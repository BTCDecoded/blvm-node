// Stage/retire, block/undo persistence, and error handling for each collected block (Item 5 stage split).

fn drain_and_retire_collected(
    state: &mut ValidationLoopState,
    workers: &mut ValidationWorkers,
    collected: CollectedBlock,
) -> Result<u64> {
    let CollectedBlock {
        next_height,
        block_hash,
        entry,
        vres,
        deferred_commit_persist_tip,
    } = collected;

    let flat_block = entry.flat_block.clone();
    let block_est_bytes = entry.feeder_est_bytes as u64;
    let validation_time = vres.elapsed;
    let utxo_base_ms = vres.view_build_ms;
    super::ms_breakdown::note_engine(
        vres.engine_append_ms,
        utxo_base_ms,
        validation_time.as_millis() as u64,
    );
    let validation_result = vres.result;
    let mut undo_log_opt = Some(vres.undo_log);

    #[cfg(feature = "profile")]
    let ibd_log_this_height = state.profile.blocked_log
        && ibd_profile_height_matches_sample(state.profile.sample, next_height);
    #[cfg(feature = "profile")]
    if ibd_log_this_height {
        blvm_protocol::profile_log!(
            "[IBD_VALIDATION] height={} phase=start (validate+suggested sync)",
            next_height
        );
    }

    let (sync_ms, evict_ms, rss_pressure, apply_utxo_ms, validation_result) = match validation_result
    {
        Ok(_utxo_delta_opt) => {
            if let Some(ref worker) = workers.ram_retire_worker {
                worker.enqueue(next_height as i32);
            } else if let Some(ref db) = state.utxo_engine {
                db.retire_ram_index_through(next_height as i32);
            }
            if workers
                .retire_dispatcher
                .send(IbdRetireWork {
                    height: next_height,
                    blocks_buf: Vec::new(),
                    block: None,
                })
                .is_err()
            {
                return match retire_thread_shutdown(&mut workers.retire_dispatcher, &state.retire_err)
                {
                    Ok(()) => Err(anyhow::anyhow!(
                        "IBD retire thread stopped (failed to send retire work at height {next_height})"
                    )),
                    Err(e) => Err(e),
                };
            }
            (0u64, 0u64, false, 0u64, Ok(()))
        }
        Err(e) => (0u64, 0u64, false, 0u64, Err(e)),
    };

    let gap_fill_ms = state
        .feeder_stall_started
        .take()
        .map(|t| t.elapsed().as_millis() as u64)
        .unwrap_or(0);
    let ibd_pressure = memory::ibd_pressure_level_snapshot();
    update_prefetch_lookahead_ema(state, utxo_base_ms, ibd_pressure);

    #[cfg(feature = "profile")]
    if ibd_log_this_height {
        blvm_protocol::profile_log!(
            "[IBD_VALIDATION] height={} phase=end utxo_base_ms={} validation_ms={} apply_utxo_ms={} apply_pending_ms=0 sync_ms={} evict_ms={}",
            next_height,
            utxo_base_ms,
            validation_time.as_millis(),
            apply_utxo_ms,
            sync_ms,
            evict_ms
        );
    }
    #[cfg(not(feature = "profile"))]
    let _ = (sync_ms, evict_ms, rss_pressure, apply_utxo_ms, gap_fill_ms);

    if let Err(ref e) = validation_result {
        error!(
            "Failed to prefetch/validate block at height {}: {}",
            next_height, e
        );
    }

    match validation_result {
        Ok(()) => {
            state.blocks_synced += 1;
            let n_txs = flat_block.tx_count();
            let n_inputs = flat_block.total_inputs();
            // Queued before the storage branch so both paths index every block.
            if let Some(filter) = vres.basic_filter {
                state
                    .filter_writer
                    .submit(crate::storage::basic_filter_index::PendingFilter {
                        height: next_height,
                        hash: block_hash,
                        prev: flat_block.header().prev_block_hash,
                        filter,
                    });
            }
            let (_drain_skipchk_us, flush_ms) = persist_and_flush_validated_block(
                state,
                workers,
                next_height,
                block_hash,
                flat_block,
                entry,
                block_est_bytes,
                &mut undo_log_opt,
                deferred_commit_persist_tip,
                ibd_pressure,
            )?;
            #[cfg(feature = "profile")]
            log_block_profile(
                state,
                next_height,
                n_txs,
                n_inputs,
                gap_fill_ms,
                utxo_base_ms,
                vres.engine_append_ms,
                vres.engine_complete_ms,
                validation_time,
                apply_utxo_ms,
                sync_ms,
                evict_ms,
                flush_ms,
            );
            #[cfg(not(feature = "profile"))]
            let _ = (n_txs, n_inputs, flush_ms);

            Ok(next_height)
        }
        Err(e) => {
            drop(entry);
            handle_validation_error(state, workers, next_height, flat_block, e)?;
            Ok(next_height)
        }
    }
}

