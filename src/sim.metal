#include <metal_stdlib>
using namespace metal;

// Packed team state in 32 bits:
// [31..24] points (8 bits, max 168)
// [23..17] reg_wins (7 bits, max 84)
// [16..10] row (7 bits, max 84)
// [9..3]   wins (7 bits, max 84)
// [2..0]   unused (0)
constant uint ADD_REG_WIN = (2u << 24) | (1u << 17) | (1u << 10) | (1u << 3);
constant uint ADD_OT_WIN  = (2u << 24) | (1u << 10) | (1u << 3);
constant uint ADD_SO_WIN  = (2u << 24) | (1u << 3);
constant uint ADD_OT_LOSS = (1u << 24);

constant uint TG_SIZE = 64u;

struct GpuGame {
    uint home_id;
    uint away_id;
    uint t0;
    uint t1;
    uint t2;
    uint t3;
    uint t4;
    uint _pad;
};

struct GpuConfig {
    uint num_games;
    uint sims_per_thread;
    uint total_sims;
    uint use_uncertainty;
    uint target_id;     // 32 = none
    uint target_conf;   // 0 = East, 1 = West
    uint target_div;    // 0 or 1
    uint _pad;
    ulong seed;
    uint base_teams[32];
    float sigma_u32[32];
    uint east_div0[8];
    uint east_div1[8];
    uint west_div0[8];
    uint west_div1[8];
    uint team_conf[32];
    uint team_div[32];
};

// xoshiro128++ RNG (16 bytes state)
inline uint rotl32(uint x, uint k) {
    return (x << k) | (x >> (32u - k));
}

inline uint next_u32(thread uint4 &s) {
    uint result = rotl32(s.x + s.w, 7u) + s.x;
    uint t = s.y << 9u;
    s.z ^= s.x;
    s.w ^= s.y;
    s.y ^= s.z;
    s.x ^= s.w;
    s.z ^= t;
    s.w = rotl32(s.w, 11u);
    return result;
}

inline ulong splitmix64(thread ulong &x) {
    ulong z = (x += 0x9E3779B97F4A7C15ULL);
    z = (z ^ (z >> 30)) * 0xBF58476D1CE4E5B9ULL;
    z = (z ^ (z >> 27)) * 0x94D049BB133111EBULL;
    return z ^ (z >> 31);
}

inline uint4 seed_rng(ulong seed) {
    ulong a = splitmix64(seed);
    ulong b = splitmix64(seed);
    return uint4((uint)a, (uint)(a >> 32), (uint)b, (uint)(b >> 32));
}

inline float next_approx_normal(thread uint4 &rng) {
    uint r0 = next_u32(rng);
    uint r1 = next_u32(rng);
    float a = float(r0 & 0xFFFFu) * (1.0f / 65536.0f);
    float b = float(r0 >> 16) * (1.0f / 65536.0f);
    float c = float(r1 & 0xFFFFu) * (1.0f / 65536.0f);
    return (a + b + c - 1.5f) * 2.0f;
}

inline uint tiebreak_hash(uint sim_tb, uint team_id) {
    uint h = (sim_tb ^ (team_id * 0x9E3779B9u)) * 0x85EBCA6Bu;
    h ^= h >> 13;
    h *= 0xC2B2AE35u;
    return (h ^ (h >> 16)) >> 5; // 27 bits
}

inline ulong make_sort_key(uint packed, uint sim_tb, uint id) {
    return ((ulong)packed << 32) | ((ulong)tiebreak_hash(sim_tb, id) << 5) | (ulong)(id & 31u);
}

inline uint key_id(ulong k) {
    return (uint)(k & 31u);
}

inline void sort_desc_8(thread ulong a[8]) {
    for (uint i = 1; i < 8; ++i) {
        ulong key = a[i];
        uint j = i;
        while (j > 0 && a[j - 1] < key) {
            a[j] = a[j - 1];
            --j;
        }
        a[j] = key;
    }
}

