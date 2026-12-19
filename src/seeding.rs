use serde::Serialize;

use crate::model::{Conference, TeamInfo};

#[derive(Clone, Copy, Default)]
pub struct TeamSim {
    pub points: u16,
    pub reg_wins: u16,
    pub row: u16,
    pub wins: u16,
    pub tiebreak: u32,
}

impl TeamSim {
    #[inline(always)]
    pub fn sort_key(self) -> u64 {
        ((self.points as u64) << 53)
            | ((self.reg_wins as u64) << 46)
            | ((self.row as u64) << 39)
            | ((self.wins as u64) << 32)
            | (self.tiebreak as u64)
    }
}

/// Fast descending insertion sort for tiny stack arrays (N <= 10).
#[inline(always)]
fn sort_desc_small<const N: usize>(arr: &mut [(u64, usize); N]) {
    let mut i = 1;
    while i < N {
        let key = arr[i];
        let mut j = i;
        while j > 0 && arr[j - 1].0 < key.0 {
            arr[j] = arr[j - 1];
            j -= 1;
        }
        arr[j] = key;
        i += 1;
    }
}

/// Full conference seeding result including exact NHL playoff bracket seeds.
#[derive(Clone, Copy)]
pub struct ConferenceSeeding {
    /// All 16 teams as `(team_id, seed_0_to_15)` where `0..=7` make playoffs.
    pub ranked: [(usize, usize); 16],
    /// Top 3 teams in division 0 (Atlantic or Central).
    pub div0_top3: [usize; 3],
    /// Top 3 teams in division 1 (Metropolitan or Pacific).
    pub div1_top3: [usize; 3],
    /// Wild card 1 and Wild card 2.
    pub wc: [usize; 2],
    /// True if division 0 winner is the #1 conference seed (plays WC2); false if div 1 winner is #1.
    pub div0_is_top_seed: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum ClinchStatus {
    Clinched,
    Eliminated,
    Alive,
}

/// Precomputed conference/division team indices for zero-allocation seeding.
#[derive(Clone, Copy)]
pub struct ConferenceLayout {
    pub div0: [usize; 8],
    pub div1: [usize; 8],
}

impl ConferenceLayout {
    pub fn from_teams(teams: &[TeamInfo], conf: Conference) -> Self {
        let mut div0 = [0usize; 8];
        let mut div1 = [0usize; 8];
        let mut c0 = 0usize;
        let mut c1 = 0usize;

        for t in teams {
            if t.conference != conf {
                continue;
            }
            if t.division.index_in_conference() == 0 {
                div0[c0] = t.id;
                c0 += 1;
            } else {
                div1[c1] = t.id;
                c1 += 1;
            }
        }
        assert_eq!(c0, 8, "expected 8 teams in division 0 of {:?}", conf);
        assert_eq!(c1, 8, "expected 8 teams in division 1 of {:?}", conf);

        Self { div0, div1 }
    }

    /// Returns conference ranking (seeds 0..=15) and exact NHL playoff bracket teams.
    #[inline]
    pub fn rank_conference(&self, teams: &[TeamSim; 32]) -> ConferenceSeeding {
        let mut d0 = [(0u64, 0usize); 8];
        let mut d1 = [(0u64, 0usize); 8];

        for i in 0..8 {
            let id0 = self.div0[i];
            d0[i] = (teams[id0].sort_key(), id0);
            let id1 = self.div1[i];
            d1[i] = (teams[id1].sort_key(), id1);
        }

        sort_desc_small(&mut d0);
        sort_desc_small(&mut d1);

        let div0_is_top_seed = d0[0].0 >= d1[0].0;
        let winners = if div0_is_top_seed {
            [d0[0], d1[0]]
        } else {
            [d1[0], d0[0]]
        };

        let mut div_top = [d0[1], d0[2], d1[1], d1[2]];
        sort_desc_small(&mut div_top);

        let mut rest = [
            d0[3], d0[4], d0[5], d0[6], d0[7],
            d1[3], d1[4], d1[5], d1[6], d1[7],
        ];
        sort_desc_small(&mut rest);

        let mut ranked = [(0usize, 0usize); 16];
        ranked[0] = (winners[0].1, 0);
        ranked[1] = (winners[1].1, 1);
        for i in 0..4 {
            ranked[2 + i] = (div_top[i].1, 2 + i);
        }
        for i in 0..10 {
            ranked[6 + i] = (rest[i].1, 6 + i);
        }

        ConferenceSeeding {
            ranked,
            div0_top3: [d0[0].1, d0[1].1, d0[2].1],
            div1_top3: [d1[0].1, d1[1].1, d1[2].1],
            wc: [rest[0].1, rest[1].1],
            div0_is_top_seed,
        }
    }