fn update_prefetch_lookahead_ema(
    state: &mut ValidationLoopState,
    utxo_base_tune_ms: u64,
    ibd_pressure: PressureLevel,
) {
    let ms = utxo_base_tune_ms as f64;
    let ema = match state.prefetch_base_ema {
        None => {
            state.prefetch_base_ema = Some(ms);
            ms
        }
        Some(prev) => {
            let n = prev * (63.0 / 64.0) + ms * (1.0 / 64.0);
            state.prefetch_base_ema = Some(n);
            n
        }
    };
    let mut target = state.nominal_prefetch_lookahead;
    if ema > 12.0 {
        target = (state.nominal_prefetch_lookahead + 32).min(128);
    } else if ema > 8.0 {
        target = (state.nominal_prefetch_lookahead * 4 / 3).min(128);
    } else if ema > 5.0 {
        target = (state.nominal_prefetch_lookahead + 16).min(128);
    } else if ema < 0.75 && state.blocks_synced > 1_000 {
        target = state.nominal_prefetch_lookahead.saturating_sub(8).max(48);
    }
    let with_pressure = dynamic_prefetch_lookahead(ibd_pressure, target);
    state
        .utxo_prefetch_lookahead_live
        .store(with_pressure, Ordering::Relaxed);
}

#[cfg(feature = "profile")]
#[allow(clippy::too_many_arguments)]
fn log_block_profile(
    state: &ValidationLoopState,
    next_height: u64,
    n_txs: usize,
    n_inputs: usize,
    gap_fill_ms: u64,
    utxo_base_ms: u64,
    engine_append_ms: u64,
    engine_complete_ms: u64,
    validation_time: Duration,
    apply_utxo_ms: u64,
    sync_ms: u64,
    evict_ms: u64,
    flush_ms: u64,
) {
    if !state.profile.enabled {
        return;
    }
    let val_ms = validation_time.as_millis() as u64;
    let total_ms = gap_fill_ms + utxo_base_ms + val_ms + apply_utxo_ms + sync_ms + evict_ms + flush_ms;
    let disk_total = gap_fill_ms + sync_ms + evict_ms + flush_ms;
    let slow = state.profile.slow_ms;
    let should_log = ibd_profile_height_matches_sample(state.profile.sample, next_height)
        || (state.profile.disk_profile && (gap_fill_ms > 0 || sync_ms > 0 || evict_ms > 0))
        || (slow > 0
            && (gap_fill_ms >= slow
                || utxo_base_ms >= slow
                || val_ms >= slow
                || apply_utxo_ms >= slow
                || sync_ms >= slow
                || evict_ms >= slow
                || flush_ms >= slow));
    if should_log && total_ms > 0 {
        blvm_protocol::profile_log!(
            "[IBD_PROFILE] height={} total_ms={} append_ms={} complete_ms={} prefetch_await=0 gap_fill={} prefetch=0 utxo_base={} validation={} apply_utxo={} sync={} evict={} flush_coord={} disk_total={} txs={} inputs={}",
            next_height,
            total_ms,
            engine_append_ms,
            engine_complete_ms,
            gap_fill_ms,
            utxo_base_ms,
            val_ms,
            apply_utxo_ms,
            sync_ms,
            evict_ms,
            flush_ms,
            disk_total,
            n_txs,
            n_inputs
        );
        blvm_protocol::profile_log!(
            "[IBD_PIPELINE] height={} utxo_flush={} block_flush={} pending={} utxo_cache=0 disk_loads=0 cache_hits=0 evictions=0",
            next_height,
            state.utxo_flush_handles.lock().len(),
            state.flush_handles.len(),
            state.pending_blocks.len(),
        );
    }
}

