# NHL Season Simulator

A high-performance Monte Carlo simulator for NHL regular seasons, playoff seeding, Stanley Cup odds, and "who to root for" game-importance analysis, rewritten in Rust.

> **Note:** The original Python/Django/Celery implementation is preserved in git history (see commits prior to the Rust rewrite).

## Features

- **Live NHL API integration**: Fetches current standings (`goalFor`, `goalAgainst`, `RW`, `ROW`, points) and remaining regular-season games directly from `api-web.nhle.com`, filtering out completed, postponed, and cancelled games.
- **Modern 32-team NHL seeding & tiebreakers**: Top 3 per division + 2 wild cards per conference, ranked by points, regulation wins (`RW`), regulation + OT wins (`ROW`), total wins, and random tiebreak.
- **Full 4-round Stanley Cup playoff bracket**: Simulates all 15 best-of-7 series (2-2-1-1-1 home-ice format) per season to estimate Round 2, Conference Finals, Stanley Cup Finals, and Cup Win probabilities.
- **Self-trained Play-by-Play Expected Goals (`--model xg`)**:
  - Incrementally fetches and caches completed NHL play-by-play games from `api-web.nhle.com`
  - Trains a 26-feature L2-regularized logistic regression xG model in Rust (distance, angle, shot type, rebounds + cross-crease speed, rush, turnovers, faceoffs, manpower, empty net) with 5-fold cross-validated AUC
  - Computes flurry-adjusted `xGF%` and team goaltending `GSAx`, blending **54% scoring chances + 29% goaltending + 17% OT-as-tie win%** with time-decay mean reversion for future games and playoffs
- **Strength-weighted probability model** (`--model strength`, default):
  - 50/50 blend of Bayesian-shrunk points% and Pythagorean goal-differential expectation ($k = 2.1$)
  - Home-ice advantage (disabled on neutral-site games)
  - Back-to-back (B2B) fatigue penalty detected automatically from schedule dates
  - Per-season latent team-strength uncertainty (disable with `--no-uncertainty`)
  - Optional `--model uniform` mode matching the original 38/38/12/12 weights
- **"Who to root for" leverage analysis** (`--team <ABBREV>`): Computes conference seed distribution (`1..16`) and identifies the highest-leverage remaining games using an $O(1)$ incremental playoff cutline check.
- **Exact clinch / elimination & magic numbers**: Flags mathematically clinched (`*` / `CL`) and eliminated (`e` / `EL`) teams alongside points magic numbers (`MAG`).
- **Offline snapshots & structured exports**: Save/load season snapshots (`--save-snapshot` / `--snapshot`) and output as `table`, `json`, or `csv`.

## Performance

Built with zero-allocation stack state, packed `u64` tiebreak keys, integer `u32` RNG thresholds (`Xoshiro256PlusPlus`), multi-core `rayon` parallelism on CPU, and a Metal compute shader (`--gpu` on macOS) using transposed on-chip LDS memory and threadgroup-local accumulators:

- **CPU (`rayon`)**: **~430,000–470,000 full seasons/sec** (all 32 teams + 4-round Stanley Cup playoffs)
- **Metal GPU (`--gpu`)**: **~3.6M–3.7M full seasons/sec** (50,000,000 seasons + 4-round playoffs in ~13.5s on AMD Radeon Pro 5300M)

## Installation & Usage

Requires Rust (`cargo` / `rustc`).

```bash
cargo build --release
```

### Examples

```bash
# Run 100,000 simulations using live NHL API data
./target/release/nhl-sim

# Run 1,000,000 simulations with seed distribution & "who to root for" for TOR
./target/release/nhl-sim --sims 1000000 --team TOR

# Run 10,000,000 simulations on macOS Metal GPU
./target/release/nhl-sim --sims 10000000 --gpu

# Run 10,000,000 simulations on macOS Metal GPU with self-trained xG model
./target/release/nhl-sim --model xg --sims 10000000 --gpu

# Save a live snapshot for offline or reproducible runs
./target/release/nhl-sim --sims 100000 --save-snapshot snapshot.json
./target/release/nhl-sim --snapshot snapshot.json --sims 1000000 --team NYR

# Use original uniform 38/38/12/12 probabilities and export CSV
./target/release/nhl-sim --model uniform --format csv > odds.csv
```

### CLI Options

| Flag | Default | Description |
| --- | --- | --- |
| `-n, --sims <N>` | `100000` | Number of simulated seasons |
| `-t, --team <ABBREV>` | — | Focus team (e.g. `TOR`, `NYR`) for seed distribution & game leverage |
| `-m, --model <MODEL>` | `strength` | Probability model: `strength`, `xg`, or `uniform` |
| `--xg-cache <PATH>` | `~/.cache/nhl-sim/shots.json` | Cache file for parsed NHL play-by-play shots (`--model xg`) |
| `--gpu` | `false` | Run simulation on macOS Metal GPU compute shader |
| `--no-uncertainty` | `false` | Disable per-season team-strength posterior uncertainty |
| `-f, --format <FMT>` | `table` | Output format: `table`, `json`, or `csv` |
| `--top-games <N>` | `15` | Number of top "who to root for" games shown in table mode |
| `--snapshot <PATH>` | — | Load standings & schedule from a local JSON snapshot |
| `--save-snapshot <PATH>` | — | Save fetched standings & schedule to a JSON file |
| `--seed <SEED>` | `42` | Deterministic RNG seed |

## Testing

```bash
cargo test --release
```
