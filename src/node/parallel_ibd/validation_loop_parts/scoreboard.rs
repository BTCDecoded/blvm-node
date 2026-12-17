use anyhow::Context;

/// Work item for the dedicated `ibd-commit-seal` background thread (P1).
struct CommitSealJob {
    height: u64,
    tip_hash: [u8; 32],
    undo_log: blvm_consensus::reorganization::BlockUndoLog,
    persist_tip: bool,
    /// Fold state at `height`, stored on the commit when the fold is caught up.
    muhash: Option<Vec<u8>>,
}

fn seal_muhash_snapshot(
    fold_active: bool,
    folder: &super::muhash_fold::InOrderMuHashFolder,
    acc: &Mutex<blvm_muhash::MuHash3072>,
    height: u64,
) -> Option<Vec<u8>> {
    if fold_active && folder.folded_through() == height {
        Some(acc.lock().serialize_running_state().to_vec())
    } else {
        None
    }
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

/// Run the IBD validation loop. Called from std::thread::spawn.
/// Skip-path undo rows queued per background LMDB batch.
/// Must be well below the 1000-block `should_advance_tip_on_skip_path` cadence so
/// `ibd-skip-undo` flushes continuously in the background instead of stalling
/// `skip_undo_flusher.sync` on all 1000 blocks at every `% 1000` boundary.
const SKIP_UNDO_BATCH: usize = 128;

pub fn run_validation_loop(params: ValidationParams) -> Result<()> {
    let feeder_state = params.feeder_state;
    let ibd_store_v2_for_validation = params.ibd_store;
    let blockstore = params.blockstore;
    let storage_clone = params.storage;
    let parallel_ibd = params.parallel_ibd;
    let protocol = params.protocol;
    let _utxo_mutex = params.utxo_mutex;
    let effective_end_live = params.effective_end_live;
    let effective_end_height = || effective_end_live.load(std::sync::atomic::Ordering::Relaxed);
    let start_height = params.start_height;
    let validation_height = params.validation_height;
    let local_replay_max_height = params.local_replay_max_height;
    // When IBD starts from genesis (start_height ≤ 1) with local replay available, the LMDB
    // UTXO store was wiped clean before this run. Skipping LMDB writes during local replay
    // eliminates the channel-fill→worker-spin→freeze loop (3000 BPS >> 97k ops/sec LMDB).
    // A one-shot bulk DashMap→LMDB write fires at the replay→download transition instead.
    let local_replay_no_lmdb_max: u64 = if start_height <= 1 && local_replay_max_height > 0 {
        local_replay_max_height
    } else {
        0 // Normal mode: incremental LMDB durability from the start.
    };
    // Shared CAS flag: exactly ONE retire shard performs the bulk cache→LMDB write at the
    // replay→download transition. Without this, each of the N retire shards (N=4 on 64-core)
    // independently fires its own bulk write — N concurrent 76M-UTXO Vec allocations → OOM.
    let local_replay_transition_done: Arc<std::sync::atomic::AtomicBool> = Arc::new(
        std::sync::atomic::AtomicBool::new(local_replay_no_lmdb_max == 0),
    );
    // Set to `true` only AFTER the winning shard's flush_full_cache_to_lmdb() completes.
    // Losing shards spin-wait on this before processing any block h > local_replay_no_lmdb_max,
    // preventing cache modifications (UTXOs being spent) from racing with the DashMap
    // iteration inside flush_full_cache_to_lmdb — the race that caused UTXO_TOTAL_MISS.
    let local_replay_hydration_done: Arc<std::sync::atomic::AtomicBool> = Arc::new(
        std::sync::atomic::AtomicBool::new(local_replay_no_lmdb_max == 0),
    );
    let mem_guard = params.mem_guard;
    let system_total_ram_mb = mem_guard.system_total_ram_mb();
    let max_pending_ops_nominal = mem_guard.nominal_max_pending_ops_for_guard();
    // Extract the spec_adds_bytes Arc before the guard goes behind a Mutex so the coordinator
    // can update it lock-free. MemoryGuard::memory_snapshot() reads it via Relaxed load.
    let spec_adds_bytes = Arc::clone(&mem_guard.spec_adds_bytes);
    let mem_mtx = Arc::new(Mutex::new(mem_guard));
    let max_ahead_live = params.max_ahead_live;
    let nominal_max_ahead = params.nominal_max_ahead;
    let utxo_nominal_max_entries = params.utxo_nominal_max_entries;
    let stall_tx = params.stall_tx;
    let utxo_engine = params.utxo_engine;
    let engine_durability = utxo_engine
        .as_ref()
        .map(|_| crate::config::ibd::ibd_engine_durability_config(None));
    let engine_gap_export_defer_until = params.engine_gap_export_defer_until;
    let checkpoint_tx = params.checkpoint_tx;
    let nominal_prefetch_lookahead = params.utxo_prefetch_lookahead.clamp(1, 128);
    let utxo_prefetch_lookahead_live = AtomicUsize::new(nominal_prefetch_lookahead);

    //
    // Blocks may arrive out of order. We maintain a small reorder buffer
    // and flush in-order blocks immediately to minimize memory usage.
    //
    // PERFORMANCE OPTIMIZATION: We use deferred (batched) storage to avoid
    // per-block database writes. Validated blocks are stored in a pending
    // buffer and flushed in batches of 1000 blocks. This improves IBD
    // performance from ~2 blocks/sec to ~50+ blocks/sec.
    let mut blocks_synced = 0;
    let validation_start = std::time::Instant::now();

    // One-shot struct size dump to identify jemalloc bin sources.
    // jemalloc small classes (LG_QUANTUM=4): 8,16,32,48,64,80,96,112,128,160,192,224,256,...
    // Objects land in the smallest class >= their allocation size.
    {
        use crate::storage::ibd_engine::memory_run::{BloomFilter, Directory, MemoryRun};
        use crate::storage::ibd_engine::spend_session::{PartialSpendSession, SpendSession};
        use crate::storage::ibd_engine::types::{OutputDetail, OutputKV};
        use blvm_consensus::bip_validation::Bip30Index;
        use blvm_consensus::block::UtxoDelta;
        use blvm_consensus::reorganization::{BlockUndoLog, UndoEntry};
        use blvm_protocol::types::{
            Block, BlockHeader, OutPoint, SharedByteString, Transaction, TransactionInput,
            TransactionOutput, UTXO,
        };
        fn arc_heap_sz<T>() -> usize {
            16 + std::mem::size_of::<T>()
        }
        fn jemalloc_bin(sz: usize) -> usize {
            // Approximate jemalloc small size class (LG_QUANTUM=4, x86_64)
            const CLASSES: &[usize] = &[
                8, 16, 32, 48, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320, 384, 448, 512, 640,
                768, 896, 1024, 1280, 1536, 1792, 2048, 2560, 3072, 3584, 4096,
            ];
            CLASSES.iter().copied().find(|&c| c >= sz).unwrap_or(sz)
        }
        macro_rules! sz {
            ($t:ty) => {{
                let s = std::mem::size_of::<$t>();
                (s, jemalloc_bin(s))
            }};
        }
        macro_rules! arc_sz {
            ($t:ty) => {{
                let s = arc_heap_sz::<$t>();
                (s, jemalloc_bin(s))
            }};
        }
        let (mr, mr_bin) = sz!(MemoryRun);
        let (arc_mr, arc_mr_bin) = arc_sz!(MemoryRun);
        let (bloom, bl_bin) = sz!(BloomFilter);
        let (dir, dir_bin) = sz!(Directory);
        let (kv, kv_bin) = sz!(OutputKV);
        let (det, det_bin) = sz!(OutputDetail);
        let (utxo, utxo_bin) = sz!(UTXO);
        let (arc_utxo, arc_utxo_bin) = arc_sz!(UTXO);
        let (sbs, sbs_bin) = sz!(SharedByteString);
        let (blk, blk_bin) = sz!(Block);
        let (tx, tx_bin) = sz!(Transaction);
        let (txin, txin_bin) = sz!(TransactionInput);
        let (txout, txout_bin) = sz!(TransactionOutput);
        let (bh, bh_bin) = sz!(BlockHeader);
        let (arc_bh, arc_bh_bin) = arc_sz!(BlockHeader);
        let (op, op_bin) = sz!(OutPoint);
        let (undo, undo_bin) = sz!(BlockUndoLog);
        let (ue, ue_bin) = sz!(UndoEntry);
        let (ps, ps_bin) = sz!(PartialSpendSession);
        let (ss, ss_bin) = sz!(SpendSession);
        let (ife, ife_bin) = sz!(InFlightEntry);
        let (evj, evj_bin) = sz!(EngineValidateJob);
        let (vr, vr_bin) = sz!(ValidateResult);
        let (utxod, utxod_bin) = sz!(UtxoDelta);
        let (bip30, bip30_bin) = sz!(Bip30Index);
        let (arc_ss, arc_ss_bin) = arc_sz!(SpendSession);
        info!(
            "[SIZE_OF_1] MemoryRun={mr}→bin{mr_bin} Arc<MemoryRun>_heap={arc_mr}→bin{arc_mr_bin} BloomFilter={bloom}→bin{bl_bin} Directory={dir}→bin{dir_bin}"
        );
        info!(
            "[SIZE_OF_2] OutputKV={kv}→bin{kv_bin} OutputDetail={det}→bin{det_bin} UTXO={utxo}→bin{utxo_bin} Arc<UTXO>_heap={arc_utxo}→bin{arc_utxo_bin} SharedByteString={sbs}→bin{sbs_bin}"
        );
        info!(
            "[SIZE_OF_3] Block={blk}→bin{blk_bin} Transaction={tx}→bin{tx_bin} TransactionInput={txin}→bin{txin_bin} TransactionOutput={txout}→bin{txout_bin}"
        );
        info!(
            "[SIZE_OF_4] BlockHeader={bh}→bin{bh_bin} Arc<BlockHeader>_heap={arc_bh}→bin{arc_bh_bin} OutPoint={op}→bin{op_bin} BlockUndoLog={undo}→bin{undo_bin} UndoEntry={ue}→bin{ue_bin}"
        );
        info!(
            "[SIZE_OF_5] PartialSpendSession={ps}→bin{ps_bin} SpendSession={ss}→bin{ss_bin} Arc<SpendSession>_heap={arc_ss}→bin{arc_ss_bin} InFlightEntry={ife}→bin{ife_bin} EngineValidateJob={evj}→bin{evj_bin} ValidateResult={vr}→bin{vr_bin}"
        );
        info!(
            "[SIZE_OF_6] UtxoDelta={utxod}→bin{utxod_bin} Bip30Index={bip30}→bin{bip30_bin} (Bip30Index=FxHashMap<Hash,usize> empty_struct_size)"
        );
    }

    // IBD Profiling (profile feature): BLVM_IBD_DEBUG=profile,blocked,disk or =profile:100,blocked or =full
    // Format: comma-separated. profile[:sample][:slow_ms] (e.g. profile:100 = every 100th block; profile:1:50 = slow threshold 50ms)
    #[cfg(feature = "profile")]
    let (ibd_profile_sample, ibd_profile_slow_ms, ibd_profile, ibd_disk_profile, ibd_blocked_log) = {
        let mut sample: u64 = 0;
        let mut slow: u64 = 0;
        let mut disk = false;
        let mut blocked_log = false;
        if let Ok(val) = std::env::var("BLVM_IBD_DEBUG") {
            let parts: Vec<&str> = val.split(',').map(|s| s.trim()).collect();
            let full = parts.iter().any(|p| *p == "full");
            for p in &parts {
                let p = *p;
                if p == "full" {
                    sample = sample.max(1);
                    disk = true;
                    blocked_log = true;
                } else if p == "profile" {
                    sample = sample.max(1);
                } else if let Some(rest_s) = p.strip_prefix("profile:") {
                    // Skip full "profile:" (8 chars); p[7..] wrongly kept a leading ':' and broke "profile:100"
                    let rest: Vec<&str> = rest_s.split(':').collect();
                    if !rest.is_empty() && !rest[0].is_empty() {
                        if let Ok(n) = rest[0].parse::<u64>() {
                            if rest.len() >= 2 && !rest[1].is_empty() {
                                // profile:sample:slow (e.g. profile:100:50)
                                sample = sample.max(n.max(1));
                                if let Ok(s) = rest[1].parse::<u64>() {
                                    slow = s;
                                }
                            } else if n < 100 {
                                // profile:50 = slow threshold 50ms (plan compat)
                                sample = sample.max(1);
                                slow = n;
                            } else {
                                // profile:100 = sample every 100 blocks
                                sample = sample.max(n);
                            }
                        }
                    }
                } else if p == "blocked" {
                    blocked_log = true;
                } else if p == "disk" {
                    disk = true;
                }
            }
            if full && sample == 0 {
                sample = 1;
                disk = true;
                blocked_log = true;
            }
            if sample > 0 && !blocked_log {
                blocked_log = true; // default blocked_log=ON when profile sampling is on
            }
        }
        let on = sample > 0 || disk;
        if on {
            info!(
                "IBD profiling ENABLED (BLVM_IBD_DEBUG): sample_interval={}, slow_threshold_ms={}, disk_io={}, blocked_log={}",
                sample, slow, disk, blocked_log
            );
        }
        if blocked_log {
            info!("IBD_BLOCKED_LOG ENABLED: every validation-blocking stall will be logged");
        }
        (sample, slow, on, disk, blocked_log)
    };
    #[cfg(not(feature = "profile"))]
    let (ibd_profile_sample, ibd_profile_slow_ms, ibd_profile, ibd_disk_profile, ibd_blocked_log) =
        (0u64, 0u64, false, false, false);

    // Track last 11 block headers for BIP113 median-time-past calculation
    // Vec + drain keeps contiguity; avoids VecDeque::make_contiguous() per-block alloc
    let mut recent_headers_buf: VecDeque<Arc<BlockHeader>> = VecDeque::with_capacity(12);
    // Seed parents of `start_height` via height_index (not tip `recent_headers` window).
    // Live 2026-07-13: gap resume at 880001 with tip ~957k seeded only 4 stale window
    // entries then fell through to tip MTP → H05 "Invalid block header" death loop.
    if start_height > 0 {
        match blockstore.headers_before_height_for_mtp(start_height) {
            Ok(stored) => {
                for header in stored {
                    blvm_protocol::types::ARC_BLOCKHEADER_CREATED
                        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    recent_headers_buf.push_back(Arc::new(header));
                }
            }
            Err(e) => {
                warn!(
                    "Failed to seed BIP113 MTP headers before {}: {e:#}",
                    start_height
                );
            }
        }
        // Tip-window fallback only when validating near tip (parents should already be
        // in the sliding recent_headers index). Never use tip MTP for deep gap replay.
        let tip_h = blockstore
            .highest_stored_height()
            .ok()
            .flatten()
            .unwrap_or(0);
        let near_tip = mtp_tip_window_fallback_ok(start_height, tip_h);
        if recent_headers_buf.is_empty()
            && near_tip
            && let Ok(stored) = blockstore.get_recent_headers(11)
        {
            for header in stored {
                blvm_protocol::types::ARC_BLOCKHEADER_CREATED
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                recent_headers_buf.push_back(Arc::new(header));
            }
        }
        if !recent_headers_buf.is_empty() {
            info!(
                "Seeded {} recent header(s) from blockstore for BIP113 MTP (before height {})",
                recent_headers_buf.len(),
                start_height
            );
        } else if start_height > 11 {
            warn!(
                "BIP113 MTP seed empty before height {} (tip={:?}) — H05 may reject blocks",
                start_height,
                blockstore.highest_stored_height().ok().flatten()
            );
        }
    }
    // Reusable scratch Vec for the per-job recent_headers snapshot: avoid one collect() alloc per
    // dispatch (the deque holds ≤11 Arc<BlockHeader> ptrs; small but occurs every block).
    let mut recent_snap_buf: Vec<Arc<BlockHeader>> = Vec::with_capacity(12);

    // DEFERRED STORAGE: Buffer validated blocks for batch commit
    // Keep flush interval small to avoid OOM on systems with limited RAM (16GB)
    // Capture both base values once: they are constant after `MemoryGuard` init, so the
    // dispatcher can compute pressure-scaled live values per block without contending on
    // `mem_mtx` (which the retire thread holds across `apply_utxo_delta` + flush decisions).
    let (storage_flush_interval, ibd_budget_mb) = {
        let g = mem_mtx.lock();
        (g.storage_flush_interval, g.budget_mb())
    };
    let mut pending_blocks: Vec<(
        Arc<Block>,
        Arc<Vec<Vec<Witness>>>,
        u64,
        blvm_consensus::reorganization::BlockUndoLog,
    )> = Vec::with_capacity(storage_flush_interval);
    /// Sum of feeder `est_bytes` for entries in `pending_blocks` (same heuristic as [`super::types::estimate_block_bytes`]; pressure-path flush only).
    let mut pending_storage_bytes: u64 = 0;
    let skip_storage = false;
    let initial_buffer_limit = mem_mtx.lock().buffer_limit(start_height);
    super::IBD_FEEDER_BUFFER_CAP.store(
        initial_buffer_limit.max(400),
        std::sync::atomic::Ordering::Relaxed,
    );

    if local_replay_max_height > 0 {
        info!(
            "IBD: local replay mode active — skipping block store writes for heights ≤ {} \
             (blocks already on disk; eliminates redundant LMDB I/O stalls during replay)",
            local_replay_max_height
        );
    }

    // Incremental prune: keep a sliding body window. Archive dests (pruning
    // disabled, or the flag off) stay at window 0 and pass horizon 0 below.
    let incremental_prune_window = storage_clone
        .pruning()
        .map(|pm| {
            super::local_block::incremental_ibd_prune_window(
                pm.config.incremental_prune_during_ibd,
                pm.is_enabled(),
                pm.config.keep_window().unwrap_or(0),
            )
        })
        .unwrap_or(0);
    let startup_horizon = super::local_block::ibd_prune_horizon(
        super::live_header_tip(),
        effective_end_height(),
        incremental_prune_window,
    );
    super::local_block::publish_ibd_prune_horizon(startup_horizon);
    if incremental_prune_window > 0 {
        info!(
            "[IBD_PRUNE] incremental window={incremental_prune_window} horizon={startup_horizon} — skip body flush and GAP_PERSIST below horizon"
        );
    }
    let ibd_undo_window = super::local_block::ibd_undo_horizon_window();
    let startup_undo_floor = super::local_block::ibd_undo_floor(
        super::live_header_tip(),
        effective_end_height(),
        ibd_undo_window,
    );
    super::local_block::publish_ibd_undo_floor(startup_undo_floor);
    if let Some(w) = ibd_undo_window {
        info!(
            "[IBD_UNDO_HORIZON] window={w} floor={startup_undo_floor} (skip historical undo persistence below floor; set BLVM_IBD_UNDO_HORIZON=all to persist all)"
        );
    }

    super::ms_breakdown::arm();
    info!(
        "Validation loop starting (deferred storage: flush every ~{} blocks [pressure-scaled], extra flush under Critical/Emergency when pending bytes exceed budget cap, initial buffer limit: {}, utxo_prefetch_lookahead_nominal: {})...",
        storage_flush_interval, initial_buffer_limit, nominal_prefetch_lookahead,
    );

    let mut next_validation_height = start_height;
    // Consecutive feeder waits at the same height without receiving a block.
    let mut feeder_stall_count: u32 = 0;
    let mut feeder_stall_at_height: u64 = start_height;
    let mut feeder_stall_started: Option<std::time::Instant> = None;

    use blvm_consensus::pow::{U256, get_block_proof};
    let mut running_header_chainwork = if start_height == 0 {
        U256::zero()
    } else {
        blockstore
            .get_hash_by_height(start_height.saturating_sub(1))
            .ok()
            .flatten()
            .and_then(|prev_hash| {
                storage_clone
                    .chain()
                    .get_chainwork(&prev_hash)
                    .ok()
                    .flatten()
            })
            .unwrap_or(U256::zero())
    };

    // FEEDER BUFFER: Block feeder drains ready_rx into shared state. We read next block and
    // lookahead blocks for protect_keys. Buffer fills while validation runs.

    // Async flush: block batches on std::thread (validation runs off tokio).
    let mut flush_handles: VecDeque<std::thread::JoinHandle<Result<()>>> = VecDeque::new();
    // Atomic mirrors readable by the watchdog without holding a mutex.
    let block_flush_in_flight = Arc::new(AtomicUsize::new(0));
    // Live count and byte estimate of entries in `pending_blocks` (blockstore flush queue).
    // Updated on every push/take; readable by watchdog for MEM_REPORT attribution.
    let pending_blocks_count_atomic: Arc<AtomicUsize> = Arc::new(AtomicUsize::new(0));
    let pending_blocks_bytes_atomic: Arc<AtomicUsize> = Arc::new(AtomicUsize::new(0));
    // Counts durability packages currently queued OR being processed by the durability thread.
    let durability_in_flight = Arc::new(AtomicUsize::new(0));
    let utxo_flush_handles = Arc::new(Mutex::new(VecDeque::<
        std::thread::JoinHandle<Result<blvm_muhash::MuHash3072>>,
    >::new()));
    // Guard: ensures flush threads are joined on ANY exit path (success or early Err return).
    // The normal success path drains utxo_flush_handles explicitly; the guard is then a no-op.
    let _utxo_flush_guard = UtxoFlushGuard(Arc::clone(&utxo_flush_handles));
    // Per-IBD-run counter shared across retire shards (kept at 1 by default; increments only
    // Engine checkpoints own durability. This counter stays for the shutdown join.
    let retire_flush_counter: Arc<AtomicUsize> = Arc::new(AtomicUsize::new(0));
    let (max_block_flushes_in_flight, max_utxo_flushes_under_pressure) = {
        let g = mem_mtx.lock();
        (g.max_block_flushes, g.max_utxo_flushes)
    };

    let ibd_defer_flush = mem_mtx.lock().defer_flush;
    let ibd_defer_checkpoint = mem_mtx.lock().defer_checkpoint_interval;

    // Reusable buffers for protect_keys (avoids 2–4 Vec+HashSet allocs per block).
    let mut blocks_buf: Vec<Arc<Block>> = Vec::with_capacity(nominal_prefetch_lookahead.max(8));
    let mut keys_buf: Vec<OutPointKey> = Vec::new();
    let mut keys_seen: rustc_hash::FxHashSet<OutPointKey> = rustc_hash::FxHashSet::default();
    // IBD v2: reuse buffer for block_input_keys (avoids ~80KB alloc per block).
    let mut keys_v2_buf: Vec<OutPointKey> = Vec::new();
    // Orchestrator no longer builds views — workers do, in parallel. Buffers
    // (utxo_base, keys_missing_buf, supplement_cache_buf) live inside each worker.

    // N-parallel pipeline state.
    // `in_flight` tracks dispatched jobs in order; `pending_results` buffers
    // out-of-order ValidateResult arrivals until we can process them in order.
    // `spec_adds` holds the speculative UTXO outputs for each in-flight block (`Arc<UtxoSet>` so
    // workers receive cheap pointer clones in their job snapshot). Lookahead blocks consult this
    // list to plug UTXOs that aren't yet in the store or staged.
    //
    // Pipeline depth (max in-flight) is decoupled from worker count below — capacity of 64 covers
    // a 4× pipeline_depth multiplier on 16-core hosts (clamp = 64). The dispatcher front-
    // runs the worker pool so a single slow block (cache-miss → 80ms view-build) does not starve
    // all N workers at the head of the in-order queue.
    let mut in_flight: VecDeque<InFlightEntry> = VecDeque::with_capacity(64);
    let mut pending_results: BTreeMap<u64, ValidateResult> = BTreeMap::new();
    // BTreeMap keyed by height so we can drop entries early (as soon as worker_cache_put_protected
    // has run for that height) without a linear scan. VecDeque forced us to wait until retire.
    let mut spec_adds: std::collections::BTreeMap<u64, Arc<UtxoSet>> =
        std::collections::BTreeMap::new();

    // File value, with the environment variable applied in ParallelIBDConfig::from_config.
    let snapshot_dir_base = parallel_ibd.config.snapshot_dir.clone();
    // Same for optional BPS CSV (read on periodic IBD log intervals only, but avoid env lookup each time)
    let ibd_bps_csv_path: Option<String> = std::env::var("BLVM_IBD_BPS_CSV").ok();
    // Same source as the snapshot directory: env overrides the file, then 1000.
    let yield_interval = parallel_ibd.config.yield_interval;

    // BIP30 O(1) index: for non-disk path, maintain locally. For disk path, DiskBackedUtxoSet owns it.
    let mut bip30_index = Bip30Index::default();
    let consensus_network = protocol.get_protocol_version().consensus_network();
    // Row 9: build the fork activation table and shared empty UTXO set once per run instead of
    // per block on the serial orchestrator below height 227,931.
    let bip30_activation =
        blvm_consensus::activation::ForkActivationTable::from_network(consensus_network);
    let bip30_empty_utxo = UtxoSet::default();
    // Set once the known height-in-coinbase block has been connected (or recovered from
    // the stored height index when resuming above it). Until then the index is required.
    // After that block the lookup may be skipped until `BIP34_IMPLIES_BIP30_LIMIT`,
    // which is when this flag is no longer enough.
    let (mut bip34_hash_matches, mut bip30_index_dropped) =
        resume_bip34_state(consensus_network, start_height, |h| {
            blockstore.get_hash_by_height(h).ok().flatten()
        });
    if bip34_hash_matches {
        info!(
            "[IBD] resume at h={} matched stored height-in-coinbase block — skipping duplicate-coinbase index (dropped={})",
            start_height, bip30_index_dropped
        );
    }
    // Kept for the retire signature. The engine holds the UTXO set, so this map stays empty.
    let staged: Arc<Mutex<BTreeMap<u64, Arc<UtxoDelta>>>> = Arc::new(Mutex::new(BTreeMap::new()));
    // Lock-free stand-in for staged.len(). The engine path does not fill it.
    let staged_count: Arc<AtomicUsize> = Arc::new(AtomicUsize::new(0));
    let retire_err: Arc<Mutex<Option<anyhow::Error>>> = Arc::new(Mutex::new(None));
    // Sharded retire (default `BLVM_IBD_RETIRE_SHARDS=1` → original single-threaded behavior).
    // N=1 path is bit-identical: the dispatcher just wraps a single mpsc channel and a single
    // retire thread, and `publisher.publish` is a no-op fold over a one-element list.
    let num_retire_shards = super::retire_dispatcher::configured_retire_shards();
    if num_retire_shards > 1 {
        info!(
            "[IBD_RETIRE] sharded retire enabled: BLVM_IBD_RETIRE_SHARDS={} (workers contend on \
             mem_mtx/mh_acc; sweet spot is 2..=4)",
            num_retire_shards
        );
    }
    // Recent rate: blocks since last status / elapsed since last status. Shows burst vs wait (avg can overstate when mostly waiting).
    let mut last_log_blocks: u64 = 0;
    let mut last_log_instant = std::time::Instant::now();
    // Peak recent BPS window — used to detect slow stretches vs good-day bursts.
    let mut peak_recent_rate: f64 = 0.0;
    let mut last_slow_stretch_log: Option<Instant> = None;
    // mi_collect removed from adaptive path (see LAST_IBD_HEAP_TRIM_WALL_MS comment).
    let mut last_rss_mb: u64 = 0;
    let mut last_collect_block: u64 = 0;
    // EMA of utxo-base build time for prefetch lookahead (single validation thread — no mutex).
    let mut prefetch_base_ema: Option<f64> = None;
    // Reusable Vec capacity for per-block dispatch snapshot. Capacity sized to handle the
    // configured pipeline depth (up to 64 in_flight at typical 8-16 worker / 16-core hosts);
    // it is a small Arc-clone vector so oversizing is cheap.
    let mut spec_adds_snapshot_buf: Vec<(u64, Arc<UtxoSet>)> = Vec::with_capacity(64);

    // Incremental UTXO commitment during IBD (Core-style; no full scan). Retire thread mutates
    // the tree under a mutex; store_commitment is called there after UTXO apply.
    #[cfg(all(feature = "utxo-commitments", feature = "production"))]
    let (commitment_tree_shared, commitment_store_opt) = {
        let pm = storage_clone.pruning();
        let tree = pm
            .as_ref()
            .and_then(|p| p.commitment_store())
            .and_then(|_| blvm_protocol::utxo_commitments::merkle_tree::UtxoMerkleTree::new().ok());
        let store = pm.and_then(|p| p.commitment_store());
        if tree.is_some() && store.is_some() {
            info!("IBD: incremental UTXO commitment enabled (applying delta per block)");
        }
        (tree.map(|t| Arc::new(Mutex::new(t))), store)
    };
    #[cfg(not(all(feature = "utxo-commitments", feature = "production")))]
    // Placeholder — retire thread skips commitment; types must not pull in optional deps.
    #[allow(unused_variables)]
    let (commitment_tree_shared, commitment_store_opt) = (None::<()>, None::<()>);

    let storage_for_retire = Arc::clone(&storage_clone);

    let ibd_muhash_accumulator: Arc<Mutex<blvm_muhash::MuHash3072>> = Arc::new(Mutex::new(
        crate::storage::ibd_utxo_muhash::load_ibd_muhash_from_chain(storage_clone.chain())?,
    ));

    // Pending-ops backpressure: cap entries in `pending_shards` at a RAM-tier-derived limit.
    // The retire thread drains pending one height at a time; without a cap, validation races
    // ahead and accumulates millions of pending UTXO ops in RAM (~200 B/entry). At h=200 k on
    // a 16 GiB host we observed 22.5 M ops (~4.6 GB) → OOM; at h=605 k on a 92 GiB shared
    // workstation pending hit 98 M with cap disabled — see docs/IBD_MEMORY_ENVELOPE_FIX.md.
    //
    // Nominal cap is derived from the RSS envelope ([`MemoryGuard::nominal_max_pending_ops`]);
    // the adaptive controller shrinks the live cap under pressure and grows up to ~1.1× nominal
    // when retire keeps up.
    // Live cap that the validation workers read on every backpressure check.
    let max_pending_ops: Arc<AtomicUsize> = Arc::new(AtomicUsize::new(max_pending_ops_nominal));
    let max_pending_ops_last_adapt_ms: Arc<AtomicU64> = Arc::new(AtomicU64::new(0));
    info!(
        "IBD: pending-ops backpressure active (max_pending_ops={}, adaptive: shrinks under \
         RSS pressure; calm growth up to ~1.1× nominal, Emergency floor max(nominal/16, 100k) — \
         see adapt_max_pending_ops_tick)",
        max_pending_ops_nominal
    );

    // P1: dedicated background commit-slot sealer (`ibd-commit-seal`) sealing every
    // N blocks / T seconds after block bodies are durable, instead of blocking the
    // serial validation orchestrator on every block.
    let mut commit_seal_worker = utxo_engine.as_ref().and_then(|db| {
        CommitSealWorker::spawn(Arc::clone(db), Arc::clone(&storage_clone), start_height)
    });

    // Background retire dispatcher: 1..N retire threads, sharded by `height % N`.
    // Each shard runs the same retire loop body as before; only the cursor wiring
    // differs (`local_last_retired` per shard, `publisher` recomputes the global min).
    // `_retire_dispatcher` is held by the outer scope until shutdown — dropping it
    // closes all senders and joins all retire threads.
    #[cfg(all(feature = "utxo-commitments", feature = "production"))]
    let mut _retire_dispatcher = {
        let staged_outer = Arc::clone(&staged);
        let staged_count_outer = Arc::clone(&staged_count);
        let store_outer = Arc::clone(&ibd_store_v2_for_validation);
        let mem_mtx_outer = Arc::clone(&mem_mtx);
        let utxo_flush_handles_outer = Arc::clone(&utxo_flush_handles);
        let retire_flush_counter_outer = Arc::clone(&retire_flush_counter);
        let max_ahead_live_outer = Arc::clone(&max_ahead_live);
        let blockstore_outer = Arc::clone(&blockstore);
        let ctree_outer = commitment_tree_shared.clone();
        let cst_outer = commitment_store_opt.clone();
        let storage_wm_outer = Arc::clone(&storage_for_retire);
        let ibd_mh_outer = Arc::clone(&ibd_muhash_accumulator);
        let retire_err_outer = Arc::clone(&retire_err);
        let mpo_outer = Arc::clone(&max_pending_ops);
        let mpo_last_outer = Arc::clone(&max_pending_ops_last_adapt_ms);
        let utxo_engine_outer = utxo_engine.clone();
        let engine_mode_for_retire = utxo_engine.is_some();
        let replay_transition_done_outer = Arc::clone(&local_replay_transition_done);
        let replay_hydration_done_outer_wc = Arc::clone(&local_replay_hydration_done);
        super::retire_dispatcher::RetireDispatcher::spawn(
            num_retire_shards,
            start_height.saturating_sub(1),
            |i, work_rx, local_last_retired, publisher| {
                let staged = Arc::clone(&staged_outer);
                let staged_count = Arc::clone(&staged_count_outer);
                let store = Arc::clone(&store_outer);
                let mem_mtx = Arc::clone(&mem_mtx_outer);
                let utxo_flush_handles = Arc::clone(&utxo_flush_handles_outer);
                let retire_flush_counter = Arc::clone(&retire_flush_counter_outer);
                let max_ahead_live = Arc::clone(&max_ahead_live_outer);
                let blockstore = Arc::clone(&blockstore_outer);
                let ctree = ctree_outer.clone();
                let cst = cst_outer.clone();
                let storage_wm = Arc::clone(&storage_wm_outer);
                let ibd_mh = Arc::clone(&ibd_mh_outer);
                let retire_err = Arc::clone(&retire_err_outer);
                let mpo = Arc::clone(&mpo_outer);
                let mpo_last = Arc::clone(&mpo_last_outer);
                let utxo_engine = utxo_engine_outer.clone();
                let replay_transition_done = Arc::clone(&replay_transition_done_outer);
                let replay_hydration_done = Arc::clone(&replay_hydration_done_outer_wc);
                std::thread::Builder::new()
                    .name(format!("ibd-retire-{i}"))
                    .spawn(move || {
                        run_ibd_retire_loop_with_commitment(
                            work_rx,
                            staged,
                            staged_count,
                            local_last_retired,
                            publisher,
                            i,
                            store,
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
                    })
                    .expect("spawn IBD retire shard")
            },
        )
    };
    #[cfg(not(all(feature = "utxo-commitments", feature = "production")))]
    let mut _retire_dispatcher = {
        let staged_outer = Arc::clone(&staged);
        let staged_count_outer = Arc::clone(&staged_count);
        let store_outer = Arc::clone(&ibd_store_v2_for_validation);
        let mem_mtx_outer = Arc::clone(&mem_mtx);
        let utxo_flush_handles_outer = Arc::clone(&utxo_flush_handles);
        let retire_flush_counter_outer = Arc::clone(&retire_flush_counter);
        let max_ahead_live_outer = Arc::clone(&max_ahead_live);
        let storage_wm_outer = Arc::clone(&storage_for_retire);
        let ibd_mh_outer = Arc::clone(&ibd_muhash_accumulator);
        let retire_err_outer = Arc::clone(&retire_err);
        let mpo_outer = Arc::clone(&max_pending_ops);
        let mpo_last_outer = Arc::clone(&max_pending_ops_last_adapt_ms);
        let engine_mode_for_retire = utxo_engine.is_some();
        let replay_transition_done_outer = Arc::clone(&local_replay_transition_done);
        let replay_hydration_done_outer = Arc::clone(&local_replay_hydration_done);
        super::retire_dispatcher::RetireDispatcher::spawn(
            num_retire_shards,
            start_height.saturating_sub(1),
            |i, work_rx, local_last_retired, publisher| {
                let staged = Arc::clone(&staged_outer);
                let staged_count = Arc::clone(&staged_count_outer);
                let store = Arc::clone(&store_outer);
                let mem_mtx = Arc::clone(&mem_mtx_outer);
                let utxo_flush_handles = Arc::clone(&utxo_flush_handles_outer);
                let retire_flush_counter = Arc::clone(&retire_flush_counter_outer);
                let max_ahead_live = Arc::clone(&max_ahead_live_outer);
                let storage_wm = Arc::clone(&storage_wm_outer);
                let ibd_mh = Arc::clone(&ibd_mh_outer);
                let retire_err = Arc::clone(&retire_err_outer);
                let mpo = Arc::clone(&mpo_outer);
                let mpo_last = Arc::clone(&mpo_last_outer);
                let replay_transition_done = Arc::clone(&replay_transition_done_outer);
                let replay_hydration_done = Arc::clone(&replay_hydration_done_outer);
                let utxo_engine = utxo_engine.clone();
                std::thread::Builder::new()
                    .name(format!("ibd-retire-{i}"))
                    .spawn(move || {
                        run_ibd_retire_loop_no_commitment(
                            work_rx,
                            staged,
                            staged_count,
                            local_last_retired,
                            publisher,
                            i,
                            store,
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
    };

    // Public `last_retired` exposed to validation workers (for backpressure) and to all
    // existing call-sites is the dispatcher's `global_last_retired = min(local across shards)`.
    // For N=1 this is bit-identical to the old single atomic.
    let last_retired: Arc<AtomicU64> = Arc::clone(_retire_dispatcher.global_last_retired());

    // ── N-parallel validation worker pool ───────────────────────────────────
    // `BLVM_IBD_MAX_PARALLEL` overrides. Otherwise default scales with **RAM**:
    // low-memory hosts stay at half-cores (capped) to limit RSS. With jemalloc
    // `retain:false,narenas:16`, 32+ GiB hosts can safely match the 16-worker ceiling
    // used on 16–31 GiB hosts while engine `pipeline_depth` stays 16.
    let worker_cap = {
        let total_gb = MemoryGuard::total_gb_rounded(system_total_ram_mb);
        if total_gb >= 64 {
            32
        } else if total_gb >= 16 {
            16
        } else {
            6
        }
    };
    let n_validate_workers: usize = crate::node::parallel_ibd::clamped_worker_count(
        std::env::var("BLVM_IBD_MAX_PARALLEL")
            .ok()
            .and_then(|s| s.parse().ok()),
        worker_cap,
    )
    .unwrap_or_else(|| {
        let cpus = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(4);
        let total_gb = MemoryGuard::total_gb_rounded(system_total_ram_mb);
        if total_gb >= 64 {
            // P10: on 64+ GiB multi-core hosts (e.g. 32 cores / 91 GiB), scaling above
            // 16 validation workers raised 300k-era mainnet IBD throughput by +19.8% without
            // P9 (706 -> 846 BPS) and +28.8% with P9 (710 -> 915 BPS) while leaving 2 cores
            // for coordinator/retire/OS threads.
            cpus.saturating_sub(2).clamp(4, 30)
        } else if total_gb >= 32 {
            cpus.saturating_sub(2).clamp(4, 16)
        } else if total_gb >= 24 {
            (cpus * 3 / 4).clamp(2, 16)
        } else if total_gb >= 16 {
            // At h=450k+ the bottleneck shifts to CPU-bound ECDSA verification, not memory.
            // The adaptive cache cap handles RSS automatically. Use cpus-2 to leave headroom
            // for coordinator, retire, and prefetch threads while maximising validation
            // parallelism. On 12-core/16GB this raises workers 8 → 10 (+25% BPS ceiling).
            cpus.saturating_sub(2).clamp(4, 16)
        } else {
            (cpus / 2).clamp(1, 6)
        }
    });

    // Pipeline depth (max in-flight blocks) is **decoupled** from worker count. With
    // pipeline_depth == n_workers, a single slow block (cache-miss → 80ms view-build) at the
    // head of the in-order queue idles all N-1 workers waiting for the orchestrator to advance.
    // We run N workers but allow a **deeper** job queue than N: workers stay
    // saturated and out-of-order completions buffer in `pending_results` until the head retires.
    //
    // Default = 32, clamped to [n_validate_workers, 64], then floored at n_validate_workers.
    // Each in-flight slot holds:
    //   - one `Arc<Block>` (refcount bump)
    //   - the pre-fetched UTXO map for that block (~few hundred KB at h=300k)
    //   - one small Arc-clone snapshot (`spec_adds_snapshot`)
    // 32 in-flight slots ≈ ~10–20 MB additional RAM (negligible vs the multi-GB UTXO cache).
    //
    // Override via `BLVM_IBD_PIPELINE_DEPTH`. Floor at `n_validate_workers`: a deeper pipeline
    // never hurts, but a pipeline shallower than the worker pool wastes worker threads.
    //
    // **Out-of-order `apply_utxo_delta`:** workers may commit height H+k before H. Flush batches
    // are therefore **height-capped** to the block the retire thread is processing (see
    // `IbdUtxoStore::drain_pending_through_height`) so `ibd_utxo_watermark` never skips ahead of
    // a sequentially valid durable UTXO set.
    //
    // Secondary concern: deep pipelines increase same-batch ADD/DELETE dedup on the same key;
    // keeping depth modest still reduces `in_flight_insertions` edge cases (see pack_flush_package).
    //
    // Decouple pipeline_depth from n_validate_workers on >=16 GiB hosts (2x workers,
    // clamped 32..=64) so a single slow view-build or heavy script block at the head of
    // the in-order retire queue does not idle the other workers. Keep 16 on <16 GiB hosts;
    // `pipeline_depth_for_pressure_and_height` dynamically contracts live in-flight depth
    // when block sizes grow or live RSS tightens instead of permanently clamping at boot.
    let engine_default_depth = if MemoryGuard::total_gb_rounded(system_total_ram_mb) >= 16 {
        n_validate_workers.saturating_mul(2).clamp(32, 64)
    } else {
        16
    };
    let n_pipeline_depth: usize = crate::node::parallel_ibd::clamped_pipeline_depth(
        std::env::var("BLVM_IBD_PIPELINE_DEPTH")
            .ok()
            .and_then(|s| s.parse().ok()),
        n_validate_workers,
        engine_default_depth,
    );

    info!(
        "IBD: n_validate_workers={} pipeline_depth={} engine_mode={}",
        n_validate_workers,
        n_pipeline_depth,
        utxo_engine.is_some()
    );

    // crossbeam_channel: native multi-consumer recv() with no Mutex — workers can dequeue concurrently.
    // unbounded() so dispatcher never blocks on a slow worker; the in-flight cap enforces backpressure.
    let (valjob_tx, valjob_rx) = crossbeam_channel::unbounded::<ValidateJob>();
    let (valres_tx, valres_rx) = crossbeam_channel::unbounded::<ValidateResult>();
    // R-359: per-block MuHash subs arrive here after the result; folded in height order by
    // `muhash_folder` so the running accumulator is always "exactly blocks ≤ folded_through".
    let (muhash_tx, muhash_rx) = crossbeam_channel::unbounded::<super::muhash_fold::MuHashSub>();
    let mut muhash_folder = super::muhash_fold::InOrderMuHashFolder::new(start_height);
    let muhash_fold_active =
        utxo_engine.is_some() && crate::config::ibd::ibd_engine_muhash_enabled();
    let use_async_engine_append = utxo_engine.is_some() && async_engine_append_enabled();
    /// Drop closes the queue first, then joins the `ibd-engine-prep` threads and
    /// `ibd-engine-append` (all exit paths).
    struct EngineAppendPipeline {
        tx: Option<crossbeam_channel::Sender<EngineAppendJob>>,
        /// R-360: `true` when `tx` feeds the prep pool (orchestrator skips txid + outcache).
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
    // Append thread needs valjob + valres senders (success → workers; append fail → orchestrator).
    let mut engine_append = if use_async_engine_append {
        let append_cap = n_pipeline_depth.saturating_mul(2).max(16);
        let (append_tx, append_rx) = crossbeam_channel::bounded::<EngineAppendJob>(append_cap);
        let vjob_tx = valjob_tx.clone();
        let vres_tx = valres_tx.clone();
        let prep_threads = engine_prep_threads();
        let append_first_height = start_height;
        let join = std::thread::Builder::new()
            .name("ibd-engine-append".into())
            .spawn(move || {
                // R-360: jobs may arrive out of height order from the prep pool; append is
                // serial and in order, so reassemble on `next_h` (same contract the MuHash
                // folder relies on: dispatch heights are contiguous from `start_height`).
                let mut queue: InOrderJobs<EngineAppendJob> = InOrderJobs::new(append_first_height);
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
                                    .send(ValidateJob::Engine(EngineValidateJob {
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
                                    }))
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
                                // Stop accepting further appends; orchestrator will see the error
                                // via in-order collect and tear down.
                                break 'recv;
                            }
                        }
                    } // while queue.pop_ready()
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
        info!("IBD: async engine append thread enabled (opt out BLVM_IBD_ASYNC_ENGINE_APPEND=0)");
        // R-360: prep pool. The orchestrator sends to `prep_tx`; each prep thread fills
        // `tx_ids` (serial SHA256d on its own thread — no rayon, see
        // `compute_block_tx_ids_into`) and the output cache, then forwards to the append
        // thread. Parallel across blocks, so the serial stages are back to
        // max(orchestrator drain, append) instead of dispatch + drain.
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
                                // Pre-encode outputs and classify/sort input keys in parallel
                                // so `ibd-engine-append` only assigns table offsets and appends
                                // to `MemoryAge[0]` serially.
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
            info!(
                "IBD: engine prep pool enabled: {} thread(s) (BLVM_IBD_PREP_THREADS, 0 = prep on orchestrator)",
                prep_threads
            );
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
    } else {
        EngineAppendPipeline {
            tx: None,
            prep_deferred: false,
            prep_handles: Vec::new(),
            handle: None,
        }
    };
    // R-361: last-reference deallocation of validated blocks moves to `ibd-drop`.
    let mut deferred_dropper = if deferred_drop_enabled() {
        info!(
            "IBD: deferred block drop enabled (ibd-drop thread; opt out BLVM_IBD_DEFERRED_DROP=0)"
        );
        DeferredDropper::spawn()
    } else {
        DeferredDropper::disabled()
    };
    // R-362: the `[IBD_TIP_SKIP]` force_sync moves to `ibd-tip-sync`.
    let mut tip_syncer = if tip_sync_inline() {
        info!(
            "IBD: tip sync inline (BLVM_IBD_TIP_SYNC=inline; force_sync on the orchestrator, R-361 behaviour)"
        );
        TipSyncer::inline()
    } else {
        info!("IBD: tip sync thread enabled (ibd-tip-sync; force_sync off the orchestrator)");
        TipSyncer::spawn(storage_clone.clone())
    };
    let mut pending_skip_undos: Vec<(
        blvm_protocol::Hash,
        blvm_consensus::reorganization::BlockUndoLog,
    )> = Vec::new();
    // Blocks flushed below `durable_tip - 1024` already wrote undo with the body.
    // Verify that boundary once so replay does not probe LMDB on every block.
    #[cfg(feature = "production")]
    let verified_skip_undo_floor: u64 = {
        const SKIP_UNDO_REPAIR_TAIL: u64 = 1024;
        let durable_tip = storage_clone
            .chain()
            .get_height()
            .ok()
            .flatten()
            .unwrap_or(0);
        let candidate = durable_tip.saturating_sub(SKIP_UNDO_REPAIR_TAIL);
        if candidate > 0
            && let Ok(Some(floor_hash)) = blockstore.get_hash_by_height(candidate)
            && blockstore.has_undo_log(&floor_hash).unwrap_or(false)
        {
            info!(
                "[IBD_SKIP_UNDO] verified undo present at floor h={} (durable_tip={});                  skipping redundant undo probes for replay heights <={}",
                candidate, durable_tip, candidate
            );
            candidate
        } else {
            0
        }
    };
    #[cfg(feature = "production")]
    let mut skip_undo_flusher = SkipUndoFlusher::spawn(Arc::clone(&blockstore));
    let (muhash_job_tx, mut _muhash_workers): (
        Option<crossbeam_channel::Sender<EngineMuHashJob>>,
        Vec<JoinHandle<()>>,
    ) = if muhash_fold_active {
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
    let mut _validate_workers: Vec<JoinHandle<()>> = Vec::with_capacity(n_validate_workers);
    for i in 0..n_validate_workers {
        let rx = valjob_rx.clone();
        let tx = valres_tx.clone();
        let mh = muhash_job_tx.clone();
        let pi = Arc::clone(&parallel_ibd);
        let bs = Arc::clone(&blockstore);
        let pr = Arc::clone(&protocol);
        let st = Arc::clone(&ibd_store_v2_for_validation);
        let lr = Arc::clone(&last_retired);
        let mpo = Arc::clone(&max_pending_ops);
        _validate_workers.push(
            std::thread::Builder::new()
                .name(format!("ibd-validate-{i}"))
                .spawn(move || run_validation_worker_shared(rx, tx, mh, pi, bs, pr, st, lr, mpo))
                .expect("spawn IBD validate worker"),
        );
    }
    drop(valjob_rx); // workers hold all live Receiver clones; dropping the prototype lets shutdown propagate
    drop(valres_tx); // workers (+ optional append thread) hold live Sender clones
    drop(muhash_job_tx); // validation workers hold the live job senders; closing wakes ibd-muhash workers on shutdown
    drop(muhash_tx); // ibd-muhash workers hold the live sub senders; orchestrator keeps only muhash_rx
    // ────────────────────────────────────────────────────────────────────────

    // ────────────────────────────────────────────────────────────────────────
    // Watchdog: log full pipeline state if validation_height stops advancing.
    //
    // Without this, a wedged validation loop produces zero log output until the
    // coordinator stall watchdog fires (and that only sees the download side).
    // The pipeline can deadlock at any of: worker pending-ops spin, valres_rx.recv()
    // (no result coming), block-flush handle.join(), retire pushing to RocksDB
    // under stop-write throttling, etc. This watchdog observes the height atomic
    // every 30 s and dumps the queue/cap/handle state when it sees a freeze, so
    // the next post-mortem can pinpoint which stage is stuck instead of guessing.
    struct IbdValidationWatchdogGuard {
        shutdown: Arc<std::sync::atomic::AtomicBool>,
        handle: Option<std::thread::JoinHandle<()>>,
    }
    impl Drop for IbdValidationWatchdogGuard {
        fn drop(&mut self) {
            self.shutdown.store(true, Ordering::Relaxed);
            if let Some(h) = self.handle.take() {
                let _ = h.join();
            }
        }
    }
    let watchdog_shutdown = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let watchdog_handle = {
        let validation_height = Arc::clone(&validation_height);
        let store = Arc::clone(&ibd_store_v2_for_validation);
        let max_pending_ops_w = Arc::clone(&max_pending_ops);
        let staged_count_w = Arc::clone(&staged_count);
        let utxo_flush_handles_w = Arc::clone(&utxo_flush_handles);
        let block_flush_in_flight_w = Arc::clone(&block_flush_in_flight);
        let durability_in_flight_w = Arc::clone(&durability_in_flight);
        let staged_w = Arc::clone(&staged);
        let shutdown = Arc::clone(&watchdog_shutdown);
        let feeder_state_w = Arc::clone(&feeder_state);
        let utxo_engine_w = utxo_engine.clone();
        let pending_blocks_count_w = Arc::clone(&pending_blocks_count_atomic);
        let pending_blocks_bytes_w = Arc::clone(&pending_blocks_bytes_atomic);
        std::thread::Builder::new()
            .name("ibd-validation-watchdog".into())
            .spawn(move || {
                const POLL: std::time::Duration = std::time::Duration::from_secs(10);
                const FREEZE_THRESHOLD: std::time::Duration = std::time::Duration::from_secs(30);
                let mut last_height = validation_height.load(Ordering::Relaxed);
                let mut last_change = std::time::Instant::now();
                let mut last_log = std::time::Instant::now() - FREEZE_THRESHOLD;
                let mut watchdog_poll_count = 0u64;
                while !shutdown.load(Ordering::Relaxed) {
                    std::thread::sleep(POLL);
                    watchdog_poll_count += 1;
                    let h = validation_height.load(Ordering::SeqCst);
                    // Every poll (10s): force-reclaim abandoned mimalloc pages.
                    //
                    // MUST be called frequently when PAGE_RECLAIM_ON_FREE=1. Cross-thread
                    // frees (feeder allocates block data → validator thread frees) produce
                    // a continuous stream of abandoned pages. Each abandoned page stays in
                    // the global abandoned list until reclaimed. Abandoned pages are NOT
                    // eligible for PURGE_DELAY until after reclaim — so they accumulate
                    // indefinitely without periodic mi_collect(true).
                    //
                    // Steady-state abandoned-page RSS ≈ allocation_rate × collect_interval.
                    // At 1-2 GB/s (h=400k-500k): 10s interval → ~10-20 GB. At 30s: 30-60 GB.
                    // Cost: ~0.5ms per call — negligible at 10s intervals.
                    #[cfg(feature = "mimalloc")]
                    {
                        unsafe { libmimalloc_sys::mi_collect(true); }
                    }

                    // Every poll (10s): for jemalloc, purge all arenas via MALLCTL_ARENAS_ALL
                    // (4096) to return dirty freed pages to the OS via MADV_DONTNEED promptly.
                    memory::purge_jemalloc_arenas();

                    // Memory pressure diagnostics (every poll). Kill decisions are handled
                    // externally by scripts/ibd-mem-monitor.sh — not inside the binary.
                    {
                        let (anon_now, swap_now) = memory::read_proc_anon_and_swap_mb();
                        let total_now = anon_now + swap_now;
                        let (swap_total_mb, swap_free_mb) = {
                            use std::io::BufRead;
                            let mut swap_total_kb = 0u64;
                            let mut swap_free_kb = 0u64;
                            if let Ok(f) = std::fs::File::open("/proc/meminfo") {
                                for line in std::io::BufReader::new(f).lines().map_while(Result::ok) {
                                    if line.starts_with("SwapTotal:") {
                                        swap_total_kb = line.split_whitespace().nth(1)
                                            .and_then(|v| v.parse().ok()).unwrap_or(0);
                                    } else if line.starts_with("SwapFree:") {
                                        swap_free_kb = line.split_whitespace().nth(1)
                                            .and_then(|v| v.parse().ok()).unwrap_or(0);
                                    }
                                }
                            }
                            (swap_total_kb / 1024, swap_free_kb / 1024)
                        };
                        let swap_used_mb = swap_total_mb.saturating_sub(swap_free_mb);
                        if swap_total_mb >= 4096 && swap_used_mb * 100 / swap_total_mb >= 70 {
                            warn!(
                                "[IBD_WATCHDOG_SWAP] h={} system swap {}MB/{}MB ({}% used). \
                                 Process anon={}MB proc_swap={}MB total_anon={}MB. \
                                 External monitor (ibd-mem-monitor.sh) should kill before OOM.",
                                h, swap_used_mb, swap_total_mb,
                                swap_used_mb * 100 / swap_total_mb,
                                anon_now, swap_now, total_now
                            );
                        }
                    }
                    // Every 60s: emit heartbeat + full memory attribution report
                    if watchdog_poll_count.is_multiple_of(6) {
                        info!(
                            "[IBD_WATCHDOG_HEARTBEAT] alive: h={} last_h={} elapsed_since_change={}s poll={}",
                            h, last_height, last_change.elapsed().as_secs(), watchdog_poll_count,
                        );
                        // --- Memory attribution report ---
                        // Read live structure sizes first (non-blocking best-effort).
                        let cache_n = store.len();
                        let cache_cap = store.cache_capacity();
                        let inflight_cap = store.inflight_capacity();
                        let pending_n = store.pending_len();
                        let inflight_n = store.in_flight_len();
                        let recently_acc_n = store.recently_accessed_len();
                        let feeder_n = feeder_state_w.0.try_lock().map(|g| g.0.len()).unwrap_or(usize::MAX);
                        let staged_n = staged_w.try_lock().map(|g| g.len()).unwrap_or(usize::MAX);

                        // Exact struct sizes for per-entry accounting.
                        // DashMap bucket = K + V = OutPointKey(40) + UtxoCacheSlot(24) = 64 bytes + 1 ctrl.
                        // Arc<UTXO> heap alloc = 16 (Arc header) + sizeof(UTXO) bytes.
                        use blvm_protocol::types::UTXO;
                        use crate::storage::ibd_utxo_store::UtxoCacheSlot;
                        type OutPointKey = [u8; 40];
                        let sz_kv = std::mem::size_of::<OutPointKey>() + std::mem::size_of::<UtxoCacheSlot>();
                        let sz_utxo = std::mem::size_of::<UTXO>();
                        let sz_arc_utxo = 16 + sz_utxo; // Arc header + UTXO
                        // PendingLogEntry = (OutPointKey, Option<Arc<UTXO>>, u64)
                        let sz_pending_entry = std::mem::size_of::<OutPointKey>() + 8 + 8; // key + ptr + height

                        // DashMap table memory = capacity × (K+V bytes + 1 ctrl byte).
                        let cache_table_mb = (cache_cap as u64 * (sz_kv as u64 + 1)) / (1024 * 1024);
                        let inflight_table_mb = (inflight_cap as u64 * (std::mem::size_of::<OutPointKey>() as u64 + 9)) / (1024 * 1024);
                        // Live Arc<UTXO> allocations on heap (cache entries × Arc<UTXO> size).
                        let arc_heap_mb = (cache_n as u64 * sz_arc_utxo as u64) / (1024 * 1024);
                        let pending_est_mb = (pending_n as u64 * sz_pending_entry as u64) / (1024 * 1024);
                        // Pending blockstore flush queue (Arc<Block> + BlockUndoLog per entry).
                        // This is the DISPATCH THREAD's Vec<...> — tracked via atomic mirrors.
                        let pb_count = pending_blocks_count_w.load(Ordering::Relaxed);
                        let pb_bytes_mb = pending_blocks_bytes_w.load(Ordering::Relaxed) / (1024 * 1024);
                        // Actual byte estimate from feeder: sum estimate_block_bytes for each entry.
                        // The old 400 KB/block fixed estimate was calibrated for pre-SegWit blocks;
                        // post-SegWit blocks can be 1–4 MB, making the estimate off by 4–10×.
                        let feeder_est_kb: u64 = if feeder_n == usize::MAX {
                            0
                        } else {
                            feeder_state_w.0.try_lock()
                                .map(|g| g.2 as u64 / 1024)
                                .unwrap_or(feeder_n as u64 * 400)
                        };
                        // Read O(1) process memory & thread counters from /proc/self/status
                        // (~50 µs, zero kernel `mmap_lock`). Previously reading `/proc/self/smaps_rollup`
                        // + `/proc/self/smaps` walked tens of thousands of VMAs under `mmap_read_lock`,
                        // stalling all validation & network threads for multiple seconds per report.
                        // Opt in to full `/proc/self/smaps` top-region breakdown with
                        // `BLVM_IBD_MEM_REPORT_SMAPS=1`.
                        let status_report = parse_proc_status_report(
                            &std::fs::read_to_string("/proc/self/status").unwrap_or_default(),
                        );
                        let (rss_total_mb, anon_mb, file_mb, vm_swap_mb, os_threads) = (
                            status_report.rss_total_mb,
                            status_report.anon_mb,
                            status_report.file_mb,
                            status_report.vm_swap_mb,
                            status_report.os_threads,
                        );
                        let smaps_report = if mem_report_smaps_enabled() {
                            parse_smaps_report(
                                &std::fs::read_to_string("/proc/self/smaps").unwrap_or_default(),
                            )
                        } else {
                            SmapsReport {
                                mi_virtual_mb: 0,
                                mi_rss_mb: 0,
                                top_anon: "disabled(set BLVM_IBD_MEM_REPORT_SMAPS=1)".to_string(),
                                mi_region_count: 0,
                            }
                        };
                        let mi_virtual_mb = smaps_report.mi_virtual_mb;
                        let mi_rss_mb = smaps_report.mi_rss_mb;
                        let top_anon = smaps_report.top_anon;
                        // Estimate staged BTreeMap: each entry is Arc<UtxoDelta> which holds
                        // FxHashMap<OutPoint, Arc<UTXO>> (additions) + FxHashSet<[u8;36]> (deletions).
                        // At h=184k: ~1000 adds × (48B slot + 72B arc_utxo) + ~800 dels × 37B slot ≈ 150KB/block.
                        let utxos_per_block_est: u64 = if h < 200_000 { 300 } else if h < 400_000 { 1000 } else { 3000 };
                        let staged_est_kb = if staged_n == usize::MAX { 0u64 } else {
                            staged_n as u64 * utxos_per_block_est * 150 / 1024
                        };
                        let mi_region_count = smaps_report.mi_region_count;
                        // Inflight Arc<UTXO> heap (separate from inflight table in DashMap).
                        let inflight_arc_mb = (inflight_n as u64 * sz_arc_utxo as u64) / (1024 * 1024);
                        // Feeder + staged pipeline bytes (already computed above as KB, convert to MB).
                        let feeder_mb = feeder_est_kb / 1024;
                        let staged_mb = staged_est_kb / 1024;
                        // Accounted anonymous = DashMap tables + live Arc<UTXO> heaps + pending log + inflight + pipeline
                        let accounted_mb = cache_table_mb + arc_heap_mb + pending_est_mb + inflight_table_mb + inflight_arc_mb + feeder_mb + staged_mb;
                        let (engine_in_place, engine_slow, engine_contention) =
                            crate::storage::ibd_engine::memory_age::memory_age_append_stats();
                        let engine_slow_pct = if engine_in_place + engine_slow > 0 {
                            engine_slow * 100 / (engine_in_place + engine_slow)
                        } else {
                            0
                        };
                        let engine_contention_pct = if engine_in_place + engine_slow > 0 {
                            engine_contention * 100 / (engine_in_place + engine_slow)
                        } else {
                            0
                        };
                        // Engine memory + per-age breakdown.
                        // b = compacter_inflight_mb: transient Vec<OutputKV> held by compacter
                        // threads during active merges. These are NOT in index_bytes yet and
                        // show up as UNEXPLAINED_ANON. Now included in accounted total.
                        let (engine_index_mb, engine_compacter_mb, engine_tail_mb, age_detail, disk_detail, table_file_mb) =
                            utxo_engine_w.as_deref().map(|db| {
                                let (a, b, c) = db.mem_usage_bytes();
                                let (ages, disk) = db.age_detail();
                                let file_mb = db.table_file_bytes() / (1024 * 1024);
                                (
                                    a as u64 / (1024 * 1024),
                                    b as u64 / (1024 * 1024),
                                    c as u64 / (1024 * 1024),
                                    ages,
                                    disk,
                                    file_mb,
                                )
                            }).unwrap_or((0, 0, 0, vec![], (0, 0), 0));
                        let engine_total_mb = engine_index_mb + engine_compacter_mb + engine_tail_mb;
                        let accounted_total_mb = accounted_mb + engine_total_mb;

                        // Process VmSwap & Threads already parsed from the single /proc/self/status pass above.
                        let total_anon_mb = anon_mb + vm_swap_mb;

                        // Format per-age detail string: "a0:2r/4MB a1:3r/18MB a2:7r/201MB a3:8r/2301MB"
                        let age_detail_str = age_detail.iter().enumerate()
                            .map(|(i, (n_runs, mb))| format!("a{i}:{n_runs}r/{mb}MB"))
                            .collect::<Vec<_>>().join(" ");
                        let disk_detail_str = format!("disk:{}segs/{}MB", disk_detail.0, disk_detail.1);
                        // Count Rayon global thread pool size. Each Rayon thread has its own
                        // mimalloc heap; at num_cpus (35) threads each holding ~60-100 MB of
                        // freed page cache, Rayon contributes ~2-3.5 GB UNEXPLAINED_ANON.
                        // BLVM_SCRIPT_THREADS=12 reduces this to ~720 MB-1.2 GB.
                        #[cfg(feature = "rayon")]
                        let rayon_threads = rayon::current_num_threads() as u64;
                        #[cfg(not(feature = "rayon"))]
                        let rayon_threads = 0u64;
                        // Per-thread mimalloc cache estimate: ~60 MB average for active threads
                        // processing large block allocations. This is an estimate; actual is
                        // visible in [MI_STATS] "thread caches" row vs anon=N in MEM_REPORT.
                        let rayon_est_mb = rayon_threads * 60;
                        // Remaining UNEXPLAINED after subtracting rayon estimate helps isolate
                        // other sources (Tokio blocking pool, validation worker stacks, etc.).
                        let unexplained_mb = anon_mb.saturating_sub(accounted_total_mb);
                        let reorder_count = memory::BLOCK_BUFFER_COUNT.load(Ordering::Relaxed);
                        let reorder_bytes_mb =
                            memory::BLOCK_BUFFER_BYTES.load(Ordering::Relaxed) / (1024 * 1024);
                        let bridge_pending = memory::BRIDGE_PENDING_COUNT.load(Ordering::Relaxed);
                        let bridge_est_mb = if reorder_count > 0 {
                            bridge_pending * reorder_bytes_mb / reorder_count
                        } else {
                            bridge_pending * 2
                        };
                        let gap_flush_on_abort =
                            memory::GAP_FLUSH_ON_ABORT_BLOCKS.load(Ordering::Relaxed);
                        let persist_q_count = crate::node::parallel_ibd::persist_lane::queued_count();
                        let persist_q_mb = crate::node::parallel_ibd::persist_lane::queued_bytes()
                            / (1024 * 1024);
                        let late_q_count = crate::node::parallel_ibd::late_body::queued_count();
                        let late_q_mb =
                            crate::node::parallel_ibd::late_body::queued_bytes() / (1024 * 1024);
                        let pipeline_buffers_mb =
                            reorder_bytes_mb + bridge_est_mb + persist_q_mb + late_q_mb;
                        let adjusted_unexplained_mb =
                            unexplained_mb.saturating_sub(pipeline_buffers_mb);
                        let post_rayon_unexplained_mb =
                            adjusted_unexplained_mb.saturating_sub(rayon_est_mb);

                        // jemalloc stats: allocated = live app bytes, resident = physical pages
                        // in jemalloc arenas (includes dirty freed pages not yet MADV_DONTNEED'd).
                        // If allocated << resident, jemalloc is holding freed pages (purge needed).
                        // If allocated ≈ resident ≈ UNEXPLAINED_ANON, the app has untracked live allocs.
                        #[cfg(all(feature = "jemalloc", not(test), not(target_os = "windows")))]
                        let (jemalloc_allocated_mb, jemalloc_active_mb, jemalloc_resident_mb, jemalloc_retained_mb) = {
                            use std::os::raw::c_void;
                            unsafe extern "C" {
                                fn _rjem_mallctl(name: *const std::ffi::c_char, oldp: *mut c_void, oldlenp: *mut usize, newp: *mut c_void, newlen: usize) -> i32;
                            }
                            unsafe {
                                // Refresh epoch to get up-to-date stats.
                                let mut epoch: u64 = 1;
                                _rjem_mallctl(c"epoch".as_ptr(), std::ptr::null_mut(), std::ptr::null_mut(),
                                              &mut epoch as *mut u64 as *mut c_void, std::mem::size_of::<u64>());
                                let mut allocated: usize = 0;
                                let mut sz = std::mem::size_of::<usize>();
                                _rjem_mallctl(c"stats.allocated".as_ptr(),
                                              &mut allocated as *mut usize as *mut c_void, &mut sz, std::ptr::null_mut(), 0);
                                let mut active: usize = 0;
                                let mut sz = std::mem::size_of::<usize>();
                                _rjem_mallctl(c"stats.active".as_ptr(),
                                              &mut active as *mut usize as *mut c_void, &mut sz, std::ptr::null_mut(), 0);
                                let mut resident: usize = 0;
                                let mut sz = std::mem::size_of::<usize>();
                                _rjem_mallctl(c"stats.resident".as_ptr(),
                                              &mut resident as *mut usize as *mut c_void, &mut sz, std::ptr::null_mut(), 0);
                                let mut retained: usize = 0;
                                let mut sz = std::mem::size_of::<usize>();
                                _rjem_mallctl(c"stats.retained".as_ptr(),
                                              &mut retained as *mut usize as *mut c_void, &mut sz, std::ptr::null_mut(), 0);
                                (
                                    allocated as u64 / (1024 * 1024),
                                    active as u64 / (1024 * 1024),
                                    resident as u64 / (1024 * 1024),
                                    retained as u64 / (1024 * 1024),
                                )
                            }
                        };
                        #[cfg(not(all(feature = "jemalloc", not(test), not(target_os = "windows"))))]
                        let (jemalloc_allocated_mb, jemalloc_active_mb, jemalloc_resident_mb, jemalloc_retained_mb) = (0u64, 0u64, 0u64, 0u64);

                        // Dump jemalloc per-size-class stats to identify where allocations are.
                        // Called once per MEM_REPORT interval. Captures the human-readable
                        // malloc_stats_print output, then extracts the size-class lines
                        // (those containing "reg_size" in the bin breakdown) and logs the
                        // top-10 by bytes allocated.  This lets us identify what object sizes
                        // are consuming the unexplained anonymous memory.
                        #[cfg(all(feature = "jemalloc", not(test), not(target_os = "windows")))]
                        {
                            use std::os::raw::{c_char, c_void};
                            use std::sync::Mutex;
                            static JEMALLOC_STATS_BUF: Mutex<Vec<u8>> = Mutex::new(Vec::new());
                            unsafe extern "C" fn je_stats_cb(opaque: *mut c_void, msg: *const c_char) {
                                if msg.is_null() { return; }
                                let bytes = unsafe { std::ffi::CStr::from_ptr(msg).to_bytes() };
                                if let Some(ptr) = unsafe { (opaque as *mut Vec<u8>).as_mut() } {
                                    ptr.extend_from_slice(bytes);
                                }
                            }
                            unsafe extern "C" {
                                fn _rjem_malloc_stats_print(
                                    write_cb: unsafe extern "C" fn(*mut c_void, *const c_char),
                                    cbopaque: *mut c_void,
                                    opts: *const c_char,
                                );
                            }
                            // Track previous curregs per bin to compute per-interval accumulation delta.
                            // Uses curregs (= allocated/sz) which is robust: unlike nmalloc/ndalloc,
                            // it does not overflow jemalloc's fixed-width print fields.
                            static PREV_CURREGS: std::sync::OnceLock<std::sync::Mutex<std::collections::HashMap<u64, u64>>>
                                = std::sync::OnceLock::new();
                            static PREV_HEIGHT: std::sync::atomic::AtomicU64
                                = std::sync::atomic::AtomicU64::new(0);
                            let _ = PREV_CURREGS.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()));

                            // Capture stats output into our buffer.
                            if let Ok(mut buf) = JEMALLOC_STATS_BUF.lock() {
                                buf.clear();
                                let opts = c"".as_ptr();
                                unsafe {
                                    _rjem_malloc_stats_print(
                                        je_stats_cb,
                                        &mut *buf as *mut Vec<u8> as *mut c_void,
                                        opts,
                                    );
                                }

                                // Write the full stats to a temp file only when explicitly requested.
                                if std::env::var_os("BLVM_IBD_JEMALLOC_DUMP").is_some() {
                                    let stats_path = "/tmp/jemalloc_ibd.txt";
                                    let _ = std::fs::write(stats_path, &*buf);
                                }

                                let text = String::from_utf8_lossy(&buf);
                                let alloc_line = text.lines()
                                    .find(|l| l.trim_start().starts_with("Allocated:"))
                                    .map(|l| l.trim().to_string())
                                    .unwrap_or_default();

                                // Parse merged-arenas bins. ROBUST PARSING:
                                // jemalloc prints: size ind allocated nmalloc (#/sec) ndalloc (#/sec) ...
                                // When nmalloc/ndalloc are large (>field width), their (#/sec) column
                                // gets concatenated into one token — column offsets shift unpredictably.
                                // Instead, use: curregs = allocated / sz  (always exact, jemalloc guarantees this).
                                // For large extents: curlextents = allocated / sz likewise.
                                struct BinRow { sz: u64, alloc: u64, curregs: u64 }
                                let mut bin_rows: Vec<BinRow> = Vec::new();
                                let mut in_merged = false;
                                let mut in_section = false; // inside bins: or large: block
                                for line in text.lines() {
                                    if line.contains("Merged arenas stats") {
                                        in_merged = true; in_section = false; continue;
                                    }
                                    // Stop at per-arena sections (arena 0:, arenas[0]:, etc.)
                                    if in_merged && (line.starts_with("arenas[") || line.starts_with("Arena ")) {
                                        break;
                                    }
                                    if in_merged && (
                                        (line.contains("bins:") && line.contains("curregs")) ||
                                        (line.contains("large:") && line.contains("curlextents"))
                                    ) {
                                        in_section = true; continue;
                                    }
                                    if in_merged && in_section && line.trim_start().starts_with("extents:") {
                                        in_section = false; continue;
                                    }
                                    if in_merged && in_section {
                                        let parts: Vec<&str> = line.split_whitespace().collect();
                                        if parts.len() >= 3 && parts[0].bytes().all(|b| b.is_ascii_digit())
                                            && let (Ok(sz), Ok(alloc)) = (
                                                parts[0].parse::<u64>(), parts[2].parse::<u64>(),
                                            )
                                                && sz > 0 && alloc > 0 {
                                                    let curregs = alloc / sz;
                                                    bin_rows.push(BinRow { sz, alloc, curregs });
                                                }
                                    }
                                }

                                // Sort by allocated bytes descending.
                                bin_rows.sort_by(|a, b| b.alloc.cmp(&a.alloc));

                                // Per-bin CURREGS delta vs previous report.
                                // This directly shows accumulation (positive = objects not freed).
                                let prev_h = PREV_HEIGHT.load(Ordering::Relaxed);
                                let blocks_since = (h.saturating_sub(prev_h)).max(1);
                                let mut delta_lines: Vec<String> = Vec::new();
                                if let Ok(mut prev_cr) = PREV_CURREGS.get().unwrap().lock() {
                                    for row in &bin_rows {
                                        let prev = *prev_cr.get(&row.sz).unwrap_or(&0);
                                        let delta_objs = row.curregs as i64 - prev as i64;
                                        let per_blk = delta_objs / blocks_since as i64;
                                        // Log any bin with meaningful per-block accumulation
                                        if delta_objs.abs() > 1000 || row.alloc > 200 * 1024 * 1024 {
                                            delta_lines.push(format!(
                                                "{}B:{}MB/{}obj({:+}/blk)",
                                                row.sz,
                                                row.alloc / (1024 * 1024),
                                                row.curregs,
                                                per_blk
                                            ));
                                        }
                                        prev_cr.insert(row.sz, row.curregs);
                                    }
                                    PREV_HEIGHT.store(h, Ordering::Relaxed);
                                }

                                let cur_map: std::collections::HashMap<u64, u64> =
                                    bin_rows.iter().map(|r| (r.sz, r.curregs)).collect();
                                let alloc_map: std::collections::HashMap<u64, u64> =
                                    bin_rows.iter().map(|r| (r.sz, r.alloc)).collect();

                                let c32   = cur_map.get(&32).copied().unwrap_or(0);
                                let c48   = cur_map.get(&48).copied().unwrap_or(0);
                                let c80   = cur_map.get(&80).copied().unwrap_or(0);
                                let c96   = cur_map.get(&96).copied().unwrap_or(0);
                                let c112  = cur_map.get(&112).copied().unwrap_or(0);
                                let c128  = cur_map.get(&128).copied().unwrap_or(0);
                                let c160  = cur_map.get(&160).copied().unwrap_or(0);
                                let c256  = cur_map.get(&256).copied().unwrap_or(0);
                                let a32   = alloc_map.get(&32).copied().unwrap_or(0)  / (1024*1024);
                                let a48   = alloc_map.get(&48).copied().unwrap_or(0)  / (1024*1024);
                                let a80   = alloc_map.get(&80).copied().unwrap_or(0)  / (1024*1024);
                                let a96   = alloc_map.get(&96).copied().unwrap_or(0)  / (1024*1024);
                                let a112  = alloc_map.get(&112).copied().unwrap_or(0) / (1024*1024);
                                let a128  = alloc_map.get(&128).copied().unwrap_or(0) / (1024*1024);
                                let a160  = alloc_map.get(&160).copied().unwrap_or(0) / (1024*1024);
                                let a256  = alloc_map.get(&256).copied().unwrap_or(0) / (1024*1024);

                                info!(
                                    "[JEMALLOC_BINS] h={h} since_h={prev_h}(+{blocks_since}blk) {alloc_line} \
                                     | live_objs: 32B={c32}({a32}MB) 48B={c48}({a48}MB) \
                                       80B={c80}({a80}MB) 96B={c96}({a96}MB) 112B={c112}({a112}MB) \
                                       128B={c128}({a128}MB) 160B={c160}({a160}MB) 256B={c256}({a256}MB) \
                                     | BIN_DELTAS(+objs/blk): {}",
                                    if delta_lines.is_empty() { "none".to_string() } else { delta_lines.join(" ") }
                                );

                                // Dump jemalloc heap profile only when BLVM_IBD_JEMALLOC_DUMP is set
                                // (requires MALLOC_CONF=prof:true). One file, overwritten (F63).
                                static PROF_DUMP_COUNT: std::sync::atomic::AtomicU64
                                    = std::sync::atomic::AtomicU64::new(0);
                                let dump_idx = PROF_DUMP_COUNT.fetch_add(1, Ordering::Relaxed);
                                if std::env::var_os("BLVM_IBD_JEMALLOC_DUMP").is_none() {
                                    let _ = dump_idx;
                                } else {
                                let prof_path = format!("{}\0", jemalloc_heap_profile_path());
                                unsafe {
                                    unsafe extern "C" {
                                        fn _rjem_mallctl(
                                            name: *const std::os::raw::c_char,
                                            oldp: *mut std::os::raw::c_void,
                                            oldlenp: *mut usize,
                                            newp: *mut std::os::raw::c_void,
                                            newlen: usize,
                                        ) -> std::os::raw::c_int;
                                    }
                                    let name_cstr = b"prof.dump\0";
                                    let path_ptr: *const std::os::raw::c_char = prof_path.as_ptr() as _;
                                    let ret = _rjem_mallctl(
                                        name_cstr.as_ptr() as _,
                                        std::ptr::null_mut(),
                                        std::ptr::null_mut(),
                                        &path_ptr as *const _ as *mut std::os::raw::c_void,
                                        std::mem::size_of::<*const std::os::raw::c_char>(),
                                    );
                                    if ret == 0 {
                                        info!("[JEMALLOC_PROF] h={h} dump #{dump_idx} written to {}", &prof_path[..prof_path.len()-1]);
                                    } else if ret == 2 {
                                        // ENOENT: profiling not enabled (MALLOC_CONF=prof:true not set) — silent skip
                                    } else {
                                        info!("[JEMALLOC_PROF] h={h} prof.dump failed errno={ret}");
                                    }
                                }
                                }
                            }
                        }

                        // Live-object counters from Drop-instrumented types.
                        let mr_live  = crate::storage::ibd_engine::memory_run::MEMORY_RUN_LIVE.load(Ordering::Relaxed);
                        let mr_total = crate::storage::ibd_engine::memory_run::MEMORY_RUN_TOTAL.load(Ordering::Relaxed);
                        let od_live  = crate::storage::ibd_engine::types::OUTPUT_DETAIL_LIVE.load(Ordering::Relaxed);
                        let od_total = crate::storage::ibd_engine::types::OUTPUT_DETAIL_CREATED.load(Ordering::Relaxed);
                        let bo_live  = crate::storage::ibd_engine::table::BLOCK_OUTPUTS_LIVE.load(Ordering::Relaxed);
                        let sbs_live  = blvm_protocol::types::SBS_SHARED_LIVE.load(Ordering::Relaxed);
                        let sbs_total = blvm_protocol::types::SBS_SHARED_TOTAL.load(Ordering::Relaxed);
                        let arc_blk_created   = blvm_protocol::types::ARC_BLOCK_CREATED.load(Ordering::Relaxed);
                        let arc_bh_created    = blvm_protocol::types::ARC_BLOCKHEADER_CREATED.load(Ordering::Relaxed);
                        let block_live = blvm_protocol::types::BLOCK_LIVE.load(Ordering::Relaxed);
                        let large_tx_slice_live =
                            blvm_protocol::types::LARGE_TX_SLICE_LIVE.load(Ordering::Relaxed);
                        let large_tx_slice_mb =
                            blvm_protocol::types::LARGE_TX_SLICE_BYTES.load(Ordering::Relaxed)
                                / (1024 * 1024);
                        let block_flush_inflight = block_flush_in_flight_w.load(Ordering::Relaxed);
                        // Weak ref check: did the sample block at BLOCK_SAMPLE_HEIGHT get freed?
                        let sample_block_alive = SAMPLE_BLOCK_WEAK
                            .get()
                            .and_then(|m| m.lock().ok())
                            .and_then(|g| g.as_ref().map(|w| w.upgrade().is_some()))
                            .unwrap_or(false);
                        // W55: positional `{}` args must match placeholder order. Pre-W55 put
                        // `gap_flush_on_abort` last while its `{}` sat before ENGINE_MEM — so
                        // `table_file` (on-disk GiB) was labeled ENGINE total and index/compacter
                        // were rotated (live: total=10254MB while ages held ~400MB).
                        info!(
                            "[MEM_REPORT] h={h} \
                             rss={}MB anon={}MB swap={}MB total_anon={}MB file_backed={}MB \
                             os_threads={os_threads} rayon_threads={rayon_threads} rayon_est=~{rayon_est_mb}MB | \
                             mimalloc virtual={}MB rss={}MB dead={}MB regions={mi_region_count} | \
                             jemalloc allocated={jemalloc_allocated_mb}MB active={jemalloc_active_mb}MB resident={jemalloc_resident_mb}MB retained={jemalloc_retained_mb}MB | \
                             cache len={cache_n} cap={cache_cap} table~{cache_table_mb}MB arc~{arc_heap_mb}MB | \
                             inflight len={inflight_n} cap={inflight_cap} table~{inflight_table_mb}MB arc~{inflight_arc_mb}MB | \
                             pending={pending_n} ~{pending_est_mb}MB recently_acc={recently_acc_n} | \
                             pending_blocks_flush={pb_count} ~{pb_bytes_mb}MB | \
                             reorder={reorder_count} ~{reorder_bytes_mb}MB bridge_pending={bridge_pending} ~{bridge_est_mb}MB persist_q={persist_q_count}(~{persist_q_mb}MB) late_q={late_q_count}(~{late_q_mb}MB) gap_flush_on_abort={} dl_received={} block_tx_len={} | \
                             staged={staged_n} ~{staged_est_kb}KB feeder={feeder_n} ~{feeder_est_kb}KB | \
                             engine_append in_place={engine_in_place} slow={engine_slow} slow_pct={engine_slow_pct}% contention={engine_contention} contention_pct={engine_contention_pct}% | \
                             ENGINE_MEM index={}MB compacter_inflight={}MB tail={}MB total={}MB table_file={}MB | \
                             AGE_DETAIL {age_detail_str} {disk_detail_str} | \
                             sz_kv={sz_kv} sz_utxo={sz_utxo} sz_arc_utxo={sz_arc_utxo} | \
                             LIVE_COUNTERS MemoryRun={mr_live}(total={mr_total}) OutputDetail={od_live}(total={od_total}) BlockOutputs={bo_live} SBS_Shared_live={sbs_live}(total={sbs_total}) ArcBlock_created={arc_blk_created} ArcBlockHdr_created={arc_bh_created} Block_live={block_live} large_tx_slice={large_tx_slice_live}(~{large_tx_slice_mb}MB) block_flush_inflight={block_flush_inflight} sample_block_{BLOCK_SAMPLE_HEIGHT}_alive={sample_block_alive} | \
                             accounted~{accounted_total_mb}MB (index={}MB compacter={}MB tail={}MB pipeline={}MB utxocache={}MB) \
                             UNEXPLAINED_ANON={unexplained_mb}MB pipeline_buffers~{pipeline_buffers_mb}MB adjusted_unexplained={adjusted_unexplained_mb}MB (post_rayon={post_rayon_unexplained_mb}MB) | \
                             top_regions: {top_anon}",
                            rss_total_mb, anon_mb, vm_swap_mb, total_anon_mb, file_mb,
                            mi_virtual_mb, mi_rss_mb, mi_virtual_mb.saturating_sub(mi_rss_mb),
                            gap_flush_on_abort,
                            memory::DOWNLOAD_RECEIVED_BLOCKS.load(Ordering::Relaxed),
                            memory::BLOCK_TX_LEN.load(Ordering::Relaxed),
                            engine_index_mb, engine_compacter_mb, engine_tail_mb, engine_total_mb, table_file_mb,
                            engine_index_mb, engine_compacter_mb, engine_tail_mb, feeder_mb + staged_mb, accounted_mb,
                        );
                        #[cfg(all(feature = "jemalloc", not(test), not(target_os = "windows")))]
                        {
                            memory::maybe_purge_jemalloc_retained("mem_report");
                        }
                        memory::maybe_madvise_data_mdb_keep_tail(file_mb, "mem_report");
                        // Dump mimalloc per-size-class stats to identify where memory is allocated.
                        // Uses a thread-local buffer + unsafe FFI to call mi_stats_print_out
                        // with a callback that logs each line via tracing.
                        //
                        // Before dumping: force reclaim of all abandoned pages. Without this,
                        // cross-thread alloc/free (32 validation workers) leaves 90%+ of pages
                        // in the global abandoned list, causing ~10 GB of phantom RSS. mi_collect
                        // is cheap here (called once per MEM_REPORT, ~60s interval).
                        #[cfg(feature = "mimalloc")]
                        {
                            use std::sync::Mutex;
                            use std::os::raw::{c_char, c_void};
                            // Collect output lines from mi_stats_print_out via a callback.
                            static MI_STATS_BUF: Mutex<Vec<String>> = Mutex::new(Vec::new());
                            extern "C" fn mi_stats_cb(msg: *const c_char, _arg: *mut c_void) {
                                if msg.is_null() { return; }
                                let s = unsafe { std::ffi::CStr::from_ptr(msg).to_string_lossy().into_owned() };
                                if let Ok(mut v) = MI_STATS_BUF.lock() { v.push(s); }
                            }
                            // Snapshot stats BEFORE collect so we can see how many pages are
                            // abandoned, then force-reclaim them.
                            if let Ok(mut v) = MI_STATS_BUF.lock() { v.clear(); }
                            unsafe { libmimalloc_sys::mi_stats_print_out(Some(mi_stats_cb), std::ptr::null_mut()); }
                            // MI_STATS row format: "  label : peak_val peak_unit total_val total_unit current_val current_unit [...]"
                            // Whitespace-split indices:  0        1  2         3          4          5         6             7
                            // We want the "current" column = index 6 (value) + index 7 (unit).
                            // Unit encoding: "K"/"M" are SI (×1000/×1e6) for page counts;
                            //                "GiB"/"MiB" are binary (×1024^3/×1024^2) for byte fields.
                            let parse_mi_current = |text: &str, label: &str, is_bytes: bool| -> u64 {
                                text.lines()
                                    .find(|l| l.trim_start().starts_with(label) && l.contains(':'))
                                    .and_then(|l| {
                                        let parts: Vec<&str> = l.split_whitespace().collect();
                                        let val_str = parts.get(6)?;
                                        let unit = parts.get(7).copied().unwrap_or("");
                                        let n = val_str.parse::<f64>().ok()?;
                                        let mult: f64 = if is_bytes {
                                            // Convert to MB
                                            match unit {
                                                "GiB" | "GB" => 1024.0,       // 1 GiB = 1024 MB
                                                "MiB" | "MB" => 1.0,          // 1 MiB = 1 MB
                                                "KiB" | "KB" => 1.0 / 1024.0, // 1 KiB → MB
                                                _ => 1.0 / (1024.0 * 1024.0), // raw bytes → MB
                                            }
                                        } else {
                                            // Page/object counts: K=1000, M=1e6
                                            match unit {
                                                "K" => 1_000.0,
                                                "M" => 1_000_000.0,
                                                _ => 1.0,
                                            }
                                        };
                                        Some((n * mult) as u64)
                                    }).unwrap_or(0)
                            };
                            let (mi_abandoned_before, mi_pages_before, mi_committed_mb_before) = {
                                let v = MI_STATS_BUF.lock().unwrap_or_else(|e| e.into_inner());
                                let text = v.concat();
                                // "pages" row is in the "pages" section (has ":"); exclude the header line.
                                let pages = parse_mi_current(&text, "pages", false);
                                let abandoned = parse_mi_current(&text, "abandoned", false);
                                let committed_mb = parse_mi_current(&text, "committed", true);
                                (abandoned, pages, committed_mb)
                            };
                            let mi_abandoned_pct = if mi_pages_before > 0 {
                                mi_abandoned_before * 100 / mi_pages_before.max(1)
                            } else { 0 };
                            // Force-reclaim all abandoned pages. This traverses mimalloc's
                            // global abandoned list and returns pages to their arenas so they
                            // can be purged. Called once per MEM_REPORT (~60s), cost is low.
                            unsafe { libmimalloc_sys::mi_collect(true); }
                            // Re-snapshot after collect to see how much was reclaimed.
                            if let Ok(mut v) = MI_STATS_BUF.lock() { v.clear(); }
                            unsafe { libmimalloc_sys::mi_stats_print_out(Some(mi_stats_cb), std::ptr::null_mut()); }
                            let (mi_abandoned_after, mi_committed_mb_after) = {
                                let v = MI_STATS_BUF.lock().unwrap_or_else(|e| e.into_inner());
                                let text = v.concat();
                                let abandoned = parse_mi_current(&text, "abandoned", false);
                                let committed_mb = parse_mi_current(&text, "committed", true);
                                (abandoned, committed_mb)
                            };
                            info!(
                                "[MI_COLLECT] h={h} abandoned_before={mi_abandoned_before} ({mi_abandoned_pct}% of {mi_pages_before} pages) \
                                 committed_before={mi_committed_mb_before}MB → \
                                 abandoned_after={mi_abandoned_after} committed_after={mi_committed_mb_after}MB"
                            );
                            if let Ok(v) = MI_STATS_BUF.lock() {
                                let full = v.concat();
                                info!("[MI_STATS] h={h}\n{full}");
                            }
                        }
                    }
                    if h != last_height {
                        last_height = h;
                        last_change = std::time::Instant::now();
                        continue;
                    }
                    if last_change.elapsed() < FREEZE_THRESHOLD {
                        continue;
                    }
                    // Throttle to one snapshot per FREEZE_THRESHOLD even if poll is faster.
                    if last_log.elapsed() < FREEZE_THRESHOLD {
                        continue;
                    }
                    last_log = std::time::Instant::now();
                    let frozen_secs = last_change.elapsed().as_secs();
                    let pending = store.pending_len();
                    let cap = max_pending_ops_w.load(Ordering::Relaxed);
                    let staged_n = staged_count_w.load(Ordering::Relaxed);
                    let block_flushes = block_flush_in_flight_w.load(Ordering::Relaxed);
                    let dur_inflight = durability_in_flight_w.load(Ordering::Relaxed);
                    // Emit the watchdog header BEFORE any potentially-blocking calls (DashMap
                    // or mutex acquisitions) so the freeze is always logged even if the
                    // detailed stats below block on a contended lock.
                    warn!(
                        "[IBD_WATCHDOG] validation frozen at h={} for {}s — \
                         pending={}/{} staged={} block_flush={} durability_inflight={} \
                         (gathering stats…)",
                        h, frozen_secs, pending, cap, staged_n, block_flushes, dur_inflight,
                    );
                    // Use try_lock to avoid watchdog deadlocking if these mutexes are held
                    // by a thread stuck in the shutdown/flush path (which would cause the
                    // watchdog to silently hang and never log the freeze diagnostic).
                    let utxo_flushes = utxo_flush_handles_w
                        .try_lock()
                        .map(|g| g.len())
                        .unwrap_or(usize::MAX);
                    // store.len() / in_flight_len() call DashMap::len() which acquires a
                    // read lock on every shard — can block if a shard is write-locked by a
                    // stuck worker. Report usize::MAX (sentinel) in that case.
                    let cache = store.len();
                    let inflight = store.in_flight_len();
                    let staged_lo_hi = staged_w
                        .try_lock()
                        .map(|g| {
                            let lo = g.keys().next().copied();
                            let hi = g.keys().next_back().copied();
                            (lo, hi, g.len())
                        })
                        .unwrap_or((None, None, usize::MAX));
                    let feeder_buf_len = feeder_state_w
                        .0
                        .try_lock()
                        .map(|g| g.0.len())
                        .unwrap_or(usize::MAX);
                    // W136: only claim contention when try_lock failed (usize::MAX).
                    // Prior legend on every freeze line false-matched soak "contended"
                    // greps while locks were free (len=0).
                    let any_lock_contended = utxo_flushes == usize::MAX
                        || staged_lo_hi.2 == usize::MAX
                        || feeder_buf_len == usize::MAX;
                    if any_lock_contended {
                        warn!(
                            "[IBD_WATCHDOG] stats: staged_btreemap=(lo={:?},hi={:?},len={}) \
                             feeder_buffer={} utxo_flush_in_flight={} \
                             cache_entries={} inflight_insertions={} \
                             — mutex contended/unavailable (MAX)",
                            staged_lo_hi.0,
                            staged_lo_hi.1,
                            staged_lo_hi.2,
                            feeder_buf_len,
                            utxo_flushes,
                            cache,
                            inflight,
                        );
                    } else {
                        warn!(
                            "[IBD_WATCHDOG] stats: staged_btreemap=(lo={:?},hi={:?},len={}) \
                             feeder_buffer={} utxo_flush_in_flight={} \
                             cache_entries={} inflight_insertions={}",
                            staged_lo_hi.0,
                            staged_lo_hi.1,
                            staged_lo_hi.2,
                            feeder_buf_len,
                            utxo_flushes,
                            cache,
                            inflight,
                        );
                    }
                }
            })
            .expect("spawn ibd-validation-watchdog")
    };
    let _watchdog_guard = IbdValidationWatchdogGuard {
        shutdown: Arc::clone(&watchdog_shutdown),
        handle: Some(watchdog_handle),
    };

    // RSS gate: fires when (anon_rss + vm_swap) = total committed anonymous exceeds the
    // live footprint limit (derived from `rss_budget_mb` + cgroup limit, dynamically
    // contracted when host `MemAvailable` approaches `host_oom_reserve_mb`).
    // Using `rss_budget_mb` rather than raw `total_mb * 72%` ensures shared workstations
    // (where 72% of 94 GiB = 67 GiB would never fire!) and containers pause and actively
    // shed optional caches before causing kernel direct-reclaim livelock.
    let rss_gate_hard_limit_mb: u64 = {
        let g = mem_mtx.lock();
        memory::footprint_limit_mb(g.rss_budget_mb)
    };
    info!(
        "[RSS_GATE] pause_limit={}MB (derived from rss_budget/cgroup, dynamically contracts with live host headroom; sheds optional caches + pauses dispatch)",
        rss_gate_hard_limit_mb
    );
    // Block counter for throttling the gate check (~3 µs per /proc read, amortized over 16 blocks).
    let mut rss_gate_check_block: u64 = 0;

    // Compacter backpressure: pause dispatch when age-2 accumulates too many runs.
    //
    // At h=430k+ with 200 BPS and ~500 entries/block, age-2 runs are created at ~1.25/sec
    // while the compacter drains at ~1.4/sec — barely any margin. Any hiccup causes runaway
    // accumulation (observed: 5→77 runs in 60 sec → 14 GB jemalloc growth → OOM).
    //
    // P2: Proportional compaction backpressure (replaces binary 16-run pause cliff).
    // Checked every COMPACTER_GATE_INTERVAL iterations when calm, and every iteration
    // while proportional throttling is active so dispatch recovers immediately once drained.
    const COMPACTER_GATE_INTERVAL: u64 = 16;
    let mut compacter_gate_check_block: u64 = 0;
    let mut compacter_throttle_active = false;
    let mut compacter_throttle_last_log = std::time::Instant::now()
        .checked_sub(std::time::Duration::from_secs(60))
        .unwrap_or_else(std::time::Instant::now);
    let mut compacter_gate_total_pause_ms: u64 = 0;
    let mut compacter_depth_cap: usize = usize::MAX;
    // HP-M5: park validation dispatch while DiskIndex is writing a spill segment so tip
    // query preads do not contend with mega writes. Opt-in via BLVM_IBD_SPILL_IO_GATE=1.
    let spill_io_gate = matches!(
        std::env::var("BLVM_IBD_SPILL_IO_GATE")
            .ok()
            .as_deref()
            .map(str::trim),
        Some("1") | Some("true") | Some("yes") | Some("on")
    );
    if spill_io_gate {
        info!("[SPILL_IO_GATE] enabled — pause validation dispatch during DiskIndex spill writes");
    }

    loop {
        // E1: ladder export isolation — idle validation while checkpoint export owns disk.
        // Do not dispatch new blocks; in-flight ops below still drain on other paths.
        {
            static EXPORT_ISO_LOGGED: std::sync::atomic::AtomicBool =
                std::sync::atomic::AtomicBool::new(false);
            let iso = !crate::node::parallel_ibd::IBD_SHUTDOWN_REQUESTED
                .load(std::sync::atomic::Ordering::Acquire)
                && crate::node::parallel_ibd::export_isolation_active();
            if iso {
                if !EXPORT_ISO_LOGGED.swap(true, std::sync::atomic::Ordering::Relaxed) {
                    info!(
                        "[IBD_EXPORT_ISOLATION] validation dispatch paused at h={} (export active)",
                        next_validation_height
                    );
                }
                std::thread::sleep(std::time::Duration::from_millis(200));
                continue;
            }
            if EXPORT_ISO_LOGGED.swap(false, std::sync::atomic::Ordering::Relaxed) {
                info!(
                    "[IBD_EXPORT_ISOLATION] validation dispatch resumed at h={}",
                    next_validation_height
                );
            }
        }

        // SIGTERM/SIGINT: stop dispatching immediately and drain in-flight → flush path.
        // Previously shutdown was only observed on feeder-stall timeout; with a full buffer
        // the loop kept validating until the process-wide grace `exit(0)` skipped tip flush.
        let shutdown_now = crate::node::parallel_ibd::IBD_SHUTDOWN_REQUESTED
            .load(std::sync::atomic::Ordering::Acquire);
        if shutdown_now && in_flight.is_empty() {
            // Nothing left to drain — fall through to the normal empty-pipeline break below.
        } else if shutdown_now {
            // Log once per shutdown (cheap: only when still draining).
            static SHUTDOWN_DRAIN_LOGGED: std::sync::atomic::AtomicBool =
                std::sync::atomic::AtomicBool::new(false);
            if !SHUTDOWN_DRAIN_LOGGED.swap(true, std::sync::atomic::Ordering::Relaxed) {
                warn!(
                    "[IBD] Graceful shutdown: stopping dispatch at h={} (in_flight={}) — \
                     draining pipeline then flushing block store + watermark",
                    next_validation_height,
                    in_flight.len()
                );
            }
        }

        // === RSS HARD GATE ===
        // Checks total committed anonymous memory (in-RAM + swapped) every 16 blocks against
        // the live footprint limit (`min(rss_gate_hard_limit_mb, live_rss_limit_mb)`) AND
        // host OOM backstop. When tripped, actively sheds optional engine caches (`hot_body`,
        // `ram_prefix`, floors eviction age) and purges jemalloc immediately instead of
        // waiting passively while direct reclaim stalls the host.
        if !shutdown_now && rss_gate_hard_limit_mb > 0 {
            rss_gate_check_block = rss_gate_check_block.wrapping_add(1);
            if rss_gate_check_block.is_multiple_of(16) {
                let (anon_mb, swap_mb) = memory::read_proc_anon_and_swap_mb();
                let total_anon_mb = anon_mb + swap_mb;
                let live_limit = memory::live_rss_limit_mb_snapshot();
                let effective_limit_mb = if live_limit > 0 {
                    rss_gate_hard_limit_mb.min(live_limit)
                } else {
                    rss_gate_hard_limit_mb
                };
                let host_backstop = memory::host_oom_backstop_active();
                if total_anon_mb >= effective_limit_mb || host_backstop {
                    warn!(
                        "[RSS_HARD_GATE] h={} anon={}MB swap={}MB total={}MB ≥ limit={}MB \
                         (base={}MB host_backstop={}) — shedding optional caches & pausing dispatch",
                        next_validation_height,
                        anon_mb,
                        swap_mb,
                        total_anon_mb,
                        effective_limit_mb,
                        rss_gate_hard_limit_mb,
                        host_backstop,
                    );
                    if let Some(db) = utxo_engine.as_deref() {
                        db.shed_all_optional_caches();
                    }
                    memory::purge_jemalloc_arenas();
                    let mut paused_ms = 0u32;
                    loop {
                        if crate::node::parallel_ibd::IBD_SHUTDOWN_REQUESTED
                            .load(std::sync::atomic::Ordering::Acquire)
                        {
                            info!(
                                "[RSS_HARD_GATE] breaking pause at h={} for graceful shutdown",
                                next_validation_height
                            );
                            break;
                        }
                        std::thread::sleep(std::time::Duration::from_millis(500));
                        paused_ms += 500;
                        // Refresh live /proc snapshot while paused so host_oom_backstop_active()
                        // and live_rss_limit_mb_snapshot() reflect memory freed by cache shedding
                        // or exiting co-tenants (otherwise they would stay stale from pre-pause).
                        {
                            let mut mem = mem_mtx.lock();
                            let snap = mem.memory_snapshot();
                            let level = mem.pressure_level_reported(&snap);
                            memory::publish_ibd_pressure(level);
                            memory::publish_ibd_rss_anon_mb(snap.rss_anon_mb);
                        }
                        let (new_anon, new_swap) = memory::read_proc_anon_and_swap_mb();
                        let new_total = new_anon + new_swap;
                        let cur_live = memory::live_rss_limit_mb_snapshot();
                        let cur_limit = if cur_live > 0 {
                            rss_gate_hard_limit_mb.min(cur_live)
                        } else {
                            rss_gate_hard_limit_mb
                        };
                        let resume_target =
                            (cur_limit * 95 / 100).max(cur_limit.saturating_sub(256));
                        if new_total < resume_target && !memory::host_oom_backstop_active() {
                            info!(
                                "[RSS_HARD_GATE] resumed h={} anon={}MB swap={}MB total={}MB \
                                 (target<{}MB) after {}ms",
                                next_validation_height,
                                new_anon,
                                new_swap,
                                new_total,
                                resume_target,
                                paused_ms
                            );
                            break;
                        }
                        if paused_ms.is_multiple_of(5_000) {
                            if let Some(db) = utxo_engine.as_deref() {
                                db.shed_all_optional_caches();
                            }
                            memory::purge_jemalloc_arenas();
                            warn!(
                                "[RSS_HARD_GATE] waiting h={} anon={}MB swap={}MB total={}MB \
                                 limit={}MB host_backstop={} paused={}ms",
                                next_validation_height,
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
            }
        }

        // === COMPACTER BACKPRESSURE (P2: proportional slowdown + safety backstop) ===
        // Smoothly tapers pipeline depth and applies gentle pacing above COMPACTER_SOFT_RUNS (10)
        // while kicking dedicated RAM + spill compacters (without faking Critical pressure).
        // Hard pause engages only above the pressure-aware safety ceiling (32 calm / 20 Critical / 16 Emergency).
        if !shutdown_now && let Some(db) = utxo_engine.as_deref() {
            compacter_gate_check_block = compacter_gate_check_block.wrapping_add(1);
            if compacter_throttle_active
                || compacter_gate_check_block.is_multiple_of(COMPACTER_GATE_INTERVAL)
            {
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
                    next_validation_height,
                    memory::live_rss_limit_mb_snapshot(),
                );
                let plan =
                    compacter_throttle_plan(a2_runs, spill_runs, pressure_now, base_depth_now);
                if plan.hard_pause {
                    compacter_throttle_active = true;
                    compacter_depth_cap = plan.effective_pipeline_depth;
                    warn!(
                        "[COMPACTER_GATE] h={} a2_runs={} spill_age={} spill_runs={} \
                         pressure={:?} resume<={} spill_merging={} disk_compact={} \
                         disk_segs={} — safety backstop pause to keep RSS inside budget",
                        next_validation_height,
                        a2_runs,
                        spill_age,
                        spill_runs,
                        pressure_now,
                        plan.hard_resume_runs,
                        if spill_age >= 3 {
                            db.age_is_merging(spill_age)
                        } else {
                            false
                        },
                        db.disk_is_compacting(),
                        db.disk_segment_count(),
                    );
                    let mut paused_ms = 0u32;
                    loop {
                        if crate::node::parallel_ibd::IBD_SHUTDOWN_REQUESTED
                            .load(std::sync::atomic::Ordering::Acquire)
                        {
                            break;
                        }
                        db.kick_compacter();
                        std::thread::sleep(std::time::Duration::from_millis(50));
                        paused_ms += 50;
                        let current_a2 = db.age_run_count(2);
                        let current_spill = if spill_age >= 3 {
                            db.age_run_count(spill_age)
                        } else {
                            0
                        };
                        if current_a2 <= plan.hard_resume_runs
                            && current_spill <= plan.hard_resume_runs
                        {
                            compacter_gate_total_pause_ms =
                                compacter_gate_total_pause_ms.saturating_add(paused_ms as u64);
                            info!(
                                "[COMPACTER_GATE] resumed h={} a2_runs={} spill_age={} spill_runs={} \
                                 after {}ms (total_pause={}ms) disk_compact={} disk_segs={}",
                                next_validation_height,
                                current_a2,
                                spill_age,
                                current_spill,
                                paused_ms,
                                compacter_gate_total_pause_ms,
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
                                next_validation_height,
                                current_a2,
                                spill_age,
                                current_spill,
                                if spill_age >= 3 {
                                    db.age_is_merging(spill_age)
                                } else {
                                    false
                                },
                                db.disk_is_compacting(),
                                db.disk_segment_count(),
                                paused_ms
                            );
                        }
                    }
                } else if plan.pace_delay_ms > 0 {
                    let entered = !compacter_throttle_active;
                    compacter_throttle_active = true;
                    compacter_depth_cap = plan.effective_pipeline_depth;
                    db.kick_compacter();
                    if entered
                        || compacter_throttle_last_log.elapsed()
                            >= std::time::Duration::from_secs(5)
                    {
                        compacter_throttle_last_log = std::time::Instant::now();
                        info!(
                            "[COMPACTER_THROTTLE] h={} a2_runs={} spill_age={} spill_runs={} \
                             depth={}→{} pace={}ms total_pause={}ms spill_merging={} disk_segs={}",
                            next_validation_height,
                            a2_runs,
                            spill_age,
                            spill_runs,
                            base_depth_now,
                            plan.effective_pipeline_depth,
                            plan.pace_delay_ms,
                            compacter_gate_total_pause_ms,
                            if spill_age >= 3 {
                                db.age_is_merging(spill_age)
                            } else {
                                false
                            },
                            db.disk_segment_count(),
                        );
                    }
                    std::thread::sleep(std::time::Duration::from_millis(plan.pace_delay_ms));
                } else {
                    if compacter_throttle_active {
                        info!(
                            "[COMPACTER_THROTTLE] cleared h={} a2_runs={} spill_age={} spill_runs={} \
                             total_pause={}ms",
                            next_validation_height,
                            a2_runs,
                            spill_age,
                            spill_runs,
                            compacter_gate_total_pause_ms,
                        );
                    }
                    compacter_throttle_active = false;
                    compacter_depth_cap = usize::MAX;
                }
            }
        }

        // === SPILL IO GATE (HP-M5) ===
        // Pause dispatch while a DiskIndex spill file write is in flight so tip complete
        // (query/pread) does not share the disk with ~10–13s mega writes.
        if !shutdown_now
            && spill_io_gate
            && let Some(db) = utxo_engine.as_deref()
            && db.spill_io_busy()
        {
            warn!(
                "[SPILL_IO_GATE] h={} — pausing dispatch (DiskIndex spill write busy)",
                next_validation_height
            );
            let mut paused_ms = 0u32;
            while db.spill_io_busy() {
                if crate::node::parallel_ibd::IBD_SHUTDOWN_REQUESTED
                    .load(std::sync::atomic::Ordering::Acquire)
                {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(50));
                paused_ms += 50;
                if paused_ms.is_multiple_of(5_000) {
                    warn!(
                        "[SPILL_IO_GATE] still waiting h={} paused={}ms",
                        next_validation_height, paused_ms
                    );
                }
            }
            if paused_ms > 0 {
                info!(
                    "[SPILL_IO_GATE] resumed h={} after {}ms",
                    next_validation_height, paused_ms
                );
            }
        }

        // === DISPATCH PHASE: fill pipeline up to pipeline_depth_live ===
        // The two historical duplicate-coinbase blocks are 91842 and 91880. Force depth=1
        // at those heights so their BIP30 index updates are applied before the next height
        // is dispatched. Otherwise pipeline_depth controls how far ahead the dispatcher can
        // run, while n_validate_workers controls how many of those in-flight blocks execute.
        let pipeline_depth_live: usize = if duplicate_coinbase_serial_height(next_validation_height)
        {
            1
        } else {
            pipeline_depth_for_pressure_and_height(
                memory::ibd_pressure_level_snapshot(),
                n_pipeline_depth,
                next_validation_height,
                memory::live_rss_limit_mb_snapshot(),
            )
            .min(compacter_depth_cap)
            .max(1)
        };

        // Backpressure: when retire is stalling (e.g. during a durability flush_disk call),
        // staged accumulates one Arc<UtxoDelta> per completed block. Each entry holds ~700 KB
        // of UTXO data at late heights; with validation at 500 BPS a 3-second stall fills
        // ~1500 entries ≈ 1 GB. Cap the backlog strictly so the orchestrator pauses dispatch
        // rather than flooding staged.
        //
        // NO in_flight.is_empty() bypass here. The old bypass dispatched ONE block per
        // iteration when staged >= cap and in_flight was empty. Because each dispatched block
        // completes and re-inserts into staged, staged grew without bound when retire was
        // stuck (observed: 32510 entries × 480 KB = 15+ GB → OOM at h≈214k). The bypass
        // was originally added to prevent a premature `break` below; that is now handled
        // by the break guard checking staged_count > 0 (see below).
        //
        // Cap sized so staged never becomes a major RSS consumer:
        //   h=82k  : ~10 KB/entry  → 512 × 10 KB  = 5 MB   (negligible)
        //   h=218k : ~480 KB/entry → 512 × 480 KB  = 246 MB (safe)
        //   h=600k : ~700 KB/entry → 512 × 700 KB  = 358 MB (safe)
        //   h=846k : ~3 MB/entry   → 512 × 3 MB    = 1.5 GB (fine on ≥32 GB hosts)
        //
        // Raised from 256 → 512 because at h>700k the retire thread transiently lags
        // (UTXO eviction scan + storage flush join) causing staged_count to overshoot
        // 256 by pipeline_depth (up to 285+). With the old cap=256, the dispatcher
        // froze for up to 90s while retire drained — validation workers idled and
        // download workers backed up. At 512, retire has twice the headroom to catch
        // up without pausing the dispatcher, eliminating the freeze-thaw cycle.
        //
        // For large-RAM hosts (≥48 GB) we scale up further: the retire lag at
        // h=800k+ is proportional to UTXO cache size (10 M entries × eviction scan).
        // Giving the dispatcher 1024 slots keeps validation continuously fed during
        // retire's periodic flush-join pauses (~2 s every 800 blocks at 8 BPS).
        let staged_dispatch_cap = {
            let base = (n_pipeline_depth * 8).max(512);
            // Scale with available RAM: large hosts tolerate deeper staging.
            let ram_scale = if utxo_nominal_max_entries >= 8_000_000 {
                // ≥48 GB tier (10 M cache entries): double the cap.
                base * 2
            } else if utxo_nominal_max_entries >= 4_000_000 {
                // 32–48 GB tier: 1.5× cap.
                base + base / 2
            } else {
                base
            };
            ram_scale.min(2048) // hard ceiling to prevent unbounded RSS on very large machines
        };
        // Snapshot once per orchestrator iteration (Relaxed load, ~1 atomic read per loop).
        let staged_now = staged_count.load(Ordering::Relaxed);

        while !shutdown_now
            && in_flight.len() < pipeline_depth_live
            && staged_now < staged_dispatch_cap
        {
            super::feeder_miss::publish_orch_want(next_validation_height);
            // IBD range is [start_height, effective_end_height] inclusive. After validating
            // effective_end_height, next_validation_height advances to end+1 — do not wait on
            // the feeder for a block that was never assigned or downloaded.
            if next_validation_height > effective_end_height() {
                break;
            }

            let is_first = in_flight.is_empty();

            // Get next block: blocking if no in-flight work, non-blocking otherwise.
            let block_tuple_opt = if is_first {
                let feeder_wait_timeout = std::time::Duration::from_secs(
                    parallel_ibd.config.download_timeout_secs.max(5),
                );
                loop {
                    let mut guard = feeder_state.0.lock();
                    if let Some((arc_b, w, input_keys, u, tx_ids, spec_adds, est_bytes)) =
                        guard.0.remove(next_validation_height)
                    {
                        // W59: latch take under feeder lock before unlock (rewind race).
                        super::tip_stage::mark_taken_from_feeder(next_validation_height);
                        guard.2 = guard.2.saturating_sub(est_bytes);
                        // Drop any stale heights below the tip (late channel deliveries).
                        let (_pruned, freed) = guard.0.prune_below(next_validation_height);
                        guard.2 = guard.2.saturating_sub(freed);
                        // Always refresh the atomic. Previously only updated when prune>0,
                        // so a sole tip take left IBD_FEEDER_BUFFER_BLOCKS=1 forever —
                        // TIP_CRAWL/gap_in_pipeline lied (live: feeder=1 while watchdog
                        // feeder_buffer=0 for 40s stalls at tip 218/770).
                        super::IBD_FEEDER_BUFFER_BLOCKS
                            .store(guard.0.len(), std::sync::atomic::Ordering::Relaxed);
                        feeder_state.1.notify_one();
                        break Some((
                            next_validation_height,
                            arc_b,
                            w,
                            input_keys,
                            u,
                            tx_ids,
                            spec_adds,
                            est_bytes,
                        ));
                    }
                    // Tip missing — prune stale junk so backpressure cannot block the tip.
                    {
                        let (pruned, freed) = guard.0.prune_below(next_validation_height);
                        guard.2 = guard.2.saturating_sub(freed);
                        if pruned > 0 {
                            tracing::warn!(
                                "[IBD_FEEDER_PRUNE] dropped {} stale block(s) below {} (feeder now {})",
                                pruned,
                                next_validation_height,
                                guard.0.len()
                            );
                            super::IBD_FEEDER_BUFFER_BLOCKS
                                .store(guard.0.len(), std::sync::atomic::Ordering::Relaxed);
                            feeder_state.1.notify_one();
                        }
                    }
                    if guard.1 && guard.0.is_empty() {
                        break None;
                    }
                    // N13: publish tip so ahead inserts skip Condvar notify.
                    super::IBD_FEEDER_WAIT_TIP.store(next_validation_height, Ordering::Relaxed);
                    super::feeder_miss::note_needed(next_validation_height);
                    drop(guard);
                    // One height from the body store. Do not hold the feeder lock across heed3.
                    // store_absent → miss → WaitFeeder as before. Not inject-2048.
                    if utxo_engine.is_some()
                        && super::local_block::store_apply_enabled()
                        && let Ok(Some((arc_b, w))) = super::local_block::leftover_stall_try_load(
                            blockstore.as_ref(),
                            next_validation_height,
                            protocol.get_protocol_version(),
                        )
                    {
                        let est = super::types::estimate_block_bytes(arc_b.as_ref(), w.as_ref());
                        super::local_block::note_store_apply(next_validation_height);
                        super::tip_stage::mark_taken_from_feeder(next_validation_height);
                        break Some((
                            next_validation_height,
                            arc_b,
                            w,
                            Vec::new(),
                            super::prefetch::engine_empty_prefetch_arc(),
                            Vec::new(),
                            super::prefetch::engine_empty_spec_adds(),
                            est,
                        ));
                    }
                    let mut guard = feeder_state.0.lock();
                    if let Some((arc_b, w, input_keys, u, tx_ids, spec_adds, est_bytes)) =
                        guard.0.remove(next_validation_height)
                    {
                        super::tip_stage::mark_taken_from_feeder(next_validation_height);
                        guard.2 = guard.2.saturating_sub(est_bytes);
                        let (_pruned, freed) = guard.0.prune_below(next_validation_height);
                        guard.2 = guard.2.saturating_sub(freed);
                        super::IBD_FEEDER_BUFFER_BLOCKS
                            .store(guard.0.len(), std::sync::atomic::Ordering::Relaxed);
                        feeder_state.1.notify_one();
                        break Some((
                            next_validation_height,
                            arc_b,
                            w,
                            input_keys,
                            u,
                            tx_ids,
                            spec_adds,
                            est_bytes,
                        ));
                    }
                    if guard.1 && guard.0.is_empty() {
                        break None;
                    }
                    let wait_start = std::time::Instant::now();
                    super::ms_breakdown::wall_enter(super::ms_breakdown::WallState::WaitFeeder);
                    let wait = feeder_state.1.wait_for(&mut guard, feeder_wait_timeout);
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
                            next_validation_height,
                            wait_ms,
                            binder,
                            feeder_now,
                            holes,
                            contig,
                        );
                    }
                    #[cfg(feature = "profile")]
                    if ibd_profile && wait_ms >= 1 {
                        let buffer_len_after = guard.0.len();
                        let ts_ms = crate::utils::time::current_timestamp_millis();
                        blvm_protocol::profile_log!(
                            "[IBD_STALL_WAIT] next_height={} duration_ms={} buffer_after={} ts_ms={}",
                            next_validation_height,
                            wait_ms,
                            buffer_len_after,
                            ts_ms
                        );
                    }
                    if wait.timed_out() {
                        // Graceful shutdown: signal received while we were waiting for the
                        // next block.  Mark the feeder as done so the dispatch while-loop
                        // breaks with None, the existing in-flight work drains, the retire
                        // thread flushes, and the final watermark checkpoint is persisted
                        // before we return — identical to a normal IBD completion path.
                        if crate::node::parallel_ibd::IBD_SHUTDOWN_REQUESTED
                            .load(std::sync::atomic::Ordering::Acquire)
                        {
                            warn!(
                                "[IBD] Graceful shutdown requested at height {} — \
                                 draining in-flight work and flushing watermark before exit",
                                next_validation_height
                            );
                            guard.1 = true; // mark feeder done; dispatch loop will see None
                            break None;
                        }
                        if next_validation_height == feeder_stall_at_height {
                            feeder_stall_count = feeder_stall_count.saturating_add(1);
                        } else {
                            feeder_stall_at_height = next_validation_height;
                            feeder_stall_count = 1;
                            feeder_stall_started = Some(std::time::Instant::now());
                        }
                        const MAX_FEEDER_STALLS: u32 = 24;
                        if feeder_stall_count >= MAX_FEEDER_STALLS {
                            // W36/W73: past local-replay / confirmed body tip, tip-SLA + force
                            // requeue recover owners — do NOT tear down IBD.
                            // Genesis has `local_replay_max_height=0`; the old `> 0 &&` gate
                            // aborted true WAN crawls after ~1080s (live: h=262716).
                            // A fatal single-peer download does not reset, including past the replay tip.
                            let past_replay = next_validation_height > local_replay_max_height;
                            let download_fatal = crate::node::parallel_ibd::IBD_DOWNLOAD_FATAL
                                .load(std::sync::atomic::Ordering::Acquire);
                            if crate::node::reliability_decisions::stall_resets(
                                download_fatal,
                                past_replay,
                            ) {
                                warn!(
                                    "[IBD_STALL] WAN tip gap: {} feeder stalls at h={} — \
                                     resetting counter (tip-SLA/force requeue; no IBD abort)",
                                    feeder_stall_count, next_validation_height
                                );
                                feeder_stall_count = 0;
                            } else if download_fatal {
                                return Err(anyhow::anyhow!(
                                    "IBD download stopped after {feeder_stall_count} feeder stalls at h={next_validation_height}: single peer exceeded chunk failures"
                                ));
                            } else {
                                let stall_secs =
                                    feeder_wait_timeout.as_secs() * u64::from(MAX_FEEDER_STALLS);
                                return match retire_thread_shutdown(
                                    &mut _retire_dispatcher,
                                    &retire_err,
                                ) {
                                    Ok(()) => Err(anyhow::anyhow!(
                                        "IBD download stalled: no block at height {next_validation_height} after ~{stall_secs}s \
                                         (coordinator/workers may have exited early)"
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
                        super::IBD_VALIDATION_STALL_WALL_MS
                            .store(stall_wall_ms, std::sync::atomic::Ordering::Relaxed);
                        super::IBD_FEEDER_BUFFER_BLOCKS
                            .store(guard.0.len(), std::sync::atomic::Ordering::Relaxed);
                        warn!(
                            "[IBD_STALL] Validation waiting for block {} (buffer has {} blocks, min_height={:?}) — coordinator/feeder may be blocked; reorder={} ~{}MB bridge_pending={} bridge_next={:?} gap_flush_on_abort={} gap_admit_drops={}",
                            next_validation_height,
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
                        // W5/A1: shared floor with coordinator B2 (`gap_ahead_floor`, default 512).
                        // L3: skip clamp when bridge still holds pending work — feeder=0 means
                        // OrderedReadyBridge gap delivery, not download-ahead excess (live 680k:
                        // clamp 4096→1024 while bridge_pending≈100 made recovery worse).
                        let bridge_pending = memory::BRIDGE_PENDING_COUNT.load(Ordering::Relaxed);
                        if bridge_pending > 0 {
                            let _ = stall_tx.send(next_validation_height);
                        } else {
                            let gap_cap = parallel_ibd
                                .config
                                .chunk_size
                                .saturating_mul(16)
                                .max(super::gap_ahead_floor())
                                .clamp(super::gap_ahead_floor(), 1024)
                                .min(nominal_max_ahead);
                            let prev_ahead = max_ahead_live.load(Ordering::Relaxed);
                            if prev_ahead > gap_cap {
                                max_ahead_live.store(gap_cap, Ordering::Relaxed);
                                warn!(
                                    "[IBD_STALL] clamping max_ahead_live {} → {} (feeder starvation at h={})",
                                    prev_ahead, gap_cap, next_validation_height
                                );
                            }
                            let _ = stall_tx.send(next_validation_height);
                        }
                    }
                }
            } else {
                // Non-blocking: feeder first, then one store load of H.
                let next_h = next_validation_height;
                let from_feeder = {
                    let mut guard = feeder_state.0.lock();
                    guard
                        .0
                        .remove(next_h)
                        .map(|(arc_b, w, ik, u, tx_ids, spec_adds, est_bytes)| {
                            super::tip_stage::mark_taken_from_feeder(next_h);
                            guard.2 = guard.2.saturating_sub(est_bytes);
                            feeder_state.1.notify_one();
                            super::IBD_FEEDER_BUFFER_BLOCKS
                                .store(guard.0.len(), std::sync::atomic::Ordering::Relaxed);
                            (next_h, arc_b, w, ik, u, tx_ids, spec_adds, est_bytes)
                        })
                };
                from_feeder.or_else(|| {
                    if utxo_engine.is_some() && super::local_block::store_apply_enabled() {
                        super::local_block::leftover_stall_try_load(
                            blockstore.as_ref(),
                            next_h,
                            protocol.get_protocol_version(),
                        )
                        .ok()
                        .flatten()
                        .map(|(arc_b, w)| {
                            let est =
                                super::types::estimate_block_bytes(arc_b.as_ref(), w.as_ref());
                            super::local_block::note_store_apply(next_h);
                            super::tip_stage::mark_taken_from_feeder(next_h);
                            (
                                next_h,
                                arc_b,
                                w,
                                Vec::new(),
                                super::prefetch::engine_empty_prefetch_arc(),
                                Vec::new(),
                                super::prefetch::engine_empty_spec_adds(),
                                est,
                            )
                        })
                    } else {
                        None
                    }
                })
            };

            let (
                h,
                block_arc_d,
                witnesses_d,
                mut input_keys_from_feeder,
                prefetched_utxos_d,
                mut tx_ids_precomputed_d,
                spec_adds_d,
                feeder_est_bytes_d,
            ) = match block_tuple_opt {
                None => {
                    if !shutdown_now && next_validation_height <= effective_end_height() {
                        super::feeder_miss::on_fill_short(
                            blockstore.as_ref(),
                            next_validation_height,
                            in_flight.len(),
                            pipeline_depth_live,
                            super::IBD_FEEDER_BUFFER_BLOCKS.load(Ordering::Relaxed),
                            false,
                        );
                    }
                    break;
                }
                Some(t) => t,
            };
            super::ms_breakdown::wall_enter(super::ms_breakdown::WallState::Dispatch);
            // N15: engine admit defers serial txid SHA — fill before append / output cache.
            // R-359: timed (`disp_txid_sum`) — this is serial SHA256d of the whole block on the
            // orchestrator thread.
            // R-360: with the prep pool the SHA and the output cache run there instead
            // (`prep_deferred`), off the orchestrator's serial per-block path.
            let prep_deferred = engine_append.prep_deferred;
            let t_disp_txid = std::time::Instant::now();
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
            if blocks_synced == 0 && in_flight.is_empty() {
                info!("Validation: first block received, height {}", h);
            }
            feeder_stall_count = 0;
            feeder_stall_started = None;

            // 4d: Lookahead blocks buffer for dynamic eviction protect_keys.
            let need_blocks_buf = ibd_store_v2_for_validation.is_dynamic_eviction();
            if need_blocks_buf {
                blocks_buf.clear();
                let guard = feeder_state.0.lock();
                let prefetch_look = utxo_prefetch_lookahead_live
                    .load(Ordering::Relaxed)
                    .clamp(1, 128);
                for off in 1..=prefetch_look {
                    let bh = h + off as u64;
                    if let Some((b, _, _, _, _, _, _)) = guard.0.get(bh) {
                        blocks_buf.push(Arc::clone(b));
                    }
                }
            }

            // `witnesses_d` is `SharedWitnesses = Arc<Vec<Vec<Witness>>>` from the feeder;
            // no Arc::new() needed — reuse the same Arc that was allocated at download time.
            let witnesses_storage_d: Arc<Vec<Vec<Witness>>> = if witnesses_d.is_empty() {
                let registry =
                    super::local_block::cached_feature_registry(protocol.get_protocol_version());
                let segwit_on =
                    registry.is_feature_active("segwit", h, block_arc_d.header.timestamp);
                if segwit_on {
                    return match retire_thread_shutdown(&mut _retire_dispatcher, &retire_err) {
                        Ok(()) => Err(anyhow::anyhow!(
                            "missing witness data for block at height {h} (SegWit active)"
                        )),
                        Err(e) => Err(e),
                    };
                }
                shared_empty_witness_stacks(block_arc_d.as_ref())
            } else if witnesses_d.len() != block_arc_d.transactions.len() {
                return match retire_thread_shutdown(&mut _retire_dispatcher, &retire_err) {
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

            // Dispatch: snapshot only, view-build runs on the worker.
            // In engine mode the worker uses `partial_session` (query+fetch via the age-tiered
            // index) rather than the legacy prefetch/cache key path, so `keys_v2_buf` is dead
            // work — skip the input-key extraction entirely.
            let _ = input_keys_from_feeder;
            if h <= 200 {
                debug!(
                    "[IBD_V2] height={} keys_needed={} store_len={}",
                    h,
                    keys_v2_buf.len(),
                    ibd_store_v2_for_validation.len()
                );
            }

            // Spec snapshot: shallow Arc clones of in-flight blocks' speculative additions.
            // Dead in engine mode — workers use `partial_session` (age-tiered query+fetch)
            // and never consult `spec_adds_snapshot`.  Skip the Arc-clone loop entirely.
            let spec_adds_snapshot: Vec<(u64, Arc<UtxoSet>)> = Vec::new();

            // Optional debug/profile snapshot (rare, off by default).
            if let Some(ref base) = snapshot_dir_base {
                const SNAPSHOT_HEIGHTS: &[u64] = &[
                    50_000, 90_000, 125_000, 133_000, 145_000, 175_000, 181_000, 190_000, 200_000,
                ];
                if SNAPSHOT_HEIGHTS.contains(&h) {
                    let utxo_set = ibd_store_v2_for_validation.to_utxo_set_snapshot();
                    ParallelIBD::dump_ibd_snapshot(
                        h,
                        block_arc_d.as_ref(),
                        witnesses_storage_d.as_slice(),
                        &utxo_set,
                        base,
                    );
                }
            }

            recent_snap_buf.clear();
            recent_snap_buf.extend(recent_headers_buf.iter().cloned());
            let recent_snap = Arc::new(std::mem::replace(
                &mut recent_snap_buf,
                Vec::with_capacity(12),
            ));
            // R-365: the BIP113 window advances at *dispatch*, not at drain. Dispatch is
            // strictly sequential (`h`, then `next_validation_height = h + 1`), so after the
            // snapshot for `h` the window must hold `h` itself for the job at `h + 1`. The
            // drain-time push lagged by up to `pipeline_depth` (64) blocks, so every job saw
            // an MTP that was 1–63 blocks stale — lower than `MTP(h-1)` — and post-CSV the
            // locktime cutoff rejected a mainnet block (R-364: 419436 "non-final transaction").
            blvm_protocol::types::ARC_BLOCKHEADER_CREATED
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            push_dispatched_header(
                &mut recent_headers_buf,
                Arc::new(block_arc_d.header.clone()),
            );
            // Per-job wall clock for header validation (reject future blocks). Cheap vs ECDSA work.
            let cached_network_time = current_timestamp();
            let block_work = get_block_proof(block_arc_d.header.bits).unwrap_or(U256::zero());
            running_header_chainwork = running_header_chainwork.saturating_add(block_work);
            let header_chainwork_for_job = running_header_chainwork;

            // Speculative additions: legacy prefetch path only. Engine workers use
            // `partial_session` and never read `spec_adds_snapshot`.
            drop(spec_adds_d);
            let keys_for_job: Vec<OutPointKey> = Vec::new();

            // After the known height-in-coinbase block, a new coinbase cannot repeat an
            // earlier one until `BIP34_IMPLIES_BIP30_LIMIT`. An empty index is the skip.
            // Before that block, and again from the limit, the orchestrator owns the single
            // canonical `bip30_index` and verifies/updates it in strict height order at drain
            // time (`verify_and_update_bip30_index`), so workers receive an empty scratch map
            // instead of cloning hundreds of MB on every block.
            let skip_bip30 = blvm_protocol::bip_validation::bip30_lookup_skippable(
                consensus_network,
                h,
                bip34_hash_matches,
            );
            if !skip_bip30 && bip30_index_dropped {
                return Err(anyhow::anyhow!(
                    "duplicate-coinbase index was dropped before height {h}"
                ));
            }
            let bip30_for_job: Bip30Index = Bip30Index::default();

            // I2: pre-build output Arc map only on the assume-valid fast path (skip_signatures).
            // Above assume_valid_height connect_block builds locally when needed; skipping here
            // avoids N in-flight pipeline jobs each holding a full per-block output cache.
            let ibd_block_outputs = None;
            super::ms_breakdown::note_dispatch_split_us(disp_txid_us, 0);

            let job_send = if let Some(ref db) = utxo_engine {
                if let Some(append_tx) = engine_append.sender() {
                    // Serial append off orchestrator: queue Phase 1; append thread → valjob_tx.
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
                    let t_append = std::time::Instant::now();
                    super::ms_breakdown::wall_enter(super::ms_breakdown::WallState::EngineAppend);
                    let mut tx_ids_sync = tx_ids_precomputed_d;
                    let flat_block_sync =
                        crate::node::parallel_ibd::flat_block_stage::take_flat_block(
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
                            return match retire_thread_shutdown(
                                &mut _retire_dispatcher,
                                &retire_err,
                            ) {
                                Ok(()) => Err(e.context(format!(
                                    "IBD engine SpendSession::append failed at height {h}"
                                ))),
                                Err(shutdown_err) => Err(shutdown_err),
                            };
                        }
                    };
                    super::ms_breakdown::wall_enter(super::ms_breakdown::WallState::Dispatch);
                    let engine_append_ms = t_append.elapsed().as_millis() as u64;
                    valjob_tx
                        .send(ValidateJob::Engine(EngineValidateJob {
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
                        }))
                        .map_err(|_| ())
                }
            } else {
                valjob_tx
                    .send(ValidateJob::Legacy(LegacyValidateJob {
                        height: h,
                        block_arc: Arc::clone(&block_arc_d),
                        witnesses_storage: Arc::clone(&witnesses_storage_d),
                        bip30_index: bip30_for_job,
                        recent_headers: recent_snap,
                        tx_ids: tx_ids_precomputed_d,
                        best_header_chainwork: header_chainwork_for_job,
                        cached_network_time,
                        keys: keys_for_job,
                        spec_adds_snapshot,
                        prefetched: prefetched_utxos_d,
                        ibd_block_outputs,
                    }))
                    .map_err(|_| ())
            };
            if job_send.is_err() {
                return match retire_thread_shutdown(&mut _retire_dispatcher, &retire_err) {
                    Ok(()) => Err(anyhow::anyhow!(
                        "IBD validate/append pipeline stopped (failed to send job at height {h})"
                    )),
                    Err(e) => Err(e),
                };
            }
            in_flight.push_back(InFlightEntry {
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
            next_validation_height = h + 1;
        } // end dispatch while
        if !shutdown_now
            && in_flight.len() < pipeline_depth_live
            && next_validation_height <= effective_end_height()
            && staged_now >= staged_dispatch_cap
        {
            super::feeder_miss::on_fill_short(
                blockstore.as_ref(),
                next_validation_height,
                in_flight.len(),
                pipeline_depth_live,
                super::IBD_FEEDER_BUFFER_BLOCKS.load(Ordering::Relaxed),
                true,
            );
        }

        // Terminate when feeder is exhausted, the validation pipeline is empty, AND the
        // retire thread has processed all staged blocks. Checking staged_count prevents:
        //
        // (a) Premature break: old code exited whenever in_flight was empty, even if staged
        //     had thousands of unretired blocks (causing corrupted UTXO state or missed work).
        //     This was the original motivation for the in_flight.is_empty() bypass in the
        //     dispatch while loop above — that bypass is now removed since we wait here.
        //
        // (b) OOM via bypass: the bypass dispatched 1 block per iteration when staged >= cap
        //     and in_flight was empty, growing staged unboundedly while retire was stuck
        //     (observed: 32510 entries × 480 KB = 15+ GB → OOM at h≈214k on 16 GiB hosts).
        //
        // When in_flight = 0 but staged > 0: retire is still processing. Sleep 10 ms to
        // avoid a busy spin, then re-enter the dispatch loop. When both are zero, IBD done.
        if in_flight.is_empty() {
            let staged_remaining = staged_count.load(Ordering::Relaxed);
            if staged_remaining == 0 {
                drain_ibd_pending_blocks_before_shutdown(
                    skip_storage,
                    &parallel_ibd,
                    &blockstore,
                    &storage_clone,
                    &mut pending_blocks,
                    &mut pending_storage_bytes,
                    &mut flush_handles,
                )?;
                break;
            }
            // Retire still has work. Yield CPU briefly, then re-check.
            // Also bail out if retire errored (it won't drain staged, so we'd spin forever).
            if retire_err.lock().is_some() {
                return match retire_thread_shutdown(&mut _retire_dispatcher, &retire_err) {
                    Ok(()) => Err(anyhow::anyhow!(
                        "IBD retire thread failed while waiting for staged drain (staged_remaining={staged_remaining})"
                    )),
                    Err(e) => Err(e),
                };
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
            continue;
        }

        // === COLLECT PHASE: wait for the next in-order result ===
        // SAFETY: in_flight is non-empty — the is_empty() guard above would have continued.
        // Attribute blocking result-wait separately (was previously left in Dispatch).
        super::ms_breakdown::wall_enter(super::ms_breakdown::WallState::CollectWait);
        let next_process_h = in_flight
            .front()
            .ok_or_else(|| anyhow::anyhow!("IBD coordinator: in_flight empty at collect phase"))?
            .height;
        // Drain any results that arrived out of order.
        while let Ok(vres) = valres_rx.try_recv() {
            // Early spec_adds drop: once worker_cache_put_protected has run (on the worker,
            // before sending the result), this block's outputs are in the DashMap cache.
            // Future workers dispatched at higher heights will find them via cache_get —
            // the spec_adds entry is no longer needed and can be freed now.
            if let Some(set) = spec_adds.remove(&vres.height) {
                let freed = (set.len() as u64).saturating_mul(64);
                spec_adds_bytes.fetch_sub(
                    freed.min(spec_adds_bytes.load(Ordering::Relaxed)),
                    Ordering::Relaxed,
                );
            }
            pending_results.insert(vres.height, vres);
        }
        let collect_head_ready = pending_results.contains_key(&next_process_h);
        // Occupancy 4-arg (d758fd7b): ready / in_flight / pending / at_depth. Not the catch-up.
        super::ms_breakdown::note_collect_outcome(
            collect_head_ready,
            in_flight.len(),
            pending_results.len(),
            in_flight.len() >= pipeline_depth_live,
        );
        // Blocking wait until we have the result for the front-of-queue entry.
        // When the dispatch pipeline has spare slots (`in_flight.len() < pipeline_depth_live`),
        // wake every 2ms to check if `next_validation_height` arrived in `feeder` so we can
        // keep all validation workers saturated instead of idling behind a slow head block.
        const VALRES_POLL_INTERVAL: std::time::Duration = std::time::Duration::from_secs(5);
        const VALRES_DISPATCH_POLL: std::time::Duration = std::time::Duration::from_millis(2);
        const VALRES_STUCK_LIMIT: std::time::Duration = std::time::Duration::from_secs(600); // 10 min
        let mut valres_wait_start = std::time::Instant::now();
        let mut last_stall_warn = std::time::Instant::now();
        let mut break_to_dispatch = false;
        while !pending_results.contains_key(&next_process_h) {
            let can_dispatch_more = !shutdown_now
                && in_flight.len() < pipeline_depth_live
                && next_validation_height <= effective_end_height()
                && staged_count.load(Ordering::Relaxed) < staged_dispatch_cap;
            let poll = if can_dispatch_more {
                VALRES_DISPATCH_POLL
            } else {
                VALRES_POLL_INTERVAL
            };
            match valres_rx.recv_timeout(poll) {
                Ok(vres) => {
                    valres_wait_start = std::time::Instant::now(); // reset on progress
                    last_stall_warn = valres_wait_start;
                    if let Some(set) = spec_adds.remove(&vres.height) {
                        let freed = (set.len() as u64).saturating_mul(64);
                        spec_adds_bytes.fetch_sub(
                            freed.min(spec_adds_bytes.load(Ordering::Relaxed)),
                            Ordering::Relaxed,
                        );
                    }
                    pending_results.insert(vres.height, vres);
                }
                Err(crossbeam_channel::RecvTimeoutError::Timeout) => {
                    if can_dispatch_more
                        && feeder_state
                            .0
                            .lock()
                            .0
                            .get(next_validation_height)
                            .is_some()
                    {
                        break_to_dispatch = true;
                        break;
                    }
                    if last_stall_warn.elapsed() >= VALRES_POLL_INTERVAL {
                        last_stall_warn = std::time::Instant::now();
                        let stuck_secs = valres_wait_start.elapsed().as_secs();
                        warn!(
                            "[IBD_VALRES_STALL] No validation result for h={} in {}s \
                             (in_flight={}, pending_results={}, workers may be stuck or block was never dispatched)",
                            next_process_h,
                            stuck_secs,
                            in_flight.len(),
                            pending_results.len(),
                        );
                        if valres_wait_start.elapsed() >= VALRES_STUCK_LIMIT {
                            return match retire_thread_shutdown(
                                &mut _retire_dispatcher,
                                &retire_err,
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
                    return match retire_thread_shutdown(&mut _retire_dispatcher, &retire_err) {
                        Ok(()) => Err(anyhow::anyhow!(
                            "IBD validate workers disconnected at height {next_process_h}"
                        )),
                        Err(e) => Err(e),
                    };
                }
            }
        }
        if break_to_dispatch {
            continue;
        }

        // Head result is available — end CollectWait here. Extract/BIP30/muhash below used to
        // inflate collect_wait (Phase4 soaks: collect_ready≈84% yet collect_wait≈40%+).
        super::ms_breakdown::wall_enter(super::ms_breakdown::WallState::Drain);

        // === EXTRACT PER-BLOCK VARIABLES FROM IN-FLIGHT ENTRY ===
        let mut entry = in_flight.pop_front().ok_or_else(|| {
            anyhow::anyhow!(
                "IBD coordinator: in_flight drained unexpectedly at height {next_process_h}"
            )
        })?;
        // DIAGNOSTIC: strong_count immediately after pop (worker should have dropped its ref).
        // Expected = 1 (only InFlightEntry). If > 1: something else holds the block before
        // we even clone it here → that holder is accumulating Arc<Block>s.
        if next_process_h % 5000 == 0 {
            let sc_pre = Arc::strong_count(&entry.block_arc);
            info!("[ARC_BLOCK_PRE] h={next_process_h} strong_count_at_pop={sc_pre}");
        }
        let vres = pending_results.remove(&next_process_h).ok_or_else(|| {
            anyhow::anyhow!("IBD coordinator: result missing for height {next_process_h}")
        })?;
        // Safety-net: if the early-drop (on result reception) missed an entry, clean it up now.
        // With the early drop path, this should rarely fire (entry is normally already gone).
        while spec_adds
            .first_key_value()
            .map(|(sh, _)| *sh <= next_process_h)
            .unwrap_or(false)
        {
            if let Some((_, set)) = spec_adds.pop_first() {
                let freed = (set.len() as u64).saturating_mul(64);
                spec_adds_bytes.fetch_sub(
                    freed.min(spec_adds_bytes.load(Ordering::Relaxed)),
                    Ordering::Relaxed,
                );
            }
        }

        let next_height = entry.height;
        let block_arc = entry.block_arc.clone();
        // Save a Weak ref to a sample block so MEM_REPORT can later confirm it was freed.
        if next_height == BLOCK_SAMPLE_HEIGHT {
            let weak = Arc::downgrade(&block_arc);
            let cell = SAMPLE_BLOCK_WEAK.get_or_init(|| std::sync::Mutex::new(None));
            *cell.lock().unwrap() = Some(weak);
            info!(
                "[SAMPLE_BLOCK_SAVED] h={next_height} strong_count={}",
                Arc::strong_count(&block_arc)
            );
        }
        let witnesses_storage = entry.witnesses_storage.clone();
        let feeder_est_bytes = entry.feeder_est_bytes;
        // View-build now happens inside the worker; tune EMA from the worker-reported time.
        let utxo_base_ms = vres.view_build_ms;
        let utxo_base_tune_ms_holder = vres.view_build_ms;
        let prefetch_ms = entry.prefetch_ms;
        let apply_pending_ms = entry.apply_pending_ms;
        // keys_v2_buf re-derivation is deferred to the error path. The previous code
        // unconditionally walked every transaction in every block on the dispatcher thread
        // to fill keys_v2_buf "for the dump_failed_block error path" — but the dispatcher
        // is single-threaded and this duplicate walk was hot per-block CPU that delayed
        // the next dispatch. On the (rare) validation-error path, we recompute the keys
        // there before dump_failed_block.
        keys_v2_buf.clear();
        let witnesses_to_use: &[Vec<Witness>] = witnesses_storage.as_slice();

        // Compute the block header hash once per drained block and reuse it for BIP34, BIP30
        // repeat checks, commit seals, skip-path persistence checks, and double-spend logging.
        let block_hash = blockstore.get_block_hash(block_arc.as_ref());

        // Workers always receive an empty scratch index (zero per-block clones); the
        // orchestrator enforces BIP30 and updates the single canonical `bip30_index` here
        // in strict ascending height order before any commit/retire. Keep the map until
        // the known height-in-coinbase block is connected, then drop it. From
        // `BIP34_IMPLIES_BIP30_LIMIT` the lookup is mandatory again and a dropped index is
        // a hard failure at dispatch.
        if !bip34_hash_matches
            && blvm_protocol::bip_validation::is_known_bip34_block(
                consensus_network,
                vres.height,
                &block_hash,
            )
        {
            bip34_hash_matches = true;
        }
        let skip_bip30 = blvm_protocol::bip_validation::bip30_lookup_skippable(
            consensus_network,
            vres.height,
            bip34_hash_matches,
        );
        if let Ok(ref utxo_delta_opt) = vres.result
            && !skip_bip30
        {
            if bip30_index_dropped {
                return match retire_thread_shutdown(&mut _retire_dispatcher, &retire_err) {
                    Ok(()) => Err(anyhow::anyhow!(
                        "duplicate-coinbase index was dropped before height {}",
                        vres.height
                    )),
                    Err(e) => Err(e),
                };
            }
            if let Err(e) = verify_and_update_bip30_index_with_table(
                &mut bip30_index,
                &bip30_activation,
                &bip30_empty_utxo,
                vres.height,
                block_arc.as_ref(),
                Some(&block_hash),
                utxo_delta_opt.as_ref(),
                false,
            ) {
                #[cfg(feature = "production")]
                let _ = skip_undo_flusher.close_and_join(&mut pending_skip_undos);
                for handle in utxo_flush_handles.lock().drain(..) {
                    let _ = handle.join();
                }
                for handle in flush_handles.drain(..) {
                    let _ = handle.join();
                }
                if !skip_storage && !pending_blocks.is_empty() {
                    let _ = parallel_ibd.flush_pending_blocks_with_opts(
                        &blockstore,
                        Some(&storage_clone),
                        &mut pending_blocks,
                        IbdBlockFlushOpts::shutdown_sync(),
                    );
                }
                if crate::node::parallel_ibd::should_mark_block_invalid(&e) {
                    let failed_hash = blockstore.get_block_hash(block_arc.as_ref());
                    match crate::node::parallel_ibd::headers::handle_consensus_invalid_block(
                        &storage_clone,
                        blockstore.as_ref(),
                        vres.height,
                        &failed_hash,
                    ) {
                        Ok(Some(alt_tip)) => warn!(
                            "[IBD_INVALID_BLOCK] height={} hash={} marked invalid — switched to alternate header chain up to height {}",
                            vres.height,
                            hex::encode(failed_hash),
                            alt_tip
                        ),
                        Ok(None) => warn!(
                            "[IBD_INVALID_BLOCK] height={} hash={} marked invalid — no alternate header chain available",
                            vres.height,
                            hex::encode(failed_hash)
                        ),
                        Err(mark_e) => warn!(
                            "Could not mark consensus-invalid block at height {} invalid: {mark_e:#}",
                            vres.height
                        ),
                    }
                }
                return match retire_thread_shutdown(&mut _retire_dispatcher, &retire_err) {
                    Ok(()) => Err(e),
                    Err(e2) => Err(e2),
                };
            }
        }
        drop(vres.bip30_post);
        if bip34_hash_matches
            && !bip30_index_dropped
            && blvm_protocol::bip_validation::bip30_lookup_skippable(
                consensus_network,
                vres.height.saturating_add(1),
                true,
            )
        {
            bip30_index.clear();
            bip30_index.shrink_to_fit();
            bip30_index_dropped = true;
            info!(
                "[IBD] height-in-coinbase block matched at h={} — cleared duplicate-coinbase index",
                vres.height
            );
        }
        // R-359: fold whatever MuHash subs have arrived, in height order (non-blocking).
        if muhash_fold_active {
            muhash_fold_ready(&mut muhash_folder, &muhash_rx, &ibd_muhash_accumulator);
        }
        // Gap replay defers checkpoint export to tip — advance GC fence periodically so
        // disk/memory compactions can cancel spent pairs (otherwise GC'd 0 merges stall BPS).
        // R-352: the same applies between sparse periodic exports (100k apart): let the
        // fence follow validation whenever no export scan is running, so spends after the
        // last export stay GC-able and the cold journal does not force exports back to 10k.
        let commit_mode = utxo_engine.as_ref().is_some_and(|db| db.commit_mode());
        if !commit_mode && utxo_engine.is_some() && next_height > 0 && next_height % 10_000 == 0 {
            let gap_replay = engine_gap_export_defer_until.is_some_and(|until| next_height < until);
            if gap_replay {
                crate::storage::ibd_engine::advance_gc_fence_to(next_height as i32);
            } else {
                let export_active = crate::node::parallel_ibd::IBD_CHECKPOINT_EXPORT_ACTIVE
                    .load(std::sync::atomic::Ordering::Acquire);
                crate::storage::ibd_engine::advance_gc_fence_between_exports(
                    next_height as i32,
                    export_active,
                );
            }
        }
        let mut deferred_commit_persist_tip = false;
        if let Some(ref dur) = engine_durability
            && next_height > 0
            && next_height % dur.muhash_persist_interval == 0
        {
            let gap_replay = engine_gap_export_defer_until.is_some_and(|until| next_height < until);
            if !gap_replay && muhash_fold_active {
                // R-359 barrier: the persisted running state must be exactly blocks ≤ h.
                if let Err(e) = muhash_fold_through(
                    &mut muhash_folder,
                    &muhash_rx,
                    &ibd_muhash_accumulator,
                    next_height,
                ) {
                    return match retire_thread_shutdown(&mut _retire_dispatcher, &retire_err) {
                        Ok(()) => Err(e),
                        Err(e2) => Err(e2),
                    };
                }
                let running = ibd_muhash_accumulator.lock().serialize_running_state();
                if let Err(e) = storage_clone
                    .chain()
                    .persist_ibd_utxo_muhash_running_only(&running)
                {
                    warn!(
                        "IBD engine: failed to persist incremental MuHash at h={next_height}: {e:#}"
                    );
                }
            }
            let in_commit_mode = utxo_engine.as_ref().is_some_and(|db| db.commit_mode());
            let persist_tip = !gap_replay || next_height % 10_000 == 0;
            // In commit_mode, defer persisting engine_validation_tip until after
            // storage.flush() + db.seal_commit() succeed so crash recovery never sees
            // a validation tip ahead of the durable commit slot.
            if in_commit_mode {
                deferred_commit_persist_tip = persist_tip;
            } else if persist_tip
                && let Err(e) = storage_clone
                    .chain()
                    .persist_engine_validation_tip(next_height)
            {
                warn!("IBD engine: failed to persist validation tip at h={next_height}: {e:#}");
            }
        }
        let validation_time = vres.elapsed;
        super::ms_breakdown::note_engine(
            vres.engine_append_ms,
            vres.view_build_ms,
            validation_time.as_millis() as u64,
        );
        // vres.result carries only Option<UtxoDelta> — tx ids are not propagated.
        let validation_result = vres.result;
        // R-361: the undo log either rides into `pending_blocks` (flush path) or goes to the
        // `ibd-drop` thread with the block (skip path) — never freed on this thread.
        let mut undo_log_opt = Some(vres.undo_log);
        // P1: commit sealing runs asynchronously on `ibd-commit-seal` every N blocks / T secs
        // after block bodies are flushed to storage (never synchronously per block here).
        let commit_persist_tip_for_block = deferred_commit_persist_tip;

        #[cfg(feature = "profile")]
        let ibd_log_this_height =
            ibd_blocked_log && ibd_profile_height_matches_sample(ibd_profile_sample, next_height);
        #[cfg(feature = "profile")]
        if ibd_log_this_height {
            blvm_protocol::profile_log!(
                "[IBD_VALIDATION] height={} phase=start (validate+suggested sync)",
                next_height
            );
        }

        // === STAGE + RETIRE ===
        let (sync_ms, evict_ms, utxo_flush_batch, rss_pressure, apply_utxo_ms, validation_result) =
            match validation_result {
                Ok(utxo_delta_opt) => {
                    // Engine mode: UTXO state lives in `UtxoDatabase`; legacy staged deltas and
                    // incremental commitments are skipped (commitments rebuilt post-IBD).
                    let _ = utxo_delta_opt;
                    // P9: Advance opt-in RAM UTXO hash index in strict consensus-validated height order.
                    if let Some(ref db) = utxo_engine {
                        db.retire_ram_index_through(next_height as i32);
                    }
                    // The retire thread only publishes. Sending Arc<Block> would pin every
                    // in-flight body on the retire channel during local replay.
                    let retire_blocks_buf = Vec::new();
                    let retire_block = None;
                    if _retire_dispatcher
                        .send(IbdRetireWork {
                            height: next_height,
                            blocks_buf: retire_blocks_buf,
                            block: retire_block,
                        })
                        .is_err()
                    {
                        return match retire_thread_shutdown(&mut _retire_dispatcher, &retire_err) {
                            Ok(()) => Err(anyhow::anyhow!(
                                "IBD retire thread stopped (failed to send retire work at height {next_height})"
                            )),
                            Err(e) => Err(e),
                        };
                    }
                    (
                        0u64,
                        0u64,
                        None::<PendingFlushPackage>,
                        false,
                        0u64,
                        Ok(None::<UtxoDelta>),
                    )
                }
                Err(e) => (0u64, 0u64, None, false, 0u64, Err(e)),
            };

        let utxo_base_tune_ms = utxo_base_tune_ms_holder;
        let gap_fill_ms = feeder_stall_started
            .take()
            .map(|t| t.elapsed().as_millis() as u64)
            .unwrap_or(0);

        // Lock-free pressure read: retire thread publishes the latest level via
        // `publish_ibd_pressure` after each `should_flush`. Avoids serializing on `mem_mtx`,
        // which retire holds across the heavy apply+evict+flush sequence (the contention
        // there capped dispatcher throughput far below worker capacity at h>300k).
        let ibd_pressure = memory::ibd_pressure_level_snapshot();

        // Prefetch lookahead: EMA on utxo-base build time (no /proc); widen when supplement is slow.
        let ms = utxo_base_tune_ms as f64;
        let ema = match prefetch_base_ema {
            None => {
                prefetch_base_ema = Some(ms);
                ms
            }
            Some(prev) => {
                let n = prev * (63.0 / 64.0) + ms * (1.0 / 64.0);
                prefetch_base_ema = Some(n);
                n
            }
        };
        let mut target = nominal_prefetch_lookahead;
        if ema > 12.0 {
            target = (nominal_prefetch_lookahead + 32).min(128);
        } else if ema > 8.0 {
            target = (nominal_prefetch_lookahead * 4 / 3).min(128);
        } else if ema > 5.0 {
            target = (nominal_prefetch_lookahead + 16).min(128);
        } else if ema < 0.75 && blocks_synced > 1_000 {
            target = nominal_prefetch_lookahead.saturating_sub(8).max(48);
        }
        let with_pressure = dynamic_prefetch_lookahead(ibd_pressure, target);
        utxo_prefetch_lookahead_live.store(with_pressure, Ordering::Relaxed);

        // V2: no pipelined sync (overlay delta applied directly).

        #[cfg(feature = "profile")]
        if ibd_log_this_height {
            blvm_protocol::profile_log!(
                "[IBD_VALIDATION] height={} phase=end utxo_base_ms={} validation_ms={} apply_utxo_ms={} apply_pending_ms={} sync_ms={} evict_ms={}",
                next_height,
                utxo_base_ms,
                validation_time.as_millis(),
                apply_utxo_ms,
                apply_pending_ms,
                sync_ms,
                evict_ms
            );
            if apply_pending_ms > 2 {
                blvm_protocol::profile_log!(
                    "[IBD_BLOCKED] phase=apply_pending height={} duration_ms={} (pending_writes/flushing scan for cache hits)",
                    next_height,
                    apply_pending_ms
                );
            }
            if sync_ms > 5 {
                blvm_protocol::profile_log!(
                    "[IBD_BLOCKED] phase=sync_await height={} duration_ms={} (validation waited for previous block sync+evict)",
                    next_height,
                    sync_ms
                );
            }
        }
        if let Err(ref e) = validation_result {
            error!(
                "Failed to prefetch/validate block at height {}: {}",
                next_height, e
            );
        }

        match validation_result {
            Ok(_utxo_delta) => {
                // Sync/evict already done in block_in_place; UTXO retire runs on `ibd-retire`.
                blocks_synced += 1;
                let n_txs = block_arc.transactions.len();
                let n_inputs: usize = block_arc
                    .transactions
                    .iter()
                    .map(|tx| tx.inputs.len())
                    .sum();

                // BIP113 window: advanced at dispatch (R-365), not here.
                // Skip writing blocks already on disk (contiguous replay cap or sparse per-height
                // body). Re-serializing into heed3 during local gap replay caused redundant heap
                // alloc + LMDB write pressure when probe_confirmed_body_height returned 0.
                // R-360: timed (`drain_skipchk_sum`) — LMDB body probe per block (`block_hash`
                // already computed once at the top of the drain step).
                let t_drain_skipchk = std::time::Instant::now();
                let prune_horizon = if incremental_prune_window == 0 {
                    0
                } else {
                    super::local_block::ibd_prune_horizon(
                        super::live_header_tip(),
                        effective_end_height(),
                        incremental_prune_window,
                    )
                };
                super::local_block::publish_ibd_prune_horizon(prune_horizon);
                if incremental_prune_window > 0
                    && prune_horizon > 0
                    && next_height < prune_horizon
                    && next_height % 10_000 == 0
                {
                    info!(
                        "[IBD_PRUNE_PERSIST_SKIP] h={next_height} horizon={prune_horizon} window={incremental_prune_window}"
                    );
                }
                let read_from_disk = super::local_block::take_block_read_from_disk(next_height);
                let persisted_by_lane =
                    super::local_block::take_block_persisted_by_lane(next_height, &block_hash);
                let already_persisted = super::local_block::should_skip_block_store_write_loaded(
                    blockstore.as_ref(),
                    next_height,
                    &block_hash,
                    local_replay_max_height,
                    prune_horizon,
                    super::local_block::disk_load_covers(next_height)
                        || read_from_disk
                        || persisted_by_lane,
                )
                .unwrap_or(false);
                let drain_skipchk_us = t_drain_skipchk.elapsed().as_micros() as u64;
                if next_height == local_replay_max_height + 1 && local_replay_max_height > 0 {
                    info!(
                        "IBD: local replay complete at height {} — resuming block store writes \
                         for network-sourced blocks",
                        next_height
                    );
                }
                if utxo_engine.is_some()
                    && let Some(until) = engine_gap_export_defer_until
                    && next_height == until.saturating_add(1)
                    && until >= start_height
                {
                    info!(
                        "[IBD_ENGINE_REPLAY] validation passed gap target h={until} \
                                 at h={next_height} — download-led sync / checkpoint export active"
                    );
                }
                // DIAGNOSTIC: sample Arc strong_count before pushing to pending_blocks.
                // Expected: 2 (entry.block_arc + block_arc) when retire thread has already
                // consumed IbdRetireWork, or 3 if IbdRetireWork is still in-flight.
                // Higher counts mean additional undiscovered holders → log them.
                if next_height % 5000 == 0 {
                    let sc = Arc::strong_count(&block_arc);
                    info!(
                        "[ARC_BLOCK_SC] h={next_height} strong_count={sc} skip={skip_storage} already_persisted={already_persisted}"
                    );
                }
                let undo_floor = super::local_block::ibd_undo_floor(
                    super::live_header_tip(),
                    effective_end_height(),
                    ibd_undo_window,
                );
                super::local_block::publish_ibd_undo_floor(undo_floor);
                let persist_undo =
                    super::local_block::should_persist_ibd_undo(next_height, undo_floor);
                if !skip_storage && !already_persisted {
                    pending_storage_bytes =
                        pending_storage_bytes.saturating_add(feeder_est_bytes as u64);
                    let undo_for_flush = if persist_undo {
                        undo_log_opt
                            .take()
                            .unwrap_or_else(blvm_consensus::reorganization::BlockUndoLog::new)
                    } else {
                        // Leave undo_log_opt for `ibd-drop` off the coordinator thread.
                        blvm_consensus::reorganization::BlockUndoLog::new()
                    };
                    pending_blocks.push((
                        block_arc,
                        Arc::clone(&witnesses_storage),
                        next_height,
                        undo_for_flush,
                    ));
                    pending_blocks_count_atomic.store(pending_blocks.len(), Ordering::Relaxed);
                    pending_blocks_bytes_atomic
                        .store(pending_storage_bytes as usize, Ordering::Relaxed);
                } else {
                    let undo_for_seal_opt = if commit_seal_worker.as_ref().is_some_and(|w| {
                        w.is_due(next_height) || next_height >= effective_end_height()
                    }) {
                        Some(
                            undo_log_opt
                                .as_ref()
                                .cloned()
                                .unwrap_or_else(blvm_consensus::reorganization::BlockUndoLog::new),
                        )
                    } else {
                        None
                    };
                    // The body was stored before this connect, so the flush that writes
                    // undo never runs. Keep the undo this connect just built within the
                    // reorg/undo horizon so a tip reorg can disconnect the block.
                    // Below the prune horizon or undo floor, skip historical undo writes.
                    #[cfg(feature = "production")]
                    if already_persisted
                        && persist_undo
                        && next_height > verified_skip_undo_floor
                        && !super::local_block::height_below_prune_horizon(
                            next_height,
                            prune_horizon,
                        )
                    {
                        let Some(undo) = undo_log_opt.take() else {
                            return Err(anyhow::anyhow!(
                                "connected height {next_height} has no undo log; not advancing the tip"
                            ));
                        };
                        pending_skip_undos.push((block_hash, undo));
                        if pending_skip_undos.len() >= SKIP_UNDO_BATCH {
                            skip_undo_flusher.submit(&mut pending_skip_undos)?;
                        }
                    }
                    if let (Some(worker), Some(undo_for_seal)) =
                        (commit_seal_worker.as_ref(), undo_for_seal_opt)
                    {
                        // Durability ordering: drain and sync pending skip-path undo
                        // logs (including `rev*.dat` fdatasync) before sealing `next_height`.
                        #[cfg(feature = "production")]
                        skip_undo_flusher.sync(&mut pending_skip_undos)?;
                        let tip_hash = blockstore.get_block_hash(block_arc.as_ref());
                        worker.record_already_durable(CommitSealJob {
                            height: next_height,
                            tip_hash,
                            undo_log: undo_for_seal,
                            persist_tip: commit_persist_tip_for_block,
                            muhash: seal_muhash_snapshot(
                                muhash_fold_active,
                                &muhash_folder,
                                &ibd_muhash_accumulator,
                                next_height,
                            ),
                        });
                    }
                    // Skip path: body already on disk, so `do_flush_to_storage` (and its
                    // `update_tip`) never runs. Without advancing `chain_info` here, durable tip
                    // stays stuck (observed: tip=236160 while validation reached ~496k with
                    // `already_persisted=true`), watermark refuses past tip, and resume rewinds
                    // to min(tip, watermark). Advance tip periodically on the skip path.
                    // F-C2: also every block in the last 1024 of the IBD range (live: tip stuck
                    // at 957632 with end=957804 — no %1000 boundary in that window).
                    if already_persisted
                        && super::should_advance_tip_on_skip_path(
                            next_height,
                            effective_end_height(),
                        )
                    {
                        // R-362: timed as `drain_tipskip_sum`. The heed3 `force_sync` that used
                        // to run here (an fsync of every dirty body page since the last one)
                        // is handed to `ibd-tip-sync`; `update_tip` stays inline.
                        let t_tipskip = Instant::now();
                        let durable = storage_clone
                            .chain()
                            .get_height()
                            .ok()
                            .flatten()
                            .unwrap_or(0);
                        if next_height > durable {
                            // Undo for this tip must be durable before chain_info moves.
                            #[cfg(feature = "production")]
                            skip_undo_flusher.sync(&mut pending_skip_undos)?;
                            storage_clone
                                .ensure_parent_chainwork(&block_arc.header, next_height)?;
                            if let Err(e) = storage_clone.chain().update_tip(
                                &block_hash,
                                &block_arc.header,
                                next_height,
                            ) {
                                warn!(
                                    "[IBD_TIP_SKIP] failed to advance chain_info tip {} → {}: {e:#}",
                                    durable, next_height
                                );
                            } else {
                                let sync_mode = if tip_syncer.request(next_height) {
                                    "bg"
                                } else if let Err(e) = storage_clone.flush() {
                                    warn!(
                                        "[IBD_TIP_SKIP] tip advanced to {} but flush failed: {e:#}",
                                        next_height
                                    );
                                    "inline-failed"
                                } else {
                                    "inline"
                                };
                                if next_height % 1_000 == 0
                                    || next_height.saturating_add(64) > effective_end_height()
                                {
                                    // Log every 1k as before; near tip log every 64 to avoid spam.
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
                    // Skip path: block_arc is not moved; force explicit drop NOW so entry.block_arc
                    // is the sole remaining reference. Confirms no leak from this scope.
                    if next_height % 5000 == 0 {
                        info!(
                            "[ARC_BLOCK_SKIP] h={next_height} block_arc dropped (already_persisted={already_persisted} skip={skip_storage})"
                        );
                    }
                    drop(block_arc);
                    // After explicit drop: only entry.block_arc (1 ref) should remain.
                    // If strong_count > 1 here: something else still holds the block.
                    if next_height % 5000 == 0 {
                        let sc_after = Arc::strong_count(&entry.block_arc);
                        info!(
                            "[ARC_BLOCK_ENTRY_SC] h={next_height} sc_after_block_arc_drop={sc_after}"
                        );
                    }
                }
                // R-361: `entry.block_arc` is the last reference on the skip path (and a
                // harmless extra one on the flush path). Its deallocation — thousands of tx /
                // script vectors — was the drain residual. Hand it, the witnesses and the
                // undo log to `ibd-drop`; the channel push is the only cost left here.
                {
                    let item = DeferredDrop {
                        block: Arc::clone(&entry.block_arc),
                        witnesses: Arc::clone(&entry.witnesses_storage),
                        undo_log: undo_log_opt.take(),
                    };
                    // Release this scope's refs first so the dropper's clones are the last
                    // ones (`entry` has no reads after this point). When the dropper is off,
                    // `send` drops `item` inline — the R-360 behaviour.
                    drop(witnesses_storage);
                    drop(entry);
                    let _ = deferred_dropper.send(item);
                }

                // Update shared validation height (allows download workers to track progress)
                validation_height.store(next_height, Ordering::Relaxed);
                let gc_height =
                    super::local_block::ibd_prune_gc_height(next_height, incremental_prune_window);
                // Far below the keep window there is no body to retain. The lookup
                // and delete take the LMDB writer on this thread; resume12 spent
                // the validation clock there while GAP_PERSIST held that writer.
                let gc_far_below_horizon = super::local_block::published_prune_horizon()
                    > gc_height.saturating_add(incremental_prune_window);
                if gc_height > 0 && !gc_far_below_horizon {
                    match super::local_block::gc_pruned_window_gap_persist(
                        blockstore.as_ref(),
                        gc_height,
                    ) {
                        Ok(true) if gc_height.is_multiple_of(10_000) => {
                            info!(
                                "[IBD_PRUNE_GAP_GC] removed body+witness h={gc_height} validated={next_height} window={incremental_prune_window}"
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

                // Pure-function variants: pressure-scaled values from the captured base + budget.
                // No `mem_mtx` acquisition on the per-block hot path.
                let flush_interval_live = MemoryGuard::storage_flush_interval_live_for(
                    storage_flush_interval,
                    ibd_pressure,
                );
                let byte_cap = MemoryGuard::storage_flush_pending_bytes_pressure_cap_for(
                    ibd_budget_mb,
                    ibd_pressure,
                );
                let pressure_min_blocks =
                    MemoryGuard::storage_flush_pressure_min_blocks(flush_interval_live);
                let flush_by_interval = pending_blocks.len() >= flush_interval_live;
                let flush_by_pressure_bytes = byte_cap.is_some_and(|cap| {
                    pending_storage_bytes >= cap && pending_blocks.len() >= pressure_min_blocks
                });
                // R-360: timed (`drain_flush_sum`) — reap + decide + spawn of the block flush.
                let t_drain_flush = std::time::Instant::now();
                // Non-blocking reap: collect any completed flush handles so we
                // don't join on the hot path. Errors are propagated immediately.
                {
                    let mut i = 0;
                    while i < flush_handles.len() {
                        if flush_handles[i].is_finished() {
                            let handle = flush_handles.remove(i).unwrap();
                            block_flush_in_flight.fetch_sub(1, Ordering::Relaxed);
                            match handle.join() {
                                Ok(Ok(())) => {}
                                Ok(Err(e)) => {
                                    return match retire_thread_shutdown(
                                        &mut _retire_dispatcher,
                                        &retire_err,
                                    ) {
                                        Ok(()) => Err(e),
                                        Err(e2) => Err(e2),
                                    };
                                }
                                Err(e) => {
                                    return match retire_thread_shutdown(
                                        &mut _retire_dispatcher,
                                        &retire_err,
                                    ) {
                                        Ok(()) => Err(anyhow::anyhow!(
                                            "Block storage flush thread panicked: {e:?}"
                                        )),
                                        Err(e2) => Err(e2),
                                    };
                                }
                            }
                        } else {
                            i += 1;
                        }
                    }
                }

                let (flush_ms, flushed_block_count) = if !skip_storage
                    && (flush_by_interval || flush_by_pressure_bytes)
                {
                    let flush_start = std::time::Instant::now();
                    // Non-blocking slot check: if all flush slots are still in-flight,
                    // skip this flush cycle — pending_blocks accumulates for one more
                    // interval.  The reap above already collected any finished handles.
                    // Hard overflow guard: if pending has grown to 4× the nominal
                    // flush interval (i.e. flushes have been slow for many blocks),
                    // do a single logged join to free a slot rather than letting
                    // pending_blocks grow without bound.
                    if flush_handles.len() >= max_block_flushes_in_flight {
                        let hard_overflow =
                            pending_blocks.len() >= flush_interval_live.saturating_mul(4);
                        if !hard_overflow {
                            // Slot busy, defer flush — validation keeps running.
                            debug!(
                                "[IBD_DEBUG] Block {}: deferring block flush (in_flight={}, pending={})",
                                next_height,
                                flush_handles.len(),
                                pending_blocks.len()
                            );
                            (0u64, 0usize)
                        } else {
                            // Hard overflow: join the oldest in-flight flush so we can
                            // spawn another. Silent defer here left chain_tip hundreds of
                            // thousands of blocks behind validation (resume reset to h=1).
                            warn!(
                                "[IBD] Block flush backpressure at h={}: joining in-flight flush \
                                 (pending={} ≥ 4×interval={})",
                                next_height,
                                pending_blocks.len(),
                                flush_interval_live.saturating_mul(4),
                            );
                            if let Some(handle) = flush_handles.pop_front() {
                                match handle.join() {
                                    Ok(Ok(())) => {}
                                    Ok(Err(e)) => {
                                        return match retire_thread_shutdown(
                                            &mut _retire_dispatcher,
                                            &retire_err,
                                        ) {
                                            Ok(()) => Err(e),
                                            Err(e2) => Err(e2),
                                        };
                                    }
                                    Err(e) => {
                                        return match retire_thread_shutdown(
                                            &mut _retire_dispatcher,
                                            &retire_err,
                                        ) {
                                            Ok(()) => Err(anyhow::anyhow!(
                                                "Block storage flush thread panicked: {e:?}"
                                            )),
                                            Err(e2) => Err(e2),
                                        };
                                    }
                                }
                            }
                            // Slot free — fall through by re-checking below would need
                            // restructuring; spawn immediately now.
                            let to_flush = std::mem::take(&mut pending_blocks);
                            pending_storage_bytes = 0;
                            pending_blocks_count_atomic.store(0, Ordering::Relaxed);
                            pending_blocks_bytes_atomic.store(0, Ordering::Relaxed);
                            let to_flush_count = to_flush.len();
                            let seal_after_flush = commit_seal_worker.as_ref().and_then(|w| {
                                let hook = w.flush_hook()?;
                                let (blk, _, h, undo) = to_flush.last()?;
                                Some((
                                    hook,
                                    CommitSealJob {
                                        height: *h,
                                        tip_hash: blockstore.get_block_hash(blk.as_ref()),
                                        undo_log: undo.clone(),
                                        persist_tip: true,
                                        muhash: seal_muhash_snapshot(
                                            muhash_fold_active,
                                            &muhash_folder,
                                            &ibd_muhash_accumulator,
                                            *h,
                                        ),
                                    },
                                ))
                            });
                            let blockstore_clone = Arc::clone(&blockstore);
                            let storage_for_flush = storage_clone.clone();
                            flush_handles.push_back(std::thread::spawn(move || {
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
                            block_flush_in_flight.fetch_add(1, Ordering::Relaxed);
                            (flush_start.elapsed().as_millis() as u64, to_flush_count)
                        }
                    } else {
                        // UTXO flushes run in parallel (fire-and-forget); no barrier here.
                        // On crash, min(chain_tip, watermark) rewinds to the last safe point.
                        let to_flush = std::mem::take(&mut pending_blocks);
                        pending_storage_bytes = 0;
                        pending_blocks_count_atomic.store(0, Ordering::Relaxed);
                        pending_blocks_bytes_atomic.store(0, Ordering::Relaxed);
                        let seal_after_flush = commit_seal_worker.as_ref().and_then(|w| {
                            let hook = w.flush_hook()?;
                            let (blk, _, h, undo) = to_flush.last()?;
                            Some((
                                hook,
                                CommitSealJob {
                                    height: *h,
                                    tip_hash: blockstore.get_block_hash(blk.as_ref()),
                                    undo_log: undo.clone(),
                                    persist_tip: true,
                                    muhash: seal_muhash_snapshot(
                                        muhash_fold_active,
                                        &muhash_folder,
                                        &ibd_muhash_accumulator,
                                        *h,
                                    ),
                                },
                            ))
                        });
                        let blockstore_clone = Arc::clone(&blockstore);
                        let storage_for_flush = storage_clone.clone();
                        let to_flush_count = to_flush.len();
                        #[cfg(feature = "profile")]
                        if ibd_profile
                            && ibd_profile_height_matches_sample(ibd_profile_sample, next_height)
                        {
                            blvm_protocol::profile_log!(
                                "[IBD_BLOCK_FLUSH_SPAWN] height={} blocks={} in_flight={}",
                                next_height,
                                to_flush_count,
                                flush_handles.len(),
                            );
                        }
                        flush_handles.push_back(std::thread::spawn(move || {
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
                        block_flush_in_flight.fetch_add(1, Ordering::Relaxed);
                        let flush_elapsed = flush_start.elapsed().as_millis() as u64;
                        debug!(
                            "[IBD_DEBUG] Block {}: spawned block storage flush (blocks={}, in_flight={}, await_took={}ms)",
                            next_height,
                            to_flush_count,
                            flush_handles.len(),
                            flush_elapsed
                        );
                        (flush_elapsed, to_flush_count)
                    } // close inner else { slot available }
                } else {
                    (0, 0)
                };
                super::ms_breakdown::note_drain_split_us(
                    drain_skipchk_us,
                    t_drain_flush.elapsed().as_micros() as u64,
                );
                if !skip_storage && pending_blocks.is_empty() && flush_ms > 0 {
                    debug!(
                        "Started async flush ({} blocks, interval_live={}, pressure={:?}, by_bytes={}, {} in flight)",
                        flushed_block_count,
                        flush_interval_live,
                        ibd_pressure,
                        flush_by_pressure_bytes,
                        flush_handles.len()
                    );
                }

                // IBD Profiling: log per-block breakdown when enabled (profile feature)
                // Ready-queue: prefetch_await=0 by design (validation never awaits prefetch).
                #[cfg(feature = "profile")]
                if ibd_profile {
                    let prefetch_await_ms = 0u64; // Ready-queue: no prefetch_await
                    let val_ms = validation_time.as_millis() as u64;
                    let total_ms = prefetch_await_ms
                        + gap_fill_ms
                        + prefetch_ms
                        + utxo_base_ms
                        + val_ms
                        + apply_utxo_ms
                        + sync_ms
                        + evict_ms
                        + flush_ms;
                    let disk_total = prefetch_await_ms
                        + gap_fill_ms
                        + prefetch_ms
                        + sync_ms
                        + evict_ms
                        + flush_ms;
                    let should_log =
                        ibd_profile_height_matches_sample(ibd_profile_sample, next_height)
                            || (ibd_disk_profile
                                && (prefetch_await_ms > 0
                                    || gap_fill_ms > 0
                                    || prefetch_ms > 0
                                    || sync_ms > 0
                                    || evict_ms > 0))
                            || (ibd_profile_slow_ms > 0
                                && (prefetch_await_ms >= ibd_profile_slow_ms
                                    || gap_fill_ms >= ibd_profile_slow_ms
                                    || prefetch_ms >= ibd_profile_slow_ms
                                    || utxo_base_ms >= ibd_profile_slow_ms
                                    || val_ms >= ibd_profile_slow_ms
                                    || apply_utxo_ms >= ibd_profile_slow_ms
                                    || sync_ms >= ibd_profile_slow_ms
                                    || evict_ms >= ibd_profile_slow_ms
                                    || flush_ms >= ibd_profile_slow_ms));
                    if should_log && total_ms > 0 {
                        blvm_protocol::profile_log!(
                            "[IBD_PROFILE] height={} total_ms={} append_ms={} complete_ms={} prefetch_await={} gap_fill={} prefetch={} utxo_base={} validation={} apply_utxo={} sync={} evict={} flush_coord={} disk_total={} txs={} inputs={}",
                            next_height,
                            total_ms,
                            vres.engine_append_ms,
                            vres.engine_complete_ms,
                            prefetch_await_ms,
                            gap_fill_ms,
                            prefetch_ms,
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
                        let (dl, ch, ev, _ph) = ibd_store_v2_for_validation.stats();
                        let utxo_stats = (ibd_store_v2_for_validation.len(), dl, ch, ev);
                        blvm_protocol::profile_log!(
                            "[IBD_PIPELINE] height={} utxo_flush={} block_flush={} pending={} utxo_cache={} disk_loads={} cache_hits={} evictions={}",
                            next_height,
                            utxo_flush_handles.lock().len(),
                            flush_handles.len(),
                            pending_blocks.len(),
                            utxo_stats.0,
                            utxo_stats.1,
                            utxo_stats.2,
                            utxo_stats.3
                        );
                    }
                }
            }
            Err(e) => {
                #[cfg(feature = "production")]
                let _ = skip_undo_flusher.close_and_join(&mut pending_skip_undos);
                for handle in utxo_flush_handles.lock().drain(..) {
                    let _ = handle.join();
                }
                for handle in flush_handles.drain(..) {
                    let _ = handle.join();
                }
                if !skip_storage && !pending_blocks.is_empty() {
                    let _ = parallel_ibd.flush_pending_blocks_with_opts(
                        &blockstore,
                        Some(&storage_clone),
                        &mut pending_blocks,
                        IbdBlockFlushOpts::shutdown_sync(),
                    );
                }
                error!("Failed to validate block at height {}: {}", next_height, e);
                if e.to_string().contains("prev_block_hash does not match")
                    && let Ok(true) =
                        crate::node::parallel_ibd::headers::discard_nonextending_successor(
                            blockstore.as_ref(),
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
                        blockstore.get_hash_by_height(next_height - 1),
                    ) {
                        (Some((txid, vout)), Ok(Some(parent_hash))) => {
                            match blockstore.get_block(&parent_hash) {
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
                                    {
                                        use anyhow::Context;
                                        Err::<(), _>(e)
                                            .context(
                                                crate::storage::ibd_autorepair::DOUBLE_SPEND_OF_CONNECTED_BLOCK,
                                            )
                                            .unwrap_err()
                                    }
                                }
                                _ => e,
                            }
                        }
                        _ => e,
                    }
                } else {
                    e
                };
                let failed_hash = blockstore.get_block_hash(block_arc.as_ref());
                let e = {
                    let data_dir = storage_clone.data_dir();
                    let facts = if let Some(db) = utxo_engine.as_deref() {
                        let before = i32::try_from(next_height).unwrap_or(i32::MAX);
                        let parsed = crate::storage::ibd_autorepair::utxo_miss_prevout(&e).map(
                            |(txid, vout)| {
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
                                let prior =
                                    crate::storage::ibd_autorepair::earlier_input_spends_prevout(
                                        block_arc.as_ref(),
                                        &txid,
                                        vout,
                                    );
                                (live, bypass, prior, key)
                            },
                        );
                        if muhash_fold_active {
                            muhash_fold_ready(
                                &mut muhash_folder,
                                &muhash_rx,
                                &ibd_muhash_accumulator,
                            );
                        }
                        let running = if muhash_fold_active {
                            let parent = next_height.saturating_sub(1);
                            if next_height > 0 && muhash_folder.folded_through() >= parent {
                                Some(ibd_muhash_accumulator.lock().serialize_running_state())
                            } else {
                                None
                            }
                        } else {
                            None
                        };
                        let running_bytes = running.as_ref().map(|b| b.as_slice());
                        let integrity_ok = db.missing_input_engine_intact(running_bytes);
                        let muhash_corroborated =
                            db.missing_input_muhash_corroborated(running_bytes);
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
                        &storage_clone,
                        blockstore.as_ref(),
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
                    && let Some(dir) = storage_clone.data_dir()
                    && let Err(flag_e) =
                        crate::storage::ibd_autorepair::set_ibd_utxo_repair_flag(&dir)
                {
                    warn!("Could not write IBD UTXO repair marker: {flag_e}");
                }
                // Re-derive input keys ONLY on error: the dispatcher hot-path no longer
                // recomputes them per-block. dump_failed_block diagnostics still need the
                // full key list, so build it here.
                block_input_keys_into_filtered(block_arc.as_ref(), &mut keys_v2_buf);
                // Diagnostic: workers now build views, so we can't peek the worker's snapshot.
                // Re-resolve from the cache to flag keys absent at this moment in time.
                if let Some(db) = utxo_engine.as_deref() {
                    let before = i32::try_from(next_height).unwrap_or(i32::MAX);
                    for k in keys_v2_buf.iter() {
                        let key = crate::storage::ibd_engine::types::to_output_key(k);
                        if !db.has_live_add_before(&key, before) {
                            error!(
                                "[IBD_MISSING_UTXO] height={} key={} in_engine=false",
                                next_height,
                                hex::encode(k),
                            );
                        }
                    }
                } else {
                    let store = &ibd_store_v2_for_validation;
                    for k in keys_v2_buf.iter() {
                        let in_cache = store.cache_get(k).is_some();
                        if !in_cache {
                            error!(
                                "[IBD_MISSING_UTXO] height={} key={} in_cache=false (not in IbdUtxoStore cache at error time)",
                                next_height,
                                hex::encode(k),
                            );
                        }
                    }
                }
                let utxo_for_dump = ibd_store_v2_for_validation.build_utxo_map(&keys_v2_buf);
                ParallelIBD::dump_failed_block(
                    parallel_ibd.config.dump_dir.as_deref(),
                    next_height,
                    block_arc.as_ref(),
                    witnesses_to_use,
                    &utxo_for_dump,
                    &e,
                );
                return match retire_thread_shutdown(&mut _retire_dispatcher, &retire_err) {
                    Ok(()) => Err(e),
                    Err(e2) => Err(e2),
                };
            }
        }

        // Yield to the runtime (config yield_interval, default 1000)
        // Allows download workers to progress; fewer yields = less validation interruption
        if yield_interval > 0 && blocks_synced % yield_interval == 0 {
            #[cfg(feature = "profile")]
            if ibd_profile && ibd_profile_height_matches_sample(ibd_profile_sample, next_height) {
                blvm_protocol::profile_log!(
                    "[IBD_YIELD] blocks_synced={} utxo_flush={} block_flush={} (yielding to runtime)",
                    blocks_synced,
                    utxo_flush_handles.lock().len(),
                    flush_handles.len()
                );
            }
            std::thread::yield_now();
        }

        // Engine mode: retire skips legacy UTXO-store pressure; poll RSS + compacter spill on
        // a tiered interval (faster when Critical/Emergency).
        if utxo_engine.is_some() && blocks_synced > 0 {
            let interval = engine_pressure_poll_interval(memory::ibd_pressure_level_snapshot());
            if blocks_synced % interval == 0 {
                memory::ibd_memory_pressure_maintenance(
                    &mem_mtx,
                    &max_ahead_live,
                    nominal_max_ahead,
                    storage_clone.as_ref(),
                    utxo_engine.as_deref(),
                );
            }
        }

        // Adaptive heap-trim block removed — mi_collect causes RSS inflation via page
        // abandonment churn. last_rss_mb / last_collect_block retained for future use.
        let _ = (last_rss_mb, last_collect_block);

        // Progress logging: early (1, 10, 100), then every 100 until 10k (so monitors/logs
        // aren't stuck showing ~99 for hundreds of blocks), then every 1000.
        let should_log = blocks_synced == 1
            || blocks_synced == 10
            || blocks_synced == 100
            || (blocks_synced > 100
                && blocks_synced < 10_000
                && blocks_synced % 100 == 0
                && blocks_synced % 1000 != 0)
            || (blocks_synced > 0 && blocks_synced % 1000 == 0);
        if should_log {
            // Don't show BPS at blocks 1, 10: elapsed includes header sync + handshake (~15-20s),
            // which makes rate look absurdly low (1/17 = 0.06 blocks/s). From block 100 we have
            // meaningful validation throughput to measure.
            let total_elapsed = validation_start.elapsed().as_secs_f64();
            let average_rate = if blocks_synced >= 100 && total_elapsed > 0.0 {
                blocks_synced as f64 / total_elapsed
            } else {
                0.0
            };
            // Recent rate: blocks since last status / time since last status. Shows actual burst vs wait.
            // When avg >> recent, we're mostly waiting (download bottleneck). When avg ≈ recent, pipeline is full.
            let blocks_since_last = blocks_synced.saturating_sub(last_log_blocks);
            let recent_elapsed = last_log_instant.elapsed().as_secs_f64();
            let recent_rate = if blocks_since_last > 0 && recent_elapsed > 0.01 {
                blocks_since_last as f64 / recent_elapsed
            } else {
                0.0
            };
            last_log_blocks = blocks_synced;
            last_log_instant = std::time::Instant::now();

            let remaining = effective_end_height().saturating_sub(next_height);
            // Use recent window rate for ETA when available: global average is inflated by
            // the trivially fast pre-SegWit empty blocks and gives a wildly optimistic ETA
            // once the node hits blocks with real UTXO/script work (h>100k).
            let eta_rate = if blocks_synced >= 1000 && recent_rate > 0.0 {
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
            // `buffer` is feeder occupancy only. Ahead parked in OrderedReadyBridge
            // (`bridge_pending`) is invisible here — B-1 printed buffer:0 with bridge p50=37.
            let buffer_size = feeder_state.0.lock().0.len();
            let bridge_pending = memory::BRIDGE_PENDING_COUNT.load(Ordering::Relaxed);

            // Show recent window as primary (current throughput); global avg as secondary context.
            let rate_str = if blocks_synced < 100 {
                "warming up (rate after block 100)".to_string()
            } else if blocks_synced >= 1000 && blocks_since_last > 0 {
                format!("{recent_rate:.1} blocks/s (avg since start: {average_rate:.1} blocks/s)")
            } else {
                format!("{average_rate:.1} blocks/s")
            };
            info!(
                "IBD: {} / {} ({:.1}%) - {} - buffer: {} - bridge: {} - ETA: {:.0}s",
                next_height,
                effective_end_height(),
                (next_height as f64 / effective_end_height() as f64) * 100.0,
                rate_str,
                buffer_size,
                bridge_pending,
                eta
            );
            super::ms_breakdown::maybe_emit(next_height, false);

            // Binder / slow-stretch attribution (default on; opt out BLVM_IBD_BINDER_LOG=0).
            // Correlates wall-tax dips (median instant ≫ wall) with supply vs engine.
            if binder_log_enabled() && blocks_synced >= 1000 && recent_rate > 0.0 {
                if recent_rate > peak_recent_rate {
                    peak_recent_rate = recent_rate;
                } else {
                    // Slow decay so a single cold window doesn't permanently lower the bar.
                    peak_recent_rate = peak_recent_rate * 0.995 + recent_rate * 0.005;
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
                    peak_recent_rate,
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
                // Slow stretch: recent ≪ peak (or absolute cold) after warm-up.
                let vs_peak = peak_recent_rate > 180.0
                    && recent_rate < peak_recent_rate * 0.55
                    && recent_rate < 280.0;
                let absolute_cold = recent_rate < 100.0 && peak_recent_rate >= 200.0;
                let throttle_ok = last_slow_stretch_log
                    .map(|t| t.elapsed() >= Duration::from_secs(5))
                    .unwrap_or(true);
                if (vs_peak || absolute_cold) && throttle_ok {
                    last_slow_stretch_log = Some(Instant::now());
                    let covering = super::IBD_TIP_COVERING.load(Ordering::Relaxed);
                    let inflight = super::IBD_TIP_IN_FLIGHT_RANGES.load(Ordering::Relaxed);
                    let tip_reorder = super::IBD_TIP_IN_REORDER.load(Ordering::Relaxed);
                    let pipe_recv0 = super::tip_stage::pipe_fill_recv0_streak();
                    warn!(
                        "[IBD_SLOW_STRETCH] h={} recent_bps={:.1} peak_bps={:.1} drop={:.0}% binder={} feeder={} holes={} contig={} await_ms={} gd_ewma_ms={:?} pressure={:?} failover={} covering={} inflight={} tip_reorder={} pipe_recv0={} — wall tax candidate",
                        next_height,
                        recent_rate,
                        peak_recent_rate,
                        if peak_recent_rate > 0.0 {
                            (1.0 - recent_rate / peak_recent_rate) * 100.0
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

            // Memory diagnostics: log RSS breakdown and data structure sizes
            if blocks_synced % 5000 == 0 {
                let (rss_kb, swap_kb) = {
                    #[cfg(target_os = "linux")]
                    {
                        let rss = std::fs::read_to_string("/proc/self/status")
                            .ok()
                            .and_then(|s| {
                                s.lines()
                                    .find(|l| l.starts_with("VmRSS:"))
                                    .and_then(|l| l.split_whitespace().nth(1))
                                    .and_then(|v| v.parse::<u64>().ok())
                            })
                            .unwrap_or(0);
                        let swap = std::fs::read_to_string("/proc/self/status")
                            .ok()
                            .and_then(|s| {
                                s.lines()
                                    .find(|l| l.starts_with("VmSwap:"))
                                    .and_then(|l| l.split_whitespace().nth(1))
                                    .and_then(|v| v.parse::<u64>().ok())
                            })
                            .unwrap_or(0);
                        (rss, swap)
                    }
                    #[cfg(not(target_os = "linux"))]
                    {
                        (0u64, 0u64)
                    }
                };
                let store_info = format!(
                    "utxo_cache={} pending={} inflight={} recent_prot={} spec_adds={}",
                    ibd_store_v2_for_validation.len(),
                    ibd_store_v2_for_validation.pending_len(),
                    ibd_store_v2_for_validation.in_flight_len(),
                    ibd_store_v2_for_validation.recently_accessed_len(),
                    spec_adds.len(),
                );
                info!(
                    "[MEM] h={} rss={}MB swap={}MB {} feeder={} threads={}",
                    next_height,
                    rss_kb / 1024,
                    swap_kb / 1024,
                    store_info,
                    buffer_size,
                    std::thread::available_parallelism()
                        .map(|n| n.get())
                        .unwrap_or(0)
                );
            }

            // BPS CSV for Core-comparable metrics (height,elapsed_sec) — same format as bitcoin-core-ibd-bench.sh
            if let Some(ref path) = ibd_bps_csv_path {
                let elapsed_sec = validation_start.elapsed().as_secs();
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
            if ibd_profile {
                blvm_protocol::profile_log!(
                    "[IBD_PREFETCH_STATS] height={} utxo_flush={} block_flush={}",
                    next_height,
                    utxo_flush_handles.lock().len(),
                    flush_handles.len()
                );
                if blocks_synced > 0 && blocks_synced % 5000 == 0 {
                    // IBD_UTXO_PATH: cumulative UTXO path stats for overlap/eviction analysis
                    let (dl, ch, ev, ph) = ibd_store_v2_for_validation.stats();
                    blvm_protocol::profile_log!(
                        "[IBD_UTXO_PATH] height={} disk_loads={} cache_hits={} evictions={} pending_hits={} cache_len={} (cumulative since start)",
                        next_height,
                        dl,
                        ch,
                        ev,
                        ph,
                        ibd_store_v2_for_validation.len()
                    );
                }
                if let Some((rss_mb, avail_mb)) = mem_mtx.lock().memory_diag() {
                    blvm_protocol::profile_log!(
                        "[IBD_DIAG] height={} rss_mb={} avail_mb={} utxo_flush={} block_flush={}",
                        next_height,
                        rss_mb,
                        avail_mb,
                        utxo_flush_handles.lock().len(),
                        flush_handles.len()
                    );
                }
            }
        }
    }

    // Drain skip-path undo before the tip sync thread observes chain_info.
    #[cfg(feature = "production")]
    skip_undo_flusher.close_and_join(&mut pending_skip_undos)?;
    #[cfg(not(feature = "production"))]
    let _ = &mut pending_skip_undos;
    super::local_block::publish_ibd_undo_floor(0);
    // Signal append thread (if any), then validation workers, then the retire thread.
    info!("IBD shutdown: signaling engine append / validation workers");
    // Close append queue + join before dropping valjob_tx so in-flight appends can enqueue.
    engine_append.close_and_join();
    drop(valjob_tx);
    // R-361: drain the deferred-drop queue before the workers are joined (frees are cheap;
    // this only guarantees no block outlives the loop).
    deferred_dropper.close_and_join();
    // R-362: finish any queued tip sync before the shutdown flushes below (they re-sync anyway).
    tip_syncer.close_and_join();
    for worker in _validate_workers {
        if let Err(e) = worker.join() {
            warn!("IBD validate worker join error: {:?}", e);
        }
    }
    for worker in _muhash_workers.drain(..) {
        if let Err(e) = worker.join() {
            warn!("IBD muhash worker join error: {:?}", e);
        }
    }
    // R-359 barrier: every drained block's MuHash sub is in `muhash_rx` now (all worker
    // senders are gone). Fold through the last drained height before any accumulator read.
    if muhash_fold_active {
        let last_drained = validation_height.load(Ordering::Relaxed);
        muhash_fold_through(
            &mut muhash_folder,
            &muhash_rx,
            &ibd_muhash_accumulator,
            last_drained,
        )?;
        info!(
            "IBD shutdown: MuHash folded through h={} (pending={})",
            muhash_folder.folded_through(),
            muhash_folder.pending_len()
        );
    }
    info!("IBD shutdown: validation workers joined; stopping retire thread");
    // Signal retire thread to finish, then take any last flush and join UTXO workers.
    retire_thread_shutdown(&mut _retire_dispatcher, &retire_err)?;
    info!("IBD shutdown: retire thread stopped");

    // Join retire-spawned UTXO commits before taking the final package so a slow thread
    // cannot hold the queue mutex while we enqueue shutdown work.
    let mut combined_shutdown_sub_mh =
        join_all_utxo_flush_handles(&utxo_flush_handles, "post-retire")?;

    // Final UTXO flush: drain remaining pending ops, then join all in-flight handles.
    // Collect sub-MuHash accumulators from all async threads (they ran without the global
    // mh_acc mutex) and fold them into the global accumulator before persisting the final
    // checkpoint.
    let mut shutdown_pkg_height: Option<u64> = None;
    // Keep a clone for the DELs phase of the two-phase commit (Arc internals, cheap clone).
    let mut shutdown_prepared_for_dels: Option<
        crate::storage::ibd_utxo_store::PreparedFlushPackage,
    > = None;
    if let Some(pkg) = ibd_store_v2_for_validation.take_remaining_flush_package() {
        shutdown_pkg_height = Some(pkg.max_block_height);
        info!(
            "IBD shutdown: final UTXO package height={} ops={}",
            pkg.max_block_height,
            pkg.ops.len()
        );
        let heights = Arc::clone(&pkg.heights);
        // Pre-compute muhash in the main thread (full rayon pool) before spawning commit thread.
        let prepared = pkg.prepare_for_disk(ibd_store_v2_for_validation.value_codec())?;
        drop(pkg);
        let mut local_mh = blvm_muhash::MuHash3072::new();
        ibd_store_v2_for_validation.compute_package_muhash(&prepared, &mut local_mh)?;
        // Keep a clone for the DELs phase (Phase 3 of two-phase commit).
        shutdown_prepared_for_dels = Some(prepared.clone());
        let store_clone = Arc::clone(&ibd_store_v2_for_validation);
        utxo_flush_handles
            .lock()
            .push_back(std::thread::spawn(move || {
                // Phase 1: ADDs only. Spends are written and synced before the watermark.
                store_clone.flush_prepared_package_adds_only(&prepared)?;
                store_clone.release_protected_heights(&heights);
                store_clone.note_utxo_flush_completed(prepared.max_block_height);
                Ok(local_mh)
            }));
    }
    combined_shutdown_sub_mh = combined_shutdown_sub_mh.multiply(&join_all_utxo_flush_handles(
        &utxo_flush_handles,
        "final-package",
    )?);
    // Fold all async threads' sub-accumulators into the global (multiply by identity is a no-op
    // so this is safe whether or not any handles had real muhash work to contribute).
    {
        let mut mh_guard = ibd_muhash_accumulator.lock();
        *mh_guard = std::mem::take(&mut *mh_guard).multiply(&combined_shutdown_sub_mh);
    }

    // ── Block store first ─────────────────────────────────────────────────────
    // Watermark / engine export must never advance past durable chain_tip. Join
    // in-flight block flushes and drain pending_blocks BEFORE persisting UTXO
    // watermark, including on SIGTERM incomplete-IBD exits.
    for handle in flush_handles.drain(..) {
        match handle.join() {
            Ok(Ok(())) => {}
            Ok(Err(e)) => return Err(e),
            Err(e) => {
                return Err(anyhow::anyhow!(
                    "Block storage flush thread panicked: {e:?}"
                ));
            }
        }
    }
    let final_commit_job = if commit_seal_worker.is_some() {
        pending_blocks
            .last()
            .map(|(blk, _, h, undo)| CommitSealJob {
                height: *h,
                tip_hash: blockstore.get_block_hash(blk.as_ref()),
                undo_log: undo.clone(),
                persist_tip: true,
                muhash: seal_muhash_snapshot(
                    muhash_fold_active,
                    &muhash_folder,
                    &ibd_muhash_accumulator,
                    *h,
                ),
            })
    } else {
        None
    };
    if !skip_storage && !pending_blocks.is_empty() {
        info!(
            "Flushing final {} pending blocks (before watermark)",
            pending_blocks.len()
        );
        parallel_ibd.flush_pending_blocks_with_opts(
            &blockstore,
            Some(&storage_clone),
            &mut pending_blocks,
            IbdBlockFlushOpts::shutdown_sync(),
        )?;
    }
    crate::node::reliability_decisions::shutdown_step(storage_clone.flush())
        .context("IBD shutdown: storage.flush after block drain failed")?;
    if let Some(mut worker) = commit_seal_worker.take() {
        worker.finish_and_seal(final_commit_job);
    }

    // Same order as a periodic checkpoint: spends are durable before the watermark.
    // A crash after the spend flush and before the watermark replays those blocks.
    // Height is clamped to durable block tip inside persist_ibd_utxo_flush_checkpoint.
    if let Some(max_height) = shutdown_pkg_height {
        let muhash_running = ibd_muhash_accumulator.lock().serialize_running_state();
        info!("IBD shutdown: flush_disk of ADDs before spends (height {max_height})");
        ibd_store_v2_for_validation.flush_disk()?;
        if let Some(ref dels_pkg) = shutdown_prepared_for_dels {
            ibd_store_v2_for_validation.flush_prepared_package_dels_only(dels_pkg)?;
            ibd_store_v2_for_validation.flush_disk()?;
        }
        info!("IBD shutdown: persisting UTXO checkpoint at height {max_height}");
        storage_clone
            .chain()
            .persist_ibd_utxo_flush_checkpoint(max_height, &muhash_running)?;
    }
    let last_validated = next_validation_height.saturating_sub(1);
    let shutdown_requested = crate::node::parallel_ibd::IBD_SHUTDOWN_REQUESTED
        .load(std::sync::atomic::Ordering::Acquire);
    if last_validated < effective_end_height() {
        if shutdown_requested {
            if let Some(ref db) = utxo_engine {
                db.flush_contiguous_length_sidecar();
            }
            let steps = if utxo_engine.is_some() {
                crate::node::reliability_decisions::shutdown_step(
                    storage_clone
                        .chain()
                        .persist_engine_validation_tip(last_validated),
                )
                .with_context(|| {
                    format!(
                        "IBD shutdown: failed to persist engine validation tip at h={last_validated}"
                    )
                })
                .and_then(|_| {
                    crate::node::reliability_decisions::shutdown_step(storage_clone.flush()).context(
                        "IBD shutdown: storage flush after engine resume hint failed",
                    )
                })
            } else {
                Ok(())
            };
            crate::node::reliability_decisions::clear_dirty_after_shutdown(steps, || {
                if let Some(data_dir) = storage_clone.data_dir() {
                    let engine_path = crate::config::ibd::ibd_engine_path(Some(data_dir.as_path()));
                    crate::storage::ibd_engine::clear_engine_dirty_flag(&engine_path);
                }
            })?;
            info!(
                "IBD shutdown: graceful stop at height {} (target {}); block store flushed",
                last_validated,
                effective_end_height()
            );
            return Ok(());
        }
        return Err(anyhow::anyhow!(
            "IBD incomplete: validated through height {} but need {}",
            last_validated,
            effective_end_height()
        ));
    }
    // Do not advance `ibd_utxo_watermark` from chain tip here. The engine export is the
    // durable UTXO height. Bumping from tip caused resume at height H with an empty or
    // partial snapshot → immediate `UTXO not found for input`.
    crate::node::reliability_decisions::clear_dirty_after_shutdown(
        crate::node::reliability_decisions::shutdown_step(ibd_store_v2_for_validation.flush_disk())
            .with_context(|| {
                format!(
                    "Failed to flush ibd_utxos memtable at final shutdown (height {last_validated})"
                )
            }),
        || {
            if let Some(ref db) = utxo_engine {
                db.flush_contiguous_length_sidecar();
            }
            if let Some(data_dir) = storage_clone.data_dir() {
                let engine_path = crate::config::ibd::ibd_engine_path(Some(data_dir.as_path()));
                crate::storage::ibd_engine::clear_engine_dirty_flag(&engine_path);
            }
            info!("IBD shutdown: validation loop complete");
        },
    )?;
    Ok(())
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct ProcStatusReport {
    rss_total_mb: u64,
    anon_mb: u64,
    file_mb: u64,
    vm_swap_mb: u64,
    os_threads: u64,
}

fn parse_proc_status_report(text: &str) -> ProcStatusReport {
    let mut out = ProcStatusReport::default();
    let parse_val = |line: &str| {
        line.split_whitespace()
            .nth(1)
            .and_then(|v| v.parse::<u64>().ok())
            .unwrap_or(0)
    };
    for line in text.lines() {
        if line.starts_with("VmRSS:") {
            out.rss_total_mb = parse_val(line) / 1024;
        } else if line.starts_with("RssAnon:") {
            out.anon_mb = parse_val(line) / 1024;
        } else if line.starts_with("RssFile:") {
            out.file_mb = parse_val(line) / 1024;
        } else if line.starts_with("VmSwap:") {
            out.vm_swap_mb = parse_val(line) / 1024;
        } else if line.starts_with("Threads:") {
            out.os_threads = parse_val(line);
        }
    }
    if out.anon_mb == 0 && out.rss_total_mb > 0 {
        out.anon_mb = out.rss_total_mb.saturating_sub(out.file_mb);
    }
    out
}

fn mem_report_smaps_enabled() -> bool {
    matches!(
        std::env::var("BLVM_IBD_MEM_REPORT_SMAPS")
            .ok()
            .as_deref()
            .map(str::trim),
        Some("1") | Some("true") | Some("TRUE") | Some("yes") | Some("on")
    )
}

struct SmapsReport {
    mi_virtual_mb: u64,
    mi_rss_mb: u64,
    top_anon: String,
    mi_region_count: usize,
}

fn parse_smaps_report(text: &str) -> SmapsReport {
    let mut mi_virtual_mb = 0u64;
    let mut mi_rss_mb = 0u64;
    let mut mi_region_count = 0usize;
    let mut in_mi = false;
    let mut regions: Vec<(u64, String)> = Vec::new();
    let mut cur_label = String::new();
    let mut cur_rss = 0u64;
    for line in text.lines() {
        if line.ends_with("[anon:mimalloc]") {
            mi_region_count += 1;
            in_mi = true;
            if let Some(range) = line.split_whitespace().next() {
                let mut parts = range.splitn(2, '-');
                if let (Some(start), Some(end)) = (parts.next(), parts.next()) {
                    let start = usize::from_str_radix(start, 16).unwrap_or(0);
                    let end = usize::from_str_radix(end, 16).unwrap_or(0);
                    mi_virtual_mb += (end.saturating_sub(start) / 1024 / 1024) as u64;
                }
            }
        } else if in_mi {
            if line.starts_with("Rss:")
                && let Some(v) = line
                    .split_whitespace()
                    .nth(1)
                    .and_then(|v| v.parse::<u64>().ok())
            {
                mi_rss_mb += v / 1024;
            }
            if line.starts_with("VmFlags:") {
                in_mi = false;
            }
        }
        if line.starts_with(|c: char| c.is_ascii_hexdigit()) {
            if cur_rss > 100 * 1024 {
                regions.push((cur_rss, cur_label.clone()));
            }
            let parts: Vec<&str> = line.splitn(6, ' ').collect();
            cur_label = parts.last().cloned().unwrap_or("").trim().to_string();
            if cur_label.is_empty() {
                cur_label = "[anon]".to_string();
            }
            cur_rss = 0;
        } else if line.starts_with("Rss:") {
            cur_rss = line
                .split_whitespace()
                .nth(1)
                .and_then(|v| v.parse::<u64>().ok())
                .unwrap_or(0);
        }
    }
    regions.sort_by(|a, b| b.0.cmp(&a.0));
    let top_anon = regions
        .into_iter()
        .take(6)
        .map(|(rss, label)| format!("{}MB:{}", rss / 1024, label))
        .collect::<Vec<_>>()
        .join(", ");
    SmapsReport {
        mi_virtual_mb,
        mi_rss_mb,
        top_anon,
        mi_region_count,
    }
}

/// One heap profile path. A height in the name left a new file on every report (F63).
fn jemalloc_heap_profile_path() -> &'static str {
    "/tmp/blvm_heap.jep"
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
}
