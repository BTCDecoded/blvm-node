// Periodic progress logging, MemoryGuard polling, binder metrics, and CSV emission (Item 5 stage split).

fn run_periodic_housekeeping(state: &mut ValidationLoopState, next_height: u64) {

    if state.yield_interval > 0 && state.blocks_synced.is_multiple_of(state.yield_interval) {
        #[cfg(feature = "profile")]
        if state.profile.enabled
            && ibd_profile_height_matches_sample(state.profile.sample, next_height)
        {
            blvm_protocol::profile_log!(
                "[IBD_YIELD] blocks_synced={} utxo_flush={} block_flush={} (yielding to runtime)",
                state.blocks_synced,
                state.utxo_flush_handles.lock().len(),
                state.flush_handles.len()
            );
        }
        std::thread::yield_now();
    }

    if state.utxo_engine.is_some() && state.blocks_synced > 0 {
        let interval = engine_pressure_poll_interval(memory::ibd_pressure_level_snapshot());
        if state.blocks_synced.is_multiple_of(interval) {
            memory::ibd_memory_pressure_maintenance(
                &state.mem_mtx,
                &state.max_ahead_live,
                state.nominal_max_ahead,
                state.storage.as_ref(),
                state.utxo_engine.as_deref(),
            );
        }
    }

    let should_log = state.blocks_synced == 1
        || state.blocks_synced == 10
        || state.blocks_synced == 100
        || (state.blocks_synced > 100
            && state.blocks_synced < 10_000
            && state.blocks_synced.is_multiple_of(100)
            && !state.blocks_synced.is_multiple_of(1000))
        || (state.blocks_synced > 0 && state.blocks_synced.is_multiple_of(1000));
    if should_log {
        emit_progress_and_binder_log(state, next_height);
    }
}

fn emit_progress_and_binder_log(state: &mut ValidationLoopState, next_height: u64) {
    let end_height = state.effective_end_height();
    let total_elapsed = state.validation_start.elapsed().as_secs_f64();
    let average_rate = if state.blocks_synced >= 100 && total_elapsed > 0.0 {
        state.blocks_synced as f64 / total_elapsed
    } else {
        0.0
    };
    let blocks_since_last = state.blocks_synced.saturating_sub(state.last_log_blocks);
    let recent_elapsed = state.last_log_instant.elapsed().as_secs_f64();
    let recent_rate = if blocks_since_last > 0 && recent_elapsed > 0.01 {
        blocks_since_last as f64 / recent_elapsed
    } else {
        0.0
    };
    state.last_log_blocks = state.blocks_synced;
    state.last_log_instant = Instant::now();

    let remaining = end_height.saturating_sub(next_height);
    let eta_rate = if state.blocks_synced >= 1000 && recent_rate > 0.0 {
        recent_rate
    } else if average_rate > 0.0 {
        average_rate
    } else {
        f64::INFINITY
    };
    let eta = if eta_rate.is_finite() && eta_rate > 0.0 {
        remaining as f64 / eta_rate
    } else {
        f64::INFINITY
    };
    let buffer_size = state.feeder_state.0.lock().0.len();
    let bridge_pending = memory::BRIDGE_PENDING_COUNT.load(Ordering::Relaxed);

    let rate_str = if state.blocks_synced < 100 {
        "warming up (rate after block 100)".to_string()
    } else if state.blocks_synced >= 1000 && blocks_since_last > 0 {
        format!("{recent_rate:.1} blocks/s (avg since start: {average_rate:.1} blocks/s)")
    } else {
        format!("{average_rate:.1} blocks/s")
    };
    info!(
        "IBD: {} / {} ({:.1}%) - {} - buffer: {} - bridge: {} - ETA: {:.0}s",
        next_height,
        end_height,
        (next_height as f64 / end_height.max(1) as f64) * 100.0,
        rate_str,
        buffer_size,
        bridge_pending,
        eta
    );
    super::ms_breakdown::maybe_emit(next_height, false);

    if binder_log_enabled() && state.blocks_synced >= 1000 && recent_rate > 0.0 {
        if recent_rate > state.peak_recent_rate {
            state.peak_recent_rate = recent_rate;
        } else {
            state.peak_recent_rate = state.peak_recent_rate * 0.995 + recent_rate * 0.005;
        }
        let feeder_now = super::IBD_FEEDER_BUFFER_BLOCKS.load(Ordering::Relaxed);
        let holes = super::IBD_TIP_BRIDGE_HOLES.load(Ordering::Relaxed);
        let contig = super::IBD_TIP_CONTIG_RUNWAY.load(Ordering::Relaxed);
        let await_ms = super::tip_stage::tip_awaiting_ms_for_cap();
        let gd = super::tip_stage::getdata_body_ewma_ms();
        let gd_ms = gd.map(|(ms, _)| ms);
        let gd_n = gd.map(|(_, n)| n).unwrap_or(0);
        let pressure = memory::ibd_pressure_level_snapshot();
        let failover = super::tip_stage::tip_failover_armed();
        let soft_retries = super::tip_stage::tip_soft_retries();
        let binder = classify_ibd_binder(
            feeder_now, holes, contig, await_ms, gd_ms, pressure, failover,
        );
        info!(
            "[IBD_BINDER] h={} recent_bps={:.1} peak_bps={:.1} binder={} feeder={} holes={} contig={} await_ms={} gd_ewma_ms={:?} gd_n={} pressure={:?} failover={} soft_retries={} window_blocks={} window_s={:.2}",
            next_height,
            recent_rate,
            state.peak_recent_rate,
            binder,
            feeder_now,
            holes,
            contig,
            await_ms,
            gd_ms,
            gd_n,
            pressure,
            failover,
            soft_retries,
            blocks_since_last,
            recent_elapsed
        );
        let vs_peak = state.peak_recent_rate > 180.0
            && recent_rate < state.peak_recent_rate * 0.55
            && recent_rate < 280.0;
        let absolute_cold = recent_rate < 100.0 && state.peak_recent_rate >= 200.0;
        let throttle_ok = state
            .last_slow_stretch_log
            .map(|t| t.elapsed() >= Duration::from_secs(5))
            .unwrap_or(true);
        if (vs_peak || absolute_cold) && throttle_ok {
            state.last_slow_stretch_log = Some(Instant::now());
            let covering = super::IBD_TIP_COVERING.load(Ordering::Relaxed);
            let inflight = super::IBD_TIP_IN_FLIGHT_RANGES.load(Ordering::Relaxed);
            let tip_reorder = super::IBD_TIP_IN_REORDER.load(Ordering::Relaxed);
            let pipe_recv0 = super::tip_stage::pipe_fill_recv0_streak();
            warn!(
                "[IBD_SLOW_STRETCH] h={} recent_bps={:.1} peak_bps={:.1} drop={:.0}% binder={} feeder={} holes={} contig={} await_ms={} gd_ewma_ms={:?} pressure={:?} failover={} covering={} inflight={} tip_reorder={} pipe_recv0={} — wall tax candidate",
                next_height,
                recent_rate,
                state.peak_recent_rate,
                if state.peak_recent_rate > 0.0 {
                    (1.0 - recent_rate / state.peak_recent_rate) * 100.0
                } else {
                    0.0
                },
                binder,
                feeder_now,
                holes,
                contig,
                await_ms,
                gd_ms,
                pressure,
                failover,
                covering,
                inflight,
                tip_reorder,
                pipe_recv0
            );
        }
    }

    emit_periodic_mem_and_csv(state, next_height, buffer_size);
}

