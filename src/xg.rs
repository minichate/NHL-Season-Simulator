use std::collections::{HashMap, HashSet};
use std::f64::consts::FRAC_PI_2;
use std::fs;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};

use anyhow::{Context, Result};
use rayon::prelude::*;
use reqwest::blocking::Client;
use serde::{Deserialize, Serialize};

use crate::nhl_api;

const NUM_FEATURES: usize = 26;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ShotSample {
    pub game_id: u64,
    pub period: u8,
    pub time_sec: u16,
    pub shooter_team: String,
    pub defending_team: String,
    pub is_goal: bool,
    pub is_empty_net: bool,
    pub dist: f32,
    pub angle: f32,
    pub behind_net: bool,
    pub is_rebound: bool,
    pub rebound_angle_speed: f32,
    pub is_rush: bool,
    pub prev_turnover: bool,
    pub prev_faceoff: bool,
    pub is_pp: bool,
    pub is_sh: bool,
    pub is_short_even: bool,
    /// 0=wrist, 1=snap, 2=slap, 3=backhand, 4=tip/deflect, 5=wrap/other
    pub shot_type: u8,
    /// Seconds since previous unblocked shot by same team in same period (999 if none)
    pub flurry_dt: f32,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ShotCache {
    pub cached_game_ids: Vec<u64>,
    pub shots: Vec<ShotSample>,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct TeamXgStats {
    pub abbrev: String,
    pub games: u32,
    pub shots_for: u32,
    pub shots_against: u32,
    pub xgf: f64,
    pub xga: f64,
    pub flurry_xgf: f64,
    pub flurry_xga: f64,
    pub gf_non_en: u32,
    pub ga_non_en: u32,
    /// Goals Saved Above Expected (xGA_non_en - GA_non_en); positive = better goaltending
    pub gsax: f64,
}

#[derive(Debug, Clone)]
pub struct XgModelSummary {
    pub num_games: usize,
    pub num_shots: usize,
    pub num_goals: usize,
    pub cv_auc: f64,
    pub team_stats: HashMap<String, TeamXgStats>,
}

// --- Play-by-Play API JSON structures ---

#[derive(Debug, Deserialize)]
struct PbpResponse {
    id: u64,
    #[serde(rename = "homeTeam")]
    home_team: PbpTeam,
    #[serde(rename = "awayTeam")]
    away_team: PbpTeam,
    #[serde(default)]
    plays: Vec<PbpPlay>,
}

#[derive(Debug, Deserialize)]
struct PbpTeam {
    id: u64,
    abbrev: String,
}

#[derive(Debug, Deserialize)]
struct PbpPlay {
    #[serde(rename = "periodDescriptor")]
    period_descriptor: Option<PeriodDesc>,
    #[serde(rename = "timeInPeriod")]
    time_in_period: Option<String>,
    #[serde(rename = "situationCode")]
    situation_code: Option<String>,
    #[serde(rename = "homeTeamDefendingSide")]
    home_defending_side: Option<String>,
    #[serde(rename = "typeDescKey")]
    type_desc_key: Option<String>,
    details: Option<PbpDetails>,
}

#[derive(Debug, Deserialize)]
struct PeriodDesc {
    number: u8,
    #[serde(rename = "periodType")]
    period_type: Option<String>,
}

#[derive(Debug, Deserialize)]
struct PbpDetails {
    #[serde(rename = "xCoord")]
    x_coord: Option<f64>,
    #[serde(rename = "yCoord")]
    y_coord: Option<f64>,
    #[serde(rename = "shotType")]
    shot_type: Option<String>,
    #[serde(rename = "eventOwnerTeamId")]
    event_owner_team_id: Option<u64>,
}

fn parse_time_sec(s: &str) -> u16 {
    let mut it = s.split(':');
    let m: u16 = it.next().and_then(|v| v.parse().ok()).unwrap_or(0);
    let sec: u16 = it.next().and_then(|v| v.parse().ok()).unwrap_or(0);
    m * 60 + sec
}

fn encode_shot_type(s: Option<&str>) -> u8 {
    match s.unwrap_or("") {
        "wrist" => 0,
        "snap" => 1,
        "slap" => 2,
        "backhand" => 3,
        "tip-in" | "deflected" => 4,
        _ => 5,
    }
}

fn parse_game_shots(pbp: &PbpResponse) -> Vec<ShotSample> {
    let mut shots = Vec::with_capacity(80);
    let home_id = pbp.home_team.id;
    let away_id = pbp.away_team.id;

    let mut prev_period: u8 = 0;
    let mut prev_time: u16 = 0;
    let mut prev_type: &str = "";
    let mut prev_owner: u64 = 0;
    let mut prev_dist: f64 = 100.0;
    let mut prev_angle: f64 = 0.0;

    // For flurry-adjusted xG: last unblocked shot time per team in current period
    let mut last_shot_time_home: Option<u16> = None;
    let mut last_shot_time_away: Option<u16> = None;

    for play in &pbp.plays {
        let pd = match &play.period_descriptor {
            Some(p) => p,
            None => continue,
        };
        if pd.period_type.as_deref() == Some("SO") {
            continue;
        }
        let period = pd.number;
        if period != prev_period {
            prev_period = period;
            prev_time = 0;
            prev_type = "";
            prev_owner = 0;
            last_shot_time_home = None;
            last_shot_time_away = None;
        }

        let time_sec = play.time_in_period.as_deref().map(parse_time_sec).unwrap_or(prev_time);
        let type_key = play.type_desc_key.as_deref().unwrap_or("");
        let details = match &play.details {
            Some(d) => d,
            None => {
                prev_time = time_sec;
                prev_type = type_key;
                continue;
            }
        };

        let owner = details.event_owner_team_id.unwrap_or(0);
        let is_shot_event = matches!(type_key, "goal" | "shot-on-goal" | "missed-shot");

        if is_shot_event && (owner == home_id || owner == away_id) {
            if let (Some(x), Some(y)) = (details.x_coord, details.y_coord) {
                let is_home = owner == home_id;
                let target_x = match play.home_defending_side.as_deref() {
                    Some("left") => if is_home { 89.0 } else { -89.0 },
                    Some("right") => if is_home { -89.0 } else { 89.0 },
                    _ => if x >= 0.0 { 89.0 } else { -89.0 },
                };

                let dx = (target_x - x) * target_x.signum();
                let dy = y;
                let dist = (dx * dx + dy * dy).sqrt().clamp(1.0, 200.0);
                let behind_net = dx < 0.0;
                let angle = if behind_net {
                    FRAC_PI_2 + (-dx).atan2(dy.abs().max(0.01))
                } else {
                    dy.abs().atan2(dx.max(0.01))
                };

                // Parse 4-digit situationCode: [away_goalie, away_skaters, home_skaters, home_goalie]
                let (is_empty_net, is_pp, is_sh, is_short_even) =
                    if let Some(sc) = play.situation_code.as_deref() {
                        let b = sc.as_bytes();
                        if b.len() == 4 {
                            let ag = b[0].saturating_sub(b'0');
                            let a_sk = b[1].saturating_sub(b'0');
                            let h_sk = b[2].saturating_sub(b'0');
                            let hg = b[3].saturating_sub(b'0');
                            let (sh_sk, def_sk, def_g) = if is_home {
                                (h_sk, a_sk, ag)
                            } else {
                                (a_sk, h_sk, hg)
                            };
                            (
                                def_g == 0,
                                sh_sk > def_sk,
                                sh_sk < def_sk,
                                sh_sk == def_sk && sh_sk <= 4,
                            )
                        } else {
                            (false, false, false, false)
                        }
                    } else {
                        (false, false, false, false)
                    };

                let dt = time_sec.saturating_sub(prev_time) as f64;
                let prev_was_shot = matches!(
                    prev_type,
                    "shot-on-goal" | "missed-shot" | "blocked-shot"
                );
                let is_rebound = prev_was_shot && prev_owner == owner && dt <= 3.0;
                let rebound_angle_speed = if is_rebound {
                    ((angle - prev_angle).abs() / dt.max(0.5)).min(4.0)
                } else {
                    0.0
                };
                let is_rush = dt <= 4.0 && prev_dist > dist + 30.0;
                let prev_turnover = dt <= 4.0 && matches!(prev_type, "takeaway" | "giveaway");
                let prev_faceoff = dt <= 4.0 && prev_type == "faceoff";

                let flurry_dt = if is_home {
                    let gap = last_shot_time_home
                        .map(|t| time_sec.saturating_sub(t) as f32)
                        .unwrap_or(999.0);
                    last_shot_time_home = Some(time_sec);
                    gap
                } else {
                    let gap = last_shot_time_away
                        .map(|t| time_sec.saturating_sub(t) as f32)
                        .unwrap_or(999.0);
                    last_shot_time_away = Some(time_sec);
                    gap
                };

                shots.push(ShotSample {
                    game_id: pbp.id,
                    period,
                    time_sec,
                    shooter_team: if is_home {
                        pbp.home_team.abbrev.clone()
                    } else {
                        pbp.away_team.abbrev.clone()
                    },
                    defending_team: if is_home {
                        pbp.away_team.abbrev.clone()
                    } else {
                        pbp.home_team.abbrev.clone()
                    },
                    is_goal: type_key == "goal",
                    is_empty_net,
                    dist: dist as f32,
                    angle: angle as f32,
                    behind_net,
                    is_rebound,
                    rebound_angle_speed: rebound_angle_speed as f32,
                    is_rush,
                    prev_turnover,
                    prev_faceoff,
                    is_pp,
                    is_sh,
                    is_short_even,
                    shot_type: encode_shot_type(details.shot_type.as_deref()),
                    flurry_dt,
                });

                prev_dist = dist;
                prev_angle = angle;
            }
        } else if let (Some(x), Some(y)) = (details.x_coord, details.y_coord) {
            let target_x = if x >= 0.0 { 89.0 } else { -89.0 };
            let dx = (target_x - x).abs();
            prev_dist = (dx * dx + y * y).sqrt();
        }

        prev_time = time_sec;
        prev_type = type_key;
        prev_owner = owner;
    }

    shots
}

/// Load cached shots and incrementally fetch any newly completed games from the NHL Play-by-Play API.
pub fn load_or_fetch_shots(
    cache_path: &Path,
    today_date: &str,
    offline: bool,
) -> Result<ShotCache> {
    let mut cache: ShotCache = if cache_path.exists() {
        let raw = fs::read_to_string(cache_path)
            .with_context(|| format!("failed to read xG cache at {}", cache_path.display()))?;
        serde_json::from_str(&raw).unwrap_or_default()
    } else {
        ShotCache::default()
    };

    if offline {
        anyhow::ensure!(
            !cache.shots.is_empty(),
            "xG cache at {} is empty and --snapshot offline mode is active",
            cache_path.display()
        );
        return Ok(cache);
    }

    // Derive season start date (Oct 1 of season start year)
    let year: i32 = today_date.get(0..4).and_then(|s| s.parse().ok()).unwrap_or(2026);
    let month: u32 = today_date.get(5..7).and_then(|s| s.parse().ok()).unwrap_or(10);
    let season_start_year = if month >= 9 { year } else { year - 1 };
    let season_start = format!("{season_start_year}-10-01");

    let all_ids = nhl_api::fetch_completed_game_ids(&season_start, today_date)?;
    let cached_set: HashSet<u64> = cache.cached_game_ids.iter().copied().collect();
    let missing: Vec<u64> = all_ids
        .into_iter()
        .filter(|id| !cached_set.contains(id))
        .collect();

    if !missing.is_empty() {
        eprintln!(
            "Fetching play-by-play for {} games ({} already cached)...",
            missing.len(),
            cache.cached_game_ids.len()
        );
        let client = Client::builder()
            .user_agent("nhl-sim/0.1")
            .pool_max_idle_per_host(12)
            .build()
            .context("failed to build HTTP client")?;

        let done = AtomicUsize::new(0);
        let total = missing.len();

        // Limit concurrency to 8 threads to be polite to api-web.nhle.com
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(8)
            .build()
            .context("failed to build fetch thread pool")?;

        let fetched: Vec<(u64, Vec<ShotSample>)> = pool.install(|| {
            missing
                .par_iter()
                .filter_map(|&gid| {
                    let url = format!("https://api-web.nhle.com/v1/gamecenter/{gid}/play-by-play");
                    let mut pbp_opt = None;
                    for _ in 0..3 {
                        if let Ok(resp) = client.get(&url).send() {
                            if resp.status().is_success() {
                                if let Ok(p) = resp.json::<PbpResponse>() {
                                    pbp_opt = Some(p);
                                    break;
                                }
                            }
                        }
                    }
                    let c = done.fetch_add(1, Ordering::Relaxed) + 1;
                    if c % 100 == 0 || c == total {
                        eprintln!("  fetched {c}/{total} games...");
                    }
                    pbp_opt.map(|pbp| (gid, parse_game_shots(&pbp)))
                })
                .collect()
        });

        for (gid, game_shots) in fetched {
            cache.cached_game_ids.push(gid);
            cache.shots.extend(game_shots);
        }
        cache.cached_game_ids.sort_unstable();

        if let Some(parent) = cache_path.parent() {
            fs::create_dir_all(parent).ok();
        }
        let serialized = serde_json::to_string(&cache)?;
        fs::write(cache_path, serialized)
            .with_context(|| format!("failed to write xG cache to {}", cache_path.display()))?;
    }

    Ok(cache)
}

// --- xG Feature Extraction & IRLS Logistic Regression Trainer ---

#[inline]
fn extract_features(s: &ShotSample) -> [f64; NUM_FEATURES] {
    let d = (s.dist as f64) / 50.0;
    let log_d = (1.0 + s.dist as f64).ln();
    let a = s.angle as f64;
    let en = if s.is_empty_net { 1.0 } else { 0.0 };
    let reb = if s.is_rebound { 1.0 } else { 0.0 };

    let mut f = [0.0f64; NUM_FEATURES];
    f[0] = 1.0;                                    // bias
    f[1] = d;                                      // distance / 50
    f[2] = d * d;                                  // distance^2
    f[3] = log_d;                                  // ln(1 + dist)
    f[4] = a;                                      // angle (rad)
    f[5] = a * a;                                  // angle^2
    f[6] = d * a;                                  // distance * angle
    f[7] = if s.dist < 15.0 { 1.0 } else { 0.0 };  // crease / inner slot
    f[8] = if s.dist < 30.0 { 1.0 } else { 0.0 };  // slot
    f[9] = if s.behind_net { 1.0 } else { 0.0 };
    f[10] = reb;
    f[11] = s.rebound_angle_speed as f64;
    f[12] = reb * d;
    f[13] = if s.is_rush { 1.0 } else { 0.0 };
    f[14] = if s.prev_turnover { 1.0 } else { 0.0 };
    f[15] = if s.prev_faceoff { 1.0 } else { 0.0 };
    f[16] = if s.is_pp { 1.0 } else { 0.0 };
    f[17] = if s.is_sh { 1.0 } else { 0.0 };
    f[18] = if s.is_short_even { 1.0 } else { 0.0 };
    f[19] = en;
    f[20] = en * d;
    // Shot type one-hot (wrist is baseline)
    match s.shot_type {
        1 => f[21] = 1.0, // snap
        2 => f[22] = 1.0, // slap
        3 => f[23] = 1.0, // backhand
        4 => f[24] = 1.0, // tip-in / deflected
        5 => f[25] = 1.0, // wrap-around / other
        _ => {}
    }
    f
}

#[inline]
fn sigmoid(z: f64) -> f64 {
    1.0 / (1.0 + (-z.clamp(-30.0, 30.0)).exp())
}

#[inline]
fn predict_prob(w: &[f64; NUM_FEATURES], x: &[f64; NUM_FEATURES]) -> f64 {
    let mut z = 0.0;
    for i in 0..NUM_FEATURES {
        z += w[i] * x[i];
    }
    sigmoid(z)
}

/// Solve A * x = b for small N x N linear system using Gaussian elimination with partial pivoting.
fn solve_linear<const N: usize>(mut a: [[f64; N]; N], mut b: [f64; N]) -> [f64; N] {
    for i in 0..N {
        let mut pivot = i;
        let mut max_val = a[i][i].abs();
        for r in (i + 1)..N {
            if a[r][i].abs() > max_val {
                max_val = a[r][i].abs();
                pivot = r;
            }
        }
        if pivot != i {
            a.swap(i, pivot);
            b.swap(i, pivot);
        }
        let diag = a[i][i];
        if diag.abs() < 1e-12 {
            continue;
        }
        for r in (i + 1)..N {
            let factor = a[r][i] / diag;
            b[r] -= factor * b[i];
            for c in i..N {
                a[r][c] -= factor * a[i][c];
            }
        }
    }

    let mut x = [0.0f64; N];
    for i in (0..N).rev() {
        let mut sum = b[i];
        for c in (i + 1)..N {
            sum -= a[i][c] * x[c];
        }
        if a[i][i].abs() > 1e-12 {
            x[i] = sum / a[i][i];
        }
    }
    x
}

/// Fit L2-regularized logistic regression via IRLS (Newton-Raphson) on a subset of indices.
fn fit_logistic(
    features: &[[f64; NUM_FEATURES]],
    labels: &[f64],
    indices: &[usize],
    l2_reg: f64,
) -> [f64; NUM_FEATURES] {
    let mut w = [0.0f64; NUM_FEATURES];
    w[0] = -2.5; // ~7.5% baseline goal rate

    for _ in 0..10 {
        let mut hess = [[0.0f64; NUM_FEATURES]; NUM_FEATURES];
        let mut grad = [0.0f64; NUM_FEATURES];

        for &idx in indices {
            let x = &features[idx];
            let p = predict_prob(&w, x);
            let err = labels[idx] - p;
            let wt = (p * (1.0 - p)).max(1e-6);

            for i in 0..NUM_FEATURES {
                let xi = x[i];
                if xi == 0.0 {
                    continue;
                }
                grad[i] += xi * err;
                let wxi = wt * xi;
                for j in i..NUM_FEATURES {
                    let xj = x[j];
                    if xj != 0.0 {
                        hess[i][j] += wxi * xj;
                    }
                }
            }
        }

        // Symmetrize & add L2 penalty (except on bias term w[0])
        for i in 0..NUM_FEATURES {
            if i > 0 {
                hess[i][i] += l2_reg;
                grad[i] -= l2_reg * w[i];
            } else {
                hess[i][i] += 1e-6;
            }
            for j in (i + 1)..NUM_FEATURES {
                hess[j][i] = hess[i][j];
            }
        }

        let step = solve_linear(hess, grad);
        let mut max_step = 0.0f64;
        for i in 0..NUM_FEATURES {
            w[i] += step[i];
            max_step = max_step.max(step[i].abs());
        }
        if max_step < 1e-5 {
            break;
        }
    }

    w
}

/// Exact ROC-AUC via rank-sum (Mann-Whitney U).
fn compute_auc(preds: &[f64], labels: &[f64]) -> f64 {
    let mut pairs: Vec<(f64, u8)> = preds
        .iter()
        .zip(labels.iter())
        .map(|(&p, &y)| (p, if y > 0.5 { 1 } else { 0 }))
        .collect();
    pairs.sort_by(|a, b| a.0.total_cmp(&b.0));

    let mut pos_rank_sum = 0.0f64;
    let mut n_pos = 0u64;
    let mut n_neg = 0u64;

    let mut i = 0;
    while i < pairs.len() {
        let mut j = i + 1;
        while j < pairs.len() && (pairs[j].0 - pairs[i].0).abs() < 1e-12 {
            j += 1;
        }
        let avg_rank = (i + j + 1) as f64 / 2.0; // 1-based average rank for ties
        for k in i..j {
            if pairs[k].1 == 1 {
                pos_rank_sum += avg_rank;
                n_pos += 1;
            } else {
                n_neg += 1;
            }
        }
        i = j;
    }

    if n_pos == 0 || n_neg == 0 {
        return 0.5;
    }
    let u = pos_rank_sum - (n_pos * (n_pos + 1)) as f64 / 2.0;
    u / (n_pos as f64 * n_neg as f64)
}

/// Train the xG model on all season shots, compute 5-fold CV AUC, and aggregate flurry-adjusted team xG & GSAx.
pub fn train_and_score_xg(cache: &ShotCache) -> Result<XgModelSummary> {
    let n = cache.shots.len();
    anyhow::ensure!(n >= 500, "not enough shots ({n}) to train xG model");

    let features: Vec<[f64; NUM_FEATURES]> = cache.shots.iter().map(extract_features).collect();
    let labels: Vec<f64> = cache
        .shots
        .iter()
        .map(|s| if s.is_goal { 1.0 } else { 0.0 })
        .collect();

    // 5-fold cross-validation grouped by game_id (no leakage between shots in the same game)
    let mut oof_preds = vec![0.0f64; n];
    for fold in 0..5u64 {
        let mut train_idx = Vec::with_capacity(n * 4 / 5);
        let mut val_idx = Vec::with_capacity(n / 5);
        for (i, s) in cache.shots.iter().enumerate() {
            if s.game_id % 5 == fold {
                val_idx.push(i);
            } else {
                train_idx.push(i);
            }
        }
        let w_fold = fit_logistic(&features, &labels, &train_idx, 10.0);
        for &vi in &val_idx {
            oof_preds[vi] = predict_prob(&w_fold, &features[vi]);
        }
    }
    let cv_auc = compute_auc(&oof_preds, &labels);

    // Fit final model on all shots
    let all_idx: Vec<usize> = (0..n).collect();
    let weights = fit_logistic(&features, &labels, &all_idx, 10.0);

    // Score all shots and compute flurry-adjusted team xGF, xGA, and GSAx
    let mut team_stats: HashMap<String, TeamXgStats> = HashMap::new();
    let mut team_games: HashMap<String, HashSet<u64>> = HashMap::new();

    // Track per-(game, period, team) flurry p_not_scored
    let mut last_key: (u64, u8, String) = (0, 0, String::new());
    let mut p_not_scored = 1.0f64;
    let mut total_goals = 0usize;

    for (i, s) in cache.shots.iter().enumerate() {
        let raw_xg = predict_prob(&weights, &features[i]);
        if s.is_goal {
            total_goals += 1;
        }

        let is_same_flurry = s.flurry_dt <= 3.0
            && last_key.0 == s.game_id
            && last_key.1 == s.period
            && last_key.2 == s.shooter_team;

        let flurry_xg = if is_same_flurry {
            let v = p_not_scored * raw_xg;
            p_not_scored *= 1.0 - raw_xg;
            v
        } else {
            last_key = (s.game_id, s.period, s.shooter_team.clone());
            p_not_scored = 1.0 - raw_xg;
            raw_xg
        };

        team_games
            .entry(s.shooter_team.clone())
            .or_default()
            .insert(s.game_id);
        team_games
            .entry(s.defending_team.clone())
            .or_default()
            .insert(s.game_id);

        // Exclude empty-net shots from team xG strength & goalie GSAx
        if !s.is_empty_net {
            let st_for = team_stats
                .entry(s.shooter_team.clone())
                .or_insert_with(|| TeamXgStats {
                    abbrev: s.shooter_team.clone(),
                    ..Default::default()
                });
            st_for.shots_for += 1;
            st_for.xgf += raw_xg;
            st_for.flurry_xgf += flurry_xg;
            if s.is_goal {
                st_for.gf_non_en += 1;
            }

            let st_ag = team_stats
                .entry(s.defending_team.clone())
                .or_insert_with(|| TeamXgStats {
                    abbrev: s.defending_team.clone(),
                    ..Default::default()
                });
            st_ag.shots_against += 1;
            st_ag.xga += raw_xg;
            st_ag.flurry_xga += flurry_xg;
            if s.is_goal {
                st_ag.ga_non_en += 1;
            }
        }
    }

    for (abbrev, st) in &mut team_stats {
        st.games = team_games.get(abbrev).map(|g| g.len() as u32).unwrap_or(0);
        st.gsax = st.xga - (st.ga_non_en as f64);
    }

    Ok(XgModelSummary {
        num_games: cache.cached_game_ids.len(),
        num_shots: n,
        num_goals: total_goals,
        cv_auc,
        team_stats,
    })
}
