// Backpressure and pause gates executed before each dispatch batch (Item 5 stage split).

fn wait_export_isolation(next_validation_height: u64) -> bool {
    static EXPORT_ISO_LOGGED: std::sync::atomic::AtomicBool =
        std::sync::atomic::AtomicBool::new(false);
    let iso = !crate::node::parallel_ibd::IBD_SHUTDOWN_REQUESTED.load(Ordering::Acquire)
        && crate::node::parallel_ibd::export_isolation_active();
    if iso {
        if !EXPORT_ISO_LOGGED.swap(true, Ordering::Relaxed) {
            info!(
                "[IBD_EXPORT_ISOLATION] validation dispatch paused at h={} (export active)",
                next_validation_height
            );
        }
        std::thread::sleep(Duration::from_millis(200));
        return true;
    }
    if EXPORT_ISO_LOGGED.swap(false, Ordering::Relaxed) {
        info!(
            "[IBD_EXPORT_ISOLATION] validation dispatch resumed at h={}",
            next_validation_height
        );
    }
    false
}

fn check_shutdown_requested(next_validation_height: u64, in_flight_len: usize) -> bool {
    let shutdown_now = crate::node::parallel_ibd::IBD_SHUTDOWN_REQUESTED.load(Ordering::Acquire);
    if shutdown_now && in_flight_len > 0 {
        static SHUTDOWN_DRAIN_LOGGED: std::sync::atomic::AtomicBool =
            std::sync::atomic::AtomicBool::new(false);
        if !SHUTDOWN_DRAIN_LOGGED.swap(true, Ordering::Relaxed) {
            warn!(
                "[IBD] Graceful shutdown: stopping dispatch at h={} (in_flight={}) — \
                 draining pipeline then flushing block store + watermark",
                next_validation_height, in_flight_len
            );
        }
    }
    shutdown_now
}

/// Checks total committed anonymous memory every 16 blocks against the live footprint limit
/// and host OOM backstop; sheds optional caches and pauses dispatch until headroom returns.
fn run_rss_hard_gate(state: &mut ValidationLoopState, shutdown_now: bool) {
    if shutdown_now || state.rss_gate_hard_limit_mb == 0 {
        return;
    }
    state.rss_gate_check_block = state.rss_gate_check_block.wrapping_add(1);
    if !state.rss_gate_check_block.is_multiple_of(16) {
        return;
    }
    let (anon_mb, swap_mb) = memory::read_proc_anon_and_swap_mb();
    let total_anon_mb = anon_mb + swap_mb;
    let live_limit = memory::live_rss_limit_mb_snapshot();
    let effective_limit_mb = if live_limit > 0 {
        state.rss_gate_hard_limit_mb.min(live_limit)
    } else {
        state.rss_gate_hard_limit_mb
    };
    let host_backstop = memory::host_oom_backstop_active();
    if total_anon_mb < effective_limit_mb && !host_backstop {
        return;
    }
    warn!(
        "[RSS_HARD_GATE] h={} anon={}MB swap={}MB total={}MB ≥ limit={}MB \
         (base={}MB host_backstop={}) — shedding optional caches & pausing dispatch",
        state.next_validation_height,
        anon_mb,
        swap_mb,
        total_anon_mb,
        effective_limit_mb,
        state.rss_gate_hard_limit_mb,
        host_backstop,
    );
    if let Some(db) = state.utxo_engine.as_deref() {
        db.shed_all_optional_caches();
    }
    memory::purge_jemalloc_arenas();
    let mut paused_ms = 0u32;
    loop {
        if crate::node::parallel_ibd::IBD_SHUTDOWN_REQUESTED.load(Ordering::Acquire) {
            info!(
                "[RSS_HARD_GATE] breaking pause at h={} for graceful shutdown",
                state.next_validation_height
            );
            break;
        }
        std::thread::sleep(Duration::from_millis(500));
        paused_ms += 500;
        {
            let mut mem = state.mem_mtx.lock();
            let snap = mem.memory_snapshot();
            let level = mem.pressure_level_reported(&snap);
            memory::publish_ibd_pressure(level);
            memory::publish_ibd_rss_anon_mb(snap.rss_anon_mb);
        }
        let (new_anon, new_swap) = memory::read_proc_anon_and_swap_mb();
        let new_total = new_anon + new_swap;
        let cur_live = memory::live_rss_limit_mb_snapshot();
        let cur_limit = if cur_live > 0 {
            state.rss_gate_hard_limit_mb.min(cur_live)
        } else {
            state.rss_gate_hard_limit_mb
        };
        let resume_target = (cur_limit * 95 / 100).max(cur_limit.saturating_sub(256));
        if new_total < resume_target && !memory::host_oom_backstop_active() {
            info!(
                "[RSS_HARD_GATE] resumed h={} anon={}MB swap={}MB total={}MB \
                 (target<{}MB) after {}ms",
                state.next_validation_height,
                new_anon,
                new_swap,
                new_total,
                resume_target,
                paused_ms
            );
            break;
        }
        if paused_ms.is_multiple_of(5_000) {
            if let Some(db) = state.utxo_engine.as_deref() {
                db.shed_all_optional_caches();
            }
            memory::purge_jemalloc_arenas();
            warn!(
                "[RSS_HARD_GATE] waiting h={} anon={}MB swap={}MB total={}MB \
                 limit={}MB host_backstop={} paused={}ms",
                state.next_validation_height,
                new_anon,
                new_swap,
                new_total,
                cur_limit,
                memory::host_oom_backstop_active(),
                paused_ms
            );
        }
    }
}

