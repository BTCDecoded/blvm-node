//! `UtxoDatabase`: combines `UtxoIndex` + `UtxoTable` into the complete IBD UTXO engine.
//!
//! The primary interface used by `SpendSession` (Phase 2) and the watermark export (Phase 3).
//!
//! ## Append flow (per block, on orchestrator thread)
//! 1. `table.append_outputs(block, tx_ids, height, &mut entries)` — encodes outputs to flat file.
//!    Returns `OutputKV::Add` entries with table IDs.
//! 2. Build `OutputKV::Delete` entries from block inputs (filtering coinbase + intra-block).
//! 3. `index.append(all_entries, height)` — inserts into age-0. Returns a `Pin`.
//!
//! ## Query flow (per block, on worker thread)
//! 1. `index.batch_query(sorted_keys, ids)` — fills ids from age layers.
//! 2. `table.fetch(ids, details)` — decodes `OutputDetail` from flat file / tail.
//!
//! ## Reorg flow
//! `erase_since(height)` — removes from mutable ages and rolls back table tail.

use super::disk_index::DiskIndex;
use super::index::UtxoIndex;
use super::memory_age::Pin;
use super::meta;
use super::table::UtxoTable;
use super::types::{
    IdCodec, OutputDetail, OutputHeader, OutputId, OutputKV, OutputKey, outpoint_to_output_key,
    to_output_key,
};
use blvm_protocol::{Block, transaction::is_coinbase};
use std::cell::RefCell;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};

/// Action decided by the 1s background engine memory reactor (`ibd-engine-memguard`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum BgMemAction {
    None,
    TrimCritical,
    ShedEmergency,
}

/// Pure decision function for the 1s background host-OOM reactor (works even when
/// `validation_loop` is parked on a network gap for 30s+).
pub(super) fn evaluate_bg_memguard_action(
    snap: &crate::node::parallel_ibd::memory::MemorySnapshot,
    base_limit_mb: u64,
) -> BgMemAction {
    use crate::node::parallel_ibd::memory::{
        effective_live_limit_mb, host_oom_reserve_mb, swap_is_constrained,
    };
    let reserve_mb = host_oom_reserve_mb(snap.mem_total_mb);
    let total_anon = snap.rss_anon_mb.saturating_add(snap.vm_swap_mb);
    let dynamic_limit = if base_limit_mb > 0 {
        effective_live_limit_mb(base_limit_mb, snap)
    } else {
        0
    };
    if (snap.sys_avail_mb > 0 && snap.sys_avail_mb < reserve_mb)
        || (dynamic_limit > 0 && total_anon >= dynamic_limit)
    {
        return BgMemAction::ShedEmergency;
    }
    let tight_avail = reserve_mb.saturating_mul(3) / 2;
    let swap_tight = swap_is_constrained(false, snap);
    let crit_pct = if swap_tight { 75 } else { 92 };
    if (snap.sys_avail_mb > 0 && snap.sys_avail_mb < tight_avail)
        || (dynamic_limit > 0 && total_anon >= dynamic_limit.saturating_mul(crit_pct) / 100)
    {
        return BgMemAction::TrimCritical;
    }
    BgMemAction::None
}