#[allow(clippy::too_many_arguments)]
fn persist_and_flush_validated_block(
    state: &mut ValidationLoopState,
    workers: &mut ValidationWorkers,
    next_height: u64,
    block_hash: Hash,
    flat_block: super::types::SharedBlock,
    entry: InFlightEntry,
    block_est_bytes: u64,
    undo_log_opt: &mut Option<blvm_consensus::reorganization::BlockUndoLog>,
    commit_persist_tip_for_block: bool,
    ibd_pressure: PressureLevel,
) -> Result<(u64, u64)> {
    let t_drain_skipchk = Instant::now();
    let prune_horizon = if state.incremental_prune_window == 0 {
        0
    } else {
        super::local_block::ibd_prune_horizon(
            super::live_header_tip(),
            state.effective_end_height(),
            state.incremental_prune_window,
        )
    };
    super::local_block::publish_ibd_prune_horizon(prune_horizon);
    if state.incremental_prune_window > 0
        && prune_horizon > 0
        && next_height < prune_horizon
        && next_height.is_multiple_of(10_000)
    {
        info!(
            "[IBD_PRUNE_PERSIST_SKIP] h={next_height} horizon={prune_horizon} window={}",
            state.incremental_prune_window
        );
    }
    let read_from_disk = super::local_block::take_block_read_from_disk(next_height);
    let persisted_by_lane =
        super::local_block::take_block_persisted_by_lane(next_height, &block_hash);
    let mut already_persisted = super::local_block::should_skip_block_store_write_loaded(
        state.blockstore.as_ref(),
        next_height,
        &block_hash,
        state.local_replay_max_height,
        prune_horizon,
        super::local_block::disk_load_covers(next_height) || read_from_disk || persisted_by_lane,
    )
    .unwrap_or(false);
    // Disk-load marks are process-global. Skip the write only when this store
    // already has the body, unless prune will drop it.
    if already_persisted && !(prune_horizon > 0 && next_height < prune_horizon) {
        already_persisted = state
            .blockstore
            .has_block_body(&block_hash)
            .unwrap_or(already_persisted);
    }
    let drain_skipchk_us = t_drain_skipchk.elapsed().as_micros() as u64;

    if next_height == state.local_replay_max_height + 1 && state.local_replay_max_height > 0 {
        info!(
            "IBD: local replay complete at height {} — resuming block store writes \
             for network-sourced blocks",
            next_height
        );
    }
    if state.utxo_engine.is_some()
        && let Some(until) = state.engine_gap_export_defer_until
        && next_height == until.saturating_add(1)
        && until >= state.start_height
    {
        info!(
            "[IBD_ENGINE_REPLAY] validation passed gap target h={until} \
             at h={next_height} — download-led sync / checkpoint export active"
        );
    }
    if next_height.is_multiple_of(5000) {
        let sc = Arc::strong_count(&flat_block);
        info!(
            "[ARC_BLOCK_SC] h={next_height} strong_count={sc} skip={} already_persisted={already_persisted}",
            state.skip_storage
        );
    }
    let undo_floor = super::local_block::ibd_undo_floor(
        super::live_header_tip(),
        state.effective_end_height(),
        state.ibd_undo_window,
    );
    super::local_block::publish_ibd_undo_floor(undo_floor);
    let persist_undo = super::local_block::should_persist_ibd_undo(next_height, undo_floor);

    if !state.skip_storage && !already_persisted {
        state.pending_storage_bytes = state.pending_storage_bytes.saturating_add(block_est_bytes);
        let undo_for_flush = if persist_undo {
            undo_log_opt.take().unwrap_or_default()
        } else {
            blvm_consensus::reorganization::BlockUndoLog::new()
        };
        state
            .pending_blocks
            .push((flat_block, next_height, undo_for_flush));
        state
            .pending_blocks_count_atomic
            .store(state.pending_blocks.len(), Ordering::Relaxed);
        state
            .pending_blocks_bytes_atomic
            .store(state.pending_storage_bytes as usize, Ordering::Relaxed);
    } else {
        handle_skipped_storage_block(
            state,
            workers,
            next_height,
            block_hash,
            flat_block,
            &entry,
            undo_log_opt,
            already_persisted,
            persist_undo,
            prune_horizon,
            commit_persist_tip_for_block,
        )?;
    }
    {
        let item = DeferredDrop {
            flat_block: Arc::clone(&entry.flat_block),
            undo_log: undo_log_opt.take(),
        };
        drop(entry);
        let _ = state.deferred_dropper.send(item);
    }

    state.validation_height.store(next_height, Ordering::Relaxed);
    state.muhash_folder.allow_through(next_height);
    let gc_height =
        super::local_block::ibd_prune_gc_height(next_height, state.incremental_prune_window);
    let gc_far_below_horizon = super::local_block::published_prune_horizon()
        > gc_height.saturating_add(state.incremental_prune_window);
    if gc_height > 0 && !gc_far_below_horizon {
        match super::local_block::gc_pruned_window_gap_persist(state.blockstore.as_ref(), gc_height)
        {
            Ok(true) if gc_height.is_multiple_of(10_000) => {
                info!(
                    "[IBD_PRUNE_GAP_GC] removed body+witness h={gc_height} validated={next_height} window={}",
                    state.incremental_prune_window
                );
            }
            Ok(_) => {}
            Err(e) if gc_height.is_multiple_of(10_000) => {
                warn!("[IBD_PRUNE_GAP_GC] h={gc_height} failed: {e:#}");
            }
            Err(_) => {}
        }
    }
    if next_height == 190_000 || next_height == 199_000 {
        super::feeder_miss::dump_dist(true);
    }

    let flush_ms =
        reap_and_spawn_block_flush(state, workers, next_height, ibd_pressure, drain_skipchk_us)?;
    Ok((drain_skipchk_us, flush_ms))
}

