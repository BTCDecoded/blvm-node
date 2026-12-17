// Feeder pull and pipeline dispatch stage for `run_validation_loop` (Item 5 stage split).

enum EmptyPipelineAction {
    Proceed,
    Break,
    SleepAndContinue,
}

type PulledBlock = (
    u64,
    Arc<Block>,
    Arc<Vec<Vec<Witness>>>,
    Vec<[u8; 40]>,
    Vec<[u8; 32]>,
    usize,
);

fn pull_next_block_blocking(
    state: &mut ValidationLoopState,
    workers: &mut ValidationWorkers,
) -> Result<Option<PulledBlock>> {
    let feeder_wait_timeout =
        Duration::from_secs(state.parallel_ibd.config.download_timeout_secs.max(5));
    loop {
        let mut guard = state.feeder_state.0.lock();
        if let Some((arc_b, w, input_keys, tx_ids, est_bytes)) =
            guard.0.remove(state.next_validation_height)
        {
            super::tip_stage::mark_taken_from_feeder(state.next_validation_height);
            guard.2 = guard.2.saturating_sub(est_bytes);
            let (_pruned, freed) = guard.0.prune_below(state.next_validation_height);
            guard.2 = guard.2.saturating_sub(freed);
            super::IBD_FEEDER_BUFFER_BLOCKS.store(guard.0.len(), Ordering::Relaxed);
            state.feeder_state.1.notify_one();
            return Ok(Some((
                state.next_validation_height,
                arc_b,
                w,
                input_keys,
                tx_ids,
                est_bytes,
            )));
        }
        {
            let (pruned, freed) = guard.0.prune_below(state.next_validation_height);
            guard.2 = guard.2.saturating_sub(freed);
            if pruned > 0 {
                warn!(
                    "[IBD_FEEDER_PRUNE] dropped {} stale block(s) below {} (feeder now {})",
                    pruned,
                    state.next_validation_height,
                    guard.0.len()
                );
                super::IBD_FEEDER_BUFFER_BLOCKS.store(guard.0.len(), Ordering::Relaxed);
                state.feeder_state.1.notify_one();
            }
        }
        if guard.1 && guard.0.is_empty() {
            return Ok(None);
        }
        super::IBD_FEEDER_WAIT_TIP.store(state.next_validation_height, Ordering::Relaxed);
        super::feeder_miss::note_needed(state.next_validation_height);
        drop(guard);

        if state.utxo_engine.is_some()
            && super::local_block::store_apply_enabled()
            && let Ok(Some((arc_b, w))) = super::local_block::leftover_stall_try_load(
                state.blockstore.as_ref(),
                state.next_validation_height,
                state.protocol.get_protocol_version(),
            )
        {
            let est = super::types::estimate_block_bytes(arc_b.as_ref(), w.as_ref());
            super::local_block::note_store_apply(state.next_validation_height);
            super::tip_stage::mark_taken_from_feeder(state.next_validation_height);
            return Ok(Some((
                state.next_validation_height,
                arc_b,
                w,
                Vec::new(),
                Vec::new(),
                est,
            )));
        }

        let mut guard = state.feeder_state.0.lock();
        if let Some((arc_b, w, input_keys, tx_ids, est_bytes)) =
            guard.0.remove(state.next_validation_height)
        {
            super::tip_stage::mark_taken_from_feeder(state.next_validation_height);
            guard.2 = guard.2.saturating_sub(est_bytes);
            let (_pruned, freed) = guard.0.prune_below(state.next_validation_height);
            guard.2 = guard.2.saturating_sub(freed);
            super::IBD_FEEDER_BUFFER_BLOCKS.store(guard.0.len(), Ordering::Relaxed);
            state.feeder_state.1.notify_one();
            return Ok(Some((
                state.next_validation_height,
                arc_b,
                w,
                input_keys,
                tx_ids,
                est_bytes,
            )));
        }
        if guard.1 && guard.0.is_empty() {
            return Ok(None);
        }

        let wait_start = Instant::now();
        super::ms_breakdown::wall_enter(super::ms_breakdown::WallState::WaitFeeder);
        let wait = state
            .feeder_state
            .1
            .wait_for(&mut guard, feeder_wait_timeout);
        let wait_ms = wait_start.elapsed().as_millis() as u64;
        if wait_ms > 0 {
            let feeder_now = guard.0.len();
            let holes = super::IBD_TIP_BRIDGE_HOLES.load(Ordering::Relaxed);
            let contig = super::IBD_TIP_CONTIG_RUNWAY.load(Ordering::Relaxed);
            let await_ms = super::tip_stage::tip_awaiting_ms_for_cap();
            let gd_ms = super::tip_stage::getdata_body_ewma_ms().map(|(ms, _)| ms);
            let pressure = memory::ibd_pressure_level_snapshot();
            let failover = super::tip_stage::tip_failover_armed();
            let binder = classify_ibd_binder(
                feeder_now, holes, contig, await_ms, gd_ms, pressure, failover,
            );
            super::ms_breakdown::note_wait_feeder_binder(binder, wait_ms);
            maybe_log_tip_hole_anatomy(
                state.next_validation_height,
                wait_ms,
                binder,
                feeder_now,
                holes,
                contig,
            );
        }
        #[cfg(feature = "profile")]
        if state.profile.enabled && wait_ms >= 1 {
            let buffer_len_after = guard.0.len();
            let ts_ms = crate::utils::time::current_timestamp_millis();
            blvm_protocol::profile_log!(
                "[IBD_WAIT_FEEDER] height={} wait_ms={} buffer_after={} ts_ms={}",
                state.next_validation_height,
                wait_ms,
                buffer_len_after,
                ts_ms
            );
        }
        if wait.timed_out() {
            if state.feeder_stall_started.is_none() {
                state.feeder_stall_started = Some(Instant::now());
            }
            if state.feeder_stall_at_height == state.next_validation_height {
                state.feeder_stall_count += 1;
            } else {
                state.feeder_stall_at_height = state.next_validation_height;
                state.feeder_stall_count = 1;
            }
            if crate::node::parallel_ibd::IBD_SHUTDOWN_REQUESTED.load(Ordering::Acquire) {
                return Ok(None);
            }
            const MAX_FEEDER_STALLS: u32 = 12;
            if state.feeder_stall_count >= MAX_FEEDER_STALLS {
                let download_fatal =
                    crate::node::parallel_ibd::IBD_DOWNLOAD_FATAL.load(Ordering::Acquire);
                let past_replay = state.next_validation_height > state.local_replay_max_height;
                if crate::node::reliability_decisions::stall_resets(download_fatal, past_replay) {
                    warn!(
                        "[IBD_STALL] WAN tip gap: {} feeder stalls at h={} — \
                         resetting counter (tip-SLA/force requeue; no IBD abort)",
                        state.feeder_stall_count, state.next_validation_height
                    );
                    state.feeder_stall_count = 0;
                } else if download_fatal {
                    return Err(anyhow::anyhow!(
                        "IBD download stopped after {} feeder stalls at h={}: single peer exceeded chunk failures",
                        state.feeder_stall_count,
                        state.next_validation_height
                    ));
                } else {
                    let stall_secs = feeder_wait_timeout.as_secs() * u64::from(MAX_FEEDER_STALLS);
                    return match retire_thread_shutdown(&mut workers.retire_dispatcher, &state.retire_err) {
                        Ok(()) => Err(anyhow::anyhow!(
                            "IBD download stalled: no block at height {} after ~{stall_secs}s \
                             (coordinator/workers may have exited early)",
                            state.next_validation_height
                        )),
                        Err(e) => Err(e),
                    };
                }
            }
            let cur_min = guard.0.min_buffered_height();
            let stall_wall_ms = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis() as u64)
                .unwrap_or(0);
            super::IBD_VALIDATION_STALL_WALL_MS.store(stall_wall_ms, Ordering::Relaxed);
            super::IBD_FEEDER_BUFFER_BLOCKS.store(guard.0.len(), Ordering::Relaxed);
            warn!(
                "[IBD_STALL] Validation waiting for block {} (buffer has {} blocks, min_height={:?}) — coordinator/feeder may be blocked; reorder={} ~{}MB bridge_pending={} bridge_next={:?} gap_flush_on_abort={} gap_admit_drops={}",
                state.next_validation_height,
                guard.0.len(),
                cur_min,
                memory::BLOCK_BUFFER_COUNT.load(Ordering::Relaxed),
                memory::BLOCK_BUFFER_BYTES.load(Ordering::Relaxed) / (1024 * 1024),
                memory::BRIDGE_PENDING_COUNT.load(Ordering::Relaxed),
                {
                    let n = memory::BRIDGE_NEXT_EXPECTED.load(Ordering::Relaxed);
                    if n == u64::MAX { None } else { Some(n) }
                },
                memory::GAP_FLUSH_ON_ABORT_BLOCKS.load(Ordering::Relaxed),
                memory::GAP_ADMIT_DROP_BLOCKS.load(Ordering::Relaxed),
            );
            let bridge_pending = memory::BRIDGE_PENDING_COUNT.load(Ordering::Relaxed);
            if bridge_pending > 0 {
                let _ = state.stall_tx.send(state.next_validation_height);
            } else {
                let gap_cap = state
                    .parallel_ibd
                    .config
                    .chunk_size
                    .saturating_mul(16)
                    .max(super::gap_ahead_floor())
                    .clamp(super::gap_ahead_floor(), 1024)
                    .min(state.nominal_max_ahead);
                let prev_ahead = state.max_ahead_live.load(Ordering::Relaxed);
                if prev_ahead > gap_cap {
                    state.max_ahead_live.store(gap_cap, Ordering::Relaxed);
                    warn!(
                        "[IBD_STALL] clamping max_ahead_live {} → {} (feeder starvation at h={})",
                        prev_ahead, gap_cap, state.next_validation_height
                    );
                }
                let _ = state.stall_tx.send(state.next_validation_height);
            }
        }
    }
}