/// P2 proportional compaction backpressure + safety backstop pause.
fn run_compacter_backpressure(
    state: &mut ValidationLoopState,
    n_pipeline_depth: usize,
    shutdown_now: bool,
) {
    const COMPACTER_GATE_INTERVAL: u64 = 16;
    if shutdown_now {
        return;
    }
    let Some(db) = state.utxo_engine.as_deref() else {
        return;
    };
    state.compacter_gate_check_block = state.compacter_gate_check_block.wrapping_add(1);
    if !state.compacter_throttle_active
        && !state
            .compacter_gate_check_block
            .is_multiple_of(COMPACTER_GATE_INTERVAL)
    {
        return;
    }
    let a2_runs = db.age_run_count(2);
    let spill_age = db.eviction_age_live().saturating_sub(1);
    let spill_runs = if spill_age >= 3 {
        db.age_run_count(spill_age)
    } else {
        0
    };
    let pressure_now = memory::ibd_pressure_level_snapshot();
    let base_depth_now = pipeline_depth_for_pressure_and_height(
        pressure_now,
        n_pipeline_depth,
        state.next_validation_height,
        memory::live_rss_limit_mb_snapshot(),
    );
    let plan = compacter_throttle_plan(a2_runs, spill_runs, pressure_now, base_depth_now);
    if plan.hard_pause {
        state.compacter_throttle_active = true;
        state.compacter_depth_cap = plan.effective_pipeline_depth;
        warn!(
            "[COMPACTER_GATE] h={} a2_runs={} spill_age={} spill_runs={} \
             pressure={:?} resume<={} spill_merging={} disk_compact={} \
             disk_segs={} — safety backstop pause to keep RSS inside budget",
            state.next_validation_height,
            a2_runs,
            spill_age,
            spill_runs,
            pressure_now,
            plan.hard_resume_runs,
            spill_age >= 3 && db.age_is_merging(spill_age),
            db.disk_is_compacting(),
            db.disk_segment_count(),
        );
        let mut paused_ms = 0u32;
        loop {
            if crate::node::parallel_ibd::IBD_SHUTDOWN_REQUESTED.load(Ordering::Acquire) {
                break;
            }
            db.kick_compacter();
            std::thread::sleep(Duration::from_millis(50));
            paused_ms += 50;
            let current_a2 = db.age_run_count(2);
            let current_spill = if spill_age >= 3 {
                db.age_run_count(spill_age)
            } else {
                0
            };
            if current_a2 <= plan.hard_resume_runs && current_spill <= plan.hard_resume_runs {
                state.compacter_gate_total_pause_ms = state
                    .compacter_gate_total_pause_ms
                    .saturating_add(paused_ms as u64);
                info!(
                    "[COMPACTER_GATE] resumed h={} a2_runs={} spill_age={} spill_runs={} \
                     after {}ms (total_pause={}ms) disk_compact={} disk_segs={}",
                    state.next_validation_height,
                    current_a2,
                    spill_age,
                    current_spill,
                    paused_ms,
                    state.compacter_gate_total_pause_ms,
                    db.disk_is_compacting(),
                    db.disk_segment_count(),
                );
                break;
            }
            if paused_ms.is_multiple_of(5_000) {
                warn!(
                    "[COMPACTER_GATE] still waiting h={} a2_runs={} spill_age={} \
                     spill_runs={} spill_merging={} disk_compact={} disk_segs={} \
                     paused={}ms",
                    state.next_validation_height,
                    current_a2,
                    spill_age,
                    current_spill,
                    spill_age >= 3 && db.age_is_merging(spill_age),
                    db.disk_is_compacting(),
                    db.disk_segment_count(),
                    paused_ms
                );
            }
        }
    } else if plan.pace_delay_ms > 0 {
        let entered = !state.compacter_throttle_active;
        state.compacter_throttle_active = true;
        state.compacter_depth_cap = plan.effective_pipeline_depth;
        db.kick_compacter();
        if entered || state.compacter_throttle_last_log.elapsed() >= Duration::from_secs(5) {
            state.compacter_throttle_last_log = Instant::now();
            info!(
                "[COMPACTER_THROTTLE] h={} a2_runs={} spill_age={} spill_runs={} \
                 depth={}→{} pace={}ms total_pause={}ms spill_merging={} disk_segs={}",
                state.next_validation_height,
                a2_runs,
                spill_age,
                spill_runs,
                base_depth_now,
                plan.effective_pipeline_depth,
                plan.pace_delay_ms,
                state.compacter_gate_total_pause_ms,
                spill_age >= 3 && db.age_is_merging(spill_age),
                db.disk_segment_count(),
            );
        }
        std::thread::sleep(Duration::from_millis(plan.pace_delay_ms));
    } else {
        if state.compacter_throttle_active {
            info!(
                "[COMPACTER_THROTTLE] cleared h={} a2_runs={} spill_age={} spill_runs={} \
                 total_pause={}ms",
                state.next_validation_height,
                a2_runs,
                spill_age,
                spill_runs,
                state.compacter_gate_total_pause_ms,
            );
        }
        state.compacter_throttle_active = false;
        state.compacter_depth_cap = usize::MAX;
    }
}

fn compute_live_pipeline_caps(
    state: &ValidationLoopState,
    n_pipeline_depth: usize,
) -> (usize, usize) {
    let pipeline_depth_live = if duplicate_coinbase_serial_height(state.next_validation_height) {
        1
    } else {
        pipeline_depth_for_pressure_and_height(
            memory::ibd_pressure_level_snapshot(),
            n_pipeline_depth,
            state.next_validation_height,
            memory::live_rss_limit_mb_snapshot(),
        )
        .min(state.compacter_depth_cap)
        .max(1)
    };
    let base = (n_pipeline_depth * 8).max(512);
    let ram_scale = if state.utxo_nominal_max_entries >= 8_000_000 {
        base * 2
    } else if state.utxo_nominal_max_entries >= 4_000_000 {
        base + base / 2
    } else {
        base
    };
    (pipeline_depth_live, ram_scale.min(2048))
}
