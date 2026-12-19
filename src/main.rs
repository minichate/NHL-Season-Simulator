mod gpu;
mod model;
mod nhl_api;
mod seeding;
mod sim;
mod xg;

use std::fs;
use std::path::PathBuf;
use std::time::Instant;

use anyhow::{Context, Result};
use clap::{Parser, ValueEnum};

use crate::model::Conference;
use crate::seeding::ClinchStatus;
use crate::sim::{Backend, ProbModel, SimResults};

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum OutputFormat {
    Table,
    Json,
    Csv,
}

#[derive(Debug, Parser)]
#[command(name = "nhl-sim", about = "High-performance Monte Carlo NHL season & playoff odds simulator")]
struct Cli {
    /// Number of season simulations to run
    #[arg(short = 'n', long, default_value_t = 100_000)]
    sims: u64,

    /// Focus team abbreviation (e.g. TOR) for seed distribution & "who to root for" analysis
    #[arg(short, long)]
    team: Option<String>,

    /// Game outcome probability model
    #[arg(short, long, value_enum, default_value_t = ProbModel::Strength)]
    model: ProbModel,

    /// Run simulation on macOS Metal GPU instead of CPU
    #[arg(long, default_value_t = false)]
    gpu: bool,

    /// Disable per-season team-strength posterior uncertainty (only applies to strength model)
    #[arg(long, default_value_t = false)]
    no_uncertainty: bool,

    /// Output format
    #[arg(short, long, value_enum, default_value_t = OutputFormat::Table)]
    format: OutputFormat,

    /// Number of top "who to root for" games to display in table mode
    #[arg(long, default_value_t = 15)]
    top_games: usize,

    /// Load season snapshot from a JSON file instead of fetching live NHL API
    #[arg(long)]
    snapshot: Option<PathBuf>,

    /// Save fetched season snapshot to a JSON file
    #[arg(long)]
    save_snapshot: Option<PathBuf>,

    /// Path to cached NHL play-by-play shots JSON (used with --model xg)
    #[arg(long)]
    xg_cache: Option<PathBuf>,

    /// Deterministic RNG seed
    #[arg(long, default_value_t = 42)]
    seed: u64,
}

fn print_table(results: &SimResults, top_games: usize, elapsed_ms: f64) {
    let sims_per_sec = (results.num_sims as f64) / (elapsed_ms / 1000.0);
    println!(
        "Simulated {} seasons on {} in {:.1}ms ({:.0} seasons/sec)\n",
        results.num_sims, results.backend, elapsed_ms, sims_per_sec
    );

    let has_xg = results.teams.iter().any(|t| t.xgf_pct.is_some());
    for conf in [Conference::East, Conference::West] {
        println!("=== {} Conference ===", conf.name());
        if has_xg {
            println!(
                "{:<6} {:<23} {:>3} {:>4} {:>5} {:>4} {:>6} {:>6} {:>8} {:>7} {:>7} {:>7} {:>7} {:>7}",
                "TEAM", "NAME", "GP", "PTS", "AVG", "MAG", "xGF%", "GSAx", "PLAYOFF", "DIV%", "R2%", "CF%", "SCF%", "CUP%"
            );
            println!("{}", "-".repeat(114));
        } else {
            println!(
                "{:<6} {:<23} {:>3} {:>4} {:>5} {:>4} {:>8} {:>7} {:>7} {:>7} {:>7} {:>7}",
                "TEAM", "NAME", "GP", "PTS", "AVG", "MAG", "PLAYOFF", "DIV%", "R2%", "CF%", "SCF%", "CUP%"
            );
            println!("{}", "-".repeat(100));
        }
        for t in results.teams.iter().filter(|t| t.conference == conf) {
            let tag = match t.status {
                ClinchStatus::Clinched => "*",
                ClinchStatus::Eliminated => "e",
                ClinchStatus::Alive => "",
            };
            let team_col = format!("{}{}", t.abbrev, tag);
            let mag_col = match (t.status, t.magic_number) {
                (ClinchStatus::Clinched, _) => "CL".to_string(),
                (ClinchStatus::Eliminated, _) => "EL".to_string(),
                (_, Some(m)) => m.to_string(),
                (_, None) => "-".to_string(),
            };
            if has_xg {
                println!(
                    "{:<6} {:<23} {:>3} {:>4} {:>5.1} {:>4} {:>5.1}% {:>+6.1} {:>7.2}% {:>6.2}% {:>6.2}% {:>6.2}% {:>6.2}% {:>6.2}%",
                    team_col,
                    t.name,
                    t.games_played,
                    t.current_points,
                    t.avg_points,
                    mag_col,
                    t.xgf_pct.unwrap_or(50.0),
                    t.gsax.unwrap_or(0.0),
                    t.playoff_pct,
                    t.division_win_pct,
                    t.round2_pct,
                    t.conf_final_pct,
                    t.cup_final_pct,
                    t.cup_win_pct
                );
            } else {
                println!(
                    "{:<6} {:<23} {:>3} {:>4} {:>5.1} {:>4} {:>7.2}% {:>6.2}% {:>6.2}% {:>6.2}% {:>6.2}% {:>6.2}%",
                    team_col,
                    t.name,
                    t.games_played,
                    t.current_points,
                    t.avg_points,
                    mag_col,
                    t.playoff_pct,
                    t.division_win_pct,
                    t.round2_pct,
                    t.conf_final_pct,
                    t.cup_final_pct,
                    t.cup_win_pct
                );
            }
        }
        println!();
    }
    println!("Legend: * = mathematically clinched (CL), e = mathematically eliminated (EL), MAG = points magic number\n");

    if let Some(target) = &results.target_team {
        if let Some(t) = results.teams.iter().find(|t| &t.abbrev == target) {
            println!("=== {} Conference Seed Distribution ===", t.abbrev);
            for (i, &pct) in t.seed_probs.iter().enumerate() {
                let bar_len = (pct / 2.0).round() as usize;
                let bar = "=".repeat(bar_len);
                println!("Seed {:>2}: {:>6.2}% |{}", i + 1, pct, bar);
                if i == 7 {
                    println!("{}--- Playoff Cutline ---", "-".repeat(20));
                }
            }
            println!();
        }

        if !results.root_for_games.is_empty() {
            println!(
                "=== Top {} Games That Matter Most for {} ===",
                top_games.min(results.root_for_games.len()),
                target
            );
            println!(
                "{:<11} {:<5} {:<5} {:<9} {:>9} {:>10} {:>10}",
                "DATE", "AWAY", "HOME", "ROOT FOR", "HOME_WIN", "AWAY_WIN", "LEVERAGE"
            );
            println!("{}", "-".repeat(66));
            for g in results.root_for_games.iter().take(top_games) {
                println!(
                    "{:<11} {:<5} {:<5} {:<9} {:>9} {:>10} {:>9.3}%",
                    g.date,
                    g.away,
                    g.home,
                    g.root_for.as_deref().unwrap_or("-"),
                    g.home_win_good,
                    g.home_loss_good,
                    g.leverage_pct
                );
            }
        }
    }
}