    /// Exact O(15) count of teams ahead of `target_id` in its own division (`above_my`)
    /// and in the other division (`above_other`). Zero sorting!
    #[inline(always)]
    pub fn count_above(&self, teams: &[TeamSim; 32], target_id: usize, target_div: usize) -> (u8, u8) {
        let target_key = teams[target_id].sort_key();
        let (my_div, other_div) = if target_div == 0 {
            (&self.div0, &self.div1)
        } else {
            (&self.div1, &self.div0)
        };

        let mut above_my = 0u8;
        for &id in my_div {
            if id != target_id && teams[id].sort_key() > target_key {
                above_my += 1;
            }
        }
        let mut above_other = 0u8;
        for &id in other_div {
            if teams[id].sort_key() > target_key {
                above_other += 1;
            }
        }
        (above_my, above_other)
    }

    /// Exact NHL playoff qualification predicate from `(above_my, above_other)`:
    /// Top 3 in own division OR among top 2 wild cards.
    #[inline(always)]
    pub fn playoffs_from_counts(above_my: u8, above_other: u8) -> bool {
        above_my < 3 || (above_my - 3) + above_other.saturating_sub(3) < 2
    }

    /// Zero-sort exact playoff qualification check for `target_id`.
    #[inline(always)]
    pub fn is_in_playoffs(&self, teams: &[TeamSim; 32], target_id: usize, target_div: usize) -> bool {
        let (above_my, above_other) = self.count_above(teams, target_id, target_div);
        Self::playoffs_from_counts(above_my, above_other)
    }