#[allow(clippy::too_many_arguments)]
fn handle_skipped_storage_block(
    state: &mut ValidationLoopState,
    workers: &mut ValidationWorkers,
    next_height: u64,
    block_hash: Hash,
    flat_block: super::types::SharedBlock,
    entry: &InFlightEntry,
    undo_log_opt: &mut Option<blvm_consensus::reorganization::BlockUndoLog>,
    already_persisted: bool,
    persist_undo: bool,
    prune_horizon: u64,
    commit_persist_tip_for_block: bool,
) -> Result<()> {
    let undo_for_seal_opt = if workers
        .commit_seal_worker
        .as_ref()
        .is_some_and(|w| w.is_due(next_height) || next_height >= state.effective_end_height())
    {
        Some(
            undo_log_opt
                .as_ref()
                .cloned()
                .unwrap_or_else(blvm_consensus::reorganization::BlockUndoLog::new),
        )
    } else {
        None
    };

    #[cfg(feature = "production")]
    if already_persisted
        && persist_undo
        && next_height > state.verified_skip_undo_floor
        && !super::local_block::height_below_prune_horizon(next_height, prune_horizon)
    {
        let Some(undo) = undo_log_opt.take() else {
            return Err(anyhow::anyhow!(
                "connected height {next_height} has no undo log; not advancing the tip"
            ));
        };
        state.pending_skip_undos.push((block_hash, undo));
        if state.pending_skip_undos.len() >= SKIP_UNDO_BATCH {
            state.skip_undo_flusher.submit(&mut state.pending_skip_undos)?;
        }
    }
    #[cfg(not(feature = "production"))]
    let _ = (persist_undo, prune_horizon);

    if let (Some(worker), Some(undo_for_seal)) =
        (workers.commit_seal_worker.as_ref(), undo_for_seal_opt)
    {
        #[cfg(feature = "production")]
        state.skip_undo_flusher.sync(&mut state.pending_skip_undos)?;
        let tip_hash = crate::node::parallel_ibd::types::flat_block_hash(&flat_block);
        worker.record_already_durable(CommitSealJob {
            height: next_height,
            tip_hash,
            undo_log: undo_for_seal,
            persist_tip: commit_persist_tip_for_block,
            muhash: seal_muhash_snapshot(
                state.muhash_fold_active,
                &mut state.muhash_folder,
                &workers.muhash_rx,
                &state.ibd_muhash_accumulator,
                next_height,
            ),
        });
    }

    if already_persisted
        && super::should_advance_tip_on_skip_path(next_height, state.effective_end_height())
    {
        let t_tipskip = Instant::now();
        let durable = state
            .storage
            .chain()
            .get_height()
            .ok()
            .flatten()
            .unwrap_or(0);
        if next_height > durable {
            #[cfg(feature = "production")]
            state.skip_undo_flusher.sync(&mut state.pending_skip_undos)?;
            let header = flat_block.header();
            state
                .storage
                .ensure_parent_chainwork(header, next_height)?;
            if let Err(e) = state
                .storage
                .chain()
                .update_tip(&block_hash, header, next_height)
            {
                warn!(
                    "[IBD_TIP_SKIP] failed to advance chain_info tip {} → {}: {e:#}",
                    durable, next_height
                );
            } else {
                let sync_mode = if state.tip_syncer.request(next_height) {
                    "bg"
                } else if let Err(e) = state.storage.flush() {
                    warn!(
                        "[IBD_TIP_SKIP] tip advanced to {} but flush failed: {e:#}",
                        next_height
                    );
                    "inline-failed"
                } else {
                    "inline"
                };
                if next_height.is_multiple_of(1_000)
                    || next_height.saturating_add(64) > state.effective_end_height()
                {
                    info!(
                        "[IBD_TIP_SKIP] advanced durable chain_info tip {} → {} \
                         (body already on disk; flush path skipped; sync={})",
                        durable, next_height, sync_mode
                    );
                }
            }
        }
        crate::node::parallel_ibd::ms_breakdown::note_drain_tipskip_us(
            t_tipskip.elapsed().as_micros() as u64,
        );
    }

    if next_height.is_multiple_of(5000) {
        info!(
            "[ARC_BLOCK_SKIP] h={next_height} flat_block dropped (already_persisted={already_persisted} skip={})",
            state.skip_storage
        );
    }
    drop(flat_block);
    if next_height.is_multiple_of(5000) {
        let sc_after = Arc::strong_count(&entry.flat_block);
        info!("[ARC_BLOCK_ENTRY_SC] h={next_height} sc_after_block_arc_drop={sc_after}");
    }
    Ok(())
}

