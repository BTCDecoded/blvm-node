// In-order result collection and BIP30 post-check stage (Item 5 stage split).

struct CollectedBlock {
    next_height: u64,
    block_hash: Hash,
    entry: InFlightEntry,
    vres: ValidateResult,
    deferred_commit_persist_tip: bool,
}

enum CollectAction {
    ContinueDispatch,
    Ready(CollectedBlock),
}

fn collect_next_in_order(
    state: &mut ValidationLoopState,
    workers: &mut ValidationWorkers,
    pipeline_depth_live: usize,
    staged_dispatch_cap: usize,
    shutdown_now: bool,
) -> Result<CollectAction> {
    super::ms_breakdown::wall_enter(super::ms_breakdown::WallState::CollectWait);
    let next_process_h = state
        .in_flight
        .front()
        .ok_or_else(|| anyhow::anyhow!("IBD coordinator: in_flight empty at collect phase"))?
        .height;

    while let Ok(vres) = workers.valres_rx.try_recv() {
        state.pending_results.insert(vres.height, vres);
    }
    let collect_head_ready = state.pending_results.contains_key(&next_process_h);
    super::ms_breakdown::note_collect_outcome(
        collect_head_ready,
        state.in_flight.len(),
        state.pending_results.len(),
        state.in_flight.len() >= pipeline_depth_live,
    );

    const VALRES_POLL_INTERVAL: Duration = Duration::from_secs(5);
    const VALRES_DISPATCH_POLL: Duration = Duration::from_millis(2);
    const VALRES_STUCK_LIMIT: Duration = Duration::from_secs(600);
    let mut valres_wait_start = Instant::now();
    let mut last_stall_warn = Instant::now();

    while !state.pending_results.contains_key(&next_process_h) {
        let can_dispatch_more = !shutdown_now
            && state.in_flight.len() < pipeline_depth_live
            && state.next_validation_height <= state.effective_end_height()
            && state.staged_count.load(Ordering::Relaxed) < staged_dispatch_cap;
        let poll = if can_dispatch_more {
            VALRES_DISPATCH_POLL
        } else {
            VALRES_POLL_INTERVAL
        };
        match workers.valres_rx.recv_timeout(poll) {
            Ok(vres) => {
                valres_wait_start = Instant::now();
                last_stall_warn = valres_wait_start;
                state.pending_results.insert(vres.height, vres);
            }
            Err(crossbeam_channel::RecvTimeoutError::Timeout) => {
                if can_dispatch_more
                    && state
                        .feeder_state
                        .0
                        .lock()
                        .0
                        .get(state.next_validation_height)
                        .is_some()
                {
                    return Ok(CollectAction::ContinueDispatch);
                }
                if last_stall_warn.elapsed() >= VALRES_POLL_INTERVAL {
                    last_stall_warn = Instant::now();
                    let stuck_secs = valres_wait_start.elapsed().as_secs();
                    warn!(
                        "[IBD_VALRES_STALL] No validation result for h={} in {}s \
                         (in_flight={}, pending_results={}, workers may be stuck or block was never dispatched)",
                        next_process_h,
                        stuck_secs,
                        state.in_flight.len(),
                        state.pending_results.len(),
                    );
                    if valres_wait_start.elapsed() >= VALRES_STUCK_LIMIT {
                        return match retire_thread_shutdown(
                            &mut workers.retire_dispatcher,
                            &state.retire_err,
                        ) {
                            Ok(()) => Err(anyhow::anyhow!(
                                "IBD validation stuck: no result for h={next_process_h} after {stuck_secs}s — \
                                 worker may have panicked or block was never delivered to feeder",
                            )),
                            Err(e) => Err(e),
                        };
                    }
                }
            }
            Err(crossbeam_channel::RecvTimeoutError::Disconnected) => {
                return match retire_thread_shutdown(&mut workers.retire_dispatcher, &state.retire_err)
                {
                    Ok(()) => Err(anyhow::anyhow!(
                        "IBD validate workers disconnected at height {next_process_h}"
                    )),
                    Err(e) => Err(e),
                };
            }
        }
    }

    super::ms_breakdown::wall_enter(super::ms_breakdown::WallState::Drain);

    let entry = state.in_flight.pop_front().ok_or_else(|| {
        anyhow::anyhow!(
            "IBD coordinator: in_flight drained unexpectedly at height {next_process_h}"
        )
    })?;
    if next_process_h.is_multiple_of(5000) {
        let sc_pre = Arc::strong_count(&entry.flat_block);
        info!("[ARC_BLOCK_PRE] h={next_process_h} strong_count_at_pop={sc_pre}");
    }
    let mut vres = state.pending_results.remove(&next_process_h).ok_or_else(|| {
        anyhow::anyhow!("IBD coordinator: result missing for height {next_process_h}")
    })?;

    let next_height = entry.height;
    if next_height == BLOCK_SAMPLE_HEIGHT {
        let weak = Arc::downgrade(&entry.flat_block);
        let cell = SAMPLE_BLOCK_WEAK.get_or_init(|| std::sync::Mutex::new(None));
        *cell.lock().unwrap() = Some(weak);
        info!(
            "[SAMPLE_BLOCK_SAVED] h={next_height} strong_count={}",
            Arc::strong_count(&entry.flat_block)
        );
    }
    state.keys_v2_buf.clear();
    let block_hash = crate::node::parallel_ibd::types::flat_block_hash(&entry.flat_block);

    let deferred_commit_persist_tip = finalize_bip30_and_muhash_barriers(
        state,
        workers,
        next_height,
        &block_hash,
        &entry.flat_block,
        &vres,
    )?;
    let _ = std::mem::take(&mut vres.bip30_post);

    Ok(CollectAction::Ready(CollectedBlock {
        next_height,
        block_hash,
        entry,
        vres,
        deferred_commit_persist_tip,
    }))
}

