// Background worker pools for `run_validation_loop` (Item 5 stage split).

/// Drop closes the queue first, then joins `ibd-engine-prep` threads and `ibd-engine-append`.
struct EngineAppendPipeline {
    tx: Option<crossbeam_channel::Sender<EngineAppendJob>>,
    prep_deferred: bool,
    prep_handles: Vec<JoinHandle<()>>,
    handle: Option<JoinHandle<()>>,
}

impl EngineAppendPipeline {
    fn sender(&self) -> Option<&crossbeam_channel::Sender<EngineAppendJob>> {
        self.tx.as_ref()
    }

    fn close_and_join(&mut self) {
        drop(self.tx.take());
        for h in self.prep_handles.drain(..) {
            if let Err(e) = h.join() {
                warn!("IBD engine prep join error: {:?}", e);
            }
        }
        if let Some(h) = self.handle.take()
            && let Err(e) = h.join()
        {
            warn!("IBD engine append join error: {:?}", e);
        }
    }
}

impl Drop for EngineAppendPipeline {
    fn drop(&mut self) {
        self.close_and_join();
    }
}

struct ValidationWorkers {
    commit_seal_worker: Option<CommitSealWorker>,
    retire_dispatcher: super::retire_dispatcher::RetireDispatcher,
    n_pipeline_depth: usize,
    valjob_tx: Option<crossbeam_channel::Sender<ValidateJob>>,
    valres_rx: crossbeam_channel::Receiver<ValidateResult>,
    muhash_rx: crossbeam_channel::Receiver<super::muhash_fold::MuHashSub>,
    engine_append: EngineAppendPipeline,
    muhash_workers: Vec<JoinHandle<()>>,
    validate_workers: Vec<JoinHandle<()>>,
    _watchdog_guard: IbdValidationWatchdogGuard,
}