inline void sort_desc_4(thread ulong a[4]) {
    for (uint i = 1; i < 4; ++i) {
        ulong key = a[i];
        uint j = i;
        while (j > 0 && a[j - 1] < key) {
            a[j] = a[j - 1];
            --j;
        }
        a[j] = key;
    }
}

inline void sort_desc_10(thread ulong a[10]) {
    for (uint i = 1; i < 10; ++i) {
        ulong key = a[i];
        uint j = i;
        while (j > 0 && a[j - 1] < key) {
            a[j] = a[j - 1];
            --j;
        }
        a[j] = key;
    }
}

// Transposed LDS indexing: team_id * TG_SIZE + lid (bank-conflict-free)
inline void apply_outcome_lds(threadgroup uint *tg_teams, uint lid, uint h, uint a, uint outcome) {
    uint hi = h * TG_SIZE + lid;
    uint ai = a * TG_SIZE + lid;
    if (outcome == 0u) {
        tg_teams[hi] += ADD_REG_WIN;
    } else if (outcome == 1u) {
        tg_teams[ai] += ADD_REG_WIN;
    } else if (outcome == 2u) {
        tg_teams[hi] += ADD_OT_WIN;
        tg_teams[ai] += ADD_OT_LOSS;
    } else if (outcome == 3u) {
        tg_teams[hi] += ADD_SO_WIN;
        tg_teams[ai] += ADD_OT_LOSS;
    } else if (outcome == 4u) {
        tg_teams[hi] += ADD_OT_LOSS;
        tg_teams[ai] += ADD_OT_WIN;
    } else {
        tg_teams[hi] += ADD_OT_LOSS;
        tg_teams[ai] += ADD_SO_WIN;
    }
}

inline void reverse_outcome_lds(threadgroup uint *tg_teams, uint lid, uint h, uint a, uint outcome) {
    uint hi = h * TG_SIZE + lid;
    uint ai = a * TG_SIZE + lid;
    if (outcome == 0u) {
        tg_teams[hi] -= ADD_REG_WIN;
    } else if (outcome == 1u) {
        tg_teams[ai] -= ADD_REG_WIN;
    } else if (outcome == 2u) {
        tg_teams[hi] -= ADD_OT_WIN;
        tg_teams[ai] -= ADD_OT_LOSS;
    } else if (outcome == 3u) {
        tg_teams[hi] -= ADD_SO_WIN;
        tg_teams[ai] -= ADD_OT_LOSS;
    } else if (outcome == 4u) {
        tg_teams[hi] -= ADD_OT_LOSS;
        tg_teams[ai] -= ADD_OT_WIN;
    } else {
        tg_teams[hi] -= ADD_OT_LOSS;
        tg_teams[ai] -= ADD_SO_WIN;
    }
}

inline uint sim_best_of_7(
    uint higher,
    uint lower,
    device const uint *playoff_home_u32,
    threadgroup const int *tg_deltas,
    uint lid,
    thread uint4 &rng
) {
    uint w_high = 0;
    uint w_low = 0;
    long delta = (long)tg_deltas[higher * TG_SIZE + lid] - (long)tg_deltas[lower * TG_SIZE + lid];
    long p_h = (long)playoff_home_u32[higher * 32u + lower] + delta;
    long p_l = (long)playoff_home_u32[lower * 32u + higher] - delta;
    uint p_at_high = (uint)clamp(p_h, 1L, 4294967294L);
    uint p_at_low  = (uint)clamp(p_l, 1L, 4294967294L);

    const bool at_high[7] = { true, true, false, false, true, false, true };
    for (uint g = 0; g < 7; ++g) {
        uint r = next_u32(rng);
        bool high_wins = at_high[g] ? (r < p_at_high) : (r >= p_at_low);
        if (high_wins) {
            if (++w_high == 4u) return higher;
        } else {
            if (++w_low == 4u) return lower;
        }
    }
    return higher;
}