struct BgMemGuardHandle {
    stop: Arc<(Mutex<bool>, Condvar)>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl Drop for BgMemGuardHandle {
    fn drop(&mut self) {
        {
            let mut stopped = self.stop.0.lock().unwrap_or_else(|e| e.into_inner());
            *stopped = true;
        }
        self.stop.1.notify_all();
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

thread_local! {
    /// Txids of the block being appended. The dispatch thread reuses this set.
    /// Drop the borrow before `index.append`.
    static APPEND_TX_ID_SET: RefCell<rustc_hash::FxHashSet<[u8; 32]>> =
        RefCell::new(rustc_hash::FxHashSet::default());
}

#[derive(Clone)]
struct CommitPending {
    height: i32,
    wal_before: u64,
    table_before: u64,
    wal_after: u64,
}

pub struct UtxoDatabase {
    pub(super) table: Arc<UtxoTable>,
    pub(super) index: UtxoIndex,
    table_path: PathBuf,
    avail_mb: u64,
    /// True when this directory's coin tip is a commit file.
    commit_mode: AtomicBool,
    pending: Mutex<Vec<CommitPending>>,
    /// Intra-block `(key, OutputId)` pairs for a height whose `PartialSpendSession`
    /// is still open. Not a field on that public struct: adding one is a semver break.
    intra_block_ids: Mutex<HashMap<i32, Vec<(OutputKey, OutputId)>>>,
    /// Optional 1s background host-OOM / tight-RAM reactor (`ibd-engine-memguard`).
    bg_memguard: Mutex<Option<BgMemGuardHandle>>,
}

/// Pre-encoded outputs and classified/sorted inputs produced off the serial append thread
/// by [`UtxoDatabase::prepare_append`] and committed in height order by
/// [`UtxoDatabase::commit_prepared_append`].
pub struct PreparedAppend {
    pub height: i32,
    local_buf: Vec<u8>,
    entries: Vec<OutputKV>,
    external_keys: Vec<OutputKey>,
    intra_block_rel_ids: Vec<(OutputKey, OutputId)>,
    prebuilt_accel: Option<(super::memory_run::Directory, super::memory_run::BloomFilter)>,
}

/// Minimum sorted `OutputKV` entries in a single block to prebuild `Directory` + `BloomFilter`
/// in parallel on `ibd-engine-prep` threads and append directly as a frozen `MemoryRun`.
/// Small early blocks (`< 4096`) continue batching into `MemoryAge[0]`'s mutable tip run.
const DIRECT_FROZEN_MIN_ENTRIES: usize = 4_096;

impl UtxoDatabase {
    /// Open or create the database at `table_path`.
    ///
    /// `avail_mb`: available system RAM in MiB. Pass `mem_guard.avail_mb_at_boot()` at the
    /// call site (parallel_ibd) so the UTXO index eviction age is derived from the same
    /// hardware snapshot that drives the rest of the IBD pipeline.  Pass `0` to fall back to
    /// `ram_tier::probe_avail_ram_mib()` (auto-detect at open time).
    ///
    /// Disk-evicted segment files are stored in `{table_path}.segs/`.
    /// Forward memory-guard pressure to the age-tiered index (`level_u8`: 0–3).
    pub fn memory_pressure_tick(&self, level_u8: u8) {
        if level_u8 >= 3 {
            self.table.handle_emergency_pressure();
        } else if level_u8 == 0 {
            self.table.restore_ram_tail_budget();
        }
        self.index.memory_pressure_tick(level_u8);
    }

    /// Hard OOM-backstop / `[RSS_HARD_GATE]` cache shed: drops `ram_prefix`, `ram_tail`,
    /// **all** `DiskSegment` `hot_body` pins (including seed seg 0), and floors live
    /// index eviction age to `K_MUTABLE_AGES`.
    pub(crate) fn stash_intra_block_ids(&self, height: i32, ids: Vec<(OutputKey, OutputId)>) {
        self.intra_block_ids
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .insert(height, ids);
    }

    pub(crate) fn take_intra_block_ids(&self, height: i32) -> Option<Vec<(OutputKey, OutputId)>> {
        self.intra_block_ids
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .remove(&height)
    }

    /// Spawn the 1-second background host-OOM / tight-RAM reactor so optional engine
    /// caches are trimmed or shed even when `validation_loop` is stalled on a network gap.
    #[cfg(all(target_os = "linux", not(test)))]
    fn start_bg_memguard(&self, rss_budget_mb: u64) {
        let mut slot = self.bg_memguard.lock().unwrap_or_else(|e| e.into_inner());
        if slot.is_some() {
            return;
        }
        let stop = Arc::new((Mutex::new(false), Condvar::new()));
        let stop_bg = Arc::clone(&stop);
        let table = Arc::clone(&self.table);
        let disk_index = Arc::clone(&self.index.disk_index);
        let eviction_age_live = self.index.eviction_age_live_arc();
        let base_limit = crate::node::parallel_ibd::memory::footprint_limit_mb(rss_budget_mb);
        let builder = std::thread::Builder::new().name("ibd-engine-memguard".to_string());
        if let Ok(handle) = builder.spawn(move || {
            use crate::node::parallel_ibd::memory::{
                PressureLevel, effective_live_limit_mb, host_oom_reserve_mb,
                ibd_pressure_level_snapshot, live_rss_limit_mb_snapshot, publish_ibd_pressure,
                publish_ibd_swap_constrained, publish_live_rss_limit_mb, purge_jemalloc_arenas,
                read_proc_live_memory_snapshot, swap_is_constrained,
            };
            let mut last_trim = std::time::Instant::now() - std::time::Duration::from_secs(10);
            let mut last_shed = std::time::Instant::now() - std::time::Duration::from_secs(10);
            let mut bg_raised_pressure = false;
            loop {
                {
                    let (lock, cvar) = &*stop_bg;
                    let guard = lock.lock().unwrap_or_else(|e| e.into_inner());
                    if *guard {
                        break;
                    }
                    let (guard, _) = cvar
                        .wait_timeout(guard, std::time::Duration::from_secs(1))
                        .unwrap_or_else(|e| e.into_inner());
                    if *guard {
                        break;
                    }
                }
                let snap = read_proc_live_memory_snapshot();
                let anchor_limit = if base_limit > 0 {
                    base_limit
                } else {
                    live_rss_limit_mb_snapshot()
                };
                let live_limit = if anchor_limit > 0 {
                    effective_live_limit_mb(anchor_limit, &snap)
                } else {
                    0
                };
                if base_limit > 0 && live_limit > 0 {
                    publish_live_rss_limit_mb(live_limit);
                }
                let swap_tight = swap_is_constrained(snap.swap_total_mb == 0, &snap);
                publish_ibd_swap_constrained(swap_tight);
                match evaluate_bg_memguard_action(&snap, anchor_limit) {
                    BgMemAction::ShedEmergency => {
                        publish_ibd_pressure(PressureLevel::Emergency);
                        bg_raised_pressure = true;
                        if last_shed.elapsed() >= std::time::Duration::from_secs(2) {
                            last_shed = std::time::Instant::now();
                            table.clear_ram_prefix();
                            disk_index.clear_all_hot_pins();
                            eviction_age_live.store(super::index::K_MUTABLE_AGES, Ordering::Release);
                            purge_jemalloc_arenas();
                            tracing::warn!(
                                "[IBD_BG_MEMGUARD] Emergency shed: sys_avail={}MB anon={}MB swap={}MB live_limit={}MB — cleared all optional caches + purged jemalloc",
                                snap.sys_avail_mb,
                                snap.rss_anon_mb,
                                snap.vm_swap_mb,
                                live_limit
                            );
                        }
                    }
                    BgMemAction::TrimCritical => {
                        if ibd_pressure_level_snapshot() < PressureLevel::Critical {
                            publish_ibd_pressure(PressureLevel::Critical);
                            bg_raised_pressure = true;
                        }
                        if last_trim.elapsed() >= std::time::Duration::from_secs(2) {
                            last_trim = std::time::Instant::now();
                            let (cleared, _) = disk_index.trim_hot_pins_for_critical();
                            if cleared > 0 {
                                purge_jemalloc_arenas();
                            }
                        }
                    }
                    BgMemAction::None => {
                        if bg_raised_pressure {
                            let reserve_mb = host_oom_reserve_mb(snap.mem_total_mb);
                            let safe_avail = snap.sys_avail_mb == 0
                                || snap.sys_avail_mb >= reserve_mb.saturating_mul(2);
                            let safe_anon = live_limit == 0
                                || snap.rss_anon_mb < live_limit.saturating_mul(65) / 100;
                            if safe_avail && safe_anon {
                                bg_raised_pressure = false;
                                publish_ibd_pressure(PressureLevel::None);
                            }
                        }
                    }
                }
            }
        }) {
            *slot = Some(BgMemGuardHandle {
                stop,
                handle: Some(handle),
            });
        }
    }

    #[cfg(not(all(target_os = "linux", not(test))))]
    fn start_bg_memguard(&self, _rss_budget_mb: u64) {}

    pub fn shed_all_optional_caches(&self) {
        self.table.clear_ram_prefix();
        self.index.shed_all_optional_caches();
    }

    /// Read the on-disk view files once before validation starts.
    ///
    /// When the committed `utxo_table.bin` and on-disk `seg_*.bin` files fit inside
    /// `BLVM_IBD_VIEW_RAM_MB` (default 1024 MiB, `0` disables), cache them in
    /// anonymous RAM so clean file page-cache reclaim (`kswapd0`) cannot evict the
    /// hot UTXO view back to slow disk seeks. Any files beyond the budget fall back
    /// to sequential page-cache warming.
    pub fn warm_view_files(&self) {
        self.warm_view_files_with_rss_budget(0);
    }

    pub fn warm_view_files_with_rss_budget(&self, rss_budget_mb: u64) {
        self.start_bg_memguard(rss_budget_mb);
        let started = std::time::Instant::now();
        let ram_budget = view_ram_budget_bytes(self.avail_mb, rss_budget_mb);
        let mut ram_files = 0u32;
        let mut ram_bytes = 0u64;
        let mut table_cached = false;
        let mut seg_budget = 0usize;
        let mut tail_budget = 0usize;

        if ram_budget > 0 {
            // Allocate view-RAM headroom to `DiskIndex` FIRST (existing + newly evicted
            // `seg_*.bin` files), capping `UtxoTable` at `BLVM_IBD_TABLE_VIEW_RAM_MB`
            // (default 256 MiB, `0` disables anonymous table cache — OS page cache +
            // UtxoTable's own 512-block mutable tail already serve recent outputs).
            let max_table_view_ram_bytes: usize = std::env::var("BLVM_IBD_TABLE_VIEW_RAM_MB")
                .ok()
                .and_then(|s| s.trim().parse::<usize>().ok())
                .unwrap_or(256)
                .saturating_mul(1024 * 1024);
            let table_total_budget = (ram_budget / 4).min(max_table_view_ram_bytes);
            seg_budget = ram_budget.saturating_sub(table_total_budget);
            let (seg_files, seg_bytes) = self.index.cache_disk_segments_in_ram(seg_budget);
            ram_files += seg_files;
            ram_bytes += seg_bytes;

            let mut table_prefix_bytes = 0usize;
            if table_total_budget > 0 {
                match self.table.cache_prefix_in_ram(table_total_budget) {
                    Ok(n) if n > 0 => {
                        ram_files += 1;
                        ram_bytes += n;
                        table_cached = true;
                        table_prefix_bytes = n as usize;
                    }
                    Ok(_) => {}
                    Err(e) => {
                        tracing::warn!("[IBD_VIEW_WARM] table RAM cache failed: {e:#}");
                    }
                }
            }
            tail_budget = table_total_budget.saturating_sub(table_prefix_bytes);
            if tail_budget > 0 {
                self.table.set_ram_tail_budget(tail_budget);
            }
        }

        let mut files = ram_files;
        let mut bytes = ram_bytes;
        if !table_cached {
            let table_bytes = warm_file(&self.table_path);
            if table_bytes > 0 {
                files += 1;
                bytes += table_bytes;
            }
        }
        if ram_files <= u32::from(table_cached) {
            let mut seg_dir = self.table_path.as_os_str().to_owned();
            seg_dir.push(".segs");
            let seg_dir = PathBuf::from(seg_dir);
            if let Ok(entries) = std::fs::read_dir(&seg_dir) {
                let mut paths: Vec<PathBuf> = entries
                    .filter_map(|entry| entry.ok().map(|entry| entry.path()))
                    .filter(|path| {
                        path.file_name()
                            .and_then(|name| name.to_str())
                            .is_some_and(|name| name.starts_with("seg_") && name.ends_with(".bin"))
                    })
                    .collect();
                paths.sort();
                for path in paths {
                    let n = warm_file(&path);
                    if n > 0 {
                        files += 1;
                        bytes += n;
                    }
                }
            }
        }
        tracing::info!(
            "[IBD_VIEW_WARM] files={files} bytes={bytes} ram_files={ram_files} ram_bytes={ram_bytes} ram_budget={ram_budget} seg_budget={seg_budget} tail_budget={tail_budget} ms={}",
            started.elapsed().as_millis()
        );
    }

    /// Approximate resident engine memory in bytes:
    /// - `index_bytes`: in-memory age tier entries + bloom filters + disk-segment blooms
    /// - `compacter_inflight_bytes`: transient merge Vecs held by compacter threads
    ///   (NOT reflected in index_bytes during the merge window; visible as UNEXPLAINED_ANON)
    /// - `tail_bytes`: in-memory tail of UtxoTable (recent block scripts)
    pub fn mem_usage_bytes(&self) -> (usize, usize, usize) {
        let index_bytes = self.index.mem_bytes();
        let compacter_inflight_bytes = super::index::COMPACTER_INFLIGHT_BYTES
            .load(std::sync::atomic::Ordering::Relaxed)
            as usize;
        let tail_bytes = self.table.tail_bytes();
        (index_bytes, compacter_inflight_bytes, tail_bytes)
    }

    /// Per-age run-count and memory breakdown for MEM_REPORT diagnostics.
    pub fn age_detail(&self) -> (Vec<(usize, u64)>, (usize, u64)) {
        self.index.age_detail()
    }

    /// Run count for age tier `age_idx` (0 = mutable tip, 2 = compacter bottleneck tier).
    ///
    /// Lightweight — just one `runs.read().len()` call. Used by the dispatch loop to detect
    /// compacter backlog and apply backpressure before RSS grows unbounded.
    pub fn age_run_count(&self, age_idx: usize) -> usize {
        self.index.age_run_count(age_idx)
    }

    /// Whether age `age_idx` holds `is_merging` (gate / stall diagnostics).
    pub fn age_is_merging(&self, age_idx: usize) -> bool {
        self.index.age_is_merging(age_idx)
    }

    /// Whether disk-segment compaction is in progress.
    pub fn disk_is_compacting(&self) -> bool {
        self.index.disk_is_compacting()
    }

    /// Whether a DiskIndex spill segment file write is in progress (`SPILL_IO_GATE`).
    pub fn spill_io_busy(&self) -> bool {
        self.index.spill_io_busy()
    }

    /// On-disk UTXO segment count.
    pub fn disk_segment_count(&self) -> usize {
        self.index.disk_segment_count()
    }

    /// Cold journal entries waiting for compact/tee (not the live UTXO count).
    pub fn disk_cold_entry_count(&self) -> u64 {
        self.index.disk_cold_entry_count()
    }

    /// Signal IBD shutdown so background disk compactions yield after their current pass,
    /// hot-pin re-promotion is skipped, and shutdown export streams via read-only TeeScan.
    pub fn request_shutdown(&self) {
        self.index.request_shutdown();
    }

    /// Live disk-eviction age (spill tier is `eviction_age - 1`).
    pub fn eviction_age_live(&self) -> usize {
        self.index.eviction_age_live()
    }

    /// Table file size on disk in bytes (not in RAM — read via pread64).
    pub fn table_file_bytes(&self) -> u64 {
        self.table.file_size_bytes()
    }

    pub fn open(table_path: impl AsRef<Path>, avail_mb: u64) -> anyhow::Result<Self> {
        Self::open_impl(table_path, avail_mb, true)
    }

    /// Open without loading on-disk segments (fast path before checkpoint re-seed).
    pub fn open_skip_segments(table_path: impl AsRef<Path>, avail_mb: u64) -> anyhow::Result<Self> {
        Self::open_impl(table_path, avail_mb, false)
    }

    fn open_impl(
        table_path: impl AsRef<Path>,
        avail_mb: u64,
        load_segments: bool,
    ) -> anyhow::Result<Self> {
        let avail_mb = if avail_mb > 0 {
            avail_mb
        } else {
            crate::utils::ram_tier::probe_avail_ram_mib()
        };
        let table_path = table_path.as_ref().to_path_buf();
        let seg_dir = {
            let mut p = table_path.as_os_str().to_owned();
            p.push(".segs");
            std::path::PathBuf::from(p)
        };
        let loaded = super::commit::load(&table_path)?;
        let record = match loaded {
            super::commit::LoadCommit::Record(rec) => Some(rec),
            super::commit::LoadCommit::Absent => None,
        };
        if let Some(rec) = record.as_ref() {
            super::commit::truncate_logs(&table_path, rec)?;
        }
        let commit_mode = record.is_some() || fresh_commit_dir(&table_path, record.is_some());
        let mutable_window = UtxoTable::mutable_window_for_avail_mb(avail_mb);
        let table = UtxoTable::open_with_mutable_window(&table_path, mutable_window)?;
        if let Some(rec) = record.as_ref() {
            table.truncate_to(rec.table_len)?;
        }
        let (disk_index, restored_cl) = if let Some(rec) = record.as_ref() {
            if load_segments {
                DiskIndex::new_named(&seg_dir, &rec.segments)?
            } else {
                DiskIndex::new_empty(&seg_dir)?
            }
        } else if load_segments {
            DiskIndex::new(&seg_dir)?
        } else {
            DiskIndex::new_empty(&seg_dir)?
        };
        let index = UtxoIndex::open_with_disk(
            Arc::new(disk_index),
            avail_mb,
            restored_cl,
            Some(&table_path),
            record.as_ref().map(|r| r.height),
        )?;
        if let Some(rec) = record.as_ref() {
            replay_wal(&index, &table_path, rec)?;
        }
        Ok(Self {
            table,
            index,
            table_path,
            avail_mb,
            commit_mode: AtomicBool::new(commit_mode),
            pending: Mutex::new(Vec::new()),
            intra_block_ids: Mutex::new(HashMap::new()),
            bg_memguard: Mutex::new(None),
        })
    }

    fn persist_contiguous_length(&self) {
        let cl = self.index.contiguous_length();
        // Sidecar is a resume hint only (checkpoint export is authoritative). Writing every
        // block was ~1 fs write/block on the serial dispatch path and capped early BPS.
        if cl >= 0 && (cl < 1000 || cl % 1000 == 0) {
            let _ = meta::write_contiguous_length_sidecar(&self.table_path, cl);
        }
    }

    /// Force-write the contiguous_length sidecar (graceful shutdown resume hint).
    pub fn flush_contiguous_length_sidecar(&self) {
        let cl = self.index.contiguous_length();
        if cl >= 0 {
            let _ = meta::write_contiguous_length_sidecar(&self.table_path, cl);
        }
    }

    /// Pre-append all outputs and record all spends for a block.
    ///
    /// Called on the **orchestrator thread** (sequentially). Returns a `Pin` that prevents
    /// the compacter from merging `height` away until the validation worker finishes.
    ///
    /// `tx_ids[i]` = sha256d(transactions[i]) — pre-computed, no re-hashing.
    pub fn append(&self, block: &Block, tx_ids: &[[u8; 32]], height: i32) -> anyhow::Result<Pin> {
        let (pin, _, _) = self.append_and_classify(block, tx_ids, height)?;
        Ok(pin)
    }

    /// Pure per-block append preparation: encodes outputs into a contiguous buffer with
    /// relative offsets, classifies inputs into external vs intra-block spends, strips
    /// intra-block `Add`s, and sorts/dedups external input keys.
    ///
    /// Safe to run in parallel on `ibd-engine-prep` threads before serial height-order
    /// commit via [`Self::commit_prepared_append`].
    pub fn prepare_append(block: &Block, tx_ids: &[[u8; 32]], height: i32) -> PreparedAppend {
        let mut entries: Vec<OutputKV> = Vec::with_capacity(
            block
                .transactions
                .iter()
                .map(|tx| tx.outputs.len() + tx.inputs.len())
                .sum(),
        );

        // Phase 1: encode outputs → Add entries with relative offsets inside `local_buf`.
        let local_buf = UtxoTable::encode_outputs_prepared(block, tx_ids, height, &mut entries);

        // Phase 2: build Delete entries + classify inputs in a single walk.
        // tx_ids[0] is the coinbase txid; tx_ids[1..] are the spendable non-coinbase txids.
        let mut external_keys: Vec<OutputKey> = Vec::new();
        let mut intra_block_keys: Vec<OutputKey> = Vec::new();

        APPEND_TX_ID_SET.with(|cell| {
            let mut tx_id_set = cell.borrow_mut();
            tx_id_set.clear();

            for (spending_idx, tx) in block.transactions.iter().enumerate() {
                if is_coinbase(tx) {
                    continue;
                }
                for input in tx.inputs.iter() {
                    let key = outpoint_to_output_key(&input.prevout);
                    if tx_id_set.contains(&input.prevout.hash) {
                        // Intra-block spend of an earlier non-coinbase transaction's output:
                        // capture its relative OutputId directly and drop the Add from `entries`
                        // so it never enters the persistent UTXO index.
                        intra_block_keys.push(key);
                    } else {
                        external_keys.push(key);
                        entries.push(OutputKV::new_delete(key, height));
                    }
                }
                // Insert after processing this transaction's inputs so neither forward
                // spends nor self-spends are classified as intra-block.
                if spending_idx < tx_ids.len() {
                    tx_id_set.insert(tx_ids[spending_idx]);
                }
            }
        });

        let mut intra_block_rel_ids: Vec<(OutputKey, OutputId)> = Vec::new();
        if !intra_block_keys.is_empty() {
            let intra_set: rustc_hash::FxHashSet<OutputKey> =
                intra_block_keys.into_iter().collect();
            intra_block_rel_ids.reserve(intra_set.len());
            entries.retain(|kv| {
                if kv.is_add() && intra_set.contains(&kv.key) {
                    intra_block_rel_ids.push((kv.key, kv.id));
                    false
                } else {
                    true
                }
            });
        }

        // Sort + dedup external keys for Phase-2 batch_query (binary search).
        super::memory_run::sort_external_keys(&mut external_keys);
        external_keys.dedup();
        // Pre-sort `entries` in parallel on `ibd-engine-prep` threads. `Ord for OutputKV`
        // depends only on `(key, Reverse(height), Reverse(op))` — patching `kv.id` in
        // `commit_prepared_append` preserves sort order bit-for-bit, removing per-block
        // sorting from the serial `ibd-engine-append` thread and `MemoryAge[0]` write lock.
        entries.sort_unstable();

        // For dense blocks (>= 4096 entries, typical at h>=300k), also build `Directory`
        // and `BloomFilter` in parallel here — both depend only on `kv.key` and sort order,
        // never on `kv.id`. `commit_prepared_append` then pushes a frozen `MemoryRun` in O(1)
        // without cloning/merging a 35k mutable run or running `freeze()` serially.
        let prebuilt_accel = if entries.len() >= DIRECT_FROZEN_MIN_ENTRIES {
            Some((
                super::memory_run::Directory::build(&entries),
                super::memory_run::BloomFilter::build(&entries),
            ))
        } else {
            None
        };

        PreparedAppend {
            height,
            local_buf,
            entries,
            external_keys,
            intra_block_rel_ids,
            prebuilt_accel,
        }
    }

    /// Serial height-order commit of a [`PreparedAppend`] produced by [`Self::prepare_append`].
    ///
    /// Assigns the block's global `UtxoTable` offset, fixes up `Add` and intra-block IDs in a
    /// single linear pass, appends to `MemoryAge[0]`, and updates `contiguous_length`.
    pub fn commit_prepared_append(
        &self,
        mut prepared: PreparedAppend,
    ) -> anyhow::Result<(Pin, Vec<OutputKey>, Vec<(OutputKey, OutputId)>)> {
        let height = prepared.height;
        let block_base = self
            .table
            .commit_encoded_outputs(prepared.local_buf, height);

        for kv in &mut prepared.entries {
            if kv.is_add() {
                let (rel_off, entry_len) = IdCodec::decode(kv.id);
                kv.id = IdCodec::encode(block_base + rel_off, entry_len);
            }
        }
        for (_, id) in &mut prepared.intra_block_rel_ids {
            let (rel_off, entry_len) = IdCodec::decode(*id);
            *id = IdCodec::encode(block_base + rel_off, entry_len);
        }

        if self.commit_mode.load(Ordering::Acquire) {
            let wal_before = super::commit::wal_len(&self.table_path);
            let table_before = self.table.append_offset();
            let wal_after = super::commit::append_wal(&self.table_path, &prepared.entries)?;
            self.pending
                .lock()
                .expect("commit pending")
                .push(CommitPending {
                    height,
                    wal_before,
                    table_before,
                    wal_after,
                });
        }
        let pin = if let Some((directory, filter)) = prepared.prebuilt_accel {
            let run = Arc::new(super::memory_run::MemoryRun::build_presorted_with_accel(
                prepared.entries,
                height,
                directory,
                filter,
            ));
            self.index.append_prebuilt_frozen(run, height)
        } else {
            self.index.append_presorted(prepared.entries, height)
        };
        self.persist_contiguous_length();
        Ok((pin, prepared.external_keys, prepared.intra_block_rel_ids))
    }

    /// Like `append` but also classifies inputs into external vs intra-block in a single pass.
    ///
    /// Eliminates the duplicate `HashSet` construction + input iteration that `SpendSession::append`
    /// previously performed after calling `UtxoDatabase::append`.  The caller receives the sorted
    /// `external_keys` (ready for `db.query`) and `intra_block_ids` (direct `(key, OutputId)` pairs
    /// for `db.fetch` from the engine tail). Intra-block-spent `Add` entries are removed before
    /// `index.append` so they never leak as permanent unspent UTXOs in the index or checkpoints.
    pub fn append_and_classify(
        &self,
        block: &Block,
        tx_ids: &[[u8; 32]],
        height: i32,
    ) -> anyhow::Result<(Pin, Vec<OutputKey>, Vec<(OutputKey, OutputId)>)> {
        let prepared = Self::prepare_append(block, tx_ids, height);
        self.commit_prepared_append(prepared)
    }

    /// Batch-resolve `sorted_keys` to `OutputId`s across all index ages.
    ///
    /// `ids` must be pre-filled with `OutputId::MAX`. After this call, `ids[i]` is the
    /// table ID for `sorted_keys[i]`, or `OutputId::MAX` if not found (disk fallback needed).
    ///
    /// `before` is an exclusive upper bound on entry height. `SpendSession` passes `before =
    /// current_height` so that Deletes appended for the current block do not shadow the Adds.
    pub fn query(&self, sorted_keys: &[OutputKey], ids: &mut [OutputId], before: i32) {
        debug_assert_eq!(sorted_keys.len(), ids.len());
        self.index.batch_query(sorted_keys, ids, before);
    }

    /// Fetch `OutputDetail` for resolved IDs. IDs are sorted by offset internally for read locality.
    pub fn fetch(
        &self,
        ids: &[OutputId],
        details: &mut Vec<OutputDetail>,
    ) -> anyhow::Result<usize> {
        self.table.fetch(ids, details)
    }

    /// Directory holding `utxo_table.bin` (and `.segs/`), for on-disk scratch such as the
    /// checkpoint-export spill. `None` only for a bare relative file name.
    pub fn table_dir(&self) -> Option<PathBuf> {
        self.table_path
            .parent()
            .filter(|d| !d.as_os_str().is_empty())
            .map(Path::to_path_buf)
    }

    /// Highest height that has been fully appended (all blocks 0..=height committed).
    /// Useful for partial-query logic: callers can query with `before=contiguous_length+1`
    /// to resolve any currently-committed outputs without waiting for future appends.
    pub fn contiguous_length(&self) -> i32 {
        self.index.contiguous_length()
    }

    /// Block until `contiguous_length >= height`. Watermark export only — NOT on hot path.
    pub fn wait_for_height(&self, height: i32) {
        self.index.wait_for_height(height);
    }

    /// This directory uses a commit file as the coin tip.
    pub fn commit_mode(&self) -> bool {
        self.commit_mode.load(Ordering::Acquire)
    }

    /// Durability for one accepted block. The caller has already made the
    /// block body durable (`Database::flush` / heed `force_sync`). A failure
    /// here leaves the previous slot in place.
    pub fn seal_commit(
        &self,
        height: i32,
        tip_hash: [u8; 32],
        undo_payload: &[u8],
    ) -> anyhow::Result<()> {
        if !self.commit_mode() {
            return Ok(());
        }
        let pending = self
            .pending
            .lock()
            .expect("commit pending")
            .iter()
            .find(|p| p.height == height)
            .cloned();
        let Some(pending) = pending else {
            anyhow::bail!("no commit wal for height {height}");
        };
        let table_len = self.table.sync_through(height.saturating_add(1))?;
        let pre = super::commit::Preimage {
            table_len: pending.table_before,
            wal_len: pending.wal_before,
            undo_len: super::commit::undo_len(&self.table_path),
        };
        let undo_end = super::commit::append_undo(&self.table_path, pre, undo_payload)?;
        super::commit::sync_wal_and_undo(&self.table_path)?;
        let mut seg_dir = self.table_path.as_os_str().to_owned();
        seg_dir.push(".segs");
        let segments = super::commit::segment_names(Path::new(&seg_dir));
        let prev_start = match super::commit::load(&self.table_path)? {
            super::commit::LoadCommit::Record(r) => r.wal_start,
            super::commit::LoadCommit::Absent => 0,
        };
        let rec = super::commit::CommitRecord {
            generation: 0,
            height,
            tip_hash,
            table_len,
            wal_start: prev_start,
            wal_len: pending.wal_after,
            undo_len: undo_end,
            segments,
        };
        let published = super::commit::publish(&self.table_path, rec)?;
        super::set_gc_fence(published.height);
        self.pending
            .lock()
            .expect("commit pending")
            .retain(|p| p.height > height);
        Ok(())
    }

    /// Reorg: remove all data at `height >= since` from mutable ages.
    pub fn erase_since(&self, since: i32) {
        self.index.erase_since(since);
        let _ = self.table.commit_before(since); // flush tail before erase
        self.persist_contiguous_length();
    }

    /// Iterate all live (non-spent) entries across all ages. For watermark export.
    pub fn scan_live(&self) -> Vec<OutputKV> {
        self.index.scan_all_live()
    }

    /// Like `scan_live` but returns the UTXO set as of `max_height` even if the engine has
    /// advanced beyond that height. Used for periodic mid-IBD checkpoint exports.
    pub fn scan_live_at_height(&self, max_height: i32) -> Vec<OutputKV> {
        self.index.scan_live_at_height(max_height)
    }

    /// Streaming version of `scan_live_at_height`.
    ///
    /// Returns a `CheckpointStream` that yields live UTXOs one at a time via a k-way merge
    /// of (small) memory-age entries and (large) disk-segment entries. Peak extra allocation
    /// is ~330 MB rather than O(UTXO_count × 56 B) for the full-Vec path.
    pub fn iter_live_at_height(
        &self,
        max_height: i32,
    ) -> anyhow::Result<(super::index::CheckpointStream, u64, u64)> {
        self.index.iter_live_at_height(max_height)
    }

    pub fn compact_for_checkpoint_sync_with_sink<F>(
        &self,
        checkpoint_height: i32,
        on_live: Option<F>,
    ) -> anyhow::Result<(u64, u64, usize)>
    where
        F: FnMut(OutputKV) -> anyhow::Result<()>,
    {
        self.index
            .compact_for_checkpoint_sync_with_sink(checkpoint_height, on_live)
    }

    pub fn collect_memory_entries_at_or_below(&self, max_height: i32) -> Vec<OutputKV> {
        self.index.collect_memory_entries_at_or_below(max_height)
    }

    /// Bulk-import UTXOs from `ibd_utxos` checkpoint (resume path). Writes table bytes and
    /// fills `entries` with Add OutputKVs tagged at `tag_height`.
    pub fn import_utxos(
        &self,
        items: &[(OutputKey, OutputHeader, Vec<u8>)],
        tag_height: i32,
        entries: &mut Vec<OutputKV>,
    ) -> anyhow::Result<()> {
        self.table.import_outputs_batch(items, tag_height, entries)
    }

    /// Append seed entries to the index and set `contiguous_length = checkpoint_height`.
    pub fn commit_seed_batch(&self, entries: &mut Vec<OutputKV>, checkpoint_height: i32) {
        self.index
            .seed_checkpoint(std::mem::take(entries), checkpoint_height);
        self.persist_contiguous_length();
    }

    /// Allocate a disk-segment slot for the streaming seed writer thread.
    /// Returns `(seg_idx, seg_dir)` — caller writes file, then calls `finalize_seed`.
    pub fn alloc_seed_seg(&self) -> (usize, std::path::PathBuf) {
        self.index.alloc_seed_seg()
    }

    /// Register the streaming-seed segment and commit the checkpoint watermark.
    pub fn finalize_seed(&self, seg: super::disk_segment::DiskSegment, checkpoint_height: i32) {
        self.index.finalize_seed(seg, checkpoint_height);
        self.persist_contiguous_length();
    }

    /// Flush all buffered table tail entries to disk.
    ///
    /// Must be called after `finalize_seed`: the table flusher never fires for seed entries
    /// because they all share the same height, so they accumulate as ~12 GB of anonymous
    /// memory until this is called.
    pub fn flush_table_tail(&self) -> anyhow::Result<()> {
        self.table.flush_all()
    }

    /// Free the unflushed script tail without writing a refused snapshot.
    pub fn discard_unflushed_tail(&self) {
        self.table.discard_tail();
    }

    /// Convert a legacy `OutPointKey = [u8; 40]` to `OutputKey = [u8; 36]`.
    #[inline]
    pub fn to_output_key(k: &[u8; 40]) -> OutputKey {
        to_output_key(k)
    }
}

fn fresh_commit_dir(table_path: &Path, already: bool) -> bool {
    let _ = table_path;
    if already {
        return false;
    }
    // A dirty reseed wipes the engine directory on purpose. An empty table is
    // that wipe, not a request to publish a commit per block. Commit mode is
    // opt-in so a failed resume cannot ratchet the coin tip.
    std::env::var("BLVM_ENGINE_COMMIT").ok().as_deref() == Some("1")
}

fn replay_wal(
    index: &UtxoIndex,
    dir: &Path,
    rec: &super::commit::CommitRecord,
) -> anyhow::Result<()> {
    let entries = super::commit::read_wal(dir, rec.wal_start, rec.wal_len)?;
    let mut batch: Vec<OutputKV> = Vec::new();
    let mut height: Option<i32> = None;
    for entry in entries {
        if height != Some(entry.height()) {
            if let Some(h) = height.take() {
                drop(index.append(std::mem::take(&mut batch), h));
            }
            height = Some(entry.height());
        }
        batch.push(entry);
    }
    if let Some(h) = height {
        drop(index.append(batch, h));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use blvm_protocol::{
        Block, BlockHeader, OutPoint, Transaction, TransactionInput, TransactionOutput,
    };
    use tempfile::NamedTempFile;

    fn make_txid(n: u8) -> [u8; 32] {
        let mut id = [0u8; 32];
        id[0] = n;
        id
    }

    fn coinbase_input() -> TransactionInput {
        TransactionInput {
            prevout: OutPoint {
                hash: [0u8; 32],
                index: 0xFFFFFFFF,
            },
            sequence: 0xFFFFFFFF,
            script_sig: vec![],
        }
    }

    fn spend_input(prev_hash: [u8; 32], prev_vout: u32) -> TransactionInput {
        TransactionInput {
            prevout: OutPoint {
                hash: prev_hash,
                index: prev_vout,
            },
            sequence: 0xFFFFFFFF,
            script_sig: vec![],
        }
    }

    fn dummy_coinbase_tx(value: i64) -> Transaction {
        Transaction {
            version: 1,
            inputs: vec![coinbase_input()].into(),
            outputs: vec![TransactionOutput {
                value,
                script_pubkey: vec![0x76, 0xa9, 0x14, 0x00],
            }]
            .into(),
            lock_time: 0,
        }
    }

    fn dummy_spend_tx(prev_hash: [u8; 32], prev_vout: u32, value: i64) -> Transaction {
        Transaction {
            version: 1,
            inputs: vec![spend_input(prev_hash, prev_vout)].into(),
            outputs: vec![TransactionOutput {
                value,
                script_pubkey: vec![0x51],
            }]
            .into(),
            lock_time: 0,
        }
    }

    fn make_block(txs: Vec<Transaction>) -> Block {
        Block {
            header: BlockHeader {
                version: 1,
                prev_block_hash: [0u8; 32],
                merkle_root: [0u8; 32],
                timestamp: 0,
                bits: 0,
                nonce: 0,
            },
            transactions: txs.into_boxed_slice(),
        }
    }

    #[serial_test::serial(ibd)]
    #[test]
    fn test_commit_seal_reopen_serves_the_coin() {
        let tmp = NamedTempFile::new().unwrap();
        let db = UtxoDatabase::open(tmp.path(), 0).unwrap();
        db.commit_mode.store(true, Ordering::Release);
        let block = make_block(vec![dummy_coinbase_tx(5_000_000_000)]);
        let tx_ids = vec![make_txid(3)];
        db.append(&block, &tx_ids, 7).unwrap();
        db.seal_commit(7, [9u8; 32], b"undo").unwrap();
        drop(db);
        let db2 = UtxoDatabase::open(tmp.path(), 0).unwrap();
        assert!(db2.commit_mode());
        assert_eq!(db2.contiguous_length(), 7);
        let mut key: OutputKey = [0u8; 36];
        key[..32].copy_from_slice(&tx_ids[0]);
        key[32..36].copy_from_slice(&0u32.to_be_bytes());
        let mut ids = [OutputId::MAX; 1];
        db2.query(&[key], &mut ids, i32::MAX);
        assert_ne!(ids[0], OutputId::MAX);
        let mut details = Vec::new();
        assert_eq!(db2.fetch(&ids, &mut details).unwrap(), 1);
        assert_eq!(details[0].header.amount, 5_000_000_000);
        crate::storage::ibd_engine::set_gc_fence(i32::MAX);
    }

    #[serial_test::serial(ibd)]
    #[test]
    fn test_unsealed_wal_suffix_is_dropped_on_reopen() {
        let tmp = NamedTempFile::new().unwrap();
        let db = UtxoDatabase::open(tmp.path(), 0).unwrap();
        db.commit_mode.store(true, Ordering::Release);
        let tx7 = vec![make_txid(7)];
        db.append(&make_block(vec![dummy_coinbase_tx(1)]), &tx7, 7)
            .unwrap();
        db.seal_commit(7, [7u8; 32], b"u").unwrap();
        let tx8 = vec![make_txid(8)];
        db.append(&make_block(vec![dummy_coinbase_tx(2)]), &tx8, 8)
            .unwrap();
        drop(db);
        let db2 = UtxoDatabase::open(tmp.path(), 0).unwrap();
        assert_eq!(db2.contiguous_length(), 7);
        let mut key7: OutputKey = [0u8; 36];
        key7[..32].copy_from_slice(&tx7[0]);
        let mut key8: OutputKey = [0u8; 36];
        key8[..32].copy_from_slice(&tx8[0]);
        let mut ids = [OutputId::MAX; 2];
        db2.query(&[key7, key8], &mut ids, i32::MAX);
        assert_ne!(ids[0], OutputId::MAX);
        assert_eq!(ids[1], OutputId::MAX);
        crate::storage::ibd_engine::set_gc_fence(i32::MAX);
    }

    #[serial_test::serial(ibd)]
    #[test]
    fn test_sidecar_ahead_of_commit_is_ignored() {
        let tmp = NamedTempFile::new().unwrap();
        let db = UtxoDatabase::open(tmp.path(), 0).unwrap();
        db.commit_mode.store(true, Ordering::Release);
        let tx = vec![make_txid(4)];
        db.append(&make_block(vec![dummy_coinbase_tx(3)]), &tx, 7)
            .unwrap();
        db.seal_commit(7, [4u8; 32], b"u").unwrap();
        drop(db);
        meta::write_contiguous_length_sidecar(tmp.path(), 50_000).unwrap();
        let db2 = UtxoDatabase::open(tmp.path(), 0).unwrap();
        assert_eq!(db2.contiguous_length(), 7);
        crate::storage::ibd_engine::set_gc_fence(i32::MAX);
    }

    #[test]
    fn test_append_query_basic() {
        let tmp = NamedTempFile::new().unwrap();
        let db = UtxoDatabase::open(tmp.path(), 0).unwrap();

        let block = make_block(vec![dummy_coinbase_tx(5_000_000_000)]);
        let tx_ids = vec![make_txid(1)];
        let _pin = db.append(&block, &tx_ids, 100).unwrap();

        let mut key: OutputKey = [0u8; 36];
        key[..32].copy_from_slice(&tx_ids[0]);
        // vout 0, big-endian
        key[32..36].copy_from_slice(&0u32.to_be_bytes());

        let mut ids = [OutputId::MAX; 1];
        db.query(&[key], &mut ids, i32::MAX);
        assert_ne!(ids[0], OutputId::MAX, "coinbase output should be in index");

        let mut details = Vec::new();
        let resolved = db.fetch(&ids, &mut details).unwrap();
        assert_eq!(resolved, 1);
        assert_eq!(details[0].header.amount, 5_000_000_000);
        assert!(details[0].header.is_coinbase());
    }

    #[serial_test::serial(ibd)]
    #[test]
    fn test_contiguous_length_sidecar_roundtrip() {
        let tmp = NamedTempFile::new().unwrap();
        let db = UtxoDatabase::open(tmp.path(), 0).unwrap();
        assert_eq!(db.contiguous_length(), -1);
        let block = make_block(vec![dummy_coinbase_tx(1_000)]);
        let txid = make_txid(1);
        db.append(&block, &[txid], 50).unwrap();
        assert_eq!(db.contiguous_length(), 50);
        drop(db);
        assert_eq!(meta::read_contiguous_length_sidecar(tmp.path()), Some(50));
        let db2 = UtxoDatabase::open(tmp.path(), 0).unwrap();
        assert_eq!(db2.contiguous_length(), 50);
    }

    #[test]
    fn test_intra_block_spend_filtered() {
        let tmp = NamedTempFile::new().unwrap();
        let db = UtxoDatabase::open(tmp.path(), 0).unwrap();

        // 3-tx block: coinbase, tx1 (creates output), tx2 (spends tx1's output intra-block).
        let txid_cb = make_txid(10); // coinbase — skipped (is_coinbase)
        let txid1 = make_txid(11); // non-coinbase, creates an output
        let txid2 = make_txid(12); // non-coinbase, spends txid1:0 (intra-block)

        let block = make_block(vec![
            dummy_coinbase_tx(5_000_000_000),
            // tx1: creates an output (will be the intra-block source)
            Transaction {
                version: 1,
                inputs: vec![spend_input(make_txid(99), 0)].into(), // external input
                outputs: vec![TransactionOutput {
                    value: 4_900_000_000,
                    script_pubkey: vec![0x51],
                }]
                .into(),
                lock_time: 0,
            },
            // tx2: spends tx1's output (txid1:0) — this is the intra-block spend
            dummy_spend_tx(txid1, 0, 4_800_000_000),
        ]);
        let tx_ids = vec![txid_cb, txid1, txid2];
        let (_pin, _ext, intra_ids) = db.append_and_classify(&block, &tx_ids, 101).unwrap();

        // Intra-block spent output txid1:0 must be returned in intra_ids for SpendSession
        // tail fetch, AND omitted from the persistent index so it never leaks as a zombie UTXO.
        let mut key: OutputKey = [0u8; 36];
        key[..32].copy_from_slice(&txid1);
        key[32..36].copy_from_slice(&0u32.to_be_bytes());
        assert_eq!(intra_ids.len(), 1);
        assert_eq!(intra_ids[0].0, key);

        let mut ids = [OutputId::MAX; 1];
        db.query(&[key], &mut ids, i32::MAX);
        assert_eq!(
            ids[0],
            OutputId::MAX,
            "intra-block spent tx1:0 must not remain in persistent UTXO index"
        );

        // Second append on this thread reuses the txid set. Same intra-block check.
        let txid_cb_b = make_txid(20);
        let txid1_b = make_txid(21);
        let txid2_b = make_txid(22);
        let block_b = make_block(vec![
            dummy_coinbase_tx(5_000_000_000),
            Transaction {
                version: 1,
                inputs: vec![spend_input(make_txid(98), 0)].into(),
                outputs: vec![TransactionOutput {
                    value: 4_900_000_000,
                    script_pubkey: vec![0x51],
                }]
                .into(),
                lock_time: 0,
            },
            dummy_spend_tx(txid1_b, 0, 4_800_000_000),
        ]);
        let (_pin_b, _ext_b, intra_ids_b) = db
            .append_and_classify(&block_b, &[txid_cb_b, txid1_b, txid2_b], 102)
            .unwrap();

        let mut key_b: OutputKey = [0u8; 36];
        key_b[..32].copy_from_slice(&txid1_b);
        key_b[32..36].copy_from_slice(&0u32.to_be_bytes());
        assert_eq!(intra_ids_b.len(), 1);
        assert_eq!(intra_ids_b[0].0, key_b);

        let mut ids_b = [OutputId::MAX; 1];
        db.query(&[key_b], &mut ids_b, i32::MAX);
        assert_eq!(
            ids_b[0],
            OutputId::MAX,
            "second block intra-block spent tx1_b:0 must not remain in persistent UTXO index"
        );

        // Unspent tx2 outputs (created by spending tx1 intra-block) MUST still be in the index.
        let mut key_tx2: OutputKey = [0u8; 36];
        key_tx2[..32].copy_from_slice(&txid2);
        key_tx2[32..36].copy_from_slice(&0u32.to_be_bytes());
        let mut ids_tx2 = [OutputId::MAX; 1];
        db.query(&[key_tx2], &mut ids_tx2, i32::MAX);
        assert_ne!(
            ids_tx2[0],
            OutputId::MAX,
            "unspent output of tx2 must remain visible in the index"
        );
    }

    #[test]
    fn test_op_return_unspendable_omitted_from_index() {
        let tmp = NamedTempFile::new().unwrap();
        let db = UtxoDatabase::open(tmp.path(), 0).unwrap();

        let txid_cb = make_txid(30);
        let txid1 = make_txid(31);
        let block = make_block(vec![
            dummy_coinbase_tx(5_000_000_000),
            Transaction {
                version: 1,
                inputs: vec![spend_input(make_txid(99), 0)].into(),
                outputs: vec![
                    TransactionOutput {
                        value: 0,
                        script_pubkey: vec![0x6a, 0x04, 0xde, 0xad, 0xbe, 0xef],
                    },
                    TransactionOutput {
                        value: 1_000_000,
                        script_pubkey: vec![0x51],
                    },
                ]
                .into(),
                lock_time: 0,
            },
        ]);
        let _pin = db.append(&block, &[txid_cb, txid1], 105).unwrap();

        let mut key_opret: OutputKey = [0u8; 36];
        key_opret[..32].copy_from_slice(&txid1);
        key_opret[32..36].copy_from_slice(&0u32.to_be_bytes());

        let mut key_spendable: OutputKey = [0u8; 36];
        key_spendable[..32].copy_from_slice(&txid1);
        key_spendable[32..36].copy_from_slice(&1u32.to_be_bytes());

        let mut ids = [OutputId::MAX; 2];
        db.query(&[key_opret, key_spendable], &mut ids, i32::MAX);
        assert_eq!(ids[0], OutputId::MAX, "OP_RETURN must not enter UTXO index");
        assert_ne!(
            ids[1],
            OutputId::MAX,
            "spendable vout=1 must remain in UTXO index with valid offset"
        );
        let mut details = Vec::new();
        db.fetch(&[ids[1]], &mut details).unwrap();
        assert_eq!(details.len(), 1);
        assert_eq!(details[0].header.amount, 1_000_000);
        assert_eq!(details[0].utxo.script_pubkey.as_ref(), &[0x51]);
    }

    #[test]
    fn test_erase_since() {
        let tmp = NamedTempFile::new().unwrap();
        let db = UtxoDatabase::open(tmp.path(), 0).unwrap();

        let txid = make_txid(20);
        let block = make_block(vec![dummy_coinbase_tx(5_000_000_000)]);
        let _pin = db.append(&block, &[txid], 200).unwrap();

        db.erase_since(200);

        let mut key: OutputKey = [0u8; 36];
        key[..32].copy_from_slice(&txid);
        let mut ids = [OutputId::MAX; 1];
        db.query(&[key], &mut ids, i32::MAX);
        assert_eq!(
            ids[0],
            OutputId::MAX,
            "entry should be gone after erase_since"
        );
    }

    #[test]
    fn test_scan_live_basic() {
        let tmp = NamedTempFile::new().unwrap();
        let db = UtxoDatabase::open(tmp.path(), 0).unwrap();

        let txid = make_txid(30);
        let block = make_block(vec![dummy_coinbase_tx(5_000_000_000)]);
        let _pin = db.append(&block, &[txid], 300).unwrap();

        let live = db.scan_live();
        assert!(!live.is_empty());
        assert!(live.iter().any(|e| e.key[..32] == txid));
    }

    #[test]
    fn test_emergency_pressure_trims_tail_before_prefix_and_restores() {
        let tmp = NamedTempFile::new().unwrap();
        let db = UtxoDatabase::open(tmp.path(), 2048).unwrap();

        let txid1 = make_txid(41);
        let block1 = make_block(vec![dummy_coinbase_tx(5_000_000_000)]);
        let _pin1 = db.append(&block1, &[txid1], 10).unwrap();
        db.table.flush_all().unwrap();
        assert!(db.table.cache_prefix_in_ram(1024 * 1024).unwrap() > 0);
        db.table.set_ram_tail_budget(1024 * 1024);

        let txid2 = make_txid(42);
        let block2 = make_block(vec![dummy_coinbase_tx(5_000_000_000)]);
        let _pin2 = db.append(&block2, &[txid2], 11).unwrap();
        db.table.flush_all().unwrap();
        assert!(db.table.ram_tail_bytes() > 0);
        assert!(db.table.ram_prefix_bytes() > 0);

        // First Emergency tick trims ram_tail only; ram_prefix stays intact.
        db.memory_pressure_tick(3);
        assert_eq!(db.table.ram_tail_bytes(), 0);
        assert!(db.table.ram_prefix_bytes() > 0);

        // Pressure returns to None -> ram_tail budget restores and caches new flushes.
        db.memory_pressure_tick(0);
        let txid3 = make_txid(43);
        let block3 = make_block(vec![dummy_coinbase_tx(5_000_000_000)]);
        let _pin3 = db.append(&block3, &[txid3], 12).unwrap();
        db.table.flush_all().unwrap();
        assert!(db.table.ram_tail_bytes() > 0);

        // Two consecutive Emergency ticks drop tail, then prefix.
        db.memory_pressure_tick(3);
        assert_eq!(db.table.ram_tail_bytes(), 0);
        assert!(db.table.ram_prefix_bytes() > 0);
        db.memory_pressure_tick(3);
        assert_eq!(db.table.ram_prefix_bytes(), 0);
    }

    #[test]
    fn test_disk_index_view_ram_retains_new_spill_and_evicts_oldest_fifo() {
        use super::super::memory_run::MemoryRun;
        let dir = tempfile::tempdir().unwrap();
        let (disk, _) = DiskIndex::new(dir.path()).unwrap();
        let disk = Arc::new(disk);

        // Budget fits exactly one 10-entry segment, not two.
        let one_seg_bytes = 10 * OutputKV::SIZE;
        disk.cache_segments_in_ram(one_seg_bytes);

        let mk_run = |base: u8, h: i32| {
            let mut entries = Vec::new();
            for i in 0..10u8 {
                let mut key = [0u8; 36];
                key[0] = base;
                key[1] = i;
                entries.push(OutputKV::new_add(key, h, i as u64));
            }
            MemoryRun::build(entries)
        };

        disk.push_run_no_compact(mk_run(1, 100)).unwrap();
        {
            let segs = disk.segments.read();
            assert_eq!(segs.len(), 1);
            assert!(
                segs[0].has_hot_body(),
                "first spill should stay in view RAM"
            );
        }

        // Second spill evicts oldest segment's hot_body FIFO and keeps the newer spill in RAM.
        disk.push_run_no_compact(mk_run(2, 200)).unwrap();
        {
            let segs = disk.segments.read();
            assert_eq!(segs.len(), 2);
            assert!(
                !segs[0].has_hot_body(),
                "older spill should be evicted FIFO"
            );
            assert!(
                segs[1].has_hot_body(),
                "newest spill should stay in view RAM"
            );
        }
    }

    #[test]
    fn test_disk_index_view_ram_preserves_base_and_pins_compacted_segment() {
        use super::super::memory_run::MemoryRun;
        let dir = tempfile::tempdir().unwrap();
        let (disk, _) = DiskIndex::new(dir.path()).unwrap();
        let disk = Arc::new(disk);

        // Budget fits two 10-entry segments (base + newest), not three.
        let two_seg_bytes = 20 * OutputKV::SIZE;
        disk.cache_segments_in_ram(two_seg_bytes);

        let mk_run = |base: u8, h: i32| {
            let mut entries = Vec::new();
            for i in 0..10u8 {
                let mut key = [0u8; 36];
                key[0] = base;
                key[1] = i;
                entries.push(OutputKV::new_add(key, h, i as u64));
            }
            MemoryRun::build(entries)
        };

        disk.push_run_no_compact(mk_run(1, 100)).unwrap();
        disk.push_run_no_compact(mk_run(2, 200)).unwrap();
        disk.push_run_no_compact(mk_run(3, 300)).unwrap();
        {
            let segs = disk.segments.read();
            assert_eq!(segs.len(), 3);
            assert!(segs[0].has_hot_body(), "base seg[0] should stay hot");
            assert!(
                !segs[1].has_hot_body(),
                "middle spill seg[1] should evict FIFO"
            );
            assert!(
                segs[2].has_hot_body(),
                "newest spill seg[2] should stay hot"
            );
        }

        // Push 1 more spill so exactly 2 contiguous cold segments [1..=2] exist.
        // With view_ram_budget_bytes > 0, early mid-band compaction folds at >=2 cold segs.
        disk.push_run_no_compact(mk_run(4, 400)).unwrap();
        {
            let segs = disk.segments.read();
            assert_eq!(segs.len(), 4);
            assert!(segs[0].has_hot_body(), "base seg[0] remains hot");
            assert!(!segs[1].has_hot_body(), "seg[1] evicted cold");
            assert!(!segs[2].has_hot_body(), "seg[2] evicted cold");
            assert!(segs[3].has_hot_body(), "newest seg[3] hot");
        }
        // Budget fits base (10) + compacted (20) + newest (10) = 40 entries.
        disk.cache_segments_in_ram(40 * OutputKV::SIZE);
        // Ensure only the 2 middle segments [1..=2] are cold before compacting.
        {
            let segs = disk.segments.read();
            segs[1].clear_hot_body();
            segs[2].clear_hot_body();
        }
        disk.compact_oldest_if_needed().unwrap();
        {
            let segs = disk.segments.read();
            assert_eq!(segs.len(), 3, "base + 1 compacted (from 2 cold) + newest");
            assert!(segs[0].has_hot_body(), "base seg[0] remains hot");
            assert!(
                segs[1].has_hot_body(),
                "newly compacted segment must be cached in view RAM"
            );
            assert!(segs[2].has_hot_body(), "newest seg remains hot");
        }
    }

    #[test]
    fn test_clear_hot_pins_keep_seed_does_not_strand_middle_pin() {
        use super::super::memory_run::MemoryRun;
        let dir = tempfile::tempdir().unwrap();
        let (disk, _) = DiskIndex::new(dir.path()).unwrap();
        let disk = Arc::new(disk);

        disk.cache_segments_in_ram(100 * OutputKV::SIZE);
        let mk_run = |base: u8, h: i32| {
            let mut key = [0u8; 36];
            key[0] = base;
            MemoryRun::build(vec![OutputKV::new_add(key, h, base as u64)])
        };
        disk.push_run_no_compact(mk_run(1, 100)).unwrap();
        disk.push_run_no_compact(mk_run(2, 200)).unwrap();
        disk.push_run_no_compact(mk_run(3, 300)).unwrap();

        // Simulate seg[0] already evicted cold while seg[1..=2] are hot.
        disk.segments.read()[0].clear_hot_body();
        disk.clear_hot_pins_keep_seed();
        let segs = disk.segments.read();
        assert!(!segs[0].has_hot_body());
        assert!(
            !segs[1].has_hot_body(),
            "middle segment must not be kept as fake seed when seg[0] is cold"
        );
        assert!(!segs[2].has_hot_body());
    }

    #[test]
    fn test_disk_index_skips_lone_cold_segment_split_by_hot_pin() {
        use super::super::memory_run::MemoryRun;
        let dir = tempfile::tempdir().unwrap();
        let (disk, _) = DiskIndex::new(dir.path()).unwrap();
        let disk = Arc::new(disk);

        // Enable view-RAM mode (midband_min_compactable == 2).
        disk.cache_segments_in_ram(100 * OutputKV::SIZE);
        let mk_run = |base: u8, h: i32| {
            let mut key = [0u8; 36];
            key[0] = base;
            MemoryRun::build(vec![OutputKV::new_add(key, h, base as u64)])
        };
        disk.push_run_no_compact(mk_run(1, 100)).unwrap();
        disk.push_run_no_compact(mk_run(2, 200)).unwrap();
        disk.push_run_no_compact(mk_run(3, 300)).unwrap();

        // Arrange [cold, hot, cold]: total cold == 2, but contiguous cold run == 1.
        // Compaction must NOT photocopy seg[0] into itself (`1 seg -> 1 seg, GC'd 0`).
        let orig_seg0_path = {
            let segs = disk.segments.read();
            segs[0].clear_hot_body();
            segs[2].clear_hot_body();
            assert!(segs[1].has_hot_body());
            segs[0].path.clone()
        };
        disk.compact_oldest_if_needed().unwrap();
        let segs = disk.segments.read();
        assert_eq!(segs.len(), 3);
        assert_eq!(
            segs[0].path, orig_seg0_path,
            "lone leading cold segment must not be photocopied"
        );
    }

    #[test]
    fn test_view_ram_budget_uses_60pct_of_rss_budget() {
        // Only run default check when env override is unset.
        if std::env::var_os("BLVM_IBD_VIEW_RAM_MB").is_none() {
            // Very tight rss_budget (<=2 GiB): 0 MiB anonymous view RAM.
            assert_eq!(view_ram_budget_bytes(4_096, 2_048), 0);
            // 4 GiB / 0-swap (~2252 MiB budget) gets modest dynamic view cache (~20%)
            // for early/mid IBD; DiskIndex sheds it automatically under pressure.
            assert_eq!(view_ram_budget_bytes(4_096, 2_252), 450 * 1024 * 1024);
            assert_eq!(view_ram_budget_bytes(4_096, 2_560), 512 * 1024 * 1024);
            // 8 GiB class: 25% capped at 1024 MiB instead of 45% (2.4 GiB).
            assert_eq!(view_ram_budget_bytes(8_192, 4_000), 1_000 * 1024 * 1024);
            assert_eq!(view_ram_budget_bytes(8_192, 5_400), 1_024 * 1024 * 1024);
            // ≥16 GiB hosts unchanged (45% of rss_budget_mb, capped at 24 GiB).
            assert_eq!(view_ram_budget_bytes(17_800, 9_800), 4_410 * 1024 * 1024);
            assert_eq!(view_ram_budget_bytes(64_000, 47_081), 21_186 * 1024 * 1024);
            assert_eq!(view_ram_budget_bytes(96_000, 80_000), 24_576 * 1024 * 1024);
        }
    }

    #[test]
    fn test_view_ram_refuses_under_elevated_pressure_and_shed_clears_seed() {
        use crate::node::parallel_ibd::memory::{
            PressureLevel, publish_ibd_pressure, reset_ibd_pressure_on_session_end,
        };
        use crate::storage::ibd_engine::{IdCodec, OutputKV};
        reset_ibd_pressure_on_session_end();

        let tmp = NamedTempFile::new().unwrap();
        let db = UtxoDatabase::open(tmp.path(), 8 * 1024).unwrap();
        // Write 200 sorted entries directly to disk segment 0 and warm view RAM
        // (exercises chunked load_all_entries + zero-copy Arc<Vec<OutputKV>> hot_body).
        let entries: Vec<OutputKV> = (0u32..200)
            .map(|i| {
                let mut key = [0u8; 36];
                key[0..4].copy_from_slice(&i.to_be_bytes());
                OutputKV::new_add(key, 1, IdCodec::encode((i as u64) * 64, 32))
            })
            .collect();
        let expected_key = entries[123].key;
        let expected_id = entries[123].id;
        db.index
            .disk_index
            .push_sorted_segment_owned(entries)
            .unwrap();
        let (files, bytes) = db.index.disk_index.cache_segments_in_ram(64 * 1024 * 1024);
        assert_eq!(files, 1);
        assert!(bytes > 0);
        let mut ids = [crate::storage::ibd_engine::OutputId::MAX];
        db.index
            .disk_index
            .batch_query(&[expected_key], &mut ids, 10);
        assert_eq!(ids[0], expected_id);

        // Under Elevated pressure, DiskIndex must refuse new optional view-RAM reservations.
        publish_ibd_pressure(PressureLevel::Elevated);
        assert!(
            !db.index.disk_index.reserve_view_ram_for_new(4096),
            "reserve_view_ram_for_new must refuse under Elevated pressure"
        );
        publish_ibd_pressure(PressureLevel::None);
        assert!(
            db.index.disk_index.reserve_view_ram_for_new(4096),
            "reserve_view_ram_for_new should allow when pressure is None"
        );

        // Normal clear_hot_pins_keep_seed keeps seg 0, whereas hard shed_all_optional_caches
        // clears even seg 0 so host_oom_backstop / RSS_HARD_GATE releases all optional RAM.
        db.index.disk_index.clear_hot_pins_keep_seed();
        assert!(
            db.index.disk_index.segments.read()[0].has_hot_body(),
            "keep_seed retains seg 0"
        );
        db.shed_all_optional_caches();
        assert!(
            !db.index.disk_index.segments.read()[0].has_hot_body(),
            "shed_all_optional_caches must clear seg 0 hot_body too"
        );
        reset_ibd_pressure_on_session_end();
    }

    #[test]
    fn wave16_critical_incremental_trim_keeps_seed_and_newest_and_contiguous_cold_prefix() {
        use super::super::memory_run::MemoryRun;
        let dir = tempfile::tempdir().unwrap();
        let (disk, _) = DiskIndex::new(dir.path()).unwrap();
        let disk = Arc::new(disk);

        // Give plenty of view-RAM budget so all 6 segments stay hot initially.
        disk.cache_segments_in_ram(1024 * OutputKV::SIZE);
        for i in 0..6u8 {
            let mut entries = Vec::with_capacity(4);
            for j in 0..4u8 {
                let mut key = [0u8; 36];
                key[0] = i;
                key[1] = j;
                entries.push(OutputKV::new_add(key, (i as i32 + 1) * 100, j as u64));
            }
            disk.push_run_no_compact(MemoryRun::build(entries)).unwrap();
        }
        {
            let segs = disk.segments.read();
            assert_eq!(segs.len(), 6);
            assert!(segs.iter().all(|s| s.has_hot_body()));
        }

        // First Critical trim (~25% of 5 non-seed segments = 1.25 segs -> clears seg[1] and seg[2]).
        let seg_bytes = disk.segments.read()[1].body_bytes();
        let (cleared1, freed1) = disk.trim_hot_pins_for_critical_with_bounds(1, 1024 * 1024);
        assert_eq!(
            cleared1, 2,
            "25% of 5 equal segs is 1.25 -> must clear 2 oldest non-seed segs"
        );
        assert_eq!(freed1, seg_bytes * 2);
        {
            let segs = disk.segments.read();
            assert!(segs[0].has_hot_body(), "seed seg[0] must stay hot");
            assert!(
                !segs[1].has_hot_body(),
                "oldest non-seed seg[1] must be cold"
            );
            assert!(
                !segs[2].has_hot_body(),
                "next oldest non-seed seg[2] must be cold"
            );
            assert!(segs[3].has_hot_body(), "newer tail seg[3] must stay hot");
            assert!(segs[4].has_hot_body(), "newer tail seg[4] must stay hot");
            assert!(segs[5].has_hot_body(), "newest seg[5] must stay hot");
        }

        // Second Critical trim continues from seg[3], preserving contiguous cold prefix [1..=3].
        let (cleared2, _) = disk.trim_hot_pins_for_critical_with_bounds(1, 1024 * 1024);
        assert_eq!(
            cleared2, 1,
            "25% of 3 remaining non-seed segs -> clears 1 segment"
        );
        {
            let segs = disk.segments.read();
            assert!(segs[0].has_hot_body(), "seed seg[0] still hot");
            assert!(!segs[1].has_hot_body() && !segs[2].has_hot_body() && !segs[3].has_hot_body());
            assert!(
                segs[4].has_hot_body() && segs[5].has_hot_body(),
                "newest tail still hot"
            );
        }

        // View-RAM headroom ceiling must stay strictly below active elev_line (65% no-swap, 82% normal).
        assert!(DiskIndex::view_ram_headroom_pct(true) < 65);
        assert!(DiskIndex::view_ram_headroom_pct(false) < 82);
    }

    #[test]
    fn wave16_live_meminfo_blocks_oom_repromote_and_protects_weak_hardware() {
        use crate::node::parallel_ibd::memory::MemorySnapshot;

        // 1. Replay Wave 15 OOM at h=616k: validation stalled so pressure=0 and stale
        //    live_limit=20G, while co-tenant (/tmp 46G + rustc) drained sys_avail to 2,500 MB.
        //    Live /proc/meminfo floor (2 * 4096 = 8,192 MB) must immediately block re-promotion
        //    and bg memguard must trigger Emergency shed before global OOM!
        let w15_oom_snap = MemorySnapshot {
            mem_total_mb: 94_161,
            sys_avail_mb: 2_500,
            swap_total_mb: 16_383,
            swap_free_mb: 0,
            rss_mb: 12_000,
            rss_anon_mb: 12_000,
            vm_swap_mb: 0,
            ..Default::default()
        };
        assert!(
            !DiskIndex::view_ram_headroom_allows_with_snap(
                130 * 1024 * 1024,
                0,
                20_000,
                false,
                0,
                false,
                &w15_oom_snap,
            ),
            "stale pressure=0 must NOT allow optional view-RAM allocation when live sys_avail < 2*reserve"
        );
        assert_eq!(
            evaluate_bg_memguard_action(&w15_oom_snap, 20_000),
            BgMemAction::ShedEmergency,
            "bg memguard must immediately shed all optional caches when sys_avail < host_oom_reserve"
        );

        // 2. Weak hardware (4 GiB SBC, reserve=512 MiB):
        //    - Ample free RAM (1,800 MB avail, 700 MB anon vs 2,400 MB limit): view-RAM allowed, bg=None.
        let pi_ok = MemorySnapshot {
            mem_total_mb: 4_096,
            sys_avail_mb: 1_800,
            rss_anon_mb: 700,
            ..Default::default()
        };
        assert!(DiskIndex::view_ram_headroom_allows_with_snap(
            64 * 1024 * 1024,
            0,
            2_400,
            false,
            0,
            false,
            &pi_ok,
        ));
        assert_eq!(
            evaluate_bg_memguard_action(&pi_ok, 2_400),
            BgMemAction::None
        );

        //    - Tight RAM (700 MB avail < 1.5*512=768 MB): refuse new view-RAM + TrimCritical.
        let pi_tight = MemorySnapshot {
            mem_total_mb: 4_096,
            sys_avail_mb: 700,
            rss_anon_mb: 1_100,
            ..Default::default()
        };
        assert!(!DiskIndex::view_ram_headroom_allows_with_snap(
            64 * 1024 * 1024,
            0,
            2_400,
            false,
            0,
            false,
            &pi_tight,
        ));
        assert_eq!(
            evaluate_bg_memguard_action(&pi_tight, 2_400),
            BgMemAction::TrimCritical
        );

        //    - Host OOM imminent (450 MB avail < 512 MB reserve): ShedEmergency!
        let pi_oom = MemorySnapshot {
            mem_total_mb: 4_096,
            sys_avail_mb: 450,
            rss_anon_mb: 1_200,
            ..Default::default()
        };
        assert_eq!(
            evaluate_bg_memguard_action(&pi_oom, 2_400),
            BgMemAction::ShedEmergency
        );

        // 3. Clean 94 GiB run (16 GiB avail, 10 GiB anon vs 20 GiB limit): allowed & healthy!
        let clean_94g = MemorySnapshot {
            mem_total_mb: 94_161,
            sys_avail_mb: 16_000,
            swap_total_mb: 16_383,
            swap_free_mb: 0,
            rss_anon_mb: 10_000,
            ..Default::default()
        };
        assert!(DiskIndex::view_ram_headroom_allows_with_snap(
            150 * 1024 * 1024,
            0,
            20_000,
            false,
            0,
            false,
            &clean_94g,
        ));
        assert_eq!(
            evaluate_bg_memguard_action(&clean_94g, 20_000),
            BgMemAction::None
        );
    }

    #[test]
    fn wave17_fifo_hot_pin_rotation_under_anon_headroom_and_weak_hardware() {
        use crate::node::parallel_ibd::memory::MemorySnapshot;
        use crate::storage::ibd_engine::{IdCodec, OutputKV};

        let tmp = NamedTempFile::new().unwrap();
        let db = UtxoDatabase::open(tmp.path(), 8 * 1024).unwrap();
        let di = &db.index.disk_index;

        // Create 5 segments, each ~1.44 MiB (30_000 * 48B) so every segment is ≥1 MiB.
        for seg_idx in 0u32..5 {
            let entries: Vec<OutputKV> = (0u32..30_000)
                .map(|i| {
                    let mut key = [0u8; 36];
                    key[0..4].copy_from_slice(&seg_idx.to_be_bytes());
                    key[4..8].copy_from_slice(&i.to_be_bytes());
                    OutputKV::new_add(key, seg_idx as i32 + 1, IdCodec::encode(i as u64 * 32, 32))
                })
                .collect();
            di.push_sorted_segment_owned(entries).unwrap();
        }
        // Generous budget (64 MiB) so `pinned_bytes (~7.2 MiB) + new_bytes (2 MiB) << budget`.
        let (files, _) = di.cache_segments_in_ram(64 * 1024 * 1024);
        assert_eq!(files, 5);

        // 1. Weak 8 GiB / tight shared host right at 78% anon headroom:
        //    live_limit=1000 MB -> headroom_limit=780 MB.
        //    snap.rss_anon_mb=779 MB, new_bytes=2 MiB -> needs ≥1 MiB evicted even though
        //    `pinned_bytes + new_bytes << budget`. Must rotate oldest non-seed [1] out,
        //    preserve seed [0] + newest [2..=4], and allow pinning the brand-new segment!
        let at_headroom = MemorySnapshot {
            mem_total_mb: 8_192,
            sys_avail_mb: 3_000,
            rss_anon_mb: 779,
            ..Default::default()
        };
        assert!(
            di.reserve_view_ram_for_segment_with_snap(
                2 * 1024 * 1024,
                None,
                1_000,
                false,
                0,
                false,
                &at_headroom,
            ),
            "must allow pinning brand-new hot segment by rotating oldest non-seed [1]"
        );
        {
            let segs = di.segments.read();
            assert!(segs[0].has_hot_body(), "seed [0] must stay pinned");
            assert!(
                !segs[1].has_hot_body(),
                "oldest non-seed [1] must rotate cold"
            );
            assert!(
                segs[2].has_hot_body() && segs[3].has_hot_body() && segs[4].has_hot_body(),
                "newer tail [2..=4] must stay hot"
            );
        }

        // 2. Non-destructive pre-flight: when anon is way above headroom (needs 100 MiB
        //    evicted, but only ~4.3 MiB non-seed pins remain), refuse WITHOUT clearing
        //    any remaining hot pins!
        let way_over = MemorySnapshot {
            mem_total_mb: 8_192,
            sys_avail_mb: 3_000,
            rss_anon_mb: 880,
            ..Default::default()
        };
        assert!(
            !di.reserve_view_ram_for_segment_with_snap(
                2 * 1024 * 1024,
                None,
                1_000,
                false,
                0,
                false,
                &way_over,
            ),
            "must refuse when non-seed pins cannot bring anon under headroom"
        );
        {
            let segs = di.segments.read();
            assert!(
                segs[0].has_hot_body()
                    && segs[2].has_hot_body()
                    && segs[3].has_hot_body()
                    && segs[4].has_hot_body(),
                "non-destructive pre-flight must leave existing pins untouched on refusal"
            );
        }

        // 3. Hard host OOM guard (sys_avail < 2 * reserve_mb = 1024 MB on 8 GiB host):
        //    refuse without touching any pins.
        let host_low = MemorySnapshot {
            mem_total_mb: 8_192,
            sys_avail_mb: 900,
            rss_anon_mb: 400,
            ..Default::default()
        };
        assert!(
            !di.reserve_view_ram_for_segment_with_snap(
                2 * 1024 * 1024,
                None,
                1_000,
                false,
                0,
                false,
                &host_low,
            ),
            "must refuse when host MemAvailable is below 2x OOM reserve"
        );
        {
            let segs = di.segments.read();
            assert!(segs[2].has_hot_body() && segs[4].has_hot_body());
        }
    }

    #[serial_test::serial(ibd_pressure)]
    #[test]
    fn test_warm_view_files_reserves_disk_index_before_table_prefix() {
        use crate::node::parallel_ibd::memory::reset_ibd_pressure_on_session_end;
        use crate::storage::ibd_engine::{IdCodec, OutputKV};
        reset_ibd_pressure_on_session_end();

        let tmp = NamedTempFile::new().unwrap();
        let db = UtxoDatabase::open(tmp.path(), 8 * 1024).unwrap();
        // Write a segment to DiskIndex and warm with a 4 GiB rss_budget (ram_budget = 1.8 GiB).
        let entries: Vec<OutputKV> = (0u32..256)
            .map(|i| {
                let mut key = [0u8; 36];
                key[0..4].copy_from_slice(&i.to_be_bytes());
                OutputKV::new_add(key, 1, IdCodec::encode((i as u64) * 64, 32))
            })
            .collect();
        db.index
            .disk_index
            .push_sorted_segment_owned(entries)
            .unwrap();
        db.warm_view_files_with_rss_budget(4_096);
        assert!(
            db.index.disk_index.segments.read()[0].has_hot_body(),
            "DiskIndex segment must be cached in view RAM ahead of utxo_table prefix"
        );
        reset_ibd_pressure_on_session_end();
    }

    #[test]
    fn test_prepare_and_commit_append_matches_append_and_classify() {
        use blvm_protocol::{
            BlockHeader, OutPoint, Transaction, TransactionInput, TransactionOutput,
        };

        let tmp = NamedTempFile::new().unwrap();
        let db = UtxoDatabase::open(tmp.path(), 64 * 1024).unwrap();

        let cb1 = Transaction {
            version: 1,
            inputs: vec![].into(),
            outputs: vec![TransactionOutput {
                value: 5_000_000_000,
                script_pubkey: vec![0x51, 0xaa].into(),
            }]
            .into(),
            lock_time: 0,
        };
        let txid_cb1 = [0x11u8; 32];
        let block1 = Block {
            header: BlockHeader::default(),
            transactions: vec![cb1].into(),
        };
        let prep1 = UtxoDatabase::prepare_append(&block1, &[txid_cb1], 1);
        let (_pin1, ext1, intra1) = db.commit_prepared_append(prep1).unwrap();
        assert!(ext1.is_empty());
        assert!(intra1.is_empty());

        // Block 2: tx1 spends block1 coinbase (external), tx2 spends tx1 output (intra-block).
        let cb2 = Transaction {
            version: 1,
            inputs: vec![].into(),
            outputs: vec![TransactionOutput {
                value: 5_000_000_000,
                script_pubkey: vec![0x52].into(),
            }]
            .into(),
            lock_time: 0,
        };
        let tx1 = Transaction {
            version: 1,
            inputs: vec![TransactionInput {
                prevout: OutPoint {
                    hash: txid_cb1,
                    index: 0,
                },
                script_sig: vec![].into(),
                sequence: 0xffff_ffff,
            }]
            .into(),
            outputs: vec![TransactionOutput {
                value: 4_999_990_000,
                script_pubkey: vec![0x53, 0xbb, 0xcc].into(),
            }]
            .into(),
            lock_time: 0,
        };
        let txid_tx1 = [0x22u8; 32];
        let tx2 = Transaction {
            version: 1,
            inputs: vec![TransactionInput {
                prevout: OutPoint {
                    hash: txid_tx1,
                    index: 0,
                },
                script_sig: vec![].into(),
                sequence: 0xffff_ffff,
            }]
            .into(),
            outputs: vec![TransactionOutput {
                value: 4_999_980_000,
                script_pubkey: vec![0x54].into(),
            }]
            .into(),
            lock_time: 0,
        };
        let block2 = Block {
            header: BlockHeader::default(),
            transactions: vec![cb2, tx1, tx2].into(),
        };
        let tx_ids2 = [[0x20u8; 32], txid_tx1, [0x33u8; 32]];
        let prep2 = UtxoDatabase::prepare_append(&block2, &tx_ids2, 2);
        let (_pin2, ext2, intra2) = db.commit_prepared_append(prep2).unwrap();
        assert_eq!(ext2.len(), 1);
        assert_eq!(intra2.len(), 1);
        // Fetch both external and intra-block resolved outputs to verify offset fixup.
        let mut ext_ids = vec![crate::storage::ibd_engine::OutputId::MAX; 1];
        db.query(&ext2, &mut ext_ids, 2);
        assert_ne!(ext_ids[0], crate::storage::ibd_engine::OutputId::MAX);
        let mut details = Vec::new();
        db.fetch(&[ext_ids[0], intra2[0].1], &mut details).unwrap();
        assert_eq!(details.len(), 2);
        assert_eq!(details[0].header.amount, 5_000_000_000);
        assert_eq!(details[1].header.amount, 4_999_990_000);
        assert_eq!(details[1].utxo.script_pubkey.as_ref(), &[0x53, 0xbb, 0xcc]);
    }
}

fn view_ram_budget_bytes(avail_mb: u64, rss_budget_mb: u64) -> usize {
    // Optional anonymous-RAM view cache (`hot_body` + `ram_prefix` + `ram_tail`).
    // Scales with `rss_budget_mb` rather than statically disabling view RAM on 4–6 GiB
    // hosts: early/mid IBD benefits from hot caching while the UTXO index fits in RAM,
    // and `DiskIndex::reserve_view_ram_for_segment_with_snap` + `MemoryGuard` pressure
    // shedding dynamically rotate/drop hot bodies as live headroom tightens.
    let default_mb: usize = if rss_budget_mb > 0 {
        if rss_budget_mb <= 2048 {
            0
        } else if rss_budget_mb <= 3072 {
            // 4 GiB / 0-swap (~2252 MiB budget) gets ~450 MiB dynamic view cache while
            // early/mid IBD fits in RAM; sheds automatically under Elevated/Critical.
            (rss_budget_mb.saturating_mul(20) / 100) as usize
        } else if avail_mb > 0 && avail_mb <= 9_216 {
            // 8 GiB class: cap at 25% / 1024 MiB instead of 45% (~2.4 GiB) so blooms,
            // MemoryAge, and OS page cache retain headroom before pressure triggers.
            ((rss_budget_mb.saturating_mul(25) / 100) as usize).min(1024)
        } else {
            // Allow up to 24 GiB on high-RAM hosts (still capped at 45% of `rss_budget_mb`
            // and guarded by `DiskIndex::view_ram_headroom_allows` + `MemoryGuard` shedding)
            // so the full ~9.4 GiB mainnet UTXO DiskIndex stays hot in RAM through 978k+.
            ((rss_budget_mb.saturating_mul(45) / 100) as usize).clamp(512, 24_576)
        }
    } else if avail_mb >= 10_240 {
        2048
    } else if avail_mb >= 4096 {
        512
    } else {
        0
    };
    let mb = std::env::var("BLVM_IBD_VIEW_RAM_MB")
        .ok()
        .and_then(|s| s.trim().parse::<usize>().ok())
        .unwrap_or(default_mb);
    mb.saturating_mul(1024 * 1024)
}

fn warm_file(path: &Path) -> u64 {
    use std::io::Read;
    let mut file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(_) => return 0,
    };
    let mut buf = vec![0u8; 1024 * 1024];
    let mut total = 0u64;
    loop {
        match file.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => total += n as u64,
        }
    }
    total
}