fn finalize_bip30_and_muhash_barriers(
    state: &mut ValidationLoopState,
    workers: &mut ValidationWorkers,
    next_height: u64,
    block_hash: &Hash,
    flat_block: &super::types::SharedBlock,
    vres: &ValidateResult,
) -> Result<bool> {
    if !state.bip34_hash_matches
        && blvm_protocol::bip_validation::is_known_bip34_block(
            state.consensus_network,
            vres.height,
            block_hash,
        )
    {
        state.bip34_hash_matches = true;
    }
    let skip_bip30 = blvm_protocol::bip_validation::bip30_lookup_skippable(
        state.consensus_network,
        vres.height,
        state.bip34_hash_matches,
    );
    if let Ok(ref utxo_delta_opt) = vres.result
        && !skip_bip30
    {
        if state.bip30_index_dropped {
            return match retire_thread_shutdown(&mut workers.retire_dispatcher, &state.retire_err) {
                Ok(()) => Err(anyhow::anyhow!(
                    "duplicate-coinbase index was dropped before height {}",
                    vres.height
                )),
                Err(e) => Err(e),
            };
        }
        if let Err(e) = verify_and_update_bip30_index_flat_with_table(
            &mut state.bip30_index,
            &state.bip30_activation,
            vres.height,
            flat_block.as_ref(),
            Some(block_hash),
            utxo_delta_opt.as_ref(),
            false,
        ) {
            flush_all_before_bip30_error(state, flat_block, vres.height, &e);
            return match retire_thread_shutdown(&mut workers.retire_dispatcher, &state.retire_err) {
                Ok(()) => Err(e),
                Err(e2) => Err(e2),
            };
        }
    }

    if state.bip34_hash_matches
        && !state.bip30_index_dropped
        && blvm_protocol::bip_validation::bip30_lookup_skippable(
            state.consensus_network,
            vres.height.saturating_add(1),
            true,
        )
    {
        state.bip30_index.clear();
        state.bip30_index.shrink_to_fit();
        state.bip30_index_dropped = true;
        info!(
            "[IBD] height-in-coinbase block matched at h={} — cleared duplicate-coinbase index",
            vres.height
        );
    }

    if state.muhash_fold_active {
        muhash_fold_ready(
            &mut state.muhash_folder,
            &workers.muhash_rx,
            &state.ibd_muhash_accumulator,
        );
    }

    let commit_mode = state.utxo_engine.as_ref().is_some_and(|db| db.commit_mode());
    if !commit_mode
        && state.utxo_engine.is_some()
        && next_height > 0
        && next_height.is_multiple_of(10_000)
    {
        let gap_replay = state
            .engine_gap_export_defer_until
            .is_some_and(|until| next_height < until);
        if gap_replay {
            crate::storage::ibd_engine::advance_gc_fence_to(next_height as i32);
        } else {
            let export_active = crate::node::parallel_ibd::IBD_CHECKPOINT_EXPORT_ACTIVE
                .load(Ordering::Acquire);
            crate::storage::ibd_engine::advance_gc_fence_between_exports(
                next_height as i32,
                export_active,
            );
        }
    }

    let mut deferred_commit_persist_tip = false;
    if let Some(ref dur) = state.engine_durability
        && next_height > 0
        && next_height.is_multiple_of(dur.muhash_persist_interval)
    {
        let gap_replay = state
            .engine_gap_export_defer_until
            .is_some_and(|until| next_height < until);
        if !gap_replay && state.muhash_fold_active {
            if let Err(e) = muhash_fold_through(
                &mut state.muhash_folder,
                &workers.muhash_rx,
                &state.ibd_muhash_accumulator,
                next_height,
            ) {
                return match retire_thread_shutdown(&mut workers.retire_dispatcher, &state.retire_err)
                {
                    Ok(()) => Err(e),
                    Err(e2) => Err(e2),
                };
            }
            let running = state
                .ibd_muhash_accumulator
                .lock()
                .serialize_running_state();
            if let Err(e) = state
                .storage
                .chain()
                .persist_ibd_utxo_muhash_running_only(&running)
            {
                warn!(
                    "IBD engine: failed to persist incremental MuHash at h={next_height}: {e:#}"
                );
            }
        }
        let in_commit_mode = state.utxo_engine.as_ref().is_some_and(|db| db.commit_mode());
        let persist_tip = !gap_replay || next_height.is_multiple_of(10_000);
        if in_commit_mode {
            deferred_commit_persist_tip = persist_tip;
        } else if persist_tip
            && let Err(e) = state
                .storage
                .chain()
                .persist_engine_validation_tip(next_height)
        {
            warn!("IBD engine: failed to persist validation tip at h={next_height}: {e:#}");
        }
    }

    Ok(deferred_commit_persist_tip)
}