fn emit_periodic_mem_and_csv(
    state: &mut ValidationLoopState,
    next_height: u64,
    buffer_size: usize,
) {
    if state.blocks_synced.is_multiple_of(5000) {
        let (rss_kb, swap_kb) = {
            #[cfg(target_os = "linux")]
            {
                let status = std::fs::read_to_string("/proc/self/status").ok();
                let parse_field = |prefix: &str| {
                    status
                        .as_deref()
                        .and_then(|s| s.lines().find(|l| l.starts_with(prefix)))
                        .and_then(|l| l.split_whitespace().nth(1))
                        .and_then(|v| v.parse::<u64>().ok())
                        .unwrap_or(0)
                };
                (parse_field("VmRSS:"), parse_field("VmSwap:"))
            }
            #[cfg(not(target_os = "linux"))]
            {
                (0u64, 0u64)
            }
        };
        info!(
            "[MEM] h={} rss={}MB swap={}MB utxo_cache=0 pending=0 inflight=0 recent_prot=0 spec_adds=0 feeder={} threads={}",
            next_height,
            rss_kb / 1024,
            swap_kb / 1024,
            buffer_size,
            std::thread::available_parallelism()
                .map(|n| n.get())
                .unwrap_or(0)
        );
    }

    if let Some(ref path) = state.ibd_bps_csv_path {
        let elapsed_sec = state.validation_start.elapsed().as_secs();
        let create_header = !std::path::Path::new(path).exists()
            || std::fs::metadata(path)
                .map(|m| m.len() == 0)
                .unwrap_or(true);
        if let Ok(mut f) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
        {
            use std::io::Write;
            if create_header {
                let _ = writeln!(f, "height,elapsed_sec");
            }
            let _ = writeln!(f, "{next_height},{elapsed_sec}");
        }
    }

    #[cfg(feature = "profile")]
    if state.profile.enabled {
        blvm_protocol::profile_log!(
            "[IBD_PREFETCH_STATS] height={} utxo_flush={} block_flush={}",
            next_height,
            state.utxo_flush_handles.lock().len(),
            state.flush_handles.len()
        );
        if state.blocks_synced > 0 && state.blocks_synced.is_multiple_of(5000) {
            blvm_protocol::profile_log!(
                "[IBD_UTXO_PATH] height={} disk_loads=0 cache_hits=0 evictions=0 pending_hits=0 cache_len=0 (engine-only)",
                next_height,
            );
        }
        if let Some((rss_mb, avail_mb)) = state.mem_mtx.lock().memory_diag() {
            blvm_protocol::profile_log!(
                "[IBD_DIAG] height={} rss_mb={} avail_mb={} utxo_flush={} block_flush={}",
                next_height,
                rss_mb,
                avail_mb,
                state.utxo_flush_handles.lock().len(),
                state.flush_handles.len()
            );
        }
    }

    let _ = &state.snapshot_dir_base;
}