fn print_csv(results: &SimResults) {
    println!("abbrev,name,conference,games_played,current_points,avg_points,status,magic_number,playoff_pct,division_win_pct,round2_pct,conf_final_pct,cup_final_pct,cup_win_pct");
    for t in &results.teams {
        let mag = t.magic_number.map(|m| m.to_string()).unwrap_or_default();
        println!(
            "{},\"{}\",{:?},{},{},{:.2},{:?},{},{:.4},{:.4},{:.4},{:.4},{:.4},{:.4}",
            t.abbrev,
            t.name,
            t.conference,
            t.games_played,
            t.current_points,
            t.avg_points,
            t.status,
            mag,
            t.playoff_pct,
            t.division_win_pct,
            t.round2_pct,
            t.conf_final_pct,
            t.cup_final_pct,
            t.cup_win_pct
        );
    }
}

fn main() -> Result<()> {
    let cli = Cli::parse();

    let snapshot = if let Some(path) = &cli.snapshot {
        let data = fs::read_to_string(path)
            .with_context(|| format!("failed to read snapshot from {}", path.display()))?;
        serde_json::from_str(&data).context("failed to parse snapshot JSON")?
    } else {
        nhl_api::fetch_live_season()?
    };

    if let Some(save_path) = &cli.save_snapshot {
        let json = serde_json::to_string_pretty(&snapshot)?;
        fs::write(save_path, json)
            .with_context(|| format!("failed to write snapshot to {}", save_path.display()))?;
    }

    let xg_summary = if cli.model == ProbModel::Xg {
        let cache_path = cli.xg_cache.clone().unwrap_or_else(|| {
            if let Ok(home) = std::env::var("HOME") {
                PathBuf::from(home).join(".cache/nhl-sim/shots.json")
            } else {
                PathBuf::from("xg_shots_cache.json")
            }
        });
        let today = snapshot
            .fetched_at
            .get(0..10)
            .unwrap_or("2026-12-31")
            .to_string();
        let shot_cache = xg::load_or_fetch_shots(&cache_path, &today, cli.snapshot.is_some())?;
        let t_xg = Instant::now();
        let summary = xg::train_and_score_xg(&shot_cache)?;
        if cli.format == OutputFormat::Table {
            println!(
                "Trained xG model on {} shots ({} goals) across {} games in {:.1}ms — 5-fold CV AUC: {:.4}",
                summary.num_shots,
                summary.num_goals,
                summary.num_games,
                t_xg.elapsed().as_secs_f64() * 1000.0,
                summary.cv_auc
            );
        }
        Some(summary)
    } else {
        None
    };

    let backend = if cli.gpu { Backend::Gpu } else { Backend::Cpu };
    let start = Instant::now();
    let results = sim::run_simulation(
        &snapshot,
        cli.sims,
        cli.model,
        !cli.no_uncertainty,
        backend,
        xg_summary.as_ref(),
        cli.team.as_deref(),
        cli.seed,
    )?;
    let elapsed_ms = start.elapsed().as_secs_f64() * 1000.0;

    match cli.format {
        OutputFormat::Table => print_table(&results, cli.top_games, elapsed_ms),
        OutputFormat::Json => println!("{}", serde_json::to_string_pretty(&results)?),
        OutputFormat::Csv => print_csv(&results),
    }

    Ok(())
}