fn flush_all_before_bip30_error(
    state: &mut ValidationLoopState,
    flat_block: &super::types::SharedBlock,
    vres_height: u64,
    err: &anyhow::Error,
) {
    #[cfg(feature = "production")]
    let _ = state
        .skip_undo_flusher
        .close_and_join(&mut state.pending_skip_undos);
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
    if crate::node::parallel_ibd::should_mark_block_invalid(err) {
        let failed_hash = crate::node::parallel_ibd::types::flat_block_hash(flat_block);
        match crate::node::parallel_ibd::headers::handle_consensus_invalid_block(
            &state.storage,
            state.blockstore.as_ref(),
            vres_height,
            &failed_hash,
        ) {
            Ok(Some(alt_tip)) => warn!(
                "[IBD_INVALID_BLOCK] height={} hash={} marked invalid — switched to alternate header chain up to height {}",
                vres_height,
                hex::encode(failed_hash),
                alt_tip
            ),
            Ok(None) => warn!(
                "[IBD_INVALID_BLOCK] height={} hash={} marked invalid — no alternate header chain available",
                vres_height,
                hex::encode(failed_hash)
            ),
            Err(mark_e) => warn!(
                "Could not mark consensus-invalid block at height {} invalid: {mark_e:#}",
                vres_height
            ),
        }
    }
}