fn spawn_retire_dispatcher(
    state: &ValidationLoopState,
) -> super::retire_dispatcher::RetireDispatcher {
    let num_retire_shards = super::retire_dispatcher::configured_retire_shards();
    if num_retire_shards > 1 {
        info!(
            "[IBD_RETIRE] sharded retire enabled: shards={} (sweet spot is 2..=4)",
            num_retire_shards
        );
    }

    #[cfg(all(feature = "utxo-commitments", feature = "production"))]
    let (commitment_tree_shared, commitment_store_opt) = {
        let pm = state.storage.pruning();
        let tree = pm
            .as_ref()
            .and_then(|p| p.commitment_store())
            .and_then(|_| {
                blvm_protocol::utxo_commitments::merkle_tree::UtxoMerkleTree::new().ok()
            });
        let store = pm.and_then(|p| p.commitment_store());
        if tree.is_some() && store.is_some() {
            info!("IBD: incremental UTXO commitment enabled (applying delta per block)");
        }
        (tree.map(|t| Arc::new(Mutex::new(t))), store)
    };

    let staged_outer = Arc::clone(&state.staged);
    let staged_count_outer = Arc::clone(&state.staged_count);
    let mem_mtx_outer = Arc::clone(&state.mem_mtx);
    let utxo_flush_handles_outer = Arc::clone(&state.utxo_flush_handles);
    let retire_flush_counter_outer = Arc::clone(&state.retire_flush_counter);
    let max_ahead_live_outer = Arc::clone(&state.max_ahead_live);
    let storage_wm_outer = Arc::clone(&state.storage);
    let ibd_mh_outer = Arc::clone(&state.ibd_muhash_accumulator);
    let retire_err_outer = Arc::clone(&state.retire_err);
    let mpo_outer = Arc::clone(&state.max_pending_ops);
    let mpo_last_outer = Arc::clone(&state.max_pending_ops_last_adapt_ms);
    let utxo_engine_outer = state.utxo_engine.clone();
    let engine_mode_for_retire = state.utxo_engine.is_some();
    let replay_transition_done_outer = Arc::clone(&state.local_replay_transition_done);
    let replay_hydration_done_outer = Arc::clone(&state.local_replay_hydration_done);
    let nominal_max_ahead = state.nominal_max_ahead;
    let ibd_defer_flush = state.ibd_defer_flush;
    let ibd_defer_checkpoint = state.ibd_defer_checkpoint;
    let max_utxo_flushes_under_pressure = state.max_utxo_flushes_under_pressure;
    let max_pending_ops_nominal = state.max_pending_ops_nominal;
    let local_replay_no_lmdb_max = state.local_replay_no_lmdb_max;
    #[cfg(not(all(feature = "utxo-commitments", feature = "production")))]
    let utxo_nominal_max_entries = state.utxo_nominal_max_entries;
    #[cfg(all(feature = "utxo-commitments", feature = "production"))]
    let blockstore_outer = Arc::clone(&state.blockstore);

    super::retire_dispatcher::RetireDispatcher::spawn(
        num_retire_shards,
        state.start_height.saturating_sub(1),
        |i, work_rx, local_last_retired, publisher| {
            let staged = Arc::clone(&staged_outer);
            let staged_count = Arc::clone(&staged_count_outer);
            let mem_mtx = Arc::clone(&mem_mtx_outer);
            let utxo_flush_handles = Arc::clone(&utxo_flush_handles_outer);
            let retire_flush_counter = Arc::clone(&retire_flush_counter_outer);
            let max_ahead_live = Arc::clone(&max_ahead_live_outer);
            let storage_wm = Arc::clone(&storage_wm_outer);
            let ibd_mh = Arc::clone(&ibd_mh_outer);
            let retire_err = Arc::clone(&retire_err_outer);
            let mpo = Arc::clone(&mpo_outer);
            let mpo_last = Arc::clone(&mpo_last_outer);
            let utxo_engine = utxo_engine_outer.clone();
            let replay_transition_done = Arc::clone(&replay_transition_done_outer);
            let replay_hydration_done = Arc::clone(&replay_hydration_done_outer);
            #[cfg(all(feature = "utxo-commitments", feature = "production"))]
            let (blockstore, ctree, cst) = (
                Arc::clone(&blockstore_outer),
                commitment_tree_shared.clone(),
                commitment_store_opt.clone(),
            );
            std::thread::Builder::new()
                .name(format!("ibd-retire-{i}"))
                .spawn(move || {
                    #[cfg(all(feature = "utxo-commitments", feature = "production"))]
                    run_ibd_retire_loop_with_commitment(
                        work_rx,
                        staged,
                        staged_count,
                        local_last_retired,
                        publisher,
                        i,
                        storage_wm,
                        mem_mtx,
                        max_ahead_live,
                        nominal_max_ahead,
                        ibd_defer_flush,
                        ibd_defer_checkpoint,
                        max_utxo_flushes_under_pressure,
                        utxo_flush_handles,
                        retire_flush_counter,
                        retire_err,
                        blockstore,
                        ctree,
                        cst,
                        ibd_mh,
                        mpo,
                        max_pending_ops_nominal,
                        mpo_last,
                        engine_mode_for_retire,
                        utxo_engine,
                        local_replay_no_lmdb_max,
                        replay_transition_done,
                        replay_hydration_done,
                    );
                    #[cfg(not(all(feature = "utxo-commitments", feature = "production")))]
                    run_ibd_retire_loop_no_commitment(
                        work_rx,
                        staged,
                        staged_count,
                        local_last_retired,
                        publisher,
                        i,
                        storage_wm,
                        mem_mtx,
                        max_ahead_live,
                        nominal_max_ahead,
                        ibd_defer_flush,
                        ibd_defer_checkpoint,
                        max_utxo_flushes_under_pressure,
                        utxo_flush_handles,
                        retire_flush_counter,
                        retire_err,
                        ibd_mh,
                        mpo,
                        max_pending_ops_nominal,
                        mpo_last,
                        engine_mode_for_retire,
                        utxo_engine,
                        local_replay_no_lmdb_max,
                        replay_transition_done,
                        replay_hydration_done,
                        utxo_nominal_max_entries,
                    );
                })
                .expect("spawn IBD retire shard")
        },
    )
}

