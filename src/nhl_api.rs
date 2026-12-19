use std::collections::{HashMap, HashSet};
use anyhow::{Context, Result};
use reqwest::blocking::Client;
use serde::Deserialize;

use crate::model::{Conference, Division, ScheduledGame, SeasonSnapshot, TeamInfo};

const STANDINGS_URL: &str = "https://api-web.nhle.com/v1/standings/now";
const SCHEDULE_NOW_URL: &str = "https://api-web.nhle.com/v1/schedule/now";

#[derive(Debug, Deserialize)]
struct StandingsResponse {
    #[serde(rename = "standingsDateTimeUtc")]
    standings_date_time_utc: Option<String>,
    standings: Vec<ApiStanding>,
}

/// Fetch all completed regular-season game IDs for the current season up to today.
pub fn fetch_completed_game_ids(season_start_date: &str, today_date: &str) -> Result<Vec<u64>> {
    let client = Client::builder()
        .user_agent("nhl-sim/0.1")
        .build()
        .context("failed to build HTTP client")?;

    let mut game_ids = Vec::new();
    let mut seen = HashSet::new();
    let mut next_date = Some(season_start_date.to_string());

    while let Some(date_str) = next_date {
        if date_str.as_str() > today_date {
            break;
        }
        let url = format!("https://api-web.nhle.com/v1/schedule/{date_str}");
        let sched: ScheduleResponse = client
            .get(&url)
            .send()
            .with_context(|| format!("failed to fetch schedule from {url}"))?
            .error_for_status()
            .with_context(|| format!("schedule endpoint error for {url}"))?
            .json()
            .with_context(|| format!("failed to parse schedule JSON from {url}"))?;

        for day in sched.game_week {
            if day.date.as_str() > today_date {
                continue;
            }
            for g in day.games {
                if g.game_type == 2 && (g.game_state == "OFF" || g.game_state == "FINAL") {
                    if seen.insert(g.id) {
                        game_ids.push(g.id);
                    }
                }
            }
        }

        next_date = sched.next_start_date;
    }

    game_ids.sort_unstable();
    Ok(game_ids)
}

#[derive(Debug, Deserialize)]
struct LocalizedString {
    default: String,
}

#[derive(Debug, Deserialize)]
struct ApiStanding {
    #[serde(rename = "teamAbbrev")]
    team_abbrev: LocalizedString,
    #[serde(rename = "teamName")]
    team_name: LocalizedString,
    #[serde(rename = "conferenceAbbrev")]
    conference_abbrev: String,
    #[serde(rename = "divisionAbbrev")]
    division_abbrev: String,
    #[serde(rename = "gamesPlayed")]
    games_played: u16,
    wins: u16,
    losses: u16,
    #[serde(rename = "otLosses")]
    ot_losses: u16,
    points: u16,
    #[serde(rename = "regulationWins")]
    regulation_wins: u16,
    #[serde(rename = "regulationPlusOtWins")]
    regulation_plus_ot_wins: u16,
    #[serde(rename = "pointPctg")]
    point_pctg: f64,
    #[serde(rename = "goalFor", default)]
    goal_for: u16,
    #[serde(rename = "goalAgainst", default)]
    goal_against: u16,
    #[serde(rename = "goalDifferential")]
    goal_differential: i16,
}

#[derive(Debug, Deserialize)]
struct ScheduleResponse {
    #[serde(rename = "nextStartDate")]
    next_start_date: Option<String>,
    #[serde(rename = "gameWeek")]
    game_week: Vec<ApiGameDay>,
}

#[derive(Debug, Deserialize)]
struct ApiGameDay {
    date: String,
    games: Vec<ApiGame>,
}

#[derive(Debug, Deserialize)]
struct ApiGame {
    id: u64,
    #[serde(rename = "gameType")]
    game_type: u8,
    #[serde(rename = "neutralSite")]
    #[serde(default)]
    neutral_site: bool,
    #[serde(rename = "gameState")]
    game_state: String,
    #[serde(rename = "gameScheduleState", default)]
    game_schedule_state: Option<String>,
    #[serde(rename = "awayTeam")]
    away_team: ApiScheduleTeam,
    #[serde(rename = "homeTeam")]
    home_team: ApiScheduleTeam,
}