fn spawn_async_block_flush_batch(
    state: &mut ValidationLoopState,
    workers: &ValidationWorkers,
    next_height: u64,
    flush_start: Instant,
) -> (u64, usize) {
    let to_flush = std::mem::take(&mut state.pending_blocks);
    state.pending_storage_bytes = 0;
    state.pending_blocks_count_atomic.store(0, Ordering::Relaxed);
    state.pending_blocks_bytes_atomic.store(0, Ordering::Relaxed);
    let to_flush_count = to_flush.len();
    let seal_after_flush = workers.commit_seal_worker.as_ref().and_then(|w| {
        let hook = w.flush_hook()?;
        let (flat, h, undo) = to_flush.last()?;
        Some((
            hook,
            CommitSealJob {
                height: *h,
                tip_hash: crate::node::parallel_ibd::types::flat_block_hash(flat),
                undo_log: undo.clone(),
                persist_tip: true,
                muhash: seal_muhash_snapshot(
                    state.muhash_fold_active,
                    &mut state.muhash_folder,
                    &workers.muhash_rx,
                    &state.ibd_muhash_accumulator,
                    *h,
                ),
            },
        ))
    });
    let blockstore_clone = Arc::clone(&state.blockstore);
    let storage_for_flush = state.storage.clone();
    #[cfg(feature = "profile")]
    if state.profile.enabled
        && ibd_profile_height_matches_sample(state.profile.sample, next_height)
    {
        blvm_protocol::profile_log!(
            "[IBD_BLOCK_FLUSH_SPAWN] height={} blocks={} in_flight={}",
            next_height,
            to_flush_count,
            state.flush_handles.len(),
        );
    }
    state.flush_handles.push_back(std::thread::spawn(move || {
        let res = ParallelIBD::do_flush_to_storage(
            blockstore_clone.as_ref(),
            Some(&storage_for_flush),
            to_flush,
            IbdBlockFlushOpts::default(),
        );
        if res.is_ok()
            && let Some((hook, job)) = seal_after_flush
        {
            hook.on_body_durable(job);
        }
        res
    }));
    state.block_flush_in_flight.fetch_add(1, Ordering::Relaxed);
    let flush_elapsed = flush_start.elapsed().as_millis() as u64;
    debug!(
        "[IBD_DEBUG] Block {}: spawned block storage flush (blocks={}, in_flight={}, await_took={}ms)",
        next_height,
        to_flush_count,
        state.flush_handles.len(),
        flush_elapsed
    );
    (flush_elapsed, to_flush_count)
}