fn compute_worker_and_depth_counts(system_total_ram_mb: u64) -> (usize, usize) {
    let total_gb = MemoryGuard::total_gb_rounded(system_total_ram_mb);
    let worker_cap = if total_gb >= 64 {
        32
    } else if total_gb >= 16 {
        16
    } else {
        6
    };
    let n_validate_workers = crate::node::parallel_ibd::clamped_worker_count(
        std::env::var("BLVM_IBD_MAX_PARALLEL")
            .ok()
            .and_then(|s| s.parse().ok()),
        worker_cap,
    )
    .unwrap_or_else(|| {
        let cpus = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(4);
        if total_gb >= 64 {
            cpus.saturating_sub(2).clamp(4, 30)
        } else if total_gb >= 32 {
            cpus.saturating_sub(2).clamp(4, 16)
        } else if total_gb >= 24 {
            (cpus * 3 / 4).clamp(2, 16)
        } else if total_gb >= 16 {
            cpus.saturating_sub(2).clamp(4, 16)
        } else {
            (cpus / 2).clamp(1, 6)
        }
    });
    let engine_default_depth = if total_gb >= 16 {
        n_validate_workers.saturating_mul(2).clamp(32, 64)
    } else {
        16
    };
    let n_pipeline_depth = crate::node::parallel_ibd::clamped_pipeline_depth(
        None,
        n_validate_workers,
        engine_default_depth,
    );
    (n_validate_workers, n_pipeline_depth)
}