fn pull_next_block_nonblocking(state: &ValidationLoopState) -> Option<PulledBlock> {
    let next_h = state.next_validation_height;
    let from_feeder = {
        let mut guard = state.feeder_state.0.lock();
        guard
            .0
            .remove(next_h)
            .map(|(arc_b, w, ik, tx_ids, est_bytes)| {
                super::tip_stage::mark_taken_from_feeder(next_h);
                guard.2 = guard.2.saturating_sub(est_bytes);
                state.feeder_state.1.notify_one();
                super::IBD_FEEDER_BUFFER_BLOCKS.store(guard.0.len(), Ordering::Relaxed);
                (next_h, arc_b, w, ik, tx_ids, est_bytes)
            })
    };
    from_feeder.or_else(|| {
        if state.utxo_engine.is_some() && super::local_block::store_apply_enabled() {
            super::local_block::leftover_stall_try_load(
                state.blockstore.as_ref(),
                next_h,
                state.protocol.get_protocol_version(),
            )
            .ok()
            .flatten()
            .map(|(arc_b, w)| {
                let est = super::types::estimate_block_bytes(arc_b.as_ref(), w.as_ref());
                super::local_block::note_store_apply(next_h);
                super::tip_stage::mark_taken_from_feeder(next_h);
                (next_h, arc_b, w, Vec::new(), Vec::new(), est)
            })
        } else {
            None
        }
    })
}