inline bool playoffs_from_counts(uint above_my, uint above_other) {
    uint other_wc = (above_other > 3u) ? (above_other - 3u) : 0u;
    return (above_my < 3u) || ((above_my - 3u) + other_wc < 2u);
}

inline void count_above_lds(
    threadgroup const uint *tg_teams,
    uint lid,
    constant uint my_div[8],
    constant uint other_div[8],
    uint tid,
    uint sim_tb,
    thread uint &above_my,
    thread uint &above_other
) {
    ulong tkey = make_sort_key(tg_teams[tid * TG_SIZE + lid], sim_tb, tid);
    above_my = 0u;
    for (uint i = 0; i < 8; ++i) {
        uint id = my_div[i];
        if (id != tid && make_sort_key(tg_teams[id * TG_SIZE + lid], sim_tb, id) > tkey) {
            above_my += 1u;
        }
    }
    above_other = 0u;
    for (uint i = 0; i < 8; ++i) {
        uint id = other_div[i];
        if (make_sort_key(tg_teams[id * TG_SIZE + lid], sim_tb, id) > tkey) {
            above_other += 1u;
        }
    }
}

struct ConfBracket {
    uint div0_top3[3];
    uint div1_top3[3];
    uint wc[2];
    bool div0_is_top;
};

inline ConfBracket rank_and_tally_lds(
    threadgroup const uint *tg_teams,
    uint lid,
    constant uint div0[8],
    constant uint div1[8],
    uint sim_tb,
    threadgroup atomic_uint *tg_in_playoffs,
    threadgroup atomic_uint *tg_div_wins,
    threadgroup atomic_uint *tg_total_points,
    threadgroup atomic_uint *tg_finish_counts
) {
    ulong d0[8];
    ulong d1[8];
    for (uint i = 0; i < 8; ++i) {
        uint id0 = div0[i];
        d0[i] = make_sort_key(tg_teams[id0 * TG_SIZE + lid], sim_tb, id0);
        uint id1 = div1[i];
        d1[i] = make_sort_key(tg_teams[id1 * TG_SIZE + lid], sim_tb, id1);
    }
    sort_desc_8(d0);
    sort_desc_8(d1);

    bool div0_is_top = (d0[0] >= d1[0]);
    ulong w0 = div0_is_top ? d0[0] : d1[0];
    ulong w1 = div0_is_top ? d1[0] : d0[0];

    ulong div_top[4] = { d0[1], d0[2], d1[1], d1[2] };
    sort_desc_4(div_top);

    ulong rest[10] = {
        d0[3], d0[4], d0[5], d0[6], d0[7],
        d1[3], d1[4], d1[5], d1[6], d1[7]
    };
    sort_desc_10(rest);

    uint ids[16];
    ids[0] = key_id(w0);
    ids[1] = key_id(w1);
    for (uint i = 0; i < 4; ++i) ids[2 + i] = key_id(div_top[i]);
    for (uint i = 0; i < 10; ++i) ids[6 + i] = key_id(rest[i]);

    for (uint s = 0; s < 16; ++s) {
        uint id = ids[s];
        uint pts = tg_teams[id * TG_SIZE + lid] >> 24;
        atomic_fetch_add_explicit(&tg_total_points[id], pts, memory_order_relaxed);
        atomic_fetch_add_explicit(&tg_finish_counts[id * 16u + s], 1u, memory_order_relaxed);
        if (s < 8u) {
            atomic_fetch_add_explicit(&tg_in_playoffs[id], 1u, memory_order_relaxed);
        }
        if (s < 2u) {
            atomic_fetch_add_explicit(&tg_div_wins[id], 1u, memory_order_relaxed);
        }
    }

    ConfBracket b;
    b.div0_top3[0] = key_id(d0[0]);
    b.div0_top3[1] = key_id(d0[1]);
    b.div0_top3[2] = key_id(d0[2]);
    b.div1_top3[0] = key_id(d1[0]);
    b.div1_top3[1] = key_id(d1[1]);
    b.div1_top3[2] = key_id(d1[2]);
    b.wc[0] = key_id(rest[0]);
    b.wc[1] = key_id(rest[1]);
    b.div0_is_top = div0_is_top;
    return b;
}