fn reap_and_spawn_block_flush(
    state: &mut ValidationLoopState,
    workers: &mut ValidationWorkers,
    next_height: u64,
    ibd_pressure: PressureLevel,
    drain_skipchk_us: u64,
) -> Result<u64> {
    let flush_interval_live =
        MemoryGuard::storage_flush_interval_live_for(state.storage_flush_interval, ibd_pressure);
    let byte_cap =
        MemoryGuard::storage_flush_pending_bytes_pressure_cap_for(state.ibd_budget_mb, ibd_pressure);
    let pressure_min_blocks = MemoryGuard::storage_flush_pressure_min_blocks(flush_interval_live);
    let flush_by_interval = state.pending_blocks.len() >= flush_interval_live;
    let flush_by_pressure_bytes = byte_cap.is_some_and(|cap| {
        state.pending_storage_bytes >= cap && state.pending_blocks.len() >= pressure_min_blocks
    });

    let t_drain_flush = Instant::now();
    let mut i = 0;
    while i < state.flush_handles.len() {
        if state.flush_handles[i].is_finished() {
            let handle = state.flush_handles.remove(i).unwrap();
            state.block_flush_in_flight.fetch_sub(1, Ordering::Relaxed);
            match handle.join() {
                Ok(Ok(())) => {}
                Ok(Err(e)) => {
                    return match retire_thread_shutdown(&mut workers.retire_dispatcher, &state.retire_err) {
                        Ok(()) => Err(e),
                        Err(e2) => Err(e2),
                    };
                }
                Err(e) => {
                    return match retire_thread_shutdown(&mut workers.retire_dispatcher, &state.retire_err) {
                        Ok(()) => Err(anyhow::anyhow!("Block storage flush thread panicked: {e:?}")),
                        Err(e2) => Err(e2),
                    };
                }
            }
        } else {
            i += 1;
        }
    }

    let (flush_ms, flushed_block_count) =
        if !state.skip_storage && (flush_by_interval || flush_by_pressure_bytes) {
            let flush_start = Instant::now();
            if state.flush_handles.len() >= state.max_block_flushes_in_flight {
                let hard_overflow =
                    state.pending_blocks.len() >= flush_interval_live.saturating_mul(4);
                if !hard_overflow {
                    debug!(
                        "[IBD_DEBUG] Block {}: deferring block flush (in_flight={}, pending={})",
                        next_height,
                        state.flush_handles.len(),
                        state.pending_blocks.len()
                    );
                    (0u64, 0usize)
                } else {
                    warn!(
                        "[IBD] Block flush backpressure at h={}: joining in-flight flush \
                         (pending={} ≥ 4×interval={})",
                        next_height,
                        state.pending_blocks.len(),
                        flush_interval_live.saturating_mul(4),
                    );
                    if let Some(handle) = state.flush_handles.pop_front() {
                        state.block_flush_in_flight.fetch_sub(1, Ordering::Relaxed);
                        match handle.join() {
                            Ok(Ok(())) => {}
                            Ok(Err(e)) => {
                                return match retire_thread_shutdown(
                                    &mut workers.retire_dispatcher,
                                    &state.retire_err,
                                ) {
                                    Ok(()) => Err(e),
                                    Err(e2) => Err(e2),
                                };
                            }
                            Err(e) => {
                                return match retire_thread_shutdown(
                                    &mut workers.retire_dispatcher,
                                    &state.retire_err,
                                ) {
                                    Ok(()) => Err(anyhow::anyhow!(
                                        "Block storage flush thread panicked: {e:?}"
                                    )),
                                    Err(e2) => Err(e2),
                                };
                            }
                        }
                    }
                    spawn_async_block_flush_batch(state, workers, next_height, flush_start)
                }
            } else {
                spawn_async_block_flush_batch(state, workers, next_height, flush_start)
            }
        } else {
            (0, 0)
        };

    super::ms_breakdown::note_drain_split_us(
        drain_skipchk_us,
        t_drain_flush.elapsed().as_micros() as u64,
    );
    if !state.skip_storage && state.pending_blocks.is_empty() && flush_ms > 0 {
        debug!(
            "Started async flush ({} blocks, interval_live={}, pressure={:?}, by_bytes={}, {} in flight)",
            flushed_block_count,
            flush_interval_live,
            ibd_pressure,
            flush_by_pressure_bytes,
            state.flush_handles.len()
        );
    }
    Ok(flush_ms)
}