#[derive(Debug, Deserialize)]
struct ApiScheduleTeam {
    abbrev: String,
}

pub fn fetch_live_season() -> Result<SeasonSnapshot> {
    let client = Client::builder()
        .user_agent("nhl-sim/0.1")
        .build()
        .context("failed to build HTTP client")?;

    let standings_resp: StandingsResponse = client
        .get(STANDINGS_URL)
        .send()
        .context("failed to fetch NHL standings")?
        .error_for_status()
        .context("NHL standings endpoint returned error status")?
        .json()
        .context("failed to parse NHL standings JSON")?;

    let mut teams = Vec::with_capacity(standings_resp.standings.len());
    let mut known_abbrevs = HashMap::new();

    for (idx, s) in standings_resp.standings.into_iter().enumerate() {
        let conference = Conference::from_abbrev(&s.conference_abbrev)
            .with_context(|| format!("unknown conference: {}", s.conference_abbrev))?;
        let division = Division::from_abbrev(&s.division_abbrev)
            .with_context(|| format!("unknown division: {}", s.division_abbrev))?;
        let abbrev = s.team_abbrev.default;
        known_abbrevs.insert(abbrev.clone(), idx);

        teams.push(TeamInfo {
            id: idx,
            abbrev,
            name: s.team_name.default,
            conference,
            division,
            games_played: s.games_played,
            wins: s.wins,
            losses: s.losses,
            ot_losses: s.ot_losses,
            points: s.points,
            reg_wins: s.regulation_wins,
            row: s.regulation_plus_ot_wins,
            point_pctg: s.point_pctg,
            goal_for: s.goal_for,
            goal_against: s.goal_against,
            goal_diff: s.goal_differential,
        });
    }

    let mut remaining_games = Vec::new();
    let mut seen_ids = HashSet::new();
    let mut next_url = Some(SCHEDULE_NOW_URL.to_string());
    let mut empty_reg_weeks = 0usize;

    while let Some(url) = next_url {
        let sched: ScheduleResponse = client
            .get(&url)
            .send()
            .with_context(|| format!("failed to fetch schedule from {url}"))?
            .error_for_status()
            .with_context(|| format!("schedule endpoint error for {url}"))?
            .json()
            .with_context(|| format!("failed to parse schedule JSON from {url}"))?;

        let mut week_reg_games = 0usize;
        for day in sched.game_week {
            for g in day.games {
                // gameType 2 = regular season
                if g.game_type != 2 {
                    continue;
                }
                week_reg_games += 1;

                // Skip already completed games
                if g.game_state == "OFF" || g.game_state == "FINAL" {
                    continue;
                }

                // Skip postponed / cancelled / TBD games
                if let Some(ref sched_state) = g.game_schedule_state {
                    if sched_state != "OK" {
                        continue;
                    }
                }

                if !known_abbrevs.contains_key(&g.home_team.abbrev)
                    || !known_abbrevs.contains_key(&g.away_team.abbrev)
                {
                    continue;
                }

                if seen_ids.insert(g.id) {
                    remaining_games.push(ScheduledGame {
                        id: g.id,
                        date: day.date.clone(),
                        home_abbrev: g.home_team.abbrev,
                        away_abbrev: g.away_team.abbrev,
                        neutral_site: g.neutral_site,
                    });
                }
            }
        }

        if week_reg_games == 0 {
            empty_reg_weeks += 1;
            if empty_reg_weeks >= 2 {
                break;
            }
        } else {
            empty_reg_weeks = 0;
        }

        next_url = sched
            .next_start_date
            .map(|d| format!("https://api-web.nhle.com/v1/schedule/{d}"));
    }

    // Ensure chronological order so back-to-back detection is exact
    remaining_games.sort_by(|a, b| a.date.cmp(&b.date).then_with(|| a.id.cmp(&b.id)));

    Ok(SeasonSnapshot {
        fetched_at: standings_resp
            .standings_date_time_utc
            .unwrap_or_else(|| "unknown".to_string()),
        teams,
        remaining_games,
    })
}