fn dispatch_single_block(
    state: &mut ValidationLoopState,
    workers: &mut ValidationWorkers,
    pulled: PulledBlock,
) -> Result<()> {
    use blvm_consensus::pow::{U256, get_block_proof};

    let (
        h,
        block_arc_d,
        witnesses_d,
        input_keys_from_feeder,
        mut tx_ids_precomputed_d,
        feeder_est_bytes_d,
    ) = pulled;

    super::ms_breakdown::wall_enter(super::ms_breakdown::WallState::Dispatch);
    let prep_deferred = workers.engine_append.prep_deferred;
    let t_disp_txid = Instant::now();
    if tx_ids_precomputed_d.is_empty() && !prep_deferred {
        if let Some(precomputed) = super::wire_txids::take_wire_tx_ids(
            h,
            block_arc_d.header.merkle_root,
            block_arc_d.transactions.len(),
        ) {
            tx_ids_precomputed_d = precomputed;
        } else {
            crate::storage::disk_utxo::compute_tx_ids_only(
                block_arc_d.as_ref(),
                &mut tx_ids_precomputed_d,
            );
        }
    }
    let disp_txid_us = t_disp_txid.elapsed().as_micros() as u64;
    super::tip_stage::finish_validated(h);
    if state.blocks_synced == 0 && state.in_flight.is_empty() {
        info!("Validation: first block received, height {}", h);
    }
    state.feeder_stall_count = 0;
    state.feeder_stall_started = None;

    let witnesses_storage_d: Arc<Vec<Vec<Witness>>> = if witnesses_d.is_empty() {
        let registry =
            super::local_block::cached_feature_registry(state.protocol.get_protocol_version());
        let segwit_on = registry.is_feature_active("segwit", h, block_arc_d.header.timestamp);
        if segwit_on {
            return match retire_thread_shutdown(&mut workers.retire_dispatcher, &state.retire_err) {
                Ok(()) => Err(anyhow::anyhow!(
                    "missing witness data for block at height {h} (SegWit active)"
                )),
                Err(e) => Err(e),
            };
        }
        shared_empty_witness_stacks(block_arc_d.as_ref())
    } else if witnesses_d.len() != block_arc_d.transactions.len() {
        return match retire_thread_shutdown(&mut workers.retire_dispatcher, &state.retire_err) {
            Ok(()) => Err(anyhow::anyhow!(
                "Witness count mismatch at height {}: {} witnesses for {} transactions",
                h,
                witnesses_d.len(),
                block_arc_d.transactions.len()
            )),
            Err(e) => Err(e),
        };
    } else {
        witnesses_d
    };

    let _ = input_keys_from_feeder;
    if h <= 200 {
        debug!("[IBD_V2] height={} keys_needed={}", h, state.keys_v2_buf.len());
    }

    if let Some(ref base) = state.snapshot_dir_base {
        const SNAPSHOT_HEIGHTS: &[u64] = &[
            50_000, 90_000, 125_000, 133_000, 145_000, 175_000, 181_000, 190_000, 200_000,
        ];
        if SNAPSHOT_HEIGHTS.contains(&h) {
            let utxo_set = UtxoSet::default();
            ParallelIBD::dump_ibd_snapshot(
                h,
                block_arc_d.as_ref(),
                witnesses_storage_d.as_slice(),
                &utxo_set,
                base,
            );
        }
    }

    state.recent_snap_buf.clear();
    state
        .recent_snap_buf
        .extend(state.recent_headers_buf.iter().cloned());
    let recent_snap = Arc::new(std::mem::replace(
        &mut state.recent_snap_buf,
        Vec::with_capacity(12),
    ));
    blvm_protocol::types::ARC_BLOCKHEADER_CREATED.fetch_add(1, Ordering::Relaxed);
    push_dispatched_header(
        &mut state.recent_headers_buf,
        Arc::new(block_arc_d.header.clone()),
    );

    let cached_network_time = current_timestamp();
    let block_work = get_block_proof(block_arc_d.header.bits).unwrap_or(U256::zero());
    state.running_header_chainwork = state.running_header_chainwork.saturating_add(block_work);
    let header_chainwork_for_job = state.running_header_chainwork;

    let skip_bip30 = blvm_protocol::bip_validation::bip30_lookup_skippable(
        state.consensus_network,
        h,
        state.bip34_hash_matches,
    );
    if !skip_bip30 && state.bip30_index_dropped {
        return Err(anyhow::anyhow!(
            "duplicate-coinbase index was dropped before height {h}"
        ));
    }
    let bip30_for_job: Bip30Index = Bip30Index::default();
    let ibd_block_outputs = None;
    super::ms_breakdown::note_dispatch_split_us(disp_txid_us, 0);

    let job_send = if let Some(ref db) = state.utxo_engine {
        if let Some(append_tx) = workers.engine_append.sender() {
            append_tx
                .send(EngineAppendJob {
                    height: h,
                    db: Arc::clone(db),
                    block_arc: Arc::clone(&block_arc_d),
                    witnesses_storage: Arc::clone(&witnesses_storage_d),
                    bip30_index: bip30_for_job,
                    recent_headers: recent_snap,
                    tx_ids: tx_ids_precomputed_d,
                    best_header_chainwork: header_chainwork_for_job,
                    cached_network_time,
                    ibd_block_outputs: ibd_block_outputs.clone(),
                    prep_deferred,
                    prepared_append: None,
                    flat_block: None,
                })
                .map_err(|_| ())
        } else {
            let t_append = Instant::now();
            super::ms_breakdown::wall_enter(super::ms_breakdown::WallState::EngineAppend);
            let mut tx_ids_sync = tx_ids_precomputed_d;
            let flat_block_sync = crate::node::parallel_ibd::flat_block_stage::take_flat_block(
                h,
                block_arc_d.header.merkle_root,
                block_arc_d.transactions.len(),
            )
            .map(|(flat, stashed_ids)| {
                if tx_ids_sync.is_empty() {
                    tx_ids_sync = stashed_ids;
                }
                flat
            });
            let partial = match match flat_block_sync.as_ref() {
                Some(flat) => SpendSession::append_flat(
                    Arc::clone(db),
                    flat,
                    tx_ids_sync.as_slice(),
                    h as i32,
                ),
                None => SpendSession::append(
                    Arc::clone(db),
                    block_arc_d.as_ref(),
                    tx_ids_sync.as_slice(),
                    h as i32,
                ),
            } {
                Ok(p) => p,
                Err(e) => {
                    return match retire_thread_shutdown(&mut workers.retire_dispatcher, &state.retire_err)
                    {
                        Ok(()) => Err(e.context(format!(
                            "IBD engine SpendSession::append failed at height {h}"
                        ))),
                        Err(shutdown_err) => Err(shutdown_err),
                    };
                }
            };
            super::ms_breakdown::wall_enter(super::ms_breakdown::WallState::Dispatch);
            let engine_append_ms = t_append.elapsed().as_millis() as u64;
            workers
                .valjob_tx
                .as_ref()
                .ok_or_else(|| anyhow::anyhow!("IBD validate worker channel closed"))?
                .send(EngineValidateJob {
                    height: h,
                    block_arc: Arc::clone(&block_arc_d),
                    witnesses_storage: Arc::clone(&witnesses_storage_d),
                    bip30_index: bip30_for_job,
                    recent_headers: recent_snap,
                    tx_ids: tx_ids_sync,
                    best_header_chainwork: header_chainwork_for_job,
                    cached_network_time,
                    partial_session: partial,
                    engine_append_ms,
                    ibd_block_outputs: ibd_block_outputs.clone(),
                    flat_block: flat_block_sync,
                })
                .map_err(|_| ())
        }
    } else {
        return match retire_thread_shutdown(&mut workers.retire_dispatcher, &state.retire_err) {
            Ok(()) => Err(anyhow::anyhow!(
                "IBD validation requires UtxoDatabase engine (legacy IbdUtxoStore path removed)"
            )),
            Err(e) => Err(e),
        };
    };

    if job_send.is_err() {
        return match retire_thread_shutdown(&mut workers.retire_dispatcher, &state.retire_err) {
            Ok(()) => Err(anyhow::anyhow!(
                "IBD validate/append pipeline stopped (failed to send job at height {h})"
            )),
            Err(e) => Err(e),
        };
    }

    state.in_flight.push_back(InFlightEntry {
        height: h,
        block_arc: block_arc_d,
        witnesses_storage: witnesses_storage_d,
        feeder_est_bytes: feeder_est_bytes_d,
        utxo_base_ms: 0,
        utxo_base_tune_ms: 0,
        prefetch_ms: 0,
        apply_pending_ms: 0,
        input_keys: None,
    });
    state.next_validation_height = h + 1;
    Ok(())
}