inline uint sim_conf_playoffs_lds(
    ConfBracket b,
    threadgroup const uint *tg_teams,
    uint lid,
    uint sim_tb,
    device const uint *playoff_home_u32,
    threadgroup const int *tg_deltas,
    thread uint4 &rng,
    threadgroup atomic_uint *tg_round2,
    threadgroup atomic_uint *tg_conf_final,
    threadgroup atomic_uint *tg_cup_final
) {
    uint a1 = b.div0_top3[0], a2 = b.div0_top3[1], a3 = b.div0_top3[2];
    uint b1 = b.div1_top3[0], b2 = b.div1_top3[1], b3 = b.div1_top3[2];
    uint wc1 = b.wc[0], wc2 = b.wc[1];
    uint a1_opp = b.div0_is_top ? wc2 : wc1;
    uint b1_opp = b.div0_is_top ? wc1 : wc2;

    uint r2_a1 = sim_best_of_7(a1, a1_opp, playoff_home_u32, tg_deltas, lid, rng);
    uint r2_a2 = sim_best_of_7(a2, a3,     playoff_home_u32, tg_deltas, lid, rng);
    uint r2_b1 = sim_best_of_7(b1, b1_opp, playoff_home_u32, tg_deltas, lid, rng);
    uint r2_b2 = sim_best_of_7(b2, b3,     playoff_home_u32, tg_deltas, lid, rng);

    atomic_fetch_add_explicit(&tg_round2[r2_a1], 1u, memory_order_relaxed);
    atomic_fetch_add_explicit(&tg_round2[r2_a2], 1u, memory_order_relaxed);
    atomic_fetch_add_explicit(&tg_round2[r2_b1], 1u, memory_order_relaxed);
    atomic_fetch_add_explicit(&tg_round2[r2_b2], 1u, memory_order_relaxed);

    bool a_swap = make_sort_key(tg_teams[r2_a1 * TG_SIZE + lid], sim_tb, r2_a1)
                < make_sort_key(tg_teams[r2_a2 * TG_SIZE + lid], sim_tb, r2_a2);
    uint cf_a = sim_best_of_7(a_swap ? r2_a2 : r2_a1, a_swap ? r2_a1 : r2_a2, playoff_home_u32, tg_deltas, lid, rng);

    bool b_swap = make_sort_key(tg_teams[r2_b1 * TG_SIZE + lid], sim_tb, r2_b1)
                < make_sort_key(tg_teams[r2_b2 * TG_SIZE + lid], sim_tb, r2_b2);
    uint cf_b = sim_best_of_7(b_swap ? r2_b2 : r2_b1, b_swap ? r2_b1 : r2_b2, playoff_home_u32, tg_deltas, lid, rng);

    atomic_fetch_add_explicit(&tg_conf_final[cf_a], 1u, memory_order_relaxed);
    atomic_fetch_add_explicit(&tg_conf_final[cf_b], 1u, memory_order_relaxed);

    bool cf_swap = make_sort_key(tg_teams[cf_a * TG_SIZE + lid], sim_tb, cf_a)
                 < make_sort_key(tg_teams[cf_b * TG_SIZE + lid], sim_tb, cf_b);
    uint champ = sim_best_of_7(cf_swap ? cf_b : cf_a, cf_swap ? cf_a : cf_b, playoff_home_u32, tg_deltas, lid, rng);
    atomic_fetch_add_explicit(&tg_cup_final[champ], 1u, memory_order_relaxed);
    return champ;
}