    /// Compute mathematical clinch / elimination status and points magic number for `target_id`.
    pub fn clinch_status(
        &self,
        current_points: &[u16; 32],
        remaining_games: &[u16; 32],
        target_id: usize,
        target_div: usize,
    ) -> (ClinchStatus, Option<u16>) {
        let (my_div, other_div) = if target_div == 0 {
            (&self.div0, &self.div1)
        } else {
            (&self.div1, &self.div0)
        };

        let t_pts = current_points[target_id];
        let t_max = t_pts + 2 * remaining_games[target_id];

        // Check elimination: even if target wins all remaining games, are enough rivals already strictly ahead?
        let mut my_locked = 0u8;
        for &id in my_div {
            if id != target_id && current_points[id] > t_max {
                my_locked += 1;
            }
        }
        let mut other_locked = 0u8;
        for &id in other_div {
            if current_points[id] > t_max {
                other_locked += 1;
            }
        }
        if !Self::playoffs_from_counts(my_locked, other_locked) {
            return (ClinchStatus::Eliminated, None);
        }

        // Compute conservative playoff magic number (points needed to guarantee playoffs even if losing ties)
        let mut max_pts = [0u16; 32];
        for i in 0..32 {
            max_pts[i] = current_points[i] + 2 * remaining_games[i];
        }

        for needed_pts in t_pts..=200 {
            let mut above_my = 0u8;
            for &id in my_div {
                if id != target_id && max_pts[id] >= needed_pts {
                    above_my += 1;
                }
            }
            let mut above_other = 0u8;
            for &id in other_div {
                if max_pts[id] >= needed_pts {
                    above_other += 1;
                }
            }
            if Self::playoffs_from_counts(above_my, above_other) {
                let magic = needed_pts - t_pts;
                if magic == 0 {
                    return (ClinchStatus::Clinched, Some(0));
                }
                return (ClinchStatus::Alive, Some(magic));
            }
        }

        (ClinchStatus::Alive, None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Division;

    fn make_teams() -> Vec<TeamInfo> {
        let divs = [
            (Conference::East, Division::Atlantic),
            (Conference::East, Division::Metropolitan),
            (Conference::West, Division::Central),
            (Conference::West, Division::Pacific),
        ];
        let mut out = Vec::new();
        let mut id = 0;
        for (conf, div) in divs {
            for j in 0..8 {
                out.push(TeamInfo {
                    id,
                    abbrev: format!("T{:02}", id),
                    name: format!("Team {}", id),
                    conference: conf,
                    division: div,
                    games_played: 82,
                    wins: 40 - j as u16,
                    losses: 30,
                    ot_losses: 12,
                    points: 100 - (j as u16 * 5),
                    reg_wins: 35 - j as u16,
                    row: 38 - j as u16,
                    point_pctg: 0.6,
                    goal_for: 250,
                    goal_against: 230,
                    goal_diff: 20,
                });
                id += 1;
            }
        }
        out
    }

    #[test]
    fn test_modern_seeding_top3_plus_wildcards() {
        let info = make_teams();
        let layout = ConferenceLayout::from_teams(&info, Conference::East);
        let mut sim = [TeamSim::default(); 32];
        let atl_pts = [110, 100, 90, 88, 86, 60, 50, 40];
        let met_pts = [105, 80, 75, 70, 65, 55, 45, 35];
        for i in 0..8 {
            sim[i].points = atl_pts[i];
            sim[8 + i].points = met_pts[i];
        }
        let seeding = layout.rank_conference(&sim);
        assert_eq!(seeding.ranked[0].0, 0);
        assert_eq!(seeding.ranked[1].0, 8);
        assert_eq!(seeding.ranked[2].0, 1);
        assert_eq!(seeding.ranked[3].0, 2);
        assert_eq!(seeding.ranked[4].0, 9);
        assert_eq!(seeding.ranked[5].0, 10);
        assert_eq!(seeding.ranked[6].0, 3);
        assert_eq!(seeding.ranked[7].0, 4);
        assert!(seeding.div0_is_top_seed);
        assert_eq!(seeding.wc, [3, 4]);

        // Verify zero-sort is_in_playoffs matches rank_conference for every team in East
        for id in 0..16 {
            let div = if id < 8 { 0 } else { 1 };
            let by_rank = seeding.ranked[..8].iter().any(|&(tid, _)| tid == id);
            let by_fast = layout.is_in_playoffs(&sim, id, div);
            assert_eq!(by_rank, by_fast, "mismatch for team {id}");
        }
    }

    #[test]
    fn test_clinch_and_elimination() {
        let info = make_teams();
        let layout = ConferenceLayout::from_teams(&info, Conference::East);
        let mut pts = [0u16; 32];
        let mut rem = [2u16; 32];
        // Team 0 has 120 pts (clinched), Team 7 has 40 pts (eliminated), others ~80-95
        let atl = [120, 95, 92, 88, 84, 80, 76, 40];
        let met = [110, 94, 90, 86, 82, 78, 74, 50];
        for i in 0..8 {
            pts[i] = atl[i];
            pts[8 + i] = met[i];
        }
        rem[7] = 1; // max 42 pts
        let (st0, m0) = layout.clinch_status(&pts, &rem, 0, 0);
        assert_eq!(st0, ClinchStatus::Clinched);
        assert_eq!(m0, Some(0));

        let (st7, m7) = layout.clinch_status(&pts, &rem, 7, 0);
        assert_eq!(st7, ClinchStatus::Eliminated);
        assert_eq!(m7, None);
    }
}
