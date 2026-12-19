use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Conference {
    East,
    West,
}

impl Conference {
    pub fn from_abbrev(s: &str) -> Option<Self> {
        match s {
            "E" | "East" | "Eastern" => Some(Self::East),
            "W" | "West" | "Western" => Some(Self::West),
            _ => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::East => "Eastern",
            Self::West => "Western",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Division {
    Atlantic,
    Metropolitan,
    Central,
    Pacific,
}

impl Division {
    pub fn from_abbrev(s: &str) -> Option<Self> {
        match s {
            "A" | "ATL" | "Atlantic" => Some(Self::Atlantic),
            "M" | "MET" | "Metropolitan" => Some(Self::Metropolitan),
            "C" | "CEN" | "Central" => Some(Self::Central),
            "P" | "PAC" | "Pacific" => Some(Self::Pacific),
            _ => None,
        }
    }

    pub fn index_in_conference(self) -> usize {
        match self {
            Self::Atlantic | Self::Central => 0,
            Self::Metropolitan | Self::Pacific => 1,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TeamInfo {
    pub id: usize,
    pub abbrev: String,
    pub name: String,
    pub conference: Conference,
    pub division: Division,
    pub games_played: u16,
    pub wins: u16,
    pub losses: u16,
    pub ot_losses: u16,
    pub points: u16,
    pub reg_wins: u16,
    pub row: u16,
    pub point_pctg: f64,
    #[serde(default)]
    pub goal_for: u16,
    #[serde(default)]
    pub goal_against: u16,
    pub goal_diff: i16,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScheduledGame {
    pub id: u64,
    pub date: String,
    pub home_abbrev: String,
    pub away_abbrev: String,
    pub neutral_site: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SeasonSnapshot {
    pub fetched_at: String,
    pub teams: Vec<TeamInfo>,
    pub remaining_games: Vec<ScheduledGame>,
}