fn handle_validation_error(
    state: &mut ValidationLoopState,
    workers: &mut ValidationWorkers,
    next_height: u64,
    flat_block: super::types::SharedBlock,
    e: anyhow::Error,
) -> Result<()> {
    #[cfg(feature = "production")]
    let _ = state
        .skip_undo_flusher
        .close_and_join(&mut state.pending_skip_undos);
    if let Some(ref mut w) = workers.ram_retire_worker {
        w.close_and_join();
    }
    for handle in state.utxo_flush_handles.lock().drain(..) {
        let _ = handle.join();
    }
    for handle in state.flush_handles.drain(..) {
        let _ = handle.join();
    }
    if !state.skip_storage && !state.pending_blocks.is_empty() {
        let _ = state.parallel_ibd.flush_pending_blocks_with_opts(
            &state.blockstore,
            Some(&state.storage),
            &mut state.pending_blocks,
            IbdBlockFlushOpts::shutdown_sync(),
        );
    }
    error!("Failed to validate block at height {}: {}", next_height, e);
    if e.to_string().contains("prev_block_hash does not match")
        && let Ok(true) = crate::node::parallel_ibd::headers::discard_nonextending_successor(
            state.blockstore.as_ref(),
            next_height.saturating_sub(1),
        )
    {
        warn!(
            "[IBD_BAD_LOCAL_BODY] height {next_height} does not extend its parent \
             header — removed the local body and height index so the next session \
             fetches the block that does"
        );
    }
    let e = if next_height > 0 {
        match (
            crate::storage::ibd_autorepair::utxo_miss_prevout(&e),
            state.blockstore.get_hash_by_height(next_height - 1),
        ) {
            (Some((txid, vout)), Ok(Some(parent_hash))) => {
                match state.blockstore.get_block(&parent_hash) {
                    Ok(Some(parent))
                        if crate::storage::ibd_autorepair::block_spends_prevout(
                            &parent, &txid, vout,
                        ) =>
                    {
                        warn!(
                            "[IBD_DOUBLE_SPEND] height={} prevout {}:{} already spent in connected parent {} — not a snapshot repair",
                            next_height,
                            hex::encode(txid),
                            vout,
                            hex::encode(parent_hash)
                        );
                        Err::<(), _>(e)
                            .context(crate::storage::ibd_autorepair::DOUBLE_SPEND_OF_CONNECTED_BLOCK)
                            .unwrap_err()
                    }
                    _ => e,
                }
            }
            _ => e,
        }
    } else {
        e
    };

    let failed_hash = crate::node::parallel_ibd::types::flat_block_hash(&flat_block);
    let e = {
        let data_dir = state.storage.data_dir();
        let facts = if let Some(db) = state.utxo_engine.as_deref() {
            let before = i32::try_from(next_height).unwrap_or(i32::MAX);
            let parsed =
                crate::storage::ibd_autorepair::utxo_miss_prevout(&e).map(|(txid, vout)| {
                    let key = crate::storage::ibd_engine::types::outpoint_to_output_key(
                        &blvm_protocol::types::OutPoint {
                            hash: txid,
                            index: vout,
                        },
                    );
                    let live = db.has_live_add_before(&key, before);
                    let bypass = if live {
                        false
                    } else {
                        db.has_live_add_bypass(&key, before)
                    };
                    let prior = crate::storage::ibd_autorepair::earlier_input_spends_prevout_flat(
                        flat_block.as_ref(),
                        &txid,
                        vout,
                    );
                    (live, bypass, prior, key)
                });
            if state.muhash_fold_active {
                muhash_fold_ready(
                    &mut state.muhash_folder,
                    &workers.muhash_rx,
                    &state.ibd_muhash_accumulator,
                );
            }
            let running = if state.muhash_fold_active {
                let parent = next_height.saturating_sub(1);
                if next_height > 0 && state.muhash_folder.folded_through() >= parent {
                    Some(
                        state
                            .ibd_muhash_accumulator
                            .lock()
                            .serialize_running_state(),
                    )
                } else {
                    None
                }
            } else {
                None
            };
            let running_bytes = running.as_ref().map(|b| b.as_slice());
            let integrity_ok = db.missing_input_engine_intact(running_bytes);
            let muhash_corroborated = db.missing_input_muhash_corroborated(running_bytes);
            match parsed {
                Some((live, bypass, prior, key)) => {
                    if (live || bypass) && !prior {
                        error!(
                            "[IBD_LOOKUP_BUG] height={} key={} path={} — worker missed a coin the engine holds; requesting repair",
                            next_height,
                            hex::encode(key),
                            db.missing_input_lookup_path(),
                        );
                    }
                    crate::storage::ibd_autorepair::MissingInputFacts {
                        live_add: Some(live),
                        bypass_found: bypass,
                        same_block_prior_spend: prior,
                        integrity_ok,
                        muhash_corroborated,
                    }
                }
                None => crate::storage::ibd_autorepair::MissingInputFacts {
                    live_add: None,
                    bypass_found: false,
                    same_block_prior_spend: false,
                    integrity_ok,
                    muhash_corroborated,
                },
            }
        } else {
            crate::storage::ibd_autorepair::MissingInputFacts {
                live_add: None,
                bypass_found: false,
                same_block_prior_spend: false,
                integrity_ok: false,
                muhash_corroborated: false,
            }
        };
        crate::storage::ibd_autorepair::apply_missing_input_policy(
            e,
            &failed_hash,
            data_dir.as_deref(),
            facts,
        )
    };

    if crate::node::parallel_ibd::should_mark_block_invalid(&e) {
        match crate::node::parallel_ibd::headers::handle_consensus_invalid_block(
            &state.storage,
            state.blockstore.as_ref(),
            next_height,
            &failed_hash,
        ) {
            Ok(Some(alt_tip)) => warn!(
                "[IBD_INVALID_BLOCK] height={} hash={} marked invalid — switched to alternate header chain up to height {}",
                next_height,
                hex::encode(failed_hash),
                alt_tip
            ),
            Ok(None) => warn!(
                "[IBD_INVALID_BLOCK] height={} hash={} marked invalid — no alternate header chain available",
                next_height,
                hex::encode(failed_hash)
            ),
            Err(mark_e) => warn!(
                "Could not mark consensus-invalid block at height {} invalid: {mark_e:#}",
                next_height
            ),
        }
    }
    if crate::storage::ibd_autorepair::validation_error_suggests_utxo_repair(&e)
        && let Some(dir) = state.storage.data_dir()
        && let Err(flag_e) = crate::storage::ibd_autorepair::set_ibd_utxo_repair_flag(&dir)
    {
        warn!("Could not write IBD UTXO repair marker: {flag_e}");
    }
    let mut tmp_tx_ids = Vec::new();
    crate::storage::disk_utxo::flat_block_input_keys_and_tx_ids_filtered(
        flat_block.as_ref(),
        &mut tmp_tx_ids,
        &mut state.keys_v2_buf,
    );
    if let Some(db) = state.utxo_engine.as_deref() {
        let before = i32::try_from(next_height).unwrap_or(i32::MAX);
        for k in state.keys_v2_buf.iter() {
            let key = crate::storage::ibd_engine::types::to_output_key(k);
            if !db.has_live_add_before(&key, before) {
                error!(
                    "[IBD_MISSING_UTXO] height={} key={} in_engine=false",
                    next_height,
                    hex::encode(k),
                );
            }
        }
    }
    let utxo_for_dump = UtxoSet::default();
    ParallelIBD::dump_failed_flat_block(
        state.parallel_ibd.config.dump_dir.as_deref(),
        next_height,
        flat_block.as_ref(),
        &utxo_for_dump,
        &e,
    );
    match retire_thread_shutdown(&mut workers.retire_dispatcher, &state.retire_err) {
        Ok(()) => Err(e),
        Err(e2) => Err(e2),
    }
}
