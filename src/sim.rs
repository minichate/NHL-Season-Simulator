use clap::ValueEnum;
use rand::{RngCore, SeedableRng};
use rand_xoshiro::Xoshiro256PlusPlus;
use rayon::prelude::*;
use serde::Serialize;

use crate::gpu;
use crate::model::{Conference, SeasonSnapshot};
use crate::seeding::{ClinchStatus, ConferenceLayout, ConferenceSeeding, TeamSim};
use crate::xg::XgModelSummary;

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum Backend {
    /// Multi-core CPU (rayon)
    Cpu,
    /// macOS Metal GPU compute shader
    Gpu,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum ProbModel {
    /// Team-strength weighted probabilities (Pythagorean + point% + home ice + B2B fatigue)
    Strength,
    /// Self-trained NHL Play-by-Play Expected Goals (54% flurry-xG + 29% GSAx + 17% win%)
    Xg,
    /// Original uniform weights: 38% Home Reg, 38% Away Reg, 12% Home OT/SO, 12% Away OT/SO
    Uniform,
}

#[derive(Clone, Copy)]
#[repr(u8)]
enum Outcome {
    HomeReg = 0,
    AwayReg = 1,
    HomeOt = 2,
    HomeSo = 3,
    AwayOt = 4,
    AwaySo = 5,
}

#[derive(Clone, Copy)]
pub(crate) struct SimGame {
    pub(crate) home_id: usize,
    pub(crate) away_id: usize,
    /// Cumulative u32 thresholds for [HomeReg, AwayReg, HomeOt, HomeSo, AwayOt] (AwaySo is remainder)
    pub(crate) t: [u32; 5],
}

pub(crate) struct PreparedSim {
    pub(crate) base_teams: [TeamSim; 32],
    pub(crate) current_points: [u16; 32],
    pub(crate) remaining_counts: [u16; 32],
    pub(crate) sigma_u32: [f64; 32],
    pub(crate) east_layout: ConferenceLayout,
    pub(crate) west_layout: ConferenceLayout,
    pub(crate) sim_games: Vec<SimGame>,
    pub(crate) playoff_home_u32: [[u32; 32]; 32],
    pub(crate) team_confs: [Conference; 32],
    pub(crate) team_divs: [usize; 32],
    pub(crate) target_id: Option<usize>,
    pub(crate) target_conf: Conference,
    pub(crate) target_div: usize,
    pub(crate) use_uncertainty: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct TeamOdds {
    pub abbrev: String,
    pub name: String,
    pub conference: Conference,
    pub current_points: u16,
    pub games_played: u16,
    pub avg_points: f64,
    pub status: ClinchStatus,
    pub magic_number: Option<u16>,
    pub playoff_pct: f64,
    pub division_win_pct: f64,
    pub round2_pct: f64,
    pub conf_final_pct: f64,
    pub cup_final_pct: f64,
    pub cup_win_pct: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub xgf_pct: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gsax: Option<f64>,
    pub seed_probs: Vec<f64>,
}

#[derive(Debug, Clone, Serialize)]
pub struct GameImportance {
    pub date: String,
    pub home: String,
    pub away: String,
    pub root_for: Option<String>,
    pub home_win_good: u64,
    pub home_loss_good: u64,
    pub leverage_pct: f64,
}

#[derive(Debug, Clone, Serialize)]
pub struct SimResults {
    pub num_sims: u64,
    pub backend: String,
    pub target_team: Option<String>,
    pub teams: Vec<TeamOdds>,
    pub root_for_games: Vec<GameImportance>,
}

pub(crate) struct SimAcc {
    pub(crate) in_playoffs: [u64; 32],
    pub(crate) div_wins: [u64; 32],
    pub(crate) round2: [u64; 32],
    pub(crate) conf_final: [u64; 32],
    pub(crate) cup_final: [u64; 32],
    pub(crate) cup_win: [u64; 32],
    pub(crate) total_points: [u64; 32],
    pub(crate) finish_counts: [[u64; 16]; 32],
    pub(crate) win_good: Vec<u64>,
    pub(crate) loss_good: Vec<u64>,
}

impl SimAcc {
    pub(crate) fn new(num_games: usize) -> Self {
        Self {
            in_playoffs: [0; 32],
            div_wins: [0; 32],
            round2: [0; 32],
            conf_final: [0; 32],
            cup_final: [0; 32],
            cup_win: [0; 32],
            total_points: [0; 32],
            finish_counts: [[0; 16]; 32],
            win_good: vec![0; num_games],
            loss_good: vec![0; num_games],
        }
    }

    fn merge(mut self, other: Self) -> Self {
        for i in 0..32 {
            self.in_playoffs[i] += other.in_playoffs[i];
            self.div_wins[i] += other.div_wins[i];
            self.round2[i] += other.round2[i];
            self.conf_final[i] += other.conf_final[i];
            self.cup_final[i] += other.cup_final[i];
            self.cup_win[i] += other.cup_win[i];
            self.total_points[i] += other.total_points[i];
            for s in 0..16 {
                self.finish_counts[i][s] += other.finish_counts[i][s];
            }
        }
        for i in 0..self.win_good.len() {
            self.win_good[i] += other.win_good[i];
            self.loss_good[i] += other.loss_good[i];
        }
        self
    }
}

/// Parse "YYYY-MM-DD" into a civil day number for back-to-back detection.
fn parse_day_number(date: &str) -> Option<i64> {
    let mut parts = date.split('-');
    let y: i64 = parts.next()?.parse().ok()?;
    let m: i64 = parts.next()?.parse().ok()?;
    let d: i64 = parts.next()?.parse().ok()?;
    // Howard Hinnant's civil-from-days formula
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = if m > 2 { m - 3 } else { m + 9 };
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    Some(era * 146097 + doe)
}

#[inline]
fn prob_to_u32(p: f64) -> u32 {
    (p.clamp(0.0, 1.0) * (u32::MAX as f64)) as u32
}

/// Compute [HomeReg, AwayReg, HomeOt, HomeSo, AwayOt] cumulative u32 thresholds.
fn compute_thresholds(
    home_strength: f64,
    away_strength: f64,
    neutral_site: bool,
    home_b2b: bool,
    away_b2b: bool,
    model: ProbModel,
) -> [u32; 5] {
    if model == ProbModel::Uniform {
        // 38% HomeReg, 38% AwayReg, 12% Home OT/SO (60% OT / 40% SO), 12% Away OT/SO
        return [
            prob_to_u32(0.38),
            prob_to_u32(0.76),
            prob_to_u32(0.832),
            prob_to_u32(0.88),
            prob_to_u32(0.952),
        ];
    }

    let p_home = compute_home_win_prob(home_strength, away_strength, neutral_site, home_b2b, away_b2b);

    // ~24% of NHL games go to OT/SO, slightly higher for evenly matched teams
    let p_ot_total = 0.24 * (1.0 - 0.5 * (p_home - 0.5).abs());
    let p_home_ot_so = p_ot_total * (0.5 + 0.2 * (p_home - 0.5));
    let p_away_ot_so = p_ot_total - p_home_ot_so;
    let p_home_reg = (p_home - p_home_ot_so).max(0.01);
    let p_away_reg = (1.0 - p_home - p_away_ot_so).max(0.01);

    let total = p_home_reg + p_away_reg + p_home_ot_so + p_away_ot_so;
    let t0 = p_home_reg / total;
    let t1 = t0 + p_away_reg / total;
    // 60% of extra-time games end in 3-on-3 OT (counts for ROW), 40% in shootout
    let t2 = t1 + (p_home_ot_so * 0.60) / total;
    let t3 = t1 + p_home_ot_so / total;
    let t4 = t3 + (p_away_ot_so * 0.60) / total;

    [
        prob_to_u32(t0),
        prob_to_u32(t1),
        prob_to_u32(t2),
        prob_to_u32(t3),
        prob_to_u32(t4),
    ]
}

fn compute_home_win_prob(
    home_strength: f64,
    away_strength: f64,
    neutral_site: bool,
    home_b2b: bool,
    away_b2b: bool,
) -> f64 {
    let num = home_strength * (1.0 - away_strength);
    let den = num + away_strength * (1.0 - home_strength);
    let mut p_home = if den > 0.0 { num / den } else { 0.5 };

    let mut logit_shift = 0.0;
    if !neutral_site {
        logit_shift += 0.16; // ~+4.0% home-ice advantage
    }
    if home_b2b && !away_b2b {
        logit_shift -= 0.14; // ~-3.5% back-to-back fatigue penalty
    } else if away_b2b && !home_b2b {
        logit_shift += 0.14;
    }

    if logit_shift != 0.0 {
        let logit = (p_home / (1.0 - p_home)).ln() + logit_shift;
        p_home = 1.0 / (1.0 + (-logit).exp());
    }
    p_home.clamp(0.10, 0.90)
}

#[inline(always)]
fn apply_outcome(teams: &mut [TeamSim; 32], home_id: usize, away_id: usize, outcome: Outcome) {
    match outcome {
        Outcome::HomeReg => {
            teams[home_id].points += 2;
            teams[home_id].reg_wins += 1;
            teams[home_id].row += 1;
            teams[home_id].wins += 1;
        }
        Outcome::AwayReg => {
            teams[away_id].points += 2;
            teams[away_id].reg_wins += 1;
            teams[away_id].row += 1;
            teams[away_id].wins += 1;
        }
        Outcome::HomeOt => {
            teams[home_id].points += 2;
            teams[away_id].points += 1;
            teams[home_id].row += 1;
            teams[home_id].wins += 1;
        }
        Outcome::HomeSo => {
            teams[home_id].points += 2;
            teams[away_id].points += 1;
            teams[home_id].wins += 1;
        }
        Outcome::AwayOt => {
            teams[home_id].points += 1;
            teams[away_id].points += 2;
            teams[away_id].row += 1;
            teams[away_id].wins += 1;
        }
        Outcome::AwaySo => {
            teams[home_id].points += 1;
            teams[away_id].points += 2;
            teams[away_id].wins += 1;
        }
    }
}

#[inline(always)]
fn reverse_outcome(teams: &mut [TeamSim; 32], home_id: usize, away_id: usize, outcome: Outcome) {
    match outcome {
        Outcome::HomeReg => {
            teams[home_id].points -= 2;
            teams[home_id].reg_wins -= 1;
            teams[home_id].row -= 1;
            teams[home_id].wins -= 1;
        }
        Outcome::AwayReg => {
            teams[away_id].points -= 2;
            teams[away_id].reg_wins -= 1;
            teams[away_id].row -= 1;
            teams[away_id].wins -= 1;
        }
        Outcome::HomeOt => {
            teams[home_id].points -= 2;
            teams[away_id].points -= 1;
            teams[home_id].row -= 1;
            teams[home_id].wins -= 1;
        }
        Outcome::HomeSo => {
            teams[home_id].points -= 2;
            teams[away_id].points -= 1;
            teams[home_id].wins -= 1;
        }
        Outcome::AwayOt => {
            teams[home_id].points -= 1;
            teams[away_id].points -= 2;
            teams[away_id].row -= 1;
            teams[away_id].wins -= 1;
        }
        Outcome::AwaySo => {
            teams[home_id].points -= 1;
            teams[away_id].points -= 2;
            teams[away_id].wins -= 1;
        }
    }
}

/// Fast RNG helper yielding two u32 values per Xoshiro256PlusPlus u64 step.
struct FastU32Rng {
    rng: Xoshiro256PlusPlus,
    cached: u32,
    has_cached: bool,
}

impl FastU32Rng {
    #[inline(always)]
    fn new(seed: u64) -> Self {
        Self {
            rng: Xoshiro256PlusPlus::seed_from_u64(seed),
            cached: 0,
            has_cached: false,
        }
    }

    #[inline(always)]
    fn next_u32(&mut self) -> u32 {
        if self.has_cached {
            self.has_cached = false;
            self.cached
        } else {
            let v = self.rng.next_u64();
            self.cached = (v >> 32) as u32;
            self.has_cached = true;
            v as u32
        }
    }

    /// Fast approximate zero-mean unit-variance normal via sum of 3 uniform i16s (Irwin-Hall).
    #[inline(always)]
    fn next_approx_normal(&mut self) -> f64 {
        let v = self.rng.next_u64();
        let a = (v & 0xFFFF) as f64 / 65536.0;
        let b = ((v >> 16) & 0xFFFF) as f64 / 65536.0;
        let c = ((v >> 32) & 0xFFFF) as f64 / 65536.0;
        // Sum of 3 U(0,1) has mean 1.5, variance 3/12 = 0.25, std = 0.5 -> multiply by 2.0
        (a + b + c - 1.5) * 2.0
    }
}

/// Simulate a best-of-7 NHL playoff series (2-2-1-1-1 home-ice format).
/// `higher` has home ice in games 1, 2, 5, 7; `lower` has home ice in games 3, 4, 6.
#[inline(always)]
fn sim_best_of_7(
    higher: usize,
    lower: usize,
    playoff_home_u32: &[[u32; 32]; 32],
    deltas: &[i32; 32],
    rng: &mut FastU32Rng,
) -> usize {
    let mut w_high = 0u8;
    let mut w_low = 0u8;
    let delta = (deltas[higher] as i64) - (deltas[lower] as i64);
    let p_at_high = (playoff_home_u32[higher][lower] as i64 + delta).clamp(1, u32::MAX as i64 - 1) as u32;
    let p_at_low = (playoff_home_u32[lower][higher] as i64 - delta).clamp(1, u32::MAX as i64 - 1) as u32;

    // Games 0,1,4,6 are at `higher`; games 2,3,5 are at `lower`
    const AT_HIGH: [bool; 7] = [true, true, false, false, true, false, true];
    for &at_high in &AT_HIGH {
        let r = rng.next_u32();
        let high_wins = if at_high { r < p_at_high } else { r >= p_at_low };
        if high_wins {
            w_high += 1;
            if w_high == 4 {
                return higher;
            }
        } else {
            w_low += 1;
            if w_low == 4 {
                return lower;
            }
        }
    }
    higher
}

/// Simulate one conference's 3 playoff rounds (R1 -> R2 -> Conf Final) and return the conference champion.
#[inline]
fn sim_conference_playoffs(
    seeding: &ConferenceSeeding,
    teams: &[TeamSim; 32],
    playoff_home_u32: &[[u32; 32]; 32],
    deltas: &[i32; 32],
    rng: &mut FastU32Rng,
    local: &mut SimAcc,
) -> usize {
    let (a1, a2, a3) = (seeding.div0_top3[0], seeding.div0_top3[1], seeding.div0_top3[2]);
    let (b1, b2, b3) = (seeding.div1_top3[0], seeding.div1_top3[1], seeding.div1_top3[2]);
    let (wc1, wc2) = (seeding.wc[0], seeding.wc[1]);

    // Top conference seed plays WC2; other division winner plays WC1
    let (a1_opp, b1_opp) = if seeding.div0_is_top_seed {
        (wc2, wc1)
    } else {
        (wc1, wc2)
    };

    // Round 1
    let r2_a1 = sim_best_of_7(a1, a1_opp, playoff_home_u32, deltas, rng);
    let r2_a2 = sim_best_of_7(a2, a3, playoff_home_u32, deltas, rng);
    let r2_b1 = sim_best_of_7(b1, b1_opp, playoff_home_u32, deltas, rng);
    let r2_b2 = sim_best_of_7(b2, b3, playoff_home_u32, deltas, rng);

    local.round2[r2_a1] += 1;
    local.round2[r2_a2] += 1;
    local.round2[r2_b1] += 1;
    local.round2[r2_b2] += 1;

    // Round 2 (Division Finals — higher regular-season sort_key gets home ice)
    let (h_a, l_a) = if teams[r2_a1].sort_key() >= teams[r2_a2].sort_key() {
        (r2_a1, r2_a2)
    } else {
        (r2_a2, r2_a1)
    };
    let (h_b, l_b) = if teams[r2_b1].sort_key() >= teams[r2_b2].sort_key() {
        (r2_b1, r2_b2)
    } else {
        (r2_b2, r2_b1)
    };

    let cf_a = sim_best_of_7(h_a, l_a, playoff_home_u32, deltas, rng);
    let cf_b = sim_best_of_7(h_b, l_b, playoff_home_u32, deltas, rng);
    local.conf_final[cf_a] += 1;
    local.conf_final[cf_b] += 1;

    // Round 3 (Conference Final)
    let (h_cf, l_cf) = if teams[cf_a].sort_key() >= teams[cf_b].sort_key() {
        (cf_a, cf_b)
    } else {
        (cf_b, cf_a)
    };
    let champ = sim_best_of_7(h_cf, l_cf, playoff_home_u32, deltas, rng);
    local.cup_final[champ] += 1;
    champ
}

pub fn run_simulation(
    snapshot: &SeasonSnapshot,
    num_sims: u64,
    model: ProbModel,
    uncertainty: bool,
    backend: Backend,
    xg_summary: Option<&XgModelSummary>,
    target_team: Option<&str>,
    seed: u64,
) -> anyhow::Result<SimResults> {
    anyhow::ensure!(
        snapshot.teams.len() == 32,
        "expected 32 NHL teams, got {}",
        snapshot.teams.len()
    );

    let mut base_teams = [TeamSim::default(); 32];
    let mut current_points = [0u16; 32];
    let mut remaining_counts = [0u16; 32];
    let mut strengths = [0.5f64; 32];
    let mut sigma_u32 = [0.0f64; 32];
    let mut target_id: Option<usize> = None;
    let mut target_conf = Conference::East;
    let mut target_div = 0usize;

    for t in &snapshot.teams {
        base_teams[t.id] = TeamSim {
            points: t.points,
            reg_wins: t.reg_wins,
            row: t.row,
            wins: t.wins,
            tiebreak: 0,
        };
        current_points[t.id] = t.points;

        // Bayesian-shrunk point percentage (50-game .500 prior to reflect NHL parity & mean reversion)
        let pts_strength = (t.points as f64 + 50.0) / (2.0 * t.games_played as f64 + 100.0);

        // Pythagorean win expectation from GF/GA (exponent 2.0, shrunk with 150 goals / ~50 games prior)
        let pyth_strength = if t.goal_for > 0 || t.goal_against > 0 {
            let gf = t.goal_for as f64 + 150.0;
            let ga = t.goal_against as f64 + 150.0;
            let gf_k = gf * gf;
            let ga_k = ga * ga;
            gf_k / (gf_k + ga_k)
        } else {
            pts_strength
        };

        // 50/50 blend of points% and Pythagorean goal-differential expectation
        let standings_strength = (0.5 * pts_strength + 0.5 * pyth_strength).clamp(0.30, 0.70);

        strengths[t.id] = if model == ProbModel::Xg {
            if let Some(xg_sum) = xg_summary {
                if let Some(st) = xg_sum.team_stats.get(&t.abbrev) {
                    // 54% Scoring Chances: flurry-adjusted xG Pythagorean (prior ~45 games = 125 xG)
                    let xgf = st.flurry_xgf + 125.0;
                    let xga = st.flurry_xga + 125.0;
                    let xg_strength = (xgf * xgf) / (xgf * xgf + xga * xga);

                    // 29% Goaltending: shrunk GSAx/game (prior 45 games at 0.0 GSAx)
                    let gsax_per_game = st.gsax / (st.games as f64 + 45.0);
                    let goalie_strength = (0.5 + 0.20 * gsax_per_game).clamp(0.35, 0.65);

                    // 17% Ability to Win: regulation win% treating OT/SO games as ties (prior 45 games)
                    let ot_games = t.wins.saturating_sub(t.reg_wins) + t.ot_losses;
                    let reg_win_eq = t.reg_wins as f64 + 0.5 * ot_games as f64;
                    let win_strength = (reg_win_eq + 22.5) / (t.games_played as f64 + 45.0);

                    (0.54 * xg_strength + 0.29 * goalie_strength + 0.17 * win_strength)
                        .clamp(0.32, 0.68)
                } else {
                    standings_strength
                }
            } else {
                standings_strength
            }
        } else {
            standings_strength
        };

        // Posterior uncertainty shrinks as more games are played
        let std_prob = 0.035 / (1.0 + (t.games_played as f64) / 25.0).sqrt();
        sigma_u32[t.id] = std_prob * (u32::MAX as f64);

        if let Some(target) = target_team {
            if t.abbrev.eq_ignore_ascii_case(target) {
                target_id = Some(t.id);
                target_conf = t.conference;
                target_div = t.division.index_in_conference();
            }
        }
    }

    if let Some(target) = target_team {
        anyhow::ensure!(target_id.is_some(), "unknown team abbreviation: {target}");
    }

    let east_layout = ConferenceLayout::from_teams(&snapshot.teams, Conference::East);
    let west_layout = ConferenceLayout::from_teams(&snapshot.teams, Conference::West);

    let mut abbrev_to_id = std::collections::HashMap::with_capacity(32);
    for t in &snapshot.teams {
        abbrev_to_id.insert(t.abbrev.as_str(), t.id);
    }

    // Track last played day per team for back-to-back fatigue detection + time-decay regression
    let first_day = snapshot
        .remaining_games
        .first()
        .and_then(|g| parse_day_number(&g.date));
    let mut last_day = [i64::MIN / 2; 32];
    let sim_games: Vec<SimGame> = snapshot
        .remaining_games
        .iter()
        .map(|g| {
            let home_id = abbrev_to_id[g.home_abbrev.as_str()];
            let away_id = abbrev_to_id[g.away_abbrev.as_str()];
            remaining_counts[home_id] += 1;
            remaining_counts[away_id] += 1;

            let day_num = parse_day_number(&g.date);
            let home_b2b = day_num.is_some_and(|d| d - last_day[home_id] == 1);
            let away_b2b = day_num.is_some_and(|d| d - last_day[away_id] == 1);
            if let Some(d) = day_num {
                last_day[home_id] = d;
                last_day[away_id] = d;
            }

            // Regress games further in the future slightly toward 0.500 (like MoneyPuck)
            let days_ahead = match (first_day, day_num) {
                (Some(f), Some(d)) => (d - f).max(0) as f64,
                _ => 0.0,
            };
            let decay = if model == ProbModel::Xg {
                1.0 / (1.0 + days_ahead / 360.0)
            } else {
                1.0
            };
            let hs = 0.5 + (strengths[home_id] - 0.5) * decay;
            let as_ = 0.5 + (strengths[away_id] - 0.5) * decay;

            SimGame {
                home_id,
                away_id,
                t: compute_thresholds(hs, as_, g.neutral_site, home_b2b, away_b2b, model),
            }
        })
        .collect();

    // Precompute 32x32 playoff game home-win probabilities in u32 space
    // (playoffs are ~120 days ahead -> mild time-decay regression for xG model)
    let playoff_decay = if model == ProbModel::Xg { 0.78 } else { 1.0 };
    let mut playoff_home_u32 = [[prob_to_u32(0.5); 32]; 32];
    for h in 0..32 {
        for a in 0..32 {
            let p = if model == ProbModel::Uniform {
                0.5
            } else {
                let hs = 0.5 + (strengths[h] - 0.5) * playoff_decay;
                let as_ = 0.5 + (strengths[a] - 0.5) * playoff_decay;
                compute_home_win_prob(hs, as_, false, false, false)
            };
            playoff_home_u32[h][a] = prob_to_u32(p);
        }
    }

    let team_confs: [Conference; 32] = {
        let mut arr = [Conference::East; 32];
        for t in &snapshot.teams {
            arr[t.id] = t.conference;
        }
        arr
    };
    let team_divs: [usize; 32] = {
        let mut arr = [0usize; 32];
        for t in &snapshot.teams {
            arr[t.id] = t.division.index_in_conference();
        }
        arr
    };

    let use_uncertainty = uncertainty && model != ProbModel::Uniform;

    let prep = PreparedSim {
        base_teams,
        current_points,
        remaining_counts,
        sigma_u32,
        east_layout,
        west_layout,
        sim_games,
        playoff_home_u32,
        team_confs,
        team_divs,
        target_id,
        target_conf,
        target_div,
        use_uncertainty,
    };

    let (acc, backend_name) = match backend {
        Backend::Gpu => {
            let (gpu_acc, dev_name) = gpu::run_metal(&prep, num_sims, seed)?;
            (gpu_acc, format!("Metal GPU ({dev_name})"))
        }
        Backend::Cpu => {
            let cpu_acc = run_cpu(&prep, num_sims, seed);
            (cpu_acc, "CPU (rayon)".to_string())
        }
    };

    let n_f = num_sims as f64;
    let mut team_odds: Vec<TeamOdds> = snapshot
        .teams
        .iter()
        .map(|t| {
            let layout = if t.conference == Conference::East {
                &prep.east_layout
            } else {
                &prep.west_layout
            };
            let (status, magic_number) = layout.clinch_status(
                &prep.current_points,
                &prep.remaining_counts,
                t.id,
                t.division.index_in_conference(),
            );
            let (xgf_pct, gsax) = xg_summary
                .and_then(|s| s.team_stats.get(&t.abbrev))
                .map(|st| {
                    let denom = st.flurry_xgf + st.flurry_xga;
                    let pct = if denom > 0.0 {
                        100.0 * st.flurry_xgf / denom
                    } else {
                        50.0
                    };
                    (Some(pct), Some(st.gsax))
                })
                .unwrap_or((None, None));
            TeamOdds {
                abbrev: t.abbrev.clone(),
                name: t.name.clone(),
                conference: t.conference,
                current_points: t.points,
                games_played: t.games_played,
                avg_points: acc.total_points[t.id] as f64 / n_f,
                status,
                magic_number,
                playoff_pct: 100.0 * acc.in_playoffs[t.id] as f64 / n_f,
                division_win_pct: 100.0 * acc.div_wins[t.id] as f64 / n_f,
                round2_pct: 100.0 * acc.round2[t.id] as f64 / n_f,
                conf_final_pct: 100.0 * acc.conf_final[t.id] as f64 / n_f,
                cup_final_pct: 100.0 * acc.cup_final[t.id] as f64 / n_f,
                cup_win_pct: 100.0 * acc.cup_win[t.id] as f64 / n_f,
                xgf_pct,
                gsax,
                seed_probs: acc.finish_counts[t.id]
                    .iter()
                    .map(|&c| 100.0 * c as f64 / n_f)
                    .collect(),
            }
        })
        .collect();

    team_odds.sort_by(|a, b| {
        b.playoff_pct
            .partial_cmp(&a.playoff_pct)
            .unwrap()
            .then_with(|| b.cup_win_pct.partial_cmp(&a.cup_win_pct).unwrap())
            .then_with(|| b.avg_points.partial_cmp(&a.avg_points).unwrap())
    });

    let mut root_for_games = Vec::new();
    if prep.target_id.is_some() {
        for (gi, g) in snapshot.remaining_games.iter().enumerate() {
            let wg = acc.win_good[gi];
            let lg = acc.loss_good[gi];
            if wg == 0 && lg == 0 {
                continue;
            }
            let (root_for, leverage_pct) = if wg > lg {
                (Some(g.home_abbrev.clone()), 100.0 * (wg - lg) as f64 / n_f)
            } else if lg > wg {
                (Some(g.away_abbrev.clone()), 100.0 * (lg - wg) as f64 / n_f)
            } else {
                (None, 0.0)
            };
            root_for_games.push(GameImportance {
                date: g.date.clone(),
                home: g.home_abbrev.clone(),
                away: g.away_abbrev.clone(),
                root_for,
                home_win_good: wg,
                home_loss_good: lg,
                leverage_pct,
            });
        }
        root_for_games.sort_by(|a, b| b.leverage_pct.partial_cmp(&a.leverage_pct).unwrap());
    }

    Ok(SimResults {
        num_sims,
        backend: backend_name,
        target_team: target_team.map(|s| s.to_uppercase()),
        teams: team_odds,
        root_for_games,
    })
}

fn run_cpu(prep: &PreparedSim, num_sims: u64, seed: u64) -> SimAcc {
    let chunk_size = 5_000u64;
    let num_chunks = num_sims.div_ceil(chunk_size);
    let num_games = prep.sim_games.len();
    let use_uncertainty = prep.use_uncertainty;
    let base_teams = prep.base_teams;
    let sigma_u32 = prep.sigma_u32;
    let east_layout = prep.east_layout;
    let west_layout = prep.west_layout;
    let sim_games = &prep.sim_games;
    let playoff_home_u32 = &prep.playoff_home_u32;
    let team_confs = prep.team_confs;
    let team_divs = prep.team_divs;
    let target_id = prep.target_id;
    let target_conf = prep.target_conf;
    let target_div = prep.target_div;

    (0..num_chunks)
        .into_par_iter()
        .map(|chunk_idx| {
            let start = chunk_idx * chunk_size;
            let count = (num_sims - start).min(chunk_size);
            let mut rng = FastU32Rng::new(
                seed.wrapping_add(chunk_idx.wrapping_mul(0x9E37_79B9_7F4A_7C15)),
            );
            let mut local = SimAcc::new(num_games);
            let mut outcomes = vec![Outcome::HomeReg; num_games];
            let mut deltas = [0i32; 32];

            for _ in 0..count {
                let mut teams = base_teams;
                for t in &mut teams {
                    t.tiebreak = rng.next_u32();
                }

                if use_uncertainty {
                    for i in 0..32 {
                        deltas[i] = (rng.next_approx_normal() * sigma_u32[i]) as i32;
                    }
                }

                for (gi, g) in sim_games.iter().enumerate() {
                    let r = rng.next_u32();
                    let t0 = if use_uncertainty {
                        let shift = (deltas[g.home_id] as i64) - (deltas[g.away_id] as i64);
                        (g.t[0] as i64 + shift).clamp(1, (g.t[1] as i64) - 1) as u32
                    } else {
                        g.t[0]
                    };

                    let outcome = if r < t0 {
                        Outcome::HomeReg
                    } else if r < g.t[1] {
                        Outcome::AwayReg
                    } else if r < g.t[2] {
                        Outcome::HomeOt
                    } else if r < g.t[3] {
                        Outcome::HomeSo
                    } else if r < g.t[4] {
                        Outcome::AwayOt
                    } else {
                        Outcome::AwaySo
                    };
                    apply_outcome(&mut teams, g.home_id, g.away_id, outcome);
                    if target_id.is_some() {
                        outcomes[gi] = outcome;
                    }
                }

                let east_seeding = east_layout.rank_conference(&teams);
                for &(id, seed) in &east_seeding.ranked {
                    local.total_points[id] += teams[id].points as u64;
                    local.finish_counts[id][seed] += 1;
                    if seed < 8 {
                        local.in_playoffs[id] += 1;
                    }
                    if seed < 2 {
                        local.div_wins[id] += 1;
                    }
                }

                let west_seeding = west_layout.rank_conference(&teams);
                for &(id, seed) in &west_seeding.ranked {
                    local.total_points[id] += teams[id].points as u64;
                    local.finish_counts[id][seed] += 1;
                    if seed < 8 {
                        local.in_playoffs[id] += 1;
                    }
                    if seed < 2 {
                        local.div_wins[id] += 1;
                    }
                }

                let east_champ = sim_conference_playoffs(
                    &east_seeding,
                    &teams,
                    playoff_home_u32,
                    &deltas,
                    &mut rng,
                    &mut local,
                );
                let west_champ = sim_conference_playoffs(
                    &west_seeding,
                    &teams,
                    playoff_home_u32,
                    &deltas,
                    &mut rng,
                    &mut local,
                );
                let (h_scf, l_scf) = if teams[east_champ].sort_key() >= teams[west_champ].sort_key() {
                    (east_champ, west_champ)
                } else {
                    (west_champ, east_champ)
                };
                let cup_winner = sim_best_of_7(h_scf, l_scf, playoff_home_u32, &deltas, &mut rng);
                local.cup_win[cup_winner] += 1;

                if let Some(tid) = target_id {
                    let layout = if target_conf == Conference::East {
                        &east_layout
                    } else {
                        &west_layout
                    };
                    let (base_above_my, base_above_other) =
                        layout.count_above(&teams, tid, target_div);
                    let currently_in =
                        ConferenceLayout::playoffs_from_counts(base_above_my, base_above_other);

                    let orig_pts = teams[tid].points;
                    let critical = if currently_in {
                        teams[tid].points = orig_pts.saturating_sub(4);
                        let flipped = !layout.is_in_playoffs(&teams, tid, target_div);
                        teams[tid].points = orig_pts;
                        flipped
                    } else {
                        teams[tid].points = orig_pts + 4;
                        let flipped = layout.is_in_playoffs(&teams, tid, target_div);
                        teams[tid].points = orig_pts;
                        flipped
                    };

                    if critical {
                        let target_key = teams[tid].sort_key();
                        let target_pts = orig_pts as i32;

                        for (gi, g) in sim_games.iter().enumerate() {
                            let h_in_conf = team_confs[g.home_id] == target_conf;
                            let a_in_conf = team_confs[g.away_id] == target_conf;
                            if !h_in_conf && !a_in_conf {
                                continue;
                            }

                            let orig_out = outcomes[gi];
                            if g.home_id == tid || g.away_id == tid {
                                reverse_outcome(&mut teams, g.home_id, g.away_id, orig_out);

                                apply_outcome(&mut teams, g.home_id, g.away_id, Outcome::HomeReg);
                                let win_good = layout.is_in_playoffs(&teams, tid, target_div);
                                reverse_outcome(&mut teams, g.home_id, g.away_id, Outcome::HomeReg);

                                apply_outcome(&mut teams, g.home_id, g.away_id, Outcome::AwayReg);
                                let loss_good = layout.is_in_playoffs(&teams, tid, target_div);
                                reverse_outcome(&mut teams, g.home_id, g.away_id, Outcome::AwayReg);

                                apply_outcome(&mut teams, g.home_id, g.away_id, orig_out);

                                if win_good && !loss_good {
                                    local.win_good[gi] += 1;
                                } else if loss_good && !win_good {
                                    local.loss_good[gi] += 1;
                                }
                            } else {
                                if (teams[g.home_id].points as i32 - target_pts).abs() > 4
                                    && (teams[g.away_id].points as i32 - target_pts).abs() > 4
                                {
                                    continue;
                                }

                                let mut am = base_above_my;
                                let mut ao = base_above_other;

                                if h_in_conf && teams[g.home_id].sort_key() > target_key {
                                    if team_divs[g.home_id] == target_div { am -= 1; } else { ao -= 1; }
                                }
                                if a_in_conf && teams[g.away_id].sort_key() > target_key {
                                    if team_divs[g.away_id] == target_div { am -= 1; } else { ao -= 1; }
                                }

                                reverse_outcome(&mut teams, g.home_id, g.away_id, orig_out);

                                apply_outcome(&mut teams, g.home_id, g.away_id, Outcome::HomeReg);
                                let mut am_w = am;
                                let mut ao_w = ao;
                                if h_in_conf && teams[g.home_id].sort_key() > target_key {
                                    if team_divs[g.home_id] == target_div { am_w += 1; } else { ao_w += 1; }
                                }
                                if a_in_conf && teams[g.away_id].sort_key() > target_key {
                                    if team_divs[g.away_id] == target_div { am_w += 1; } else { ao_w += 1; }
                                }
                                let win_good = ConferenceLayout::playoffs_from_counts(am_w, ao_w);
                                reverse_outcome(&mut teams, g.home_id, g.away_id, Outcome::HomeReg);

                                apply_outcome(&mut teams, g.home_id, g.away_id, Outcome::AwayReg);
                                let mut am_l = am;
                                let mut ao_l = ao;
                                if h_in_conf && teams[g.home_id].sort_key() > target_key {
                                    if team_divs[g.home_id] == target_div { am_l += 1; } else { ao_l += 1; }
                                }
                                if a_in_conf && teams[g.away_id].sort_key() > target_key {
                                    if team_divs[g.away_id] == target_div { am_l += 1; } else { ao_l += 1; }
                                }
                                let loss_good = ConferenceLayout::playoffs_from_counts(am_l, ao_l);
                                reverse_outcome(&mut teams, g.home_id, g.away_id, Outcome::AwayReg);

                                apply_outcome(&mut teams, g.home_id, g.away_id, orig_out);

                                if win_good && !loss_good {
                                    local.win_good[gi] += 1;
                                } else if loss_good && !win_good {
                                    local.loss_good[gi] += 1;
                                }
                            }
                        }
                    }
                }
            }

            local
        })
        .reduce(|| SimAcc::new(num_games), SimAcc::merge)
}