fn spawn_engine_append_pipeline(
    use_async: bool,
    start_height: u64,
    n_pipeline_depth: usize,
    valjob_tx: &crossbeam_channel::Sender<ValidateJob>,
    valres_tx: &crossbeam_channel::Sender<ValidateResult>,
) -> EngineAppendPipeline {
    if !use_async {
        return EngineAppendPipeline {
            tx: None,
            prep_deferred: false,
            prep_handles: Vec::new(),
            handle: None,
        };
    }
    let append_cap = n_pipeline_depth.saturating_mul(2).max(16);
    let (append_tx, append_rx) = crossbeam_channel::bounded::<EngineAppendJob>(append_cap);
    let vjob_tx = valjob_tx.clone();
    let vres_tx = valres_tx.clone();
    let prep_threads = engine_prep_threads();
    let join = std::thread::Builder::new()
        .name("ibd-engine-append".into())
        .spawn(move || {
            let mut queue: InOrderJobs<EngineAppendJob> = InOrderJobs::new(start_height);
            'recv: while let Ok(job) = append_rx.recv() {
                let job_h = job.height;
                if let Err((expected, job)) = queue.push(job_h, job) {
                    let _ = vres_tx.send(ValidateResult {
                        height: job_h,
                        result: Err(anyhow::anyhow!(
                            "IBD engine append: height {job_h} below next expected {expected}"
                        )),
                        undo_log: blvm_consensus::reorganization::BlockUndoLog::new(),
                        bip30_post: job.bip30_index,
                        elapsed: Duration::ZERO,
                        view_build_ms: 0,
                        engine_append_ms: 0,
                        engine_complete_ms: 0,
                    });
                    break 'recv;
                }
                while let Some(mut job) = queue.pop_ready() {
                    let t_append = Instant::now();
                    let append_res = match job.prepared_append {
                        Some(prepared) => {
                            SpendSession::append_prepared(Arc::clone(&job.db), prepared)
                        }
                        None => {
                            if job.flat_block.is_none()
                                && let Some((flat, stashed_tx_ids)) =
                                    crate::node::parallel_ibd::flat_block_stage::take_flat_block(
                                        job.height,
                                        job.block_arc.header.merkle_root,
                                        job.block_arc.transactions.len(),
                                    )
                            {
                                if job.tx_ids.is_empty() {
                                    job.tx_ids = stashed_tx_ids;
                                }
                                job.flat_block = Some(flat);
                            }
                            match job.flat_block.as_ref() {
                                Some(flat) => SpendSession::append_flat(
                                    Arc::clone(&job.db),
                                    flat,
                                    job.tx_ids.as_slice(),
                                    job.height as i32,
                                ),
                                None => SpendSession::append(
                                    Arc::clone(&job.db),
                                    job.block_arc.as_ref(),
                                    job.tx_ids.as_slice(),
                                    job.height as i32,
                                ),
                            }
                        }
                    };
                    match append_res {
                        Ok(partial) => {
                            let engine_append_ms = t_append.elapsed().as_millis() as u64;
                            if vjob_tx
                                .send(EngineValidateJob {
                                    height: job.height,
                                    block_arc: job.block_arc,
                                    witnesses_storage: job.witnesses_storage,
                                    bip30_index: job.bip30_index,
                                    recent_headers: job.recent_headers,
                                    tx_ids: job.tx_ids,
                                    best_header_chainwork: job.best_header_chainwork,
                                    cached_network_time: job.cached_network_time,
                                    partial_session: partial,
                                    engine_append_ms,
                                    ibd_block_outputs: job.ibd_block_outputs,
                                    flat_block: job.flat_block,
                                })
                                .is_err()
                            {
                                break 'recv;
                            }
                        }
                        Err(e) => {
                            let _ = vres_tx.send(ValidateResult {
                                height: job.height,
                                result: Err(e.context(format!(
                                    "IBD engine SpendSession::append failed at height {}",
                                    job.height
                                ))),
                                undo_log: blvm_consensus::reorganization::BlockUndoLog::new(),
                                bip30_post: job.bip30_index,
                                elapsed: Duration::ZERO,
                                view_build_ms: 0,
                                engine_append_ms: t_append.elapsed().as_millis() as u64,
                                engine_complete_ms: 0,
                            });
                            break 'recv;
                        }
                    }
                }
            }
            if queue.pending_len() > 0 {
                warn!(
                    "IBD engine append: exiting with {} job(s) pending (next_h={})",
                    queue.pending_len(),
                    queue.next_height()
                );
            }
        })
        .expect("spawn IBD engine append thread");
    info!("IBD: async engine append thread enabled");

    let (front_tx, prep_handles) = if prep_threads > 0 {
        let (prep_tx, prep_rx) = crossbeam_channel::unbounded::<EngineAppendJob>();
        let mut handles = Vec::with_capacity(prep_threads);
        for i in 0..prep_threads {
            let rx = prep_rx.clone();
            let out = append_tx.clone();
            handles.push(
                std::thread::Builder::new()
                    .name(format!("ibd-engine-prep-{i}"))
                    .spawn(move || {
                        while let Ok(mut job) = rx.recv() {
                            let t_prep = Instant::now();
                            if let Some((flat, stashed_tx_ids)) =
                                crate::node::parallel_ibd::flat_block_stage::take_flat_block(
                                    job.height,
                                    job.block_arc.header.merkle_root,
                                    job.block_arc.transactions.len(),
                                )
                            {
                                if job.tx_ids.is_empty() {
                                    job.tx_ids = stashed_tx_ids;
                                }
                                job.flat_block = Some(flat);
                            }
                            if job.prep_deferred {
                                job.ibd_block_outputs = engine_prep_deferred(
                                    job.block_arc.as_ref(),
                                    job.height,
                                    blvm_consensus::block::get_assume_valid_height(),
                                    &mut job.tx_ids,
                                );
                            }
                            if job.tx_ids.len() == job.block_arc.transactions.len() {
                                job.prepared_append = Some(match job.flat_block.as_ref() {
                                    Some(flat) => {
                                        crate::storage::ibd_engine::database::UtxoDatabase::prepare_append_flat(
                                            flat,
                                            job.tx_ids.as_slice(),
                                            job.height as i32,
                                        )
                                    }
                                    None => {
                                        crate::storage::ibd_engine::database::UtxoDatabase::prepare_append(
                                            job.block_arc.as_ref(),
                                            job.tx_ids.as_slice(),
                                            job.height as i32,
                                        )
                                    }
                                });
                            }
                            crate::node::parallel_ibd::ms_breakdown::note_engine_prep_us(
                                t_prep.elapsed().as_micros() as u64,
                            );
                            if out.send(job).is_err() {
                                break;
                            }
                        }
                    })
                    .expect("spawn IBD engine prep thread"),
            );
        }
        drop(append_tx);
        info!("IBD: engine prep pool enabled: {} thread(s)", prep_threads);
        (prep_tx, handles)
    } else {
        (append_tx, Vec::new())
    };

    EngineAppendPipeline {
        tx: Some(front_tx),
        prep_deferred: prep_threads > 0,
        prep_handles,
        handle: Some(join),
    }
}

