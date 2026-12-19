#[cfg(target_os = "macos")]
mod imp {
    use std::mem;
    use anyhow::{anyhow, Result};
    use metal::{CompileOptions, Device, MTLResourceOptions, MTLSize};
    use objc::rc::autoreleasepool;

    use crate::model::Conference;
    use crate::sim::{PreparedSim, SimAcc};

    const SHADER_SRC: &str = include_str!("sim.metal");

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct GpuGame {
        home_id: u32,
        away_id: u32,
        t0: u32,
        t1: u32,
        t2: u32,
        t3: u32,
        t4: u32,
        _pad: u32,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct GpuConfig {
        num_games: u32,
        sims_per_thread: u32,
        total_sims: u32,
        use_uncertainty: u32,
        target_id: u32,
        target_conf: u32,
        target_div: u32,
        _pad: u32,
        seed: u64,
        base_teams: [u32; 32],
        sigma_u32: [f32; 32],
        east_div0: [u32; 8],
        east_div1: [u32; 8],
        west_div0: [u32; 8],
        west_div1: [u32; 8],
        team_conf: [u32; 32],
        team_div: [u32; 32],
    }

    fn pick_best_device() -> Result<Device> {
        let devices = Device::all();
        // Prefer discrete (non-low-power) GPU such as AMD Radeon Pro, else system default
        if let Some(d) = devices.into_iter().find(|d| !d.is_low_power()) {
            return Ok(d);
        }
        Device::system_default().ok_or_else(|| anyhow!("no Metal GPU device found"))
    }

    pub fn run_metal(prep: &PreparedSim, num_sims: u64, seed: u64) -> Result<(SimAcc, String)> {
        autoreleasepool(|| {
            let device = pick_best_device()?;
            let dev_name = device.name().to_string();

            let options = CompileOptions::new();
            let library = device
                .new_library_with_source(SHADER_SRC, &options)
                .map_err(|e| anyhow!("Metal shader compile error: {e}"))?;
            let func = library
                .get_function("simulate_seasons", None)
                .map_err(|e| anyhow!("Metal function lookup error: {e}"))?;
            let pipeline = device
                .new_compute_pipeline_state_with_function(&func)
                .map_err(|e| anyhow!("Metal pipeline error: {e}"))?;

            let queue = device.new_command_queue();

            let gpu_games: Vec<GpuGame> = prep
                .sim_games
                .iter()
                .map(|g| GpuGame {
                    home_id: g.home_id as u32,
                    away_id: g.away_id as u32,
                    t0: g.t[0],
                    t1: g.t[1],
                    t2: g.t[2],
                    t3: g.t[3],
                    t4: g.t[4],
                    _pad: 0,
                })
                .collect();

            let mut playoff_flat = [0u32; 32 * 32];
            for h in 0..32 {
                for a in 0..32 {
                    playoff_flat[h * 32 + a] = prep.playoff_home_u32[h][a];
                }
            }

            let ro_opts = if device.has_unified_memory() {
                MTLResourceOptions::StorageModeShared
            } else {
                MTLResourceOptions::StorageModeManaged
            };
            let games_buf = device.new_buffer_with_data(
                gpu_games.as_ptr() as *const _,
                (gpu_games.len().max(1) * mem::size_of::<GpuGame>()) as u64,
                ro_opts,
            );
            let playoff_buf = device.new_buffer_with_data(
                playoff_flat.as_ptr() as *const _,
                mem::size_of_val(&playoff_flat) as u64,
                ro_opts,
            );

            let num_games = prep.sim_games.len();
            let mut base_teams_packed = [0u32; 32];
            for i in 0..32 {
                let t = prep.base_teams[i];
                base_teams_packed[i] = ((t.points as u32) << 24)
                    | ((t.reg_wins as u32) << 17)
                    | ((t.row as u32) << 10)
                    | ((t.wins as u32) << 3);
            }

            let mut sigma_f32 = [0.0f32; 32];
            let mut team_conf_u32 = [0u32; 32];
            let mut team_div_u32 = [0u32; 32];
            for i in 0..32 {
                sigma_f32[i] = prep.sigma_u32[i] as f32;
                team_conf_u32[i] = if prep.team_confs[i] == Conference::East { 0 } else { 1 };
                team_div_u32[i] = prep.team_divs[i] as u32;
            }

            let mut east_div0 = [0u32; 8];
            let mut east_div1 = [0u32; 8];
            let mut west_div0 = [0u32; 8];
            let mut west_div1 = [0u32; 8];
            for i in 0..8 {
                east_div0[i] = prep.east_layout.div0[i] as u32;
                east_div1[i] = prep.east_layout.div1[i] as u32;
                west_div0[i] = prep.west_layout.div0[i] as u32;
                west_div1[i] = prep.west_layout.div1[i] as u32;
            }

            let make_zero_buf = |count: usize| {
                let bytes = (count.max(1) * mem::size_of::<u32>()) as u64;
                device.new_buffer(bytes, MTLResourceOptions::StorageModeShared)
            };

            let b_in_playoffs = make_zero_buf(32);
            let b_div_wins = make_zero_buf(32);
            let b_round2 = make_zero_buf(32);
            let b_conf_final = make_zero_buf(32);
            let b_cup_final = make_zero_buf(32);
            let b_cup_win = make_zero_buf(32);
            let b_total_points = make_zero_buf(32);
            let b_finish_counts = make_zero_buf(32 * 16);
            let b_win_good = make_zero_buf(num_games.max(1));
            let b_loss_good = make_zero_buf(num_games.max(1));

            let mut total_acc = SimAcc::new(num_games);

            // Chunk into <= 2,000,000 sims per GPU command buffer to avoid u32 overflow & watchdog timeouts
            let max_batch: u64 = 2_000_000;
            let mut remaining = num_sims;
            let mut batch_idx = 0u64;

            while remaining > 0 {
                let batch_sims = remaining.min(max_batch) as u32;
                remaining -= batch_sims as u64;

                // Zero output buffers before each batch
                unsafe {
                    for (buf, len) in [
                        (&b_in_playoffs, 32),
                        (&b_div_wins, 32),
                        (&b_round2, 32),
                        (&b_conf_final, 32),
                        (&b_cup_final, 32),
                        (&b_cup_win, 32),
                        (&b_total_points, 32),
                        (&b_finish_counts, 32 * 16),
                        (&b_win_good, num_games.max(1)),
                        (&b_loss_good, num_games.max(1)),
                    ] {
                        std::ptr::write_bytes(buf.contents() as *mut u32, 0, len);
                    }
                }

                // Target ~16,384 threads per batch for high GPU occupancy + low atomic contention
                let target_threads: u32 = 16_384;
                let sims_per_thread = batch_sims.div_ceil(target_threads).max(1);
                let num_threads = batch_sims.div_ceil(sims_per_thread);

                let cfg = GpuConfig {
                    num_games: num_games as u32,
                    sims_per_thread,
                    total_sims: batch_sims,
                    use_uncertainty: if prep.use_uncertainty { 1 } else { 0 },
                    target_id: prep.target_id.map(|id| id as u32).unwrap_or(32),
                    target_conf: if prep.target_conf == Conference::East { 0 } else { 1 },
                    target_div: prep.target_div as u32,
                    _pad: 0,
                    seed: seed.wrapping_add(batch_idx.wrapping_mul(0xD1B5_4A32_D192_ED03)),
                    base_teams: base_teams_packed,
                    sigma_u32: sigma_f32,
                    east_div0,
                    east_div1,
                    west_div0,
                    west_div1,
                    team_conf: team_conf_u32,
                    team_div: team_div_u32,
                };

                let cfg_buf = device.new_buffer_with_data(
                    &cfg as *const GpuConfig as *const _,
                    mem::size_of::<GpuConfig>() as u64,
                    MTLResourceOptions::StorageModeShared,
                );

                let cmd = queue.new_command_buffer();
                let enc = cmd.new_compute_command_encoder();
                enc.set_compute_pipeline_state(&pipeline);
                enc.set_buffer(0, Some(&cfg_buf), 0);
                enc.set_buffer(1, Some(&games_buf), 0);
                enc.set_buffer(2, Some(&playoff_buf), 0);
                enc.set_buffer(3, Some(&b_in_playoffs), 0);
                enc.set_buffer(4, Some(&b_div_wins), 0);
                enc.set_buffer(5, Some(&b_round2), 0);
                enc.set_buffer(6, Some(&b_conf_final), 0);
                enc.set_buffer(7, Some(&b_cup_final), 0);
                enc.set_buffer(8, Some(&b_cup_win), 0);
                enc.set_buffer(9, Some(&b_total_points), 0);
                enc.set_buffer(10, Some(&b_finish_counts), 0);
                enc.set_buffer(11, Some(&b_win_good), 0);
                enc.set_buffer(12, Some(&b_loss_good), 0);

                let tg_size: u64 = 64;
                let padded_threads = (num_threads as u64).div_ceil(tg_size) * tg_size;
                let grid_size = MTLSize::new(padded_threads, 1, 1);
                let threadgroup_size = MTLSize::new(tg_size, 1, 1);
                enc.dispatch_threads(grid_size, threadgroup_size);
                enc.end_encoding();

                cmd.commit();
                cmd.wait_until_completed();

                // Read back u32 results into u64 accumulator
                unsafe {
                    let s_in = std::slice::from_raw_parts(b_in_playoffs.contents() as *const u32, 32);
                    let s_div = std::slice::from_raw_parts(b_div_wins.contents() as *const u32, 32);
                    let s_r2 = std::slice::from_raw_parts(b_round2.contents() as *const u32, 32);
                    let s_cf = std::slice::from_raw_parts(b_conf_final.contents() as *const u32, 32);
                    let s_scf = std::slice::from_raw_parts(b_cup_final.contents() as *const u32, 32);
                    let s_cup = std::slice::from_raw_parts(b_cup_win.contents() as *const u32, 32);
                    let s_pts = std::slice::from_raw_parts(b_total_points.contents() as *const u32, 32);
                    let s_fin = std::slice::from_raw_parts(b_finish_counts.contents() as *const u32, 32 * 16);
                    let s_wg = std::slice::from_raw_parts(b_win_good.contents() as *const u32, num_games);
                    let s_lg = std::slice::from_raw_parts(b_loss_good.contents() as *const u32, num_games);

                    for i in 0..32 {
                        total_acc.in_playoffs[i] += s_in[i] as u64;
                        total_acc.div_wins[i] += s_div[i] as u64;
                        total_acc.round2[i] += s_r2[i] as u64;
                        total_acc.conf_final[i] += s_cf[i] as u64;
                        total_acc.cup_final[i] += s_scf[i] as u64;
                        total_acc.cup_win[i] += s_cup[i] as u64;
                        total_acc.total_points[i] += s_pts[i] as u64;
                        for s in 0..16 {
                            total_acc.finish_counts[i][s] += s_fin[i * 16 + s] as u64;
                        }
                    }
                    for gi in 0..num_games {
                        total_acc.win_good[gi] += s_wg[gi] as u64;
                        total_acc.loss_good[gi] += s_lg[gi] as u64;
                    }
                }

                batch_idx += 1;
            }

            Ok((total_acc, dev_name))
        })
    }
}

#[cfg(not(target_os = "macos"))]
mod imp {
    use anyhow::{bail, Result};
    use crate::sim::{PreparedSim, SimAcc};

    pub fn run_metal(_prep: &PreparedSim, _num_sims: u64, _seed: u64) -> Result<(SimAcc, String)> {
        bail!("Metal GPU backend is only supported on macOS")
    }
}

pub use imp::run_metal;
