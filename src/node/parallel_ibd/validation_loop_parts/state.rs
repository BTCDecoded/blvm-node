// Explicit orchestrator state for `run_validation_loop` (Item 5 stage split).

#[cfg(feature = "profile")]
struct IbdProfileConfig {
    sample: u64,
    slow_ms: u64,
    enabled: bool,
    disk_profile: bool,
    blocked_log: bool,
}

#[cfg(not(feature = "profile"))]
struct IbdProfileConfig;

impl IbdProfileConfig {
    fn from_env() -> Self {
        #[cfg(feature = "profile")]
        {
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
                        let rest: Vec<&str> = rest_s.split(':').collect();
                        if !rest.is_empty() && !rest[0].is_empty() {
                            if let Ok(n) = rest[0].parse::<u64>() {
                                if rest.len() >= 2 && !rest[1].is_empty() {
                                    sample = sample.max(n.max(1));
                                    if let Ok(s) = rest[1].parse::<u64>() {
                                        slow = s;
                                    }
                                } else if n < 100 {
                                    sample = sample.max(1);
                                    slow = n;
                                } else {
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
                    blocked_log = true;
                }
            }
            let enabled = sample > 0 || disk;
            if enabled {
                info!(
                    "IBD profiling ENABLED (BLVM_IBD_DEBUG): sample_interval={}, slow_threshold_ms={}, disk_io={}, blocked_log={}",
                    sample, slow, disk, blocked_log
                );
            }
            if blocked_log {
                info!("IBD_BLOCKED_LOG ENABLED: every validation-blocking stall will be logged");
            }
            Self {
                sample,
                slow_ms: slow,
                enabled,
                disk_profile: disk,
                blocked_log,
            }
        }
        #[cfg(not(feature = "profile"))]
        {
            Self
        }
    }
}

/// One-shot struct size dump to identify jemalloc bin sources.
fn log_ibd_struct_sizes() {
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
        const CLASSES: &[usize] = &[
            8, 16, 32, 48, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320, 384, 448, 512, 640, 768,
            896, 1024, 1280, 1536, 1792, 2048, 2560, 3072, 3584, 4096,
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

fn seed_recent_headers_for_mtp(
    blockstore: &BlockStore,
    start_height: u64,
) -> VecDeque<Arc<BlockHeader>> {
    let mut recent_headers_buf: VecDeque<Arc<BlockHeader>> = VecDeque::with_capacity(12);
    if start_height == 0 {
        return recent_headers_buf;
    }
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
    let tip_h = blockstore
        .highest_stored_height()
        .ok()
        .flatten()
        .unwrap_or(0);
    if recent_headers_buf.is_empty()
        && mtp_tip_window_fallback_ok(start_height, tip_h)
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
    recent_headers_buf
}

struct ValidationLoopState {
    feeder_state: FeederState,
    blockstore: Arc<BlockStore>,
    storage: Arc<Storage>,
    parallel_ibd: Arc<super::ParallelIBD>,
    protocol: Arc<BitcoinProtocolEngine>,
    _utxo_mutex: Arc<std::sync::Mutex<UtxoSet>>,
    effective_end_live: Arc<AtomicU64>,
    start_height: u64,
    validation_height: Arc<AtomicU64>,
    local_replay_max_height: u64,
    local_replay_no_lmdb_max: u64,
    local_replay_transition_done: Arc<std::sync::atomic::AtomicBool>,
    local_replay_hydration_done: Arc<std::sync::atomic::AtomicBool>,
    mem_mtx: Arc<Mutex<MemoryGuard>>,
    system_total_ram_mb: u64,
    max_pending_ops_nominal: usize,
    max_ahead_live: Arc<AtomicU64>,
    nominal_max_ahead: u64,
    utxo_nominal_max_entries: usize,
    stall_tx: tokio::sync::broadcast::Sender<u64>,
    utxo_engine: Option<Arc<UtxoDatabase>>,
    engine_durability: Option<crate::config::ibd::IbdEngineDurabilityConfig>,
    engine_gap_export_defer_until: Option<u64>,
    _checkpoint_tx: Option<std::sync::mpsc::SyncSender<u64>>,
    nominal_prefetch_lookahead: usize,
    utxo_prefetch_lookahead_live: AtomicUsize,
    profile: IbdProfileConfig,

    blocks_synced: u64,
    validation_start: Instant,
    next_validation_height: u64,
    feeder_stall_count: u32,
    feeder_stall_at_height: u64,
    feeder_stall_started: Option<Instant>,
    running_header_chainwork: blvm_consensus::pow::U256,

    recent_headers_buf: VecDeque<Arc<BlockHeader>>,
    recent_snap_buf: Vec<Arc<BlockHeader>>,
    keys_v2_buf: Vec<OutPointKey>,
    in_flight: VecDeque<InFlightEntry>,
    pending_results: BTreeMap<u64, ValidateResult>,

    storage_flush_interval: usize,
    ibd_budget_mb: u64,
    skip_storage: bool,
    incremental_prune_window: u64,
    ibd_undo_window: Option<u64>,
    pending_blocks: Vec<(
        super::types::SharedBlock,
        u64,
        blvm_consensus::reorganization::BlockUndoLog,
    )>,
    pending_storage_bytes: u64,
    flush_handles: VecDeque<JoinHandle<Result<()>>>,
    block_flush_in_flight: Arc<AtomicUsize>,
    pending_blocks_count_atomic: Arc<AtomicUsize>,
    pending_blocks_bytes_atomic: Arc<AtomicUsize>,
    durability_in_flight: Arc<AtomicUsize>,
    utxo_flush_handles: Arc<Mutex<VecDeque<JoinHandle<Result<blvm_muhash::MuHash3072>>>>>,
    _utxo_flush_guard: UtxoFlushGuard,
    retire_flush_counter: Arc<AtomicUsize>,
    max_block_flushes_in_flight: usize,
    max_utxo_flushes_under_pressure: usize,
    ibd_defer_flush: bool,
    ibd_defer_checkpoint: u64,
    pending_skip_undos: Vec<(Hash, blvm_consensus::reorganization::BlockUndoLog)>,
    #[cfg(feature = "production")]
    verified_skip_undo_floor: u64,
    #[cfg(feature = "production")]
    skip_undo_flusher: SkipUndoFlusher,
    filter_writer: crate::storage::basic_filter_index::IbdFilterWriter,
    deferred_dropper: DeferredDropper,
    tip_syncer: TipSyncer,

    snapshot_dir_base: Option<String>,
    ibd_bps_csv_path: Option<String>,
    yield_interval: u64,
    bip30_index: Bip30Index,
    consensus_network: blvm_protocol::types::Network,
    bip30_activation: blvm_consensus::activation::ForkActivationTable,
    bip30_empty_utxo: UtxoSet,
    bip34_hash_matches: bool,
    bip30_index_dropped: bool,
    staged: Arc<Mutex<BTreeMap<u64, Arc<blvm_consensus::block::UtxoDelta>>>>,
    staged_count: Arc<AtomicUsize>,
    retire_err: Arc<Mutex<Option<anyhow::Error>>>,
    ibd_muhash_accumulator: Arc<Mutex<blvm_muhash::MuHash3072>>,
    max_pending_ops: Arc<AtomicUsize>,
    max_pending_ops_last_adapt_ms: Arc<AtomicU64>,
    muhash_folder: super::muhash_fold::InOrderMuHashFolder,
    muhash_fold_active: bool,

    last_log_blocks: u64,
    last_log_instant: Instant,
    peak_recent_rate: f64,
    last_slow_stretch_log: Option<Instant>,
    prefetch_base_ema: Option<f64>,

    rss_gate_hard_limit_mb: u64,
    rss_gate_check_block: u64,
    compacter_gate_check_block: u64,
    compacter_throttle_active: bool,
    compacter_throttle_last_log: Instant,
    compacter_gate_total_pause_ms: u64,
    compacter_depth_cap: usize,
}

impl ValidationLoopState {
    #[inline]
    fn effective_end_height(&self) -> u64 {
        self.effective_end_live.load(Ordering::Relaxed)
    }

    fn new(params: ValidationParams) -> Result<Self> {
        use blvm_consensus::pow::U256;

        let local_replay_no_lmdb_max =
            if params.start_height <= 1 && params.local_replay_max_height > 0 {
                params.local_replay_max_height
            } else {
                0
            };
        let local_replay_transition_done = Arc::new(std::sync::atomic::AtomicBool::new(
            local_replay_no_lmdb_max == 0,
        ));
        let local_replay_hydration_done = Arc::new(std::sync::atomic::AtomicBool::new(
            local_replay_no_lmdb_max == 0,
        ));
        let system_total_ram_mb = params.mem_guard.system_total_ram_mb();
        let max_pending_ops_nominal = params.mem_guard.nominal_max_pending_ops_for_guard();
        let mem_mtx = Arc::new(Mutex::new(params.mem_guard));
        let engine_durability = params
            .utxo_engine
            .as_ref()
            .map(|_| crate::config::ibd::ibd_engine_durability_config(None));
        let nominal_prefetch_lookahead = params.utxo_prefetch_lookahead.clamp(1, 128);

        log_ibd_struct_sizes();
        let profile = IbdProfileConfig::from_env();
        let recent_headers_buf =
            seed_recent_headers_for_mtp(params.blockstore.as_ref(), params.start_height);

        let (
            storage_flush_interval,
            ibd_budget_mb,
            initial_buffer_limit,
            max_block_flushes_in_flight,
            max_utxo_flushes_under_pressure,
            ibd_defer_flush,
            ibd_defer_checkpoint,
            rss_gate_hard_limit_mb,
        ) = {
            let g = mem_mtx.lock();
            (
                g.storage_flush_interval,
                g.budget_mb(),
                g.buffer_limit(params.start_height),
                g.max_block_flushes,
                g.max_utxo_flushes,
                g.defer_flush,
                g.defer_checkpoint_interval,
                memory::footprint_limit_mb(g.rss_budget_mb),
            )
        };
        super::IBD_FEEDER_BUFFER_CAP.store(initial_buffer_limit.max(400), Ordering::Relaxed);

        if params.local_replay_max_height > 0 {
            info!(
                "IBD: local replay mode active — skipping block store writes for heights ≤ {} \
                 (blocks already on disk; eliminates redundant LMDB I/O stalls during replay)",
                params.local_replay_max_height
            );
        }

        let effective_end_init = params.effective_end_live.load(Ordering::Relaxed);
        let incremental_prune_window = params
            .storage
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
            effective_end_init,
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
            effective_end_init,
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

        let running_header_chainwork = if params.start_height == 0 {
            U256::zero()
        } else {
            params
                .blockstore
                .get_hash_by_height(params.start_height.saturating_sub(1))
                .ok()
                .flatten()
                .and_then(|prev_hash| {
                    params
                        .storage
                        .chain()
                        .get_chainwork(&prev_hash)
                        .ok()
                        .flatten()
                })
                .unwrap_or(U256::zero())
        };

        let utxo_flush_handles = Arc::new(Mutex::new(VecDeque::new()));
        let _utxo_flush_guard = UtxoFlushGuard(Arc::clone(&utxo_flush_handles));
        let consensus_network = params.protocol.get_protocol_version().consensus_network();
        let bip30_activation =
            blvm_consensus::activation::ForkActivationTable::from_network(consensus_network);
        let (bip34_hash_matches, bip30_index_dropped) =
            resume_bip34_state(consensus_network, params.start_height, |h| {
                params.blockstore.get_hash_by_height(h).ok().flatten()
            });
        if bip34_hash_matches {
            info!(
                "[IBD] resume at h={} matched stored height-in-coinbase block — skipping duplicate-coinbase index (dropped={})",
                params.start_height, bip30_index_dropped
            );
        }
        let muhash_wanted =
            params.utxo_engine.is_some() && crate::config::ibd::ibd_engine_muhash_enabled();
        let resumed_muhash = if muhash_wanted {
            crate::storage::ibd_utxo_muhash::resume_ibd_muhash(
                params.storage.chain(),
                params.utxo_engine.as_deref(),
                params.start_height,
            )?
        } else {
            None
        };
        if muhash_wanted && resumed_muhash.is_none() {
            warn!(
                "IBD engine: the commit at h={} holds no MuHash; the fold is off for this session",
                params.start_height.saturating_sub(1)
            );
        }
        let muhash_fold_active = resumed_muhash.is_some();
        let ibd_muhash_accumulator = Arc::new(Mutex::new(resumed_muhash.unwrap_or_default()));
        info!(
            "IBD: pending-ops backpressure active (max_pending_ops={}, adaptive: shrinks under \
             RSS pressure; calm growth up to ~1.1× nominal, Emergency floor max(nominal/16, 100k) — \
             see adapt_max_pending_ops_tick)",
            max_pending_ops_nominal
        );
        info!(
            "[RSS_GATE] pause_limit={}MB (derived from rss_budget/cgroup, dynamically contracts with live host headroom; sheds optional caches + pauses dispatch)",
            rss_gate_hard_limit_mb
        );

        let deferred_dropper = if deferred_drop_enabled() {
            info!("IBD: deferred block drop enabled (ibd-drop thread)");
            DeferredDropper::spawn()
        } else {
            DeferredDropper::disabled()
        };
        let tip_syncer = if tip_sync_inline() {
            info!("IBD: tip sync inline (force_sync on the orchestrator)");
            TipSyncer::inline()
        } else {
            info!("IBD: tip sync thread enabled (ibd-tip-sync; force_sync off the orchestrator)");
            TipSyncer::spawn(params.storage.clone())
        };

        #[cfg(feature = "production")]
        let verified_skip_undo_floor: u64 = {
            const SKIP_UNDO_REPAIR_TAIL: u64 = 1024;
            let durable_tip = params
                .storage
                .chain()
                .get_height()
                .ok()
                .flatten()
                .unwrap_or(0);
            let candidate = durable_tip.saturating_sub(SKIP_UNDO_REPAIR_TAIL);
            if candidate > 0
                && let Ok(Some(floor_hash)) = params.blockstore.get_hash_by_height(candidate)
                && params.blockstore.has_undo_log(&floor_hash).unwrap_or(false)
            {
                info!(
                    "[IBD_SKIP_UNDO] verified undo present at floor h={} (durable_tip={}); skipping redundant undo probes for replay heights <={}",
                    candidate, durable_tip, candidate
                );
                candidate
            } else {
                0
            }
        };
        #[cfg(feature = "production")]
        let skip_undo_flusher = SkipUndoFlusher::spawn(Arc::clone(&params.blockstore));
        let filter_writer =
            crate::storage::basic_filter_index::IbdFilterWriter::spawn(Arc::clone(&params.storage));

        let bip30_index = if bip30_index_dropped {
            Bip30Index::default()
        } else {
            match params
                .storage
                .live_bip30_index(params.utxo_engine.as_deref())
            {
                Ok(index) => {
                    info!(
                        "[IBD] rebuilt BIP30 index from {} txids at height {}",
                        index.len(),
                        params.start_height
                    );
                    index
                }
                Err(e) => {
                    return Err(anyhow::anyhow!(
                        "BIP30 index rebuild failed at height {}: {e:#}",
                        params.start_height
                    ));
                }
            }
        };

        Ok(Self {
            feeder_state: params.feeder_state,
            blockstore: params.blockstore,
            storage: params.storage,
            snapshot_dir_base: params.parallel_ibd.config.snapshot_dir.clone(),
            yield_interval: params.parallel_ibd.config.yield_interval,
            parallel_ibd: params.parallel_ibd,
            protocol: params.protocol,
            _utxo_mutex: params.utxo_mutex,
            effective_end_live: params.effective_end_live,
            start_height: params.start_height,
            validation_height: params.validation_height,
            local_replay_max_height: params.local_replay_max_height,
            local_replay_no_lmdb_max,
            local_replay_transition_done,
            local_replay_hydration_done,
            mem_mtx,
            system_total_ram_mb,
            max_pending_ops_nominal,
            max_ahead_live: params.max_ahead_live,
            nominal_max_ahead: params.nominal_max_ahead,
            utxo_nominal_max_entries: params.utxo_nominal_max_entries,
            stall_tx: params.stall_tx,
            utxo_engine: params.utxo_engine,
            engine_durability,
            engine_gap_export_defer_until: params.engine_gap_export_defer_until,
            _checkpoint_tx: params.checkpoint_tx,
            nominal_prefetch_lookahead,
            utxo_prefetch_lookahead_live: AtomicUsize::new(nominal_prefetch_lookahead),
            profile,

            blocks_synced: 0,
            validation_start: Instant::now(),
            next_validation_height: params.start_height,
            feeder_stall_count: 0,
            feeder_stall_at_height: params.start_height,
            feeder_stall_started: None,
            running_header_chainwork,

            recent_headers_buf,
            recent_snap_buf: Vec::with_capacity(12),
            keys_v2_buf: Vec::new(),
            in_flight: VecDeque::with_capacity(64),
            pending_results: BTreeMap::new(),

            storage_flush_interval,
            ibd_budget_mb,
            skip_storage: false,
            incremental_prune_window,
            ibd_undo_window,
            pending_blocks: Vec::with_capacity(storage_flush_interval),
            pending_storage_bytes: 0,
            flush_handles: VecDeque::new(),
            block_flush_in_flight: Arc::new(AtomicUsize::new(0)),
            pending_blocks_count_atomic: Arc::new(AtomicUsize::new(0)),
            pending_blocks_bytes_atomic: Arc::new(AtomicUsize::new(0)),
            durability_in_flight: Arc::new(AtomicUsize::new(0)),
            utxo_flush_handles,
            _utxo_flush_guard,
            retire_flush_counter: Arc::new(AtomicUsize::new(0)),
            max_block_flushes_in_flight,
            max_utxo_flushes_under_pressure,
            ibd_defer_flush,
            ibd_defer_checkpoint,
            pending_skip_undos: Vec::new(),
            #[cfg(feature = "production")]
            verified_skip_undo_floor,
            #[cfg(feature = "production")]
            skip_undo_flusher,
            filter_writer,
            deferred_dropper,
            tip_syncer,

            ibd_bps_csv_path: std::env::var("BLVM_IBD_BPS_CSV").ok(),
            bip30_index,
            consensus_network,
            bip30_activation,
            bip30_empty_utxo: UtxoSet::default(),
            bip34_hash_matches,
            bip30_index_dropped,
            staged: Arc::new(Mutex::new(BTreeMap::new())),
            staged_count: Arc::new(AtomicUsize::new(0)),
            retire_err: Arc::new(Mutex::new(None)),
            ibd_muhash_accumulator,
            max_pending_ops: Arc::new(AtomicUsize::new(max_pending_ops_nominal)),
            max_pending_ops_last_adapt_ms: Arc::new(AtomicU64::new(0)),
            muhash_folder: super::muhash_fold::InOrderMuHashFolder::new(params.start_height),
            muhash_fold_active,

            last_log_blocks: 0,
            last_log_instant: Instant::now(),
            peak_recent_rate: 0.0,
            last_slow_stretch_log: None,
            prefetch_base_ema: None,

            rss_gate_hard_limit_mb,
            rss_gate_check_block: 0,
            compacter_gate_check_block: 0,
            compacter_throttle_active: false,
            compacter_throttle_last_log: Instant::now()
                .checked_sub(Duration::from_secs(60))
                .unwrap_or_else(Instant::now),
            compacter_gate_total_pause_ms: 0,
            compacter_depth_cap: usize::MAX,
        })
    }
}
