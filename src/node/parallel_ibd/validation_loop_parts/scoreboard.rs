use anyhow::Context;

/// Work item for the dedicated `ibd-commit-seal` background thread (P1).
struct CommitSealJob {
    height: u64,
    tip_hash: [u8; 32],
    undo_log: blvm_consensus::reorganization::BlockUndoLog,
    persist_tip: bool,
    /// Fold state at `height`, stored on the commit so a restart resumes the fold with the coins.
    muhash: Option<Vec<u8>>,
}

/// Fold through exactly `height` and return its running state. `None` when the fold is off,
/// or already past `height` (an earlier job asked for a higher one).
fn seal_muhash_snapshot(
    fold_active: bool,
    folder: &mut super::muhash_fold::InOrderMuHashFolder,
    rx: &crossbeam_channel::Receiver<super::muhash_fold::MuHashSub>,
    acc: &Arc<Mutex<blvm_muhash::MuHash3072>>,
    height: u64,
) -> Option<Vec<u8>> {
    if !fold_active {
        return None;
    }
    if let Err(e) = muhash_fold_through(folder, rx, acc, height) {
        warn!("IBD commit seal at h={height}: no MuHash stored: {e:#}");
        return None;
    }
    (folder.folded_through() == height).then(|| acc.lock().serialize_running_state().to_vec())
}

/// Tracks ordered durability tickets for async block/undo flush batches so
/// `CommitSealWorker` never seals height `H` while an earlier batch (`<= H`)
/// has not finished appending and fdatasyncing its flat-file bytes and
/// committing its DB locators.
#[derive(Default)]
struct CommitSealDurabilityBarrier {
    next_seq: u64,
    contiguous_done: u64,
    completed: std::collections::BTreeMap<u64, CommitSealJob>,
}

impl CommitSealDurabilityBarrier {
    fn reserve(&mut self) -> u64 {
        self.next_seq += 1;
        self.next_seq
    }

    /// Record completion of ticket `seq`. Returns the highest contiguous
    /// `CommitSealJob` whose predecessors `1..=seq` are all durable, if the
    /// contiguous frontier advanced.
    fn complete(&mut self, seq: u64, job: CommitSealJob) -> Option<CommitSealJob> {
        self.completed.insert(seq, job);
        let mut ready = None;
        while let Some(next_job) = self.completed.remove(&(self.contiguous_done + 1)) {
            self.contiguous_done += 1;
            ready = Some(next_job);
        }
        ready
    }
}

/// Dedicated background commit-slot sealer (`ibd-commit-seal`).
///
/// Replaces per-block synchronous `storage.flush()` + `db.seal_commit()` on the
/// serial validation orchestrator with periodic seals every `N` blocks
/// (`BLVM_IBD_COMMIT_INTERVAL_BLOCKS`, default 2,000) or `T` seconds
/// (`BLVM_IBD_COMMIT_INTERVAL_SECS`, default 30), plus one final blocking seal
/// after block bodies are drained on clean exit.
struct CommitSealWorker {
    tx: Option<std::sync::mpsc::SyncSender<CommitSealJob>>,
    handle: Option<std::thread::JoinHandle<()>>,
    interval_blocks: u64,
    interval_secs: u64,
    last_sealed_height: std::sync::Arc<std::sync::atomic::AtomicU64>,
    last_sealed_at: std::sync::Arc<parking_lot::Mutex<std::time::Instant>>,
    last_flushed_candidate: std::sync::Arc<parking_lot::Mutex<Option<CommitSealJob>>>,
    barrier: std::sync::Arc<parking_lot::Mutex<CommitSealDurabilityBarrier>>,
}

/// Shared handle passed into async block-flush threads to notify `CommitSealWorker`
/// as soon as a block batch (and every earlier batch) is durable in storage.
#[derive(Clone)]
struct CommitSealFlushHook {
    tx: std::sync::mpsc::SyncSender<CommitSealJob>,
    interval_blocks: u64,
    interval_secs: u64,
    last_sealed_height: std::sync::Arc<std::sync::atomic::AtomicU64>,
    last_sealed_at: std::sync::Arc<parking_lot::Mutex<std::time::Instant>>,
    last_flushed_candidate: std::sync::Arc<parking_lot::Mutex<Option<CommitSealJob>>>,
    barrier: std::sync::Arc<parking_lot::Mutex<CommitSealDurabilityBarrier>>,
    seq: u64,
}

impl CommitSealFlushHook {
    fn is_due(&self, height: u64) -> bool {
        let last_h = self
            .last_sealed_height
            .load(std::sync::atomic::Ordering::Acquire);
        height.saturating_sub(last_h) >= self.interval_blocks
            || self.last_sealed_at.lock().elapsed()
                >= std::time::Duration::from_secs(self.interval_secs)
    }

    fn on_body_durable(self, job: CommitSealJob) {
        let Some(ready_job) = self.barrier.lock().complete(self.seq, job) else {
            return;
        };
        let due = self.is_due(ready_job.height);
        if due {
            let h = ready_job.height;
            if let Err(std::sync::mpsc::TrySendError::Full(returned)) = self.tx.try_send(ready_job)
            {
                *self.last_flushed_candidate.lock() = Some(returned);
            } else {
                let mut guard = self.last_flushed_candidate.lock();
                if guard.as_ref().is_some_and(|c| c.height <= h) {
                    *guard = None;
                }
            }
        } else {
            let mut guard = self.last_flushed_candidate.lock();
            if guard.as_ref().is_none_or(|c| ready_job.height > c.height) {
                *guard = Some(ready_job);
            }
        }
    }
}