impl ValidationWorkers {
    fn spawn(state: &ValidationLoopState) -> Self {
        let commit_seal_worker = state.utxo_engine.as_ref().and_then(|db| {
            CommitSealWorker::spawn(Arc::clone(db), Arc::clone(&state.storage), state.start_height)
        });
        let retire_dispatcher = spawn_retire_dispatcher(state);
        let last_retired = Arc::clone(retire_dispatcher.global_last_retired());

        let (n_validate_workers, n_pipeline_depth) =
            compute_worker_and_depth_counts(state.system_total_ram_mb);
        info!(
            "IBD: n_validate_workers={} pipeline_depth={} engine_mode={}",
            n_validate_workers,
            n_pipeline_depth,
            state.utxo_engine.is_some()
        );

        let (valjob_tx, valjob_rx) = crossbeam_channel::unbounded::<ValidateJob>();
        let (valres_tx, valres_rx) = crossbeam_channel::unbounded::<ValidateResult>();
        let (muhash_tx, muhash_rx) =
            crossbeam_channel::unbounded::<super::muhash_fold::MuHashSub>();

        let engine_append = spawn_engine_append_pipeline(
            state.utxo_engine.is_some() && async_engine_append_enabled(),
            state.start_height,
            n_pipeline_depth,
            &valjob_tx,
            &valres_tx,
        );

        let (muhash_job_tx, muhash_workers) = if state.muhash_fold_active {
            let cpus = std::thread::available_parallelism()
                .map(|n| n.get())
                .unwrap_or(4);
            let n_muhash_workers = (cpus / 4).clamp(2, 6);
            let (job_tx, job_rx) = crossbeam_channel::bounded::<EngineMuHashJob>(64);
            let mut handles = Vec::with_capacity(n_muhash_workers);
            for i in 0..n_muhash_workers {
                let rx = job_rx.clone();
                let sub_tx = muhash_tx.clone();
                handles.push(
                    std::thread::Builder::new()
                        .name(format!("ibd-muhash-{i}"))
                        .spawn(move || run_engine_muhash_worker(rx, sub_tx))
                        .expect("spawn IBD muhash worker"),
                );
            }
            drop(job_rx);
            info!(
                "IBD: off-worker MuHash pool enabled (workers={}, queue_cap=64)",
                n_muhash_workers
            );
            (Some(job_tx), handles)
        } else {
            (None, Vec::new())
        };

        let mut validate_workers = Vec::with_capacity(n_validate_workers);
        for i in 0..n_validate_workers {
            let rx = valjob_rx.clone();
            let tx = valres_tx.clone();
            let mh = muhash_job_tx.clone();
            let pi = Arc::clone(&state.parallel_ibd);
            let bs = Arc::clone(&state.blockstore);
            let pr = Arc::clone(&state.protocol);
            let lr = Arc::clone(&last_retired);
            validate_workers.push(
                std::thread::Builder::new()
                    .name(format!("ibd-validate-{i}"))
                    .spawn(move || run_validation_worker_shared(rx, tx, mh, pi, bs, pr, lr))
                    .expect("spawn IBD validate worker"),
            );
        }
        drop(valjob_rx);
        drop(valres_tx);
        drop(muhash_job_tx);
        drop(muhash_tx);

        let _watchdog_guard = spawn_validation_watchdog(state);

        Self {
            commit_seal_worker,
            retire_dispatcher,
            n_pipeline_depth,
            valjob_tx: Some(valjob_tx),
            valres_rx,
            muhash_rx,
            engine_append,
            muhash_workers,
            validate_workers,
            _watchdog_guard,
        }
    }
}