kernel void simulate_seasons(
    constant GpuConfig &cfg [[buffer(0)]],
    device const GpuGame *games [[buffer(1)]],
    device const uint *playoff_home_u32 [[buffer(2)]],
    device atomic_uint *out_in_playoffs [[buffer(3)]],
    device atomic_uint *out_div_wins [[buffer(4)]],
    device atomic_uint *out_round2 [[buffer(5)]],
    device atomic_uint *out_conf_final [[buffer(6)]],
    device atomic_uint *out_cup_final [[buffer(7)]],
    device atomic_uint *out_cup_win [[buffer(8)]],
    device atomic_uint *out_total_points [[buffer(9)]],
    device atomic_uint *out_finish_counts [[buffer(10)]],
    device atomic_uint *out_win_good [[buffer(11)]],
    device atomic_uint *out_loss_good [[buffer(12)]],
    uint gid [[thread_position_in_grid]],
    uint lid [[thread_position_in_threadgroup]]
) {
    // On-chip LDS storage (~19 KB total): zero scratch spills & 16,000x fewer global atomics!
    threadgroup uint tg_teams[32 * TG_SIZE];
    threadgroup int  tg_deltas[32 * TG_SIZE];
    threadgroup atomic_uint tg_in_playoffs[32];
    threadgroup atomic_uint tg_div_wins[32];
    threadgroup atomic_uint tg_round2[32];
    threadgroup atomic_uint tg_conf_final[32];
    threadgroup atomic_uint tg_cup_final[32];
    threadgroup atomic_uint tg_cup_win[32];
    threadgroup atomic_uint tg_total_points[32];
    threadgroup atomic_uint tg_finish_counts[32 * 16];

    // Cooperatively zero threadgroup accumulators
    if (lid < 32u) {
        atomic_store_explicit(&tg_in_playoffs[lid], 0u, memory_order_relaxed);
        atomic_store_explicit(&tg_div_wins[lid], 0u, memory_order_relaxed);
        atomic_store_explicit(&tg_round2[lid], 0u, memory_order_relaxed);
        atomic_store_explicit(&tg_conf_final[lid], 0u, memory_order_relaxed);
        atomic_store_explicit(&tg_cup_final[lid], 0u, memory_order_relaxed);
        atomic_store_explicit(&tg_cup_win[lid], 0u, memory_order_relaxed);
        atomic_store_explicit(&tg_total_points[lid], 0u, memory_order_relaxed);
    }
    for (uint i = lid; i < 512u; i += TG_SIZE) {
        atomic_store_explicit(&tg_finish_counts[i], 0u, memory_order_relaxed);
    }
    for (uint i = 0; i < 32u; ++i) {
        tg_deltas[i * TG_SIZE + lid] = 0;
    }
    threadgroup_barrier(mem_flags::mem_threadgroup);

    uint start_sim = gid * cfg.sims_per_thread;
    if (start_sim < cfg.total_sims) {
        uint end_sim = min(start_sim + cfg.sims_per_thread, cfg.total_sims);
        uint4 rng = seed_rng(cfg.seed ^ ((ulong)gid * 0x9E3779B97F4A7C15ULL));
        uint num_games = cfg.num_games;
        bool use_unc = (cfg.use_uncertainty != 0u);

        for (uint sim_idx = start_sim; sim_idx < end_sim; ++sim_idx) {
            for (uint i = 0; i < 32u; ++i) {
                tg_teams[i * TG_SIZE + lid] = cfg.base_teams[i];
            }
            uint sim_tb = next_u32(rng);

            if (use_unc) {
                for (uint i = 0; i < 32u; ++i) {
                    tg_deltas[i * TG_SIZE + lid] = (int)(next_approx_normal(rng) * cfg.sigma_u32[i]);
                }
            }

            uint4 game_rng_start = rng;

            for (uint gi = 0; gi < num_games; ++gi) {
                GpuGame g = games[gi];
                uint r = next_u32(rng);
                uint t0 = g.t0;
                if (use_unc) {
                    long shift = (long)tg_deltas[g.home_id * TG_SIZE + lid]
                               - (long)tg_deltas[g.away_id * TG_SIZE + lid];
                    t0 = (uint)clamp((long)t0 + shift, 1L, (long)g.t1 - 1L);
                }
                uint outcome;
                if (r < t0) outcome = 0u;
                else if (r < g.t1) outcome = 1u;
                else if (r < g.t2) outcome = 2u;
                else if (r < g.t3) outcome = 3u;
                else if (r < g.t4) outcome = 4u;
                else outcome = 5u;

                apply_outcome_lds(tg_teams, lid, g.home_id, g.away_id, outcome);
            }

            ConfBracket east_b = rank_and_tally_lds(
                tg_teams, lid, cfg.east_div0, cfg.east_div1, sim_tb,
                tg_in_playoffs, tg_div_wins, tg_total_points, tg_finish_counts
            );
            ConfBracket west_b = rank_and_tally_lds(
                tg_teams, lid, cfg.west_div0, cfg.west_div1, sim_tb,
                tg_in_playoffs, tg_div_wins, tg_total_points, tg_finish_counts
            );

            uint east_champ = sim_conf_playoffs_lds(
                east_b, tg_teams, lid, sim_tb, playoff_home_u32, tg_deltas, rng,
                tg_round2, tg_conf_final, tg_cup_final
            );
            uint west_champ = sim_conf_playoffs_lds(
                west_b, tg_teams, lid, sim_tb, playoff_home_u32, tg_deltas, rng,
                tg_round2, tg_conf_final, tg_cup_final
            );

            bool scf_swap = make_sort_key(tg_teams[east_champ * TG_SIZE + lid], sim_tb, east_champ)
                          < make_sort_key(tg_teams[west_champ * TG_SIZE + lid], sim_tb, west_champ);
            uint cup_winner = sim_best_of_7(
                scf_swap ? west_champ : east_champ,
                scf_swap ? east_champ : west_champ,
                playoff_home_u32, tg_deltas, lid, rng
            );
            atomic_fetch_add_explicit(&tg_cup_win[cup_winner], 1u, memory_order_relaxed);

            // Critical-game "who to root for" sensitivity analysis
            if (cfg.target_id < 32u) {
                uint tid = cfg.target_id;
                uint tconf = cfg.target_conf;
                uint tdiv = cfg.target_div;

                constant uint *my_div = (tconf == 0u)
                    ? ((tdiv == 0u) ? cfg.east_div0 : cfg.east_div1)
                    : ((tdiv == 0u) ? cfg.west_div0 : cfg.west_div1);
                constant uint *other_div = (tconf == 0u)
                    ? ((tdiv == 0u) ? cfg.east_div1 : cfg.east_div0)
                    : ((tdiv == 0u) ? cfg.west_div1 : cfg.west_div0);

                uint base_am, base_ao;
                count_above_lds(tg_teams, lid, my_div, other_div, tid, sim_tb, base_am, base_ao);
                bool currently_in = playoffs_from_counts(base_am, base_ao);

                uint orig_packed = tg_teams[tid * TG_SIZE + lid];
                uint orig_pts = orig_packed >> 24;
                bool critical = false;
                if (currently_in) {
                    uint sub_pts = (orig_pts >= 4u) ? (orig_pts - 4u) : 0u;
                    tg_teams[tid * TG_SIZE + lid] = (sub_pts << 24) | (orig_packed & 0x00FFFFFFu);
                    uint am2, ao2;
                    count_above_lds(tg_teams, lid, my_div, other_div, tid, sim_tb, am2, ao2);
                    critical = !playoffs_from_counts(am2, ao2);
                    tg_teams[tid * TG_SIZE + lid] = orig_packed;
                } else {
                    uint add_pts = min(orig_pts + 4u, 255u);
                    tg_teams[tid * TG_SIZE + lid] = (add_pts << 24) | (orig_packed & 0x00FFFFFFu);
                    uint am2, ao2;
                    count_above_lds(tg_teams, lid, my_div, other_div, tid, sim_tb, am2, ao2);
                    critical = playoffs_from_counts(am2, ao2);
                    tg_teams[tid * TG_SIZE + lid] = orig_packed;
                }

                if (critical) {
                    ulong target_key = make_sort_key(tg_teams[tid * TG_SIZE + lid], sim_tb, tid);
                    int target_pts = (int)orig_pts;
                    uint4 rrng = game_rng_start;

                    for (uint gi = 0; gi < num_games; ++gi) {
                        GpuGame g = games[gi];
                        uint r = next_u32(rrng);

                        bool h_in_conf = (cfg.team_conf[g.home_id] == tconf);
                        bool a_in_conf = (cfg.team_conf[g.away_id] == tconf);
                        if (!h_in_conf && !a_in_conf) continue;

                        bool involves_target = (g.home_id == tid || g.away_id == tid);
                        if (!involves_target) {
                            int hp = (int)(tg_teams[g.home_id * TG_SIZE + lid] >> 24);
                            int ap = (int)(tg_teams[g.away_id * TG_SIZE + lid] >> 24);
                            if (abs(hp - target_pts) > 4 && abs(ap - target_pts) > 4) {
                                continue;
                            }
                        }

                        uint t0 = g.t0;
                        if (use_unc) {
                            long shift = (long)tg_deltas[g.home_id * TG_SIZE + lid]
                                       - (long)tg_deltas[g.away_id * TG_SIZE + lid];
                            t0 = (uint)clamp((long)t0 + shift, 1L, (long)g.t1 - 1L);
                        }
                        uint orig_out;
                        if (r < t0) orig_out = 0u;
                        else if (r < g.t1) orig_out = 1u;
                        else if (r < g.t2) orig_out = 2u;
                        else if (r < g.t3) orig_out = 3u;
                        else if (r < g.t4) orig_out = 4u;
                        else orig_out = 5u;

                        bool win_good, loss_good;
                        if (involves_target) {
                            reverse_outcome_lds(tg_teams, lid, g.home_id, g.away_id, orig_out);

                            apply_outcome_lds(tg_teams, lid, g.home_id, g.away_id, 0u);
                            uint amw, aow;
                            count_above_lds(tg_teams, lid, my_div, other_div, tid, sim_tb, amw, aow);
                            win_good = playoffs_from_counts(amw, aow);
                            reverse_outcome_lds(tg_teams, lid, g.home_id, g.away_id, 0u);

                            apply_outcome_lds(tg_teams, lid, g.home_id, g.away_id, 1u);
                            uint aml, aol;
                            count_above_lds(tg_teams, lid, my_div, other_div, tid, sim_tb, aml, aol);
                            loss_good = playoffs_from_counts(aml, aol);
                            reverse_outcome_lds(tg_teams, lid, g.home_id, g.away_id, 1u);

                            apply_outcome_lds(tg_teams, lid, g.home_id, g.away_id, orig_out);
                        } else {
                            uint am = base_am;
                            uint ao = base_ao;
                            if (h_in_conf && make_sort_key(tg_teams[g.home_id * TG_SIZE + lid], sim_tb, g.home_id) > target_key) {
                                if (cfg.team_div[g.home_id] == tdiv) am -= 1u; else ao -= 1u;
                            }
                            if (a_in_conf && make_sort_key(tg_teams[g.away_id * TG_SIZE + lid], sim_tb, g.away_id) > target_key) {
                                if (cfg.team_div[g.away_id] == tdiv) am -= 1u; else ao -= 1u;
                            }

                            reverse_outcome_lds(tg_teams, lid, g.home_id, g.away_id, orig_out);

                            apply_outcome_lds(tg_teams, lid, g.home_id, g.away_id, 0u);
                            uint amw = am, aow = ao;
                            if (h_in_conf && make_sort_key(tg_teams[g.home_id * TG_SIZE + lid], sim_tb, g.home_id) > target_key) {
                                if (cfg.team_div[g.home_id] == tdiv) amw += 1u; else aow += 1u;
                            }
                            if (a_in_conf && make_sort_key(tg_teams[g.away_id * TG_SIZE + lid], sim_tb, g.away_id) > target_key) {
                                if (cfg.team_div[g.away_id] == tdiv) amw += 1u; else aow += 1u;
                            }
                            win_good = playoffs_from_counts(amw, aow);
                            reverse_outcome_lds(tg_teams, lid, g.home_id, g.away_id, 0u);

                            apply_outcome_lds(tg_teams, lid, g.home_id, g.away_id, 1u);
                            uint aml = am, aol = ao;
                            if (h_in_conf && make_sort_key(tg_teams[g.home_id * TG_SIZE + lid], sim_tb, g.home_id) > target_key) {
                                if (cfg.team_div[g.home_id] == tdiv) aml += 1u; else aol += 1u;
                            }
                            if (a_in_conf && make_sort_key(tg_teams[g.away_id * TG_SIZE + lid], sim_tb, g.away_id) > target_key) {
                                if (cfg.team_div[g.away_id] == tdiv) aml += 1u; else aol += 1u;
                            }
                            loss_good = playoffs_from_counts(aml, aol);
                            reverse_outcome_lds(tg_teams, lid, g.home_id, g.away_id, 1u);

                            apply_outcome_lds(tg_teams, lid, g.home_id, g.away_id, orig_out);
                        }

                        if (win_good && !loss_good) {
                            atomic_fetch_add_explicit(&out_win_good[gi], 1u, memory_order_relaxed);
                        } else if (loss_good && !win_good) {
                            atomic_fetch_add_explicit(&out_loss_good[gi], 1u, memory_order_relaxed);
                        }
                    }
                }
            }
        }
    }

    // Flush threadgroup LDS accumulators to global memory once per threadgroup
    threadgroup_barrier(mem_flags::mem_threadgroup);
    if (lid < 32u) {
        uint v;
        v = atomic_load_explicit(&tg_in_playoffs[lid], memory_order_relaxed);
        if (v) atomic_fetch_add_explicit(&out_in_playoffs[lid], v, memory_order_relaxed);
        v = atomic_load_explicit(&tg_div_wins[lid], memory_order_relaxed);
        if (v) atomic_fetch_add_explicit(&out_div_wins[lid], v, memory_order_relaxed);
        v = atomic_load_explicit(&tg_round2[lid], memory_order_relaxed);
        if (v) atomic_fetch_add_explicit(&out_round2[lid], v, memory_order_relaxed);
        v = atomic_load_explicit(&tg_conf_final[lid], memory_order_relaxed);
        if (v) atomic_fetch_add_explicit(&out_conf_final[lid], v, memory_order_relaxed);
        v = atomic_load_explicit(&tg_cup_final[lid], memory_order_relaxed);
        if (v) atomic_fetch_add_explicit(&out_cup_final[lid], v, memory_order_relaxed);
        v = atomic_load_explicit(&tg_cup_win[lid], memory_order_relaxed);
        if (v) atomic_fetch_add_explicit(&out_cup_win[lid], v, memory_order_relaxed);
        v = atomic_load_explicit(&tg_total_points[lid], memory_order_relaxed);
        if (v) atomic_fetch_add_explicit(&out_total_points[lid], v, memory_order_relaxed);
    }
    for (uint i = lid; i < 512u; i += TG_SIZE) {
        uint v = atomic_load_explicit(&tg_finish_counts[i], memory_order_relaxed);
        if (v) atomic_fetch_add_explicit(&out_finish_counts[i], v, memory_order_relaxed);
    }
}