impl CommitSealWorker {
    fn spawn(
        db: std::sync::Arc<crate::storage::ibd_engine::UtxoDatabase>,
        storage: std::sync::Arc<crate::storage::Storage>,
        start_height: u64,
    ) -> Option<Self> {
        if !db.commit_mode() {
            return None;
        }
        let interval_blocks: u64 = std::env::var("BLVM_IBD_COMMIT_INTERVAL_BLOCKS")
            .ok()
            .and_then(|s| s.trim().parse().ok())
            .filter(|&n| n >= 1)
            .unwrap_or(2_000);
        let interval_secs: u64 = std::env::var("BLVM_IBD_COMMIT_INTERVAL_SECS")
            .ok()
            .and_then(|s| s.trim().parse().ok())
            .filter(|&n| n >= 1)
            .unwrap_or(30);
        Self::spawn_with_intervals(db, storage, start_height, interval_blocks, interval_secs)
    }

    fn spawn_with_intervals(
        db: std::sync::Arc<crate::storage::ibd_engine::UtxoDatabase>,
        storage: std::sync::Arc<crate::storage::Storage>,
        start_height: u64,
        interval_blocks: u64,
        interval_secs: u64,
    ) -> Option<Self> {
        if !db.commit_mode() {
            return None;
        }
        let last_sealed_height = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(
            start_height.saturating_sub(1),
        ));
        let last_sealed_at =
            std::sync::Arc::new(parking_lot::Mutex::new(std::time::Instant::now()));
        let last_flushed_candidate = std::sync::Arc::new(parking_lot::Mutex::new(None));
        let barrier = std::sync::Arc::new(parking_lot::Mutex::new(
            CommitSealDurabilityBarrier::default(),
        ));
        let (tx, rx) = std::sync::mpsc::sync_channel::<CommitSealJob>(2);
        let sealed_h_bg = std::sync::Arc::clone(&last_sealed_height);
        let sealed_at_bg = std::sync::Arc::clone(&last_sealed_at);
        let handle = std::thread::Builder::new()
            .name("ibd-commit-seal".to_string())
            .spawn(move || {
                while let Ok(job) = rx.recv() {
                    if job.height <= sealed_h_bg.load(std::sync::atomic::Ordering::Acquire) {
                        continue;
                    }
                    let t0 = std::time::Instant::now();
                    // Download resumes here, so filters below this height must be stored first.
                    crate::storage::basic_filter_index::wait_for_ibd_filters(&storage, job.height);
                    if let Err(e) = storage.flush() {
                        tracing::warn!(
                            "IBD engine: body flush before commit at h={} failed: {e:#}",
                            job.height
                        );
                        continue;
                    }
                    let payload = bincode::serialize(&job.undo_log).unwrap_or_default();
                    if let Some(bytes) = job.muhash.as_deref() {
                        db.note_seal_muhash(bytes);
                    }
                    if let Err(e) = db.seal_commit(job.height as i32, job.tip_hash, &payload) {
                        tracing::warn!(
                            "IBD engine: commit seal failed at h={} (previous slot kept): {e:#}",
                            job.height
                        );
                        continue;
                    }
                    sealed_h_bg.store(job.height, std::sync::atomic::Ordering::Release);
                    *sealed_at_bg.lock() = std::time::Instant::now();
                    if job.persist_tip
                        && let Err(e) = storage
                            .chain()
                            .persist_engine_validation_tip(job.height)
                    {
                        tracing::warn!(
                            "IBD engine: failed to persist validation tip at h={}: {e:#}",
                            job.height
                        );
                    }
                    tracing::info!(
                        "[IBD_COMMIT_SEAL] height={} elapsed_ms={} wal_live_mb={:.1} deferred_segs={}",
                        job.height,
                        t0.elapsed().as_millis(),
                        db.commit_wal_live_bytes() as f64 / (1024.0 * 1024.0),
                        db.disk_deferred_unlink_len(),
                    );
                }
            })
            .ok()?;
        tracing::info!(
            "[IBD_COMMIT_SEAL] background sealer active (interval_blocks={interval_blocks}, interval_secs={interval_secs})"
        );
        Some(Self {
            tx: Some(tx),
            handle: Some(handle),
            interval_blocks,
            interval_secs,
            last_sealed_height,
            last_sealed_at,
            last_flushed_candidate,
            barrier,
        })
    }

    fn flush_hook(&self) -> Option<CommitSealFlushHook> {
        self.tx.as_ref().map(|tx| {
            let seq = self.barrier.lock().reserve();
            CommitSealFlushHook {
                tx: tx.clone(),
                interval_blocks: self.interval_blocks,
                interval_secs: self.interval_secs,
                last_sealed_height: std::sync::Arc::clone(&self.last_sealed_height),
                last_sealed_at: std::sync::Arc::clone(&self.last_sealed_at),
                last_flushed_candidate: std::sync::Arc::clone(&self.last_flushed_candidate),
                barrier: std::sync::Arc::clone(&self.barrier),
                seq,
            }
        })
    }

    fn is_due(&self, height: u64) -> bool {
        let last_h = self
            .last_sealed_height
            .load(std::sync::atomic::Ordering::Acquire);
        height.saturating_sub(last_h) >= self.interval_blocks
            || self.last_sealed_at.lock().elapsed()
                >= std::time::Duration::from_secs(self.interval_secs)
    }

    fn record_already_durable(&self, job: CommitSealJob) {
        if let Some(hook) = self.flush_hook() {
            hook.on_body_durable(job);
        }
    }

    fn finish_and_seal(&mut self, final_job: Option<CommitSealJob>) {
        let chosen = match (final_job, self.last_flushed_candidate.lock().take()) {
            (Some(a), Some(b)) => Some(if a.height >= b.height { a } else { b }),
            (a, b) => a.or(b),
        };
        if let (Some(tx), Some(job)) = (self.tx.as_ref(), chosen)
            && job.height
                > self
                    .last_sealed_height
                    .load(std::sync::atomic::Ordering::Acquire)
        {
            let _ = tx.send(job);
        }
        drop(self.tx.take());
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

impl Drop for CommitSealWorker {
    fn drop(&mut self) {
        drop(self.tx.take());
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

/// Soft run-count threshold (1.25× fan-in=8) above which proportional compaction
/// slowdown engages instead of cliff-halting dispatch (P2).
pub(crate) const COMPACTER_SOFT_RUNS: usize = 10;
/// Hard safety-ceiling run count under calm/Elevated RAM pressure (4× fan-in).
pub(crate) const COMPACTER_HARD_RUNS_CALM: usize = 32;
/// Hard safety-ceiling run count under Critical RAM pressure.
pub(crate) const COMPACTER_HARD_RUNS_CRITICAL: usize = 20;
/// Hard safety-ceiling run count under Emergency RAM pressure.
pub(crate) const COMPACTER_HARD_RUNS_EMERGENCY: usize = 16;

/// Proportional compaction backpressure decision (P2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct CompacterThrottlePlan {
    /// Scaled validation pipeline depth (`1..=base_depth`).
    pub effective_pipeline_depth: usize,
    /// Per-tick proportional pacing delay in milliseconds (`0` when healthy).
    pub pace_delay_ms: u64,
    /// True only when backlog breaches the pressure-aware safety ceiling.
    pub hard_pause: bool,
    /// Resume target when `hard_pause` is active.
    pub hard_resume_runs: usize,
}

/// Compute proportional compaction backpressure from age-2 / spill-tier run counts
/// and live `MemoryGuard` pressure (P2).
///
/// Replaces the legacy binary 16-run pause cliff with:
/// - `backlog <= 10`: full pipeline depth, 0ms pacing.
/// - `10 < backlog <= hard_ceiling`: linear pipeline-depth taper down to 25% (min 2)
///   plus 1–25ms proportional pacing so validation stays warm while compacters drain.
/// - `backlog > hard_ceiling`: bounded safety pause backstop (32 calm, 20 Critical,
///   16 Emergency) so RSS never runs away on slow disks.
pub(crate) fn compacter_throttle_plan(
    a2_runs: usize,
    spill_runs: usize,
    pressure: super::memory::PressureLevel,
    base_depth: usize,
) -> CompacterThrottlePlan {
    use super::memory::PressureLevel;
    let base_depth = base_depth.max(1);
    let (hard_ceiling, hard_resume) = match pressure {
        PressureLevel::None | PressureLevel::Elevated => (COMPACTER_HARD_RUNS_CALM, 24),
        PressureLevel::Critical => (COMPACTER_HARD_RUNS_CRITICAL, 12),
        PressureLevel::Emergency => (COMPACTER_HARD_RUNS_EMERGENCY, 8),
    };
    let backlog = a2_runs.max(spill_runs);
    if backlog <= COMPACTER_SOFT_RUNS {
        return CompacterThrottlePlan {
            effective_pipeline_depth: base_depth,
            pace_delay_ms: 0,
            hard_pause: false,
            hard_resume_runs: hard_resume,
        };
    }
    let min_depth = (base_depth / 4).max(2).min(base_depth);
    if backlog > hard_ceiling {
        return CompacterThrottlePlan {
            effective_pipeline_depth: min_depth,
            pace_delay_ms: 0,
            hard_pause: true,
            hard_resume_runs: hard_resume,
        };
    }
    let span = hard_ceiling.saturating_sub(COMPACTER_SOFT_RUNS).max(1);
    let excess = backlog.saturating_sub(COMPACTER_SOFT_RUNS);
    let depth_drop = (base_depth.saturating_sub(min_depth) * excess) / span;
    let effective_pipeline_depth = base_depth.saturating_sub(depth_drop).max(min_depth);
    let pace_delay_ms = (1 + (24 * excess as u64) / span as u64).min(25);
    CompacterThrottlePlan {
        effective_pipeline_depth,
        pace_delay_ms,
        hard_pause: false,
        hard_resume_runs: hard_resume,
    }
}

/// Heights where a duplicate coinbase must update the index before the next block is dispatched.
pub(crate) fn duplicate_coinbase_serial_height(height: u64) -> bool {
    height == 91842 || height == 91880
}

/// Recover BIP34 activation match + BIP30 skip state when resuming IBD past the
/// known height-in-coinbase block (227,931 mainnet / 21,111 testnet).
///
/// A process that resumes above the BIP34 activation block never connects that
/// block itself, so without consulting the stored height index `bip34_hash_matches`
/// would stay `false` for the entire resumed run and keep `bip30_index` alive and
/// growing past 227,931.
///
/// Marks `bip30_index_dropped = true` only while `start_height` is inside the
/// skippable window `(bip34_height, BIP34_IMPLIES_BIP30_LIMIT)`; at or above
/// `BIP34_IMPLIES_BIP30_LIMIT`, BIP30 lookup is mandatory again.
pub(crate) fn resume_bip34_state<F>(
    network: blvm_protocol::types::Network,
    start_height: u64,
    mut hash_at_height: F,
) -> (bool, bool)
where
    F: FnMut(u64) -> Option<blvm_protocol::Hash>,
{
    let activation = match network {
        blvm_protocol::types::Network::Mainnet => {
            blvm_protocol::constants::BIP34_ACTIVATION_MAINNET
        }
        blvm_protocol::types::Network::Testnet => {
            blvm_protocol::constants::BIP34_ACTIVATION_TESTNET
        }
        _ => return (false, false),
    };
    if start_height <= activation {
        return (false, false);
    }
    let Some(hash) = hash_at_height(activation) else {
        return (false, false);
    };
    if !blvm_protocol::bip_validation::is_known_bip34_block(network, activation, &hash) {
        return (false, false);
    }
    let dropped =
        blvm_protocol::bip_validation::bip30_lookup_skippable(network, start_height, true);
    (true, dropped)
}

/// In-order BIP30 duplicate-txid check and index update on the validation orchestrator.
///
/// Cloning the full `Bip30Index` (`FxHashMap<Hash, usize>`) on every dispatched block
/// copied hundreds of MB per in-flight block (`O(pipeline_depth × |UTXO|)` RAM) and lost
/// intermediate updates whenever `pipeline_depth > 1`. Workers instead pass an empty
/// scratch index to skip `connect_block_ibd`'s O(n) `utxo_set.iter()` fallback, while the
/// orchestrator verifies and mutates the single canonical `bip30_index` in strict ascending
/// height order at drain time before committing or retiring the block.
pub(crate) fn verify_and_update_bip30_index(
    bip30_index: &mut Bip30Index,
    network: blvm_protocol::types::Network,
    height: u64,
    block: &Block,
    delta: Option<&UtxoDelta>,
    skip_bip30: bool,
) -> Result<()> {
    if skip_bip30 {
        return Ok(());
    }
    let activation = blvm_consensus::activation::ForkActivationTable::from_network(network);
    let empty_utxo = UtxoSet::default();
    verify_and_update_bip30_index_with_table(
        bip30_index,
        &activation,
        &empty_utxo,
        height,
        block,
        None,
        delta,
        skip_bip30,
    )
}

/// Same as [`verify_and_update_bip30_index`], reusing a prebuilt `ForkActivationTable`,
/// shared empty `UtxoSet`, and precomputed block header hash (Row 9: avoids rebuilding the
/// activation table, allocating an empty map, and re-hashing the header on every pre-BIP34
/// block).
#[allow(clippy::too_many_arguments)]
pub(crate) fn verify_and_update_bip30_index_with_table(
    bip30_index: &mut Bip30Index,
    activation: &blvm_consensus::activation::ForkActivationTable,
    empty_utxo: &UtxoSet,
    height: u64,
    block: &Block,
    header_hash: Option<&Hash>,
    delta: Option<&UtxoDelta>,
    skip_bip30: bool,
) -> Result<()> {
    if skip_bip30 {
        return Ok(());
    }
    let bip30_ok = blvm_protocol::bip_validation::check_bip30(
        block,
        empty_utxo,
        Some(bip30_index),
        height,
        activation,
        None,
        false,
    )
    .map_err(|e| anyhow::anyhow!("BIP30 check error at height {height}: {e}"))?;
    if !bip30_ok {
        return Err(anyhow::Error::new(
            crate::node::parallel_ibd::ConsensusBlockInvalid {
                height,
                reason: "BIP30: duplicate transaction id".to_string(),
            },
        ));
    }
    if !blvm_consensus::activation::IsForkActive::is_fork_active(
        activation,
        blvm_protocol::types::ForkId::Bip30,
        height,
    ) || height == 0
    {
        return Ok(());
    }
    // Historical mainnet duplicates (91842, 91880) overwrite the prior coinbase's outputs.
    if let Some(coinbase) = block.transactions.first() {
        let is_repeat = match header_hash {
            Some(h) => blvm_protocol::bip_validation::is_bip30_repeat_block(height, h),
            None => blvm_protocol::bip_validation::is_bip30_repeat_block(
                height,
                &blvm_protocol::block::block_header_hash(&block.header),
            ),
        };
        if is_repeat {
            let cb_txid = blvm_protocol::block::calculate_tx_id(coinbase);
            bip30_index.remove(&cb_txid);
        }
    }
    if let Some(d) = delta {
        for del_key in &d.deletions {
            let outpoint = blvm_protocol::utxo_overlay::utxo_deletion_key_to_outpoint(del_key);
            if let std::collections::hash_map::Entry::Occupied(mut o) =
                bip30_index.entry(outpoint.hash)
            {
                *o.get_mut() = o.get().saturating_sub(1);
                if *o.get() == 0 {
                    o.remove();
                }
            }
        }
        for (outpoint, _arc) in d.additions.iter() {
            *bip30_index.entry(outpoint.hash).or_insert(0) += 1;
        }
    } else {
        for tx in &block.transactions {
            if !blvm_protocol::transaction::is_coinbase(tx) {
                for input in &tx.inputs {
                    if let std::collections::hash_map::Entry::Occupied(mut o) =
                        bip30_index.entry(input.prevout.hash)
                    {
                        *o.get_mut() = o.get().saturating_sub(1);
                        if *o.get() == 0 {
                            o.remove();
                        }
                    }
                }
            }
            if !tx.outputs.is_empty() {
                let txid = blvm_protocol::block::calculate_tx_id(tx);
                *bip30_index.entry(txid).or_insert(0) += tx.outputs.len();
            }
        }
    }
    Ok(())
}

/// Zero-copy `FlatBlock` variant of [`verify_and_update_bip30_index_with_table`].
#[allow(clippy::too_many_arguments)]
pub(crate) fn verify_and_update_bip30_index_flat_with_table(
    bip30_index: &mut Bip30Index,
    activation: &blvm_consensus::activation::ForkActivationTable,
    height: u64,
    flat: &blvm_primitives::FlatBlock,
    header_hash: Option<&Hash>,
    delta: Option<&UtxoDelta>,
    skip_bip30: bool,
) -> Result<()> {
    if skip_bip30 {
        return Ok(());
    }
    if !blvm_consensus::activation::IsForkActive::is_fork_active(
        activation,
        blvm_protocol::types::ForkId::Bip30,
        height,
    ) {
        return Ok(());
    }
    let tx_ids = flat.compute_tx_ids();
    let computed_hash;
    let hash_ref = match header_hash {
        Some(h) => h,
        None => {
            computed_hash = crate::node::parallel_ibd::types::flat_block_hash(flat);
            &computed_hash
        }
    };
    let is_repeat = blvm_protocol::bip_validation::is_bip30_repeat_block(height, hash_ref);
    if !is_repeat {
        for txid in &tx_ids {
            if bip30_index.get(txid).is_some_and(|&c| c > 0) {
                return Err(anyhow::Error::new(
                    crate::node::parallel_ibd::ConsensusBlockInvalid {
                        height,
                        reason: "BIP30: duplicate transaction id".to_string(),
                    },
                ));
            }
        }
    }
    if height == 0 {
        return Ok(());
    }
    if is_repeat && let Some(cb_txid) = tx_ids.first() {
        bip30_index.remove(cb_txid);
    }
    if let Some(d) = delta {
        for del_key in &d.deletions {
            let outpoint = blvm_protocol::utxo_overlay::utxo_deletion_key_to_outpoint(del_key);
            if let std::collections::hash_map::Entry::Occupied(mut o) =
                bip30_index.entry(outpoint.hash)
            {
                *o.get_mut() = o.get().saturating_sub(1);
                if *o.get() == 0 {
                    o.remove();
                }
            }
        }
        for (outpoint, _arc) in d.additions.iter() {
            *bip30_index.entry(outpoint.hash).or_insert(0) += 1;
        }
    } else {
        for (idx, tx) in flat.txs().enumerate() {
            if idx > 0 {
                for input in tx.inputs() {
                    let prev = input.prevout();
                    if let std::collections::hash_map::Entry::Occupied(mut o) =
                        bip30_index.entry(prev.hash)
                    {
                        *o.get_mut() = o.get().saturating_sub(1);
                        if *o.get() == 0 {
                            o.remove();
                        }
                    }
                }
            }
            let out_count = tx.output_count();
            if out_count > 0 {
                *bip30_index.entry(tx_ids[idx]).or_insert(0) += out_count;
            }
        }
    }
    Ok(())
}

/// Run the IBD validation loop. Called from std::thread::spawn.
/// Skip-path undo rows queued per background LMDB batch.
/// Must be well below the 1000-block `should_advance_tip_on_skip_path` cadence so
/// `ibd-skip-undo` flushes continuously in the background instead of stalling
/// `skip_undo_flusher.sync` on all 1000 blocks at every `% 1000` boundary.
const SKIP_UNDO_BATCH: usize = 128;

pub fn run_validation_loop(params: ValidationParams) -> Result<()> {
    let mut state = ValidationLoopState::new(params)?;
    let mut workers = ValidationWorkers::spawn(&state);

    loop {
        if wait_export_isolation(state.next_validation_height) {
            continue;
        }
        let shutdown_now =
            check_shutdown_requested(state.next_validation_height, state.in_flight.len());
        run_rss_hard_gate(&mut state, shutdown_now);
        run_compacter_backpressure(&mut state, workers.n_pipeline_depth, shutdown_now);

        let (pipeline_depth_live, staged_dispatch_cap) =
            compute_live_pipeline_caps(&state, workers.n_pipeline_depth);
        dispatch_pipeline_batch(
            &mut state,
            &mut workers,
            pipeline_depth_live,
            staged_dispatch_cap,
            shutdown_now,
        )?;

        match check_empty_pipeline_termination(&mut state, &mut workers)? {
            EmptyPipelineAction::Break => break,
            EmptyPipelineAction::SleepAndContinue => continue,
            EmptyPipelineAction::Proceed => {}
        }

        let collected = match collect_next_in_order(
            &mut state,
            &mut workers,
            pipeline_depth_live,
            staged_dispatch_cap,
            shutdown_now,
        )? {
            CollectAction::ContinueDispatch => continue,
            CollectAction::Ready(c) => c,
        };

        let drained_height = drain_and_retire_collected(&mut state, &mut workers, collected)?;
        run_periodic_housekeeping(&mut state, drained_height);
    }

    shutdown_validation_loop(&mut state, &mut workers)
}

#[cfg(test)]
mod duplicate_coinbase_depth_tests {
    use super::duplicate_coinbase_serial_height;

    #[test]
    fn only_the_two_duplicate_heights_are_serial() {
        assert!(!duplicate_coinbase_serial_height(91709));
        assert!(!duplicate_coinbase_serial_height(91710));
        assert!(duplicate_coinbase_serial_height(91842));
        assert!(!duplicate_coinbase_serial_height(91855));
        assert!(!duplicate_coinbase_serial_height(91856));
        assert!(duplicate_coinbase_serial_height(91880));
    }

    #[test]
    fn one_smaps_pass_matches_the_three_figures() {
        let text = "\
7f0000000000-7f0000100000 rw-p 00000000 00:00 0 [anon:mimalloc]
Rss:              204800 kB
VmFlags: rd wr mr mw me ac sd
7f0000100000-7f0000200000 rw-p 00000000 00:00 0
Rss:               4096 kB
";
        let report = super::parse_smaps_report(text);
        assert_eq!(report.mi_region_count, 1);
        assert_eq!(report.mi_virtual_mb, 1);
        assert_eq!(report.mi_rss_mb, 200);
        assert!(report.top_anon.contains("[anon:mimalloc]"));
    }

    #[test]
    fn proc_status_report_parses_rss_anon_file_swap_and_threads() {
        let text = "\
Name:\tblvm
Threads:\t111
VmRSS:\t17373936 kB
RssAnon:\t17213796 kB
RssFile:\t   95548 kB
VmSwap:\t   10240 kB
";
        let report = super::parse_proc_status_report(text);
        assert_eq!(report.rss_total_mb, 17373936 / 1024);
        assert_eq!(report.anon_mb, 17213796 / 1024);
        assert_eq!(report.file_mb, 95548 / 1024);
        assert_eq!(report.vm_swap_mb, 10);
        assert_eq!(report.os_threads, 111);
    }
}

#[cfg(test)]
mod heap_profile_path_tests {
    #[test]
    fn the_heap_profile_is_one_file() {
        let path = super::jemalloc_heap_profile_path();
        assert_eq!(path, "/tmp/blvm_heap.jep");
        assert!(!path.contains('{'));
    }
}

#[cfg(test)]
mod bip30_in_order_tests {
    use super::{resume_bip34_state, verify_and_update_bip30_index};
    use blvm_protocol::bip_validation::{BIP34_IMPLIES_BIP30_LIMIT, Bip30Index};
    use blvm_protocol::block::{UtxoDelta, calculate_tx_id};
    use blvm_protocol::constants::{BIP34_ACTIVATION_MAINNET, BIP34_ACTIVATION_TESTNET};
    use blvm_protocol::types::{
        Block, BlockHeader, Hash, Network, OutPoint, Transaction, TransactionInput,
        TransactionOutput, UTXO,
    };
    use rustc_hash::{FxHashMap, FxHashSet};
    use std::sync::Arc;

    // Known BIP34 activation block hashes (digest byte order), matching Bitcoin Core.
    const BIP34_MAINNET_HASH: Hash = [
        0xb8, 0x08, 0x08, 0x9c, 0x75, 0x6a, 0xdd, 0x15, 0x91, 0xb1, 0xd1, 0x7b, 0xab, 0x44, 0xbb,
        0xa3, 0xfe, 0xd9, 0xe0, 0x2f, 0x94, 0x2a, 0xb4, 0x89, 0x4b, 0x02, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00,
    ];
    const BIP34_TESTNET_HASH: Hash = [
        0xf8, 0x8e, 0xcd, 0x99, 0x12, 0xd0, 0x0d, 0x3f, 0x5c, 0x2a, 0x8e, 0x0f, 0x50, 0x41, 0x7d,
        0x3e, 0x41, 0x5c, 0x75, 0xb3, 0xab, 0xe5, 0x84, 0x34, 0x6d, 0xa9, 0xb3, 0x23, 0x00, 0x00,
        0x00, 0x00,
    ];

    fn deletion_key(op: &OutPoint) -> [u8; 36] {
        let mut k = [0u8; 36];
        k[..32].copy_from_slice(&op.hash);
        k[32..36].copy_from_slice(&op.index.to_le_bytes());
        k
    }

    fn make_coinbase_block(nonce: u64, value: i64, extra_byte: u8) -> Block {
        let coinbase = Transaction {
            version: 1,
            inputs: vec![TransactionInput {
                prevout: OutPoint {
                    hash: [0u8; 32],
                    index: u32::MAX,
                },
                script_sig: vec![0x01, extra_byte],
                sequence: u32::MAX as u64,
            }]
            .into(),
            outputs: vec![TransactionOutput {
                value,
                script_pubkey: vec![0x51],
            }]
            .into(),
            lock_time: 0,
        };
        Block {
            header: BlockHeader {
                version: 1,
                prev_block_hash: [0u8; 32],
                merkle_root: [0u8; 32],
                timestamp: 1_300_000_000,
                bits: 0x1d00ffff,
                nonce,
            },
            transactions: vec![coinbase].into_boxed_slice(),
        }
    }

    #[test]
    fn resume_bip34_state_recovers_skip_window_and_fails_closed() {
        // Resuming past 227,931 on mainnet with matching stored hash enables skip + dropped.
        assert_eq!(
            resume_bip34_state(Network::Mainnet, 610_698, |h| {
                (h == BIP34_ACTIVATION_MAINNET).then_some(BIP34_MAINNET_HASH)
            }),
            (true, true)
        );
        // Exactly at 227,931: block is about to be connected by this process.
        assert_eq!(
            resume_bip34_state(Network::Mainnet, BIP34_ACTIVATION_MAINNET, |h| {
                (h == BIP34_ACTIVATION_MAINNET).then_some(BIP34_MAINNET_HASH)
            }),
            (false, false)
        );
        // Wrong hash at 227,931 must fail closed.
        assert_eq!(
            resume_bip34_state(Network::Mainnet, 610_698, |_| Some([0x11; 32])),
            (false, false)
        );
        // Missing stored hash at 227,931 must fail closed.
        assert_eq!(
            resume_bip34_state(Network::Mainnet, 610_698, |_| None),
            (false, false)
        );
        // At or above BIP34_IMPLIES_BIP30_LIMIT, BIP30 lookup is required again (not dropped).
        assert_eq!(
            resume_bip34_state(Network::Mainnet, BIP34_IMPLIES_BIP30_LIMIT, |h| {
                (h == BIP34_ACTIVATION_MAINNET).then_some(BIP34_MAINNET_HASH)
            }),
            (true, false)
        );
        // Testnet activation block match.
        assert_eq!(
            resume_bip34_state(Network::Testnet, BIP34_ACTIVATION_TESTNET + 1, |h| {
                (h == BIP34_ACTIVATION_TESTNET).then_some(BIP34_TESTNET_HASH)
            }),
            (true, true)
        );
        // Regtest never skips BIP30.
        assert_eq!(
            resume_bip34_state(Network::Regtest, 610_698, |_| Some(BIP34_MAINNET_HASH)),
            (false, false)
        );
    }

    #[test]
    fn verify_and_update_rejects_unspent_duplicate_and_allows_after_spend() {
        let mut idx = Bip30Index::default();
        let b1 = make_coinbase_block(1, 50_0000_0000, 0xaa);
        let txid1 = calculate_tx_id(&b1.transactions[0]);
        let op1 = OutPoint {
            hash: txid1,
            index: 0,
        };
        let mut adds = FxHashMap::default();
        adds.insert(
            op1,
            Arc::new(UTXO {
                value: 50_0000_0000,
                script_pubkey: vec![0x51].into(),
                height: 1,
                is_coinbase: true,
            }),
        );
        let delta1 = UtxoDelta {
            additions: adds,
            deletions: FxHashSet::default(),
        };

        verify_and_update_bip30_index(&mut idx, Network::Mainnet, 1, &b1, Some(&delta1), false)
            .expect("first block with txid1 must pass");
        assert_eq!(idx.get(&txid1), Some(&1));

        // Duplicate unspent coinbase txid in a later block must be rejected.
        let b2_dup = make_coinbase_block(2, 50_0000_0000, 0xaa);
        let err = verify_and_update_bip30_index(
            &mut idx,
            Network::Mainnet,
            2,
            &b2_dup,
            Some(&delta1),
            false,
        )
        .expect_err("duplicate unspent txid must fail BIP30");
        assert!(
            err.to_string().contains("BIP30"),
            "error should mention BIP30: {err}"
        );

        // Spending op1 removes txid1 from the index so recreating it later is permitted.
        let b2_spend = make_coinbase_block(3, 50_0000_0000, 0xbb);
        let txid2 = calculate_tx_id(&b2_spend.transactions[0]);
        let mut adds2 = FxHashMap::default();
        adds2.insert(
            OutPoint {
                hash: txid2,
                index: 0,
            },
            Arc::new(UTXO {
                value: 50_0000_0000,
                script_pubkey: vec![0x51].into(),
                height: 2,
                is_coinbase: true,
            }),
        );
        let mut dels2 = FxHashSet::default();
        dels2.insert(deletion_key(&op1));
        let delta2 = UtxoDelta {
            additions: adds2,
            deletions: dels2,
        };
        verify_and_update_bip30_index(
            &mut idx,
            Network::Mainnet,
            2,
            &b2_spend,
            Some(&delta2),
            false,
        )
        .expect("spend block must pass");
        assert!(!idx.contains_key(&txid1));
        assert_eq!(idx.get(&txid2), Some(&1));

        // Recreating txid1 now succeeds because its prior output was spent.
        verify_and_update_bip30_index(&mut idx, Network::Mainnet, 3, &b2_dup, Some(&delta1), false)
            .expect("spent txid may be recreated under BIP30");
        assert_eq!(idx.get(&txid1), Some(&1));

        // skip_bip30 bypasses lookup and leaves index untouched.
        verify_and_update_bip30_index(&mut idx, Network::Mainnet, 227_932, &b2_dup, None, true)
            .expect("skip_bip30=true must bypass check");
    }

    #[test]
    fn verify_and_update_bip30_index_with_table_matches_wrapper() {
        let activation =
            blvm_consensus::activation::ForkActivationTable::from_network(Network::Mainnet);
        let empty_utxo = blvm_protocol::UtxoSet::default();
        let mut idx_wrapper = Bip30Index::default();
        let mut idx_table = Bip30Index::default();

        let b1 = make_coinbase_block(1, 50_0000_0000, 0xaa);
        let txid1 = calculate_tx_id(&b1.transactions[0]);
        let b1_hash = blvm_protocol::block::block_header_hash(&b1.header);

        let mut adds1 = FxHashMap::default();
        let op1 = OutPoint {
            hash: txid1,
            index: 0,
        };
        adds1.insert(
            op1,
            Arc::new(UTXO {
                value: 50_0000_0000,
                script_pubkey: vec![0x51].into(),
                height: 1,
                is_coinbase: true,
            }),
        );
        let delta1 = UtxoDelta {
            additions: adds1,
            deletions: FxHashSet::default(),
        };

        verify_and_update_bip30_index(
            &mut idx_wrapper,
            Network::Mainnet,
            1,
            &b1,
            Some(&delta1),
            false,
        )
        .unwrap();
        super::verify_and_update_bip30_index_with_table(
            &mut idx_table,
            &activation,
            &empty_utxo,
            1,
            &b1,
            Some(&b1_hash),
            Some(&delta1),
            false,
        )
        .unwrap();
        assert_eq!(idx_wrapper, idx_table);

        // Duplicate unspent txid rejected identically.
        let b2_dup = make_coinbase_block(2, 50_0000_0000, 0xaa);
        let b2_hash = blvm_protocol::block::block_header_hash(&b2_dup.header);
        assert!(
            verify_and_update_bip30_index(
                &mut idx_wrapper,
                Network::Mainnet,
                2,
                &b2_dup,
                None,
                false,
            )
            .is_err()
        );
        assert!(
            super::verify_and_update_bip30_index_with_table(
                &mut idx_table,
                &activation,
                &empty_utxo,
                2,
                &b2_dup,
                Some(&b2_hash),
                None,
                false,
            )
            .is_err()
        );
        assert_eq!(idx_wrapper, idx_table);
    }

    #[cfg(all(feature = "heed3", feature = "production"))]
    #[test]
    fn commit_seal_worker_waits_for_earlier_batch_and_syncs_flat_files() {
        use crate::storage::Storage;
        use crate::storage::database::DatabaseBackend;
        use crate::storage::ibd_engine::UtxoDatabase;

        let dir = tempfile::TempDir::new().unwrap();
        let storage_dir = dir.path().join("storage");
        let engine_dir = dir.path().join("engine");
        let storage =
            Arc::new(Storage::with_backend(&storage_dir, DatabaseBackend::Heed3).unwrap());
        let db = Arc::new(UtxoDatabase::open_with_commit_mode(&engine_dir, 64, true).unwrap());

        // Append heights 10 and 20 into the commit-mode UTXO engine so `seal_commit` has
        // valid pending WAL entries to seal.
        for (h, tag) in [(10i32, 0x10u8), (20i32, 0x20u8)] {
            let blk = make_coinbase_block(h as u64, 50_0000_0000, tag);
            let txid = calculate_tx_id(&blk.transactions[0]);
            db.append(&blk, &[txid], h).unwrap();
        }

        // Seal interval = 1 block so every contiguous completion triggers a seal immediately.
        let mut worker = super::CommitSealWorker::spawn_with_intervals(
            Arc::clone(&db),
            Arc::clone(&storage),
            1,
            1,
            3600,
        )
        .expect("commit_mode enabled");

        // Reserve two flush batches in height order: seq 1 (h=10), seq 2 (h=20).
        let hook1 = worker.flush_hook().unwrap();
        let hook2 = worker.flush_hook().unwrap();

        let make_job = |h: u64| super::CommitSealJob {
            height: h,
            tip_hash: [h as u8; 32],
            undo_log: blvm_consensus::reorganization::BlockUndoLog::new(),
            persist_tip: false,
            muhash: None,
        };

        // Batch 2 completes BEFORE batch 1: CommitSealWorker MUST NOT seal h=20 yet.
        hook2.on_body_durable(make_job(20));
        std::thread::sleep(std::time::Duration::from_millis(80));
        assert_eq!(
            worker
                .last_sealed_height
                .load(std::sync::atomic::Ordering::Acquire),
            0,
            "seal must wait while earlier batch (seq 1 / h=10) is still in flight"
        );

        // Write an unsynced flat-file payload to prove CommitSealWorker's `storage.flush()`
        // fdatasyncs flat files before sealing the commit slot.
        let blocks = storage.blocks();
        let flat = blocks
            .flat_files_for_test()
            .expect("flat files attached");
        let payload = b"unsynced-body-before-seal";
        let loc = flat.append_block_blob(payload).unwrap();

        // Now batch 1 completes: contiguous frontier advances through seq 2 (h=20),
        // triggering `storage.flush()` (which syncs `blk`/`rev`) followed by `db.seal_commit(20)`.
        hook1.on_body_durable(make_job(10));
        worker.finish_and_seal(None);

        assert_eq!(
            worker
                .last_sealed_height
                .load(std::sync::atomic::Ordering::Acquire),
            20
        );
        // Simulate OS crash immediately after seal: the flat-file payload MUST survive
        // because CommitSealWorker flushed flat files before sealing.
        flat.simulate_os_crash_truncate_unsynced().unwrap();
        assert_eq!(flat.read_block_blob(&loc).unwrap().unwrap(), payload);
    }

    #[cfg(feature = "production")]
    #[test]
    fn commit_seal_worker_waits_for_queued_filters() {
        use crate::storage::ibd_engine::UtxoDatabase;
        use std::sync::atomic::Ordering;

        let dir = tempfile::TempDir::new().unwrap();
        let storage = Arc::new(crate::storage::Storage::new(dir.path().join("storage")).unwrap());
        let db =
            Arc::new(UtxoDatabase::open_with_commit_mode(&dir.path().join("engine"), 64, true).unwrap());
        let blk = make_coinbase_block(10, 5_000_000_000, 0x10);
        let txid = calculate_tx_id(&blk.transactions[0]);
        db.append(&blk, &[txid], 10).unwrap();

        let held = crate::storage::basic_filter_index::HeldIbdFilters::new(&storage, 10);
        let mut worker = super::CommitSealWorker::spawn_with_intervals(
            Arc::clone(&db),
            Arc::clone(&storage),
            1,
            1,
            3600,
        )
        .expect("commit_mode enabled");
        worker.record_already_durable(super::CommitSealJob {
            height: 10,
            tip_hash: [10; 32],
            undo_log: blvm_consensus::reorganization::BlockUndoLog::new(),
            persist_tip: false,
            muhash: None,
        });
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        while held.awaited() < 10 {
            assert!(std::time::Instant::now() < deadline, "seal never waited");
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert_eq!(worker.last_sealed_height.load(Ordering::Acquire), 0);
        drop(held);
        worker.finish_and_seal(None);
        assert_eq!(worker.last_sealed_height.load(Ordering::Acquire), 10);
    }
}