fn dispatch_pipeline_batch(
    state: &mut ValidationLoopState,
    workers: &mut ValidationWorkers,
    pipeline_depth_live: usize,
    staged_dispatch_cap: usize,
    shutdown_now: bool,
) -> Result<()> {
    let staged_now = state.staged_count.load(Ordering::Relaxed);
    while !shutdown_now
        && state.in_flight.len() < pipeline_depth_live
        && staged_now < staged_dispatch_cap
    {
        super::feeder_miss::publish_orch_want(state.next_validation_height);
        if state.next_validation_height > state.effective_end_height() {
            break;
        }
        let is_first = state.in_flight.is_empty();
        let block_tuple_opt = if is_first {
            pull_next_block_blocking(state, workers)?
        } else {
            pull_next_block_nonblocking(state)
        };
        let Some(pulled) = block_tuple_opt else {
            if !shutdown_now && state.next_validation_height <= state.effective_end_height() {
                super::feeder_miss::on_fill_short(
                    state.blockstore.as_ref(),
                    state.next_validation_height,
                    state.in_flight.len(),
                    pipeline_depth_live,
                    super::IBD_FEEDER_BUFFER_BLOCKS.load(Ordering::Relaxed),
                    false,
                );
            }
            break;
        };
        dispatch_single_block(state, workers, pulled)?;
    }
    if !shutdown_now
        && state.in_flight.len() < pipeline_depth_live
        && state.next_validation_height <= state.effective_end_height()
        && staged_now >= staged_dispatch_cap
    {
        super::feeder_miss::on_fill_short(
            state.blockstore.as_ref(),
            state.next_validation_height,
            state.in_flight.len(),
            pipeline_depth_live,
            super::IBD_FEEDER_BUFFER_BLOCKS.load(Ordering::Relaxed),
            true,
        );
    }
    Ok(())
}

fn check_empty_pipeline_termination(
    state: &mut ValidationLoopState,
    workers: &mut ValidationWorkers,
) -> Result<EmptyPipelineAction> {
    if !state.in_flight.is_empty() {
        return Ok(EmptyPipelineAction::Proceed);
    }
    let staged_remaining = state.staged_count.load(Ordering::Relaxed);
    if staged_remaining == 0 {
        drain_ibd_pending_blocks_before_shutdown(
            state.skip_storage,
            &state.parallel_ibd,
            &state.blockstore,
            &state.storage,
            &mut state.pending_blocks,
            &mut state.pending_storage_bytes,
            &mut state.flush_handles,
        )?;
        return Ok(EmptyPipelineAction::Break);
    }
    if state.retire_err.lock().is_some() {
        return match retire_thread_shutdown(&mut workers.retire_dispatcher, &state.retire_err) {
            Ok(()) => Err(anyhow::anyhow!(
                "IBD retire thread failed while waiting for staged drain (staged_remaining={staged_remaining})"
            )),
            Err(e) => Err(e),
        };
    }
    std::thread::sleep(Duration::from_millis(10));
    Ok(EmptyPipelineAction::SleepAndContinue)
}
