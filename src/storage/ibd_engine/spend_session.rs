//! `SpendSession`: one-block UTXO resolution session.
//!
//! ## Two-phase design
//!
//! **Phase 1 — `SpendSession::append` (serial; dispatch or dedicated append thread)**
//! Calls `db.append()` to record this block's outputs + input delete-markers in the index.
//! Returns a `PartialSpendSession` that carries the `Pin` (prevents compacter eviction),
//! the classified input keys, and a back-reference to the engine. This phase is write-only
//! and completes in O(outputs + inputs) time with no disk reads. Height order is preserved by
//! a single consumer (orchestrator or `ibd-engine-append`).
//!
//! **Phase 2 — `SpendSession::complete` (worker thread, parallel)**
//! Consumes the `PartialSpendSession` and performs:
//! - `db.query(sorted_external_keys)` → `OutputId[]`   (binary search, read-only)
//! - `db.fetch(sorted_ids)` → `OutputDetail[]`          (tail/disk read, batched lock)
//! - Build `key_to_idx`, `local_spends`
//!
//! Moving Phase 2 to workers means all N workers can run query+fetch in parallel, while Phase 1
//! stays sequential on one thread (orchestrator or dedicated append). Height ordering is
//! preserved because that single consumer appends in height order before enqueueing workers.
//!
//! ## Intra-block filtering
//! Replicates `block_input_keys_into_filtered_with_tx_ids` logic:
//! - Skip entire coinbase transaction (`is_coinbase(tx)`)
//! - For non-coinbase txs: skip inputs whose `prevout.hash ∈ {tx_ids[1..spending_idx]}`
//!   (i.e., funded by an earlier non-coinbase tx in this block). These are resolved from
//!   the engine's in-memory tail outputs appended in `db.append`.
//!
//! ## Ordering guarantee
//! Phase 1 appends happen on a single thread in height order. By the time a worker's Phase 2
//! runs for block h, all blocks 1..=h have already been appended (append is ahead of workers).
//! Workers query with `before=h` so they never see their own deletes.

use super::database::UtxoDatabase;
use super::memory_age::Pin;
use super::types::{
    IdCodec, OUTPUT_ID_DELETED, OutputDetail, OutputId, OutputKey, outpoint_to_output_key,
    output_key_to_outpoint,
};
use blvm_consensus::utxo_overlay::UtxoLookup;
use blvm_protocol::transaction::is_coinbase;
use blvm_protocol::types::SharedByteString;
use blvm_protocol::{Block, OutPoint, UTXO};
use rustc_hash::FxHashMap;
use std::cell::RefCell;
use std::sync::{Arc, OnceLock};
use std::time::Instant;

thread_local! {
    static FETCH_IDS_SCRATCH: RefCell<Vec<OutputId>> = const { RefCell::new(Vec::new()) };
    /// Reuse per-block query shells (plan backlog: SpendSession::complete alloc).
    static IDS_SCRATCH: RefCell<Vec<OutputId>> = const { RefCell::new(Vec::new()) };
    static FETCH_ORDER_SCRATCH: RefCell<Vec<(usize, OutputId)>> = const { RefCell::new(Vec::new()) };
    static KEY_TO_IDX_SCRATCH: RefCell<FxHashMap<OutputKey, usize>> =
        RefCell::new(FxHashMap::with_hasher(Default::default()));
}

/// `BLVM_IBD_HOTPATH_TIMERS=N` → log `[IBD_HOTPATH]` every N heights.
/// Default **1000**. `0` disables.
/// Works without `--features profile` so release-fast can attribute query/fetch/fill.
pub fn hotpath_timer_sample() -> u64 {
    static SAMPLE: OnceLock<u64> = OnceLock::new();
    *SAMPLE.get_or_init(|| {
        std::env::var("BLVM_IBD_HOTPATH_TIMERS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(1000)
    })
}

// ─── Phase 1 result ─────────────────────────────────────────────────────────

/// Output of Phase 1 (`SpendSession::append`). Carries everything needed to complete Phase 2
/// on a worker thread. Cheap to send across a channel.
pub struct PartialSpendSession {
    /// RAII pin that prevents the compacter from merging height `h` away.
    pub pin: Pin,
    /// Sorted external input keys (keys from blocks prior to this one).
    pub external_keys: Vec<OutputKey>,
    /// Intra-block input keys (funded by earlier non-coinbase txs in the same block).
    ///
    /// The table `OutputId`s for those keys are stashed on `db` for `complete`.
    /// The public field stays `Vec<OutputKey>` so existing struct literals keep compiling.
    pub intra_block_keys: Vec<OutputKey>,
    /// Block height (used for `before` filtering in query and for local-spend lookup).
    pub height: i32,
    /// Reference to the engine (needed for Phase 2 query+fetch).
    pub db: Arc<UtxoDatabase>,
}

// ─── Phase 2 result ─────────────────────────────────────────────────────────

/// Resolved inputs for one block. Built by `SpendSession::complete` on the worker thread;
/// consumed to build the `UtxoSet` for `validate_block_only`.
///
/// The age-0 pin is released inside `complete()` after query+fetch — validation no longer
/// needs the pin, and holding it through `validate_block_only` was the main PIN_BLOCKED
/// amplifier (pipeline_depth tip heights blocking age-0 merges).
pub struct SpendSession {
    /// Resolved external inputs (from prior blocks), in fetch order.
    pub details: Vec<OutputDetail>,
    /// Maps `OutputKey → index into details`. Worker uses this for UTXO lookup.
    pub key_to_idx: FxHashMap<OutputKey, usize>,
    /// Intra-block inputs (funded by earlier non-coinbase txs in the same block).
    /// Resolved from the engine's in-memory tail outputs appended in `db.append`.
    pub local_spends: FxHashMap<OutputKey, OutputDetail>,
    /// Phase-2 sub-timers (ms). Always filled; logged when `BLVM_IBD_HOTPATH_TIMERS` is set.
    pub query_ms: u64,
    /// Split of `query_ms`: in-RAM ages vs DiskIndex fallback (from `take_last_query_split_ms`).
    pub ages_ms: u64,
    pub disk_ms: u64,
    /// F5a: DiskIndex I/O from the query that filled `disk_ms`.
    pub disk_preads: u64,
    pub disk_pread_kb: u64,
    pub disk_max_pread_kb: u64,
    pub disk_cands: u64,
    pub disk_segs: u64,
    pub fetch_ms: u64,
    /// key_to_idx build + intra-block resolve.
    pub map_ms: u64,
}

/// Resolved inputs for one block, stored in a map-free sorted layout (`P5`).
///
/// Built by [`PartialSpendSession::complete_sorted`] on the worker thread. Reuses the already-
/// sorted `external_keys` slice from Phase 1 plus a flat `key_to_detail` index vector instead
/// of allocating and hashing a per-block `FxHashMap<OutputKey, usize>`.
pub struct SortedSpendSession {
    /// Resolved external inputs (from prior blocks), in file-offset fetch order.
    pub details: Vec<OutputDetail>,
    /// Strictly sorted, deduplicated external input keys (moved from `PartialSpendSession`).
    pub sorted_keys: Vec<OutputKey>,
    /// Maps position `i` in `sorted_keys` to an index into `details`, or `u32::MAX` if unresolved.
    pub key_to_detail: Vec<u32>,
    /// Number of resolved external keys (`key_to_detail[i] != u32::MAX`).
    pub resolved_external_count: usize,
    /// Intra-block inputs (funded by earlier non-coinbase txs in the same block), sorted by key.
    pub local_spends: Vec<(OutputKey, OutputDetail)>,
    /// Phase-2 sub-timers (ms). Always filled; logged when `BLVM_IBD_HOTPATH_TIMERS` is set.
    pub query_ms: u64,
    /// Split of `query_ms`: in-RAM ages vs DiskIndex fallback (from `take_last_query_split_ms`).
    pub ages_ms: u64,
    pub disk_ms: u64,
    /// F5a: DiskIndex I/O from the query that filled `disk_ms`.
    pub disk_preads: u64,
    pub disk_pread_kb: u64,
    pub disk_max_pread_kb: u64,
    pub disk_cands: u64,
    pub disk_segs: u64,
    pub fetch_ms: u64,
    /// Map build time (ms). Always `0` for `SortedSpendSession` since no map is built.
    pub map_ms: u64,
}

impl SortedSpendSession {
    /// Look up a resolved **external** (pre-block) input by its 36-byte [`OutputKey`] via
    /// binary search (zero hashing).
    ///
    /// Intra-block outputs (`local_spends`) are intentionally omitted here so the base view
    /// preserves the `C1` invariant (no forward/self/duplicate intra-block spends or false
    /// BIP30 collisions); use [`Self::get_by_key_including_local`] for MuHash cancellation.
    #[inline]
    pub fn get_by_key(&self, key: &OutputKey) -> Option<&UTXO> {
        if let Ok(pos) = self.sorted_keys.binary_search(key) {
            let detail_idx = self.key_to_detail[pos];
            if detail_idx != u32::MAX {
                return Some(&self.details[detail_idx as usize].utxo);
            }
        }
        None
    }

    /// Look up a resolved input (external or intra-block) for MuHash spend cancellation.
    #[inline]
    pub fn get_by_key_including_local(&self, key: &OutputKey) -> Option<&UTXO> {
        if let Some(u) = self.get_by_key(key) {
            return Some(u);
        }
        if let Ok(pos) = self.local_spends.binary_search_by(|(k, _)| k.cmp(key)) {
            return Some(&self.local_spends[pos].1.utxo);
        }
        None
    }

    /// Total resolved external (pre-block) inputs, matching [`SpendSessionLookup::len`].
    #[inline]
    pub fn resolved_len(&self) -> usize {
        self.resolved_external_count
    }

    /// In-place `UtxoSet` fill matching [`session_fill_utxo_set`] (external pre-block coins only).
    pub fn fill_utxo_set(&self, out: &mut blvm_protocol::UtxoSet) {
        out.clear();
        out.reserve(self.resolved_external_count);
        for (key, &detail_idx) in self.sorted_keys.iter().zip(self.key_to_detail.iter()) {
            if detail_idx != u32::MAX {
                let op = output_key_to_outpoint(key);
                out.insert(op, Arc::new(self.details[detail_idx as usize].utxo.clone()));
            }
        }
    }

    /// Copy only external coinbase prevouts into `out` (F75), matching [`session_fill_coinbase_utxos`].
    pub fn fill_coinbase_utxos(&self, out: &mut blvm_protocol::UtxoSet) {
        out.clear();
        for (key, &detail_idx) in self.sorted_keys.iter().zip(self.key_to_detail.iter()) {
            if detail_idx != u32::MAX {
                let utxo = &self.details[detail_idx as usize].utxo;
                if utxo.is_coinbase {
                    out.insert(output_key_to_outpoint(key), Arc::new(utxo.clone()));
                }
            }
        }
    }
}

impl PartialSpendSession {
    /// Phase 2 (map-free sorted layout, `P5`): query the index and fetch UTXO details on a
    /// worker thread without allocating or hashing a per-block `FxHashMap`.
    pub fn complete_sorted(self) -> anyhow::Result<SortedSpendSession> {
        let stashed = self.db.take_intra_block_ids(self.height);
        let PartialSpendSession {
            pin,
            mut external_keys,
            intra_block_keys,
            height,
            db,
        } = self;

        // `UtxoDatabase::prepare_append` produces strictly sorted, deduplicated keys. Guard
        // against synthetic external struct literals so `binary_search` always holds.
        if !external_keys.windows(2).all(|w| w[0] < w[1]) {
            external_keys.sort_unstable();
            external_keys.dedup();
        }

        let t_query = Instant::now();
        let (
            query_ms,
            ages_ms,
            disk_ms,
            disk_preads,
            disk_pread_kb,
            disk_max_pread_kb,
            disk_cands,
            disk_segs,
            details,
            key_to_detail,
            resolved_external_count,
            fetch_ms,
        ) = IDS_SCRATCH.with(|ids_cell| {
            FETCH_ORDER_SCRATCH.with(|order_cell| {
                let mut ids = ids_cell.borrow_mut();
                ids.clear();
                ids.resize(external_keys.len(), OutputId::MAX);
                db.query(&external_keys, &mut ids, height);
                let query_ms = t_query.elapsed().as_millis() as u64;
                let (ages_ms, disk_ms) = super::index::take_last_query_split_ms();
                let (disk_preads, disk_pread_kb, disk_max_pread_kb, disk_cands, disk_segs) =
                    super::index::take_last_disk_io_stats();

                let t_fetch = Instant::now();
                let mut fetch_order = order_cell.borrow_mut();
                fetch_order.clear();
                for (i, id) in ids.iter().enumerate() {
                    if *id != OutputId::MAX && *id != OUTPUT_ID_DELETED {
                        fetch_order.push((i, *id));
                    }
                }
                fetch_order.sort_unstable_by_key(|&(_, id)| IdCodec::decode(id).0);

                let mut raw_details: Vec<OutputDetail> = Vec::new();
                FETCH_IDS_SCRATCH.with(|cell| {
                    let mut fetch_ids = cell.borrow_mut();
                    fetch_ids.clear();
                    fetch_ids.reserve(fetch_order.len());
                    fetch_ids.extend(fetch_order.iter().map(|&(_, id)| id));
                    raw_details.reserve(fetch_ids.len());
                    db.fetch(&fetch_ids, &mut raw_details)?;
                    Ok::<(), anyhow::Error>(())
                })?;
                let fetch_ms = t_fetch.elapsed().as_millis() as u64;

                let mut key_to_detail = vec![u32::MAX; external_keys.len()];
                debug_assert!(fetch_order.len() < u32::MAX as usize);
                for (fetch_rank, &(key_idx, _id)) in fetch_order.iter().enumerate() {
                    key_to_detail[key_idx] = fetch_rank as u32;
                }
                let resolved_external_count = fetch_order.len();

                Ok::<_, anyhow::Error>((
                    query_ms,
                    ages_ms,
                    disk_ms,
                    disk_preads,
                    disk_pread_kb,
                    disk_max_pread_kb,
                    disk_cands,
                    disk_segs,
                    raw_details,
                    key_to_detail,
                    resolved_external_count,
                    fetch_ms,
                ))
            })
        })?;

        let local_spends = match stashed {
            Some(pairs) => resolve_intra_block_ids_sorted(&db, pairs)?,
            None => resolve_intra_block_sorted(&db, intra_block_keys, height)?,
        };

        // Pin only protects query+fetch from merging away this height's Add entries.
        drop(pin);

        Ok(SortedSpendSession {
            details,
            sorted_keys: external_keys,
            key_to_detail,
            resolved_external_count,
            local_spends,
            query_ms,
            ages_ms,
            disk_ms,
            disk_preads,
            disk_pread_kb,
            disk_max_pread_kb,
            disk_cands,
            disk_segs,
            fetch_ms,
            map_ms: 0,
        })
    }

    /// Phase 2: query the index and fetch UTXO details. Runs on a worker thread.
    ///
    /// Safe to call in parallel across workers because:
    /// 1. All Phase 1 appends are done before any Phase 2 starts (dispatch is ahead).
    /// 2. Workers use `before=height` which filters out concurrent same-height additions.
    /// 3. The table's fetch path is lock-safe (one mutex per fetch call; no per-record lock).
    pub fn complete(self) -> anyhow::Result<SpendSession> {
        let stashed = self.db.take_intra_block_ids(self.height);
        let PartialSpendSession {
            pin,
            external_keys,
            intra_block_keys,
            height,
            db,
        } = self;

        // Step 1: query external keys (batch binary-search in age-tiered index).
        let t_query = Instant::now();
        let (
            query_ms,
            ages_ms,
            disk_ms,
            disk_preads,
            disk_pread_kb,
            disk_max_pread_kb,
            disk_cands,
            disk_segs,
            details,
            key_to_idx,
            fetch_ms,
            map_ms,
        ) = IDS_SCRATCH.with(|ids_cell| {
            FETCH_ORDER_SCRATCH.with(|order_cell| {
                KEY_TO_IDX_SCRATCH.with(|map_cell| {
                    let mut ids = ids_cell.borrow_mut();
                    ids.clear();
                    ids.resize(external_keys.len(), OutputId::MAX);
                    db.query(&external_keys, &mut ids, height);
                    let query_ms = t_query.elapsed().as_millis() as u64;
                    let (ages_ms, disk_ms) = super::index::take_last_query_split_ms();
                    let (disk_preads, disk_pread_kb, disk_max_pread_kb, disk_cands, disk_segs) =
                        super::index::take_last_disk_io_stats();

                    let t_fetch = Instant::now();
                    let mut fetch_order = order_cell.borrow_mut();
                    fetch_order.clear();
                    for (i, id) in ids.iter().enumerate() {
                        if *id != OutputId::MAX && *id != OUTPUT_ID_DELETED {
                            fetch_order.push((i, *id));
                        }
                    }
                    fetch_order.sort_unstable_by_key(|&(_, id)| IdCodec::decode(id).0);

                    let mut raw_details: Vec<OutputDetail> = Vec::new();
                    FETCH_IDS_SCRATCH.with(|cell| {
                        let mut fetch_ids = cell.borrow_mut();
                        fetch_ids.clear();
                        fetch_ids.reserve(fetch_order.len());
                        fetch_ids.extend(fetch_order.iter().map(|&(_, id)| id));
                        raw_details.reserve(fetch_ids.len());
                        db.fetch(&fetch_ids, &mut raw_details)?;
                        Ok::<(), anyhow::Error>(())
                    })?;
                    let fetch_ms = t_fetch.elapsed().as_millis() as u64;

                    let t_map = Instant::now();
                    let mut key_to_idx = map_cell.borrow_mut();
                    key_to_idx.clear();
                    key_to_idx.reserve(fetch_order.len());
                    for (fetch_rank, (key_idx, _id)) in fetch_order.iter().enumerate() {
                        let key = external_keys[*key_idx];
                        key_to_idx.insert(key, fetch_rank);
                    }
                    let key_to_idx = std::mem::take(&mut *key_to_idx);
                    let map_ms = t_map.elapsed().as_millis() as u64;

                    Ok::<_, anyhow::Error>((
                        query_ms,
                        ages_ms,
                        disk_ms,
                        disk_preads,
                        disk_pread_kb,
                        disk_max_pread_kb,
                        disk_cands,
                        disk_segs,
                        raw_details,
                        key_to_idx,
                        fetch_ms,
                        map_ms,
                    ))
                })
            })
        })?;

        // Step 4: in-crate appends stashed `(key, OutputId)` pairs. A struct literal
        // built outside this crate has only `intra_block_keys` and uses the query path.
        let local_spends = match stashed {
            Some(pairs) => resolve_intra_block_ids(&db, pairs)?,
            None => resolve_intra_block(&db, intra_block_keys, height)?,
        };

        // Pin only protects query+fetch from merging away this height's Add entries.
        // Drop before returning so validation / result queue do not stall age-0 merges.
        drop(pin);

        Ok(SpendSession {
            details,
            key_to_idx,
            local_spends,
            query_ms,
            ages_ms,
            disk_ms,
            disk_preads,
            disk_pread_kb,
            disk_max_pread_kb,
            disk_cands,
            disk_segs,
            fetch_ms,
            map_ms,
        })
    }
}

impl SpendSession {
    /// Phase 1: append this block's outputs + delete-markers to the engine index.
    ///
    /// Called sequentially on the append consumer (dispatch or `ibd-engine-append`). Returns a
    /// `PartialSpendSession` to be
    /// sent to the worker for Phase 2 completion.
    ///
    /// Delegates to `UtxoDatabase::append_and_classify` which builds the `tx_id_set` and
    /// classifies inputs in a single pass — eliminating the duplicate `HashSet` that this
    /// function previously constructed after the `db.append` call.
    pub fn append(
        db: Arc<UtxoDatabase>,
        block: &Block,
        tx_ids: &[[u8; 32]],
        height: i32,
    ) -> anyhow::Result<PartialSpendSession> {
        let prepared = UtxoDatabase::prepare_append(block, tx_ids, height);
        Self::append_prepared(db, prepared)
    }

    /// Zero-copy `FlatBlock` Phase 1 append (`P7` Phase A).
    pub fn append_flat(
        db: Arc<UtxoDatabase>,
        flat: &blvm_primitives::FlatBlock,
        tx_ids: &[[u8; 32]],
        height: i32,
    ) -> anyhow::Result<PartialSpendSession> {
        let prepared = UtxoDatabase::prepare_append_flat(flat, tx_ids, height);
        Self::append_prepared(db, prepared)
    }

    /// Phase 1 commit for a block pre-encoded and classified off-thread by
    /// [`UtxoDatabase::prepare_append`] (e.g., on `ibd-engine-prep` threads).
    pub fn append_prepared(
        db: Arc<UtxoDatabase>,
        prepared: super::database::PreparedAppend,
    ) -> anyhow::Result<PartialSpendSession> {
        let height = prepared.height;
        let (pin, external_keys, intra_pairs) = db.commit_prepared_append(prepared)?;
        let intra_block_keys: Vec<OutputKey> = intra_pairs.iter().map(|(key, _)| *key).collect();
        db.stash_intra_block_ids(height, intra_pairs);
        Ok(PartialSpendSession {
            pin,
            external_keys,
            intra_block_keys,
            height,
            db,
        })
    }

    /// Legacy combined path (dispatch thread does everything). Kept for compatibility
    /// and used in tests. In production IBD the two-phase path is used.
    pub fn resolve(
        db: &UtxoDatabase,
        block: &Block,
        tx_ids: &[[u8; 32]],
        height: i32,
    ) -> anyhow::Result<Self> {
        let (pin, external_keys, intra_block_ids) =
            db.append_and_classify(block, tx_ids, height)?;

        let mut ids: Vec<OutputId> = vec![OutputId::MAX; external_keys.len()];
        db.query(&external_keys, &mut ids, height);

        let mut fetch_order: Vec<(usize, OutputId)> = ids
            .iter()
            .enumerate()
            .filter(|&(_, id)| *id != OutputId::MAX && *id != OUTPUT_ID_DELETED)
            .map(|(i, id)| (i, *id))
            .collect();
        fetch_order.sort_unstable_by_key(|&(_, id)| IdCodec::decode(id).0);

        let fetch_ids: Vec<OutputId> = fetch_order.iter().map(|&(_, id)| id).collect();
        let mut raw_details: Vec<OutputDetail> = Vec::with_capacity(fetch_ids.len());
        db.fetch(&fetch_ids, &mut raw_details)?;

        let mut key_to_idx: FxHashMap<OutputKey, usize> =
            FxHashMap::with_capacity_and_hasher(fetch_order.len(), Default::default());
        for (fetch_rank, (key_idx, _id)) in fetch_order.iter().enumerate() {
            let key = external_keys[*key_idx];
            key_to_idx.insert(key, fetch_rank);
        }
        let details = raw_details; // move, no per-entry clone

        let local_spends = resolve_intra_block_ids(db, intra_block_ids)?;

        // Same as two-phase path: pin only needed through query+fetch.
        drop(pin);

        Ok(SpendSession {
            details,
            key_to_idx,
            local_spends,
            query_ms: 0,
            ages_ms: 0,
            disk_ms: 0,
            disk_preads: 0,
            disk_pread_kb: 0,
            disk_max_pread_kb: 0,
            disk_cands: 0,
            disk_segs: 0,
            fetch_ms: 0,
            map_ms: 0,
        })
    }
}

// ─── Intra-block batch resolver ──────────────────────────────────────────────

/// Resolve `intra_block_keys` when no id stash is present (external struct literals).
fn resolve_intra_block(
    db: &UtxoDatabase,
    mut keys: Vec<OutputKey>,
    height: i32,
) -> anyhow::Result<FxHashMap<OutputKey, OutputDetail>> {
    if keys.is_empty() {
        return Ok(FxHashMap::default());
    }
    keys.sort_unstable();
    keys.dedup();
    let mut ids = vec![OutputId::MAX; keys.len()];
    db.query(&keys, &mut ids, height + 1);
    let mut fetch_pairs: Vec<(usize, OutputId)> = ids
        .iter()
        .enumerate()
        .filter(|&(_, id)| *id != OutputId::MAX && *id != OUTPUT_ID_DELETED)
        .map(|(i, id)| (i, *id))
        .collect();
    fetch_pairs.sort_unstable_by_key(|&(_, id)| IdCodec::decode(id).0);
    let mut raw: Vec<OutputDetail> = Vec::new();
    FETCH_IDS_SCRATCH.with(|cell| {
        let mut fetch_ids = cell.borrow_mut();
        fetch_ids.clear();
        fetch_ids.reserve(fetch_pairs.len());
        fetch_ids.extend(fetch_pairs.iter().map(|&(_, id)| id));
        raw.reserve(fetch_ids.len());
        db.fetch(&fetch_ids, &mut raw)?;
        Ok::<(), anyhow::Error>(())
    })?;
    let mut map = FxHashMap::with_capacity_and_hasher(fetch_pairs.len(), Default::default());
    let mut raw_iter = raw.into_iter();
    for &(key_idx, _) in fetch_pairs.iter() {
        if let Some(detail) = raw_iter.next() {
            map.insert(keys[key_idx], detail);
        }
    }
    Ok(map)
}

/// Resolve intra-block `(key, OutputId)` pairs directly from the engine tail via one batch fetch.
///
/// Since `append_and_classify` already captured each intra-block output's `OutputId` before
/// dropping its `Add` from the persistent index, no `db.query` is needed here.
fn resolve_intra_block_ids(
    db: &UtxoDatabase,
    mut pairs: Vec<(OutputKey, OutputId)>,
) -> anyhow::Result<FxHashMap<OutputKey, OutputDetail>> {
    if pairs.is_empty() {
        return Ok(FxHashMap::default());
    }

    // Sort by file offset for read locality.
    pairs.sort_unstable_by_key(|&(_, id)| IdCodec::decode(id).0);

    let mut raw: Vec<OutputDetail> = Vec::new();
    FETCH_IDS_SCRATCH.with(|cell| {
        let mut fetch_ids = cell.borrow_mut();
        fetch_ids.clear();
        fetch_ids.reserve(pairs.len());
        fetch_ids.extend(pairs.iter().map(|&(_, id)| id));
        raw.reserve(fetch_ids.len());
        db.fetch(&fetch_ids, &mut raw)?;
        Ok::<(), anyhow::Error>(())
    })?;

    let mut map = FxHashMap::with_capacity_and_hasher(pairs.len(), Default::default());
    let mut raw_iter = raw.into_iter();
    for &(key, _) in pairs.iter() {
        if let Some(d) = raw_iter.next() {
            map.insert(key, d);
        }
    }
    Ok(map)
}

/// Map-free sorted intra-block resolver when no id stash is present.
fn resolve_intra_block_sorted(
    db: &UtxoDatabase,
    mut keys: Vec<OutputKey>,
    height: i32,
) -> anyhow::Result<Vec<(OutputKey, OutputDetail)>> {
    if keys.is_empty() {
        return Ok(Vec::new());
    }
    keys.sort_unstable();
    keys.dedup();
    let mut ids = vec![OutputId::MAX; keys.len()];
    db.query(&keys, &mut ids, height + 1);
    let mut fetch_pairs: Vec<(usize, OutputId)> = ids
        .iter()
        .enumerate()
        .filter(|&(_, id)| *id != OutputId::MAX && *id != OUTPUT_ID_DELETED)
        .map(|(i, id)| (i, *id))
        .collect();
    fetch_pairs.sort_unstable_by_key(|&(_, id)| IdCodec::decode(id).0);
    let mut raw: Vec<OutputDetail> = Vec::new();
    FETCH_IDS_SCRATCH.with(|cell| {
        let mut fetch_ids = cell.borrow_mut();
        fetch_ids.clear();
        fetch_ids.reserve(fetch_pairs.len());
        fetch_ids.extend(fetch_pairs.iter().map(|&(_, id)| id));
        raw.reserve(fetch_ids.len());
        db.fetch(&fetch_ids, &mut raw)?;
        Ok::<(), anyhow::Error>(())
    })?;
    let mut out = Vec::with_capacity(fetch_pairs.len());
    let mut raw_iter = raw.into_iter();
    for &(key_idx, _) in fetch_pairs.iter() {
        if let Some(detail) = raw_iter.next() {
            out.push((keys[key_idx], detail));
        }
    }
    out.sort_unstable_by(|a, b| a.0.cmp(&b.0));
    out.dedup_by(|a, b| a.0 == b.0);
    Ok(out)
}

/// Map-free sorted intra-block `(key, OutputId)` resolver using one batch fetch.
fn resolve_intra_block_ids_sorted(
    db: &UtxoDatabase,
    mut pairs: Vec<(OutputKey, OutputId)>,
) -> anyhow::Result<Vec<(OutputKey, OutputDetail)>> {
    if pairs.is_empty() {
        return Ok(Vec::new());
    }

    // Sort by file offset for read locality.
    pairs.sort_unstable_by_key(|&(_, id)| IdCodec::decode(id).0);

    let mut raw: Vec<OutputDetail> = Vec::new();
    FETCH_IDS_SCRATCH.with(|cell| {
        let mut fetch_ids = cell.borrow_mut();
        fetch_ids.clear();
        fetch_ids.reserve(pairs.len());
        fetch_ids.extend(pairs.iter().map(|&(_, id)| id));
        raw.reserve(fetch_ids.len());
        db.fetch(&fetch_ids, &mut raw)?;
        Ok::<(), anyhow::Error>(())
    })?;

    let mut out = Vec::with_capacity(pairs.len());
    let mut raw_iter = raw.into_iter();
    for &(key, _) in pairs.iter() {
        if let Some(d) = raw_iter.next() {
            out.push((key, d));
        }
    }
    out.sort_unstable_by(|a, b| a.0.cmp(&b.0));
    out.dedup_by(|a, b| a.0 == b.0);
    Ok(out)
}

// ─── session_to_utxo_set ────────────────────────────────────────────────────

/// Zero-copy [`UtxoLookup`] view over a completed [`SpendSession`] (W2-1).
///
/// Serves **external** (pre-block) coins only. Intra-block outputs (`local_spends`) are
/// materialized sequentially in `UtxoOverlay::additions` during block validation; exposing
/// them in the base view would allow forward spends, self-spends, intra-block double-spends,
/// and false BIP30 collisions.
#[cfg(feature = "production")]
pub struct SpendSessionLookup<'a>(pub &'a SpendSession);

#[cfg(feature = "production")]
impl UtxoLookup for SpendSessionLookup<'_> {
    #[inline]
    fn get(&self, outpoint: &OutPoint) -> Option<&UTXO> {
        let key = outpoint_to_output_key(outpoint);
        self.0
            .key_to_idx
            .get(&key)
            .map(|&idx| &self.0.details[idx].utxo)
    }

    #[inline]
    fn len(&self) -> usize {
        self.0.key_to_idx.len()
    }
}

/// Zero-copy, map-free [`UtxoLookup`] view over a [`SortedSpendSession`] (`P5`).
///
/// Serves external (pre-block) coins only, matching [`SpendSessionLookup`] (`C1`).
#[cfg(feature = "production")]
pub struct SortedSpendSessionLookup<'a>(pub &'a SortedSpendSession);

#[cfg(feature = "production")]
impl UtxoLookup for SortedSpendSessionLookup<'_> {
    #[inline]
    fn get(&self, outpoint: &OutPoint) -> Option<&UTXO> {
        let key = outpoint_to_output_key(outpoint);
        self.0.get_by_key(&key)
    }

    #[inline]
    fn len(&self) -> usize {
        self.0.resolved_len()
    }
}

/// Fill `out` with the external (pre-block) UTXOs from a completed `SpendSession`.
/// Called on the worker thread.
/// Clears `out` first, then fills in-place to reuse the existing HashMap allocation across
/// blocks (avoids one heap alloc + dealloc per block in the engine validation hot path).
///
/// One `Arc<UTXO>` per entry.
/// `SharedByteString::from` is inline (no heap alloc) for P2PKH/P2SH/P2WPKH (≤25B scripts).
#[cfg(feature = "production")]
pub fn session_to_utxo_set(session: &SpendSession) -> blvm_protocol::UtxoSet {
    let mut map: blvm_protocol::UtxoSet = Default::default();
    map.reserve(session.details.len());
    session_fill_utxo_set(session, &mut map);
    map
}

/// In-place variant: clears `out` and fills it with external (pre-block) coins from the
/// session. Intra-block spends are handled sequentially via `UtxoOverlay::additions` and
/// intentionally omitted from the base view.
#[cfg(feature = "production")]
pub fn session_fill_utxo_set(session: &SpendSession, out: &mut blvm_protocol::UtxoSet) {
    out.clear();
    out.reserve(session.details.len());

    for (key, idx) in &session.key_to_idx {
        let op = output_key_to_outpoint(key);
        out.insert(op, Arc::new(session.details[*idx].utxo.clone()));
    }
}

/// N28: prove `SpendSessionLookup` ≡ `session_fill_utxo_set` for every key in the session.
/// Must pass before enabling `BLVM_IBD_SPEND_LOOKUP=1` on live IBD.
#[cfg(feature = "production")]
pub fn session_lookup_matches_fill(session: &SpendSession) -> bool {
    let mut filled = blvm_protocol::UtxoSet::default();
    session_fill_utxo_set(session, &mut filled);
    let lookup = SpendSessionLookup(session);
    if lookup.len() != filled.len() {
        return false;
    }
    for (op, arc) in filled.iter() {
        match lookup.get(op) {
            Some(u)
                if std::ptr::eq(u as *const _, arc.as_ref() as *const _)
                    || (u.value == arc.value
                        && u.height == arc.height
                        && u.is_coinbase == arc.is_coinbase
                        && u.script_pubkey.as_ref() == arc.script_pubkey.as_ref()) => {}
            _ => return false,
        }
    }
    true
}

/// Prove `SortedSpendSessionLookup` ≡ `SortedSpendSession::fill_utxo_set` for every key (`P5`).
#[cfg(feature = "production")]
pub fn sorted_session_lookup_matches_fill(session: &SortedSpendSession) -> bool {
    let mut filled = blvm_protocol::UtxoSet::default();
    session.fill_utxo_set(&mut filled);
    let lookup = SortedSpendSessionLookup(session);
    if lookup.len() != filled.len() {
        return false;
    }
    for (op, arc) in filled.iter() {
        match lookup.get(op) {
            Some(u)
                if std::ptr::eq(u as *const _, arc.as_ref() as *const _)
                    || (u.value == arc.value
                        && u.height == arc.height
                        && u.is_coinbase == arc.is_coinbase
                        && u.script_pubkey.as_ref() == arc.script_pubkey.as_ref()) => {}
            _ => return false,
        }
    }
    true
}

/// Zero-copy [`SpendSessionLookup`] path (default **on**; opt-out `BLVM_IBD_SPEND_LOOKUP=0`).
///
/// Paired with `fill_coinbase_utxos` (preserving spent coinbase prevouts in `utxo_set`
/// for BIP30) and `undo_log_from_overlay` reading spent coins from `ibd_utxo_lookup`, this avoids
/// building a per-block `UtxoSet` HashMap and cloning thousands of `Arc<UTXO>`s per block.
///
/// Cached in a `OnceLock` outside tests (`H1`) so workers do not lock the process environment on
/// every block.
#[cfg(feature = "production")]
pub fn spend_session_lookup_enabled() -> bool {
    let parse = || {
        !matches!(
            std::env::var("BLVM_IBD_SPEND_LOOKUP")
                .ok()
                .as_deref()
                .map(str::trim),
            Some("0" | "false" | "FALSE" | "off" | "OFF" | "no" | "NO")
        )
    };
    #[cfg(test)]
    {
        parse()
    }
    #[cfg(not(test))]
    {
        static ENABLED: OnceLock<bool> = OnceLock::new();
        *ENABLED.get_or_init(parse)
    }
}

#[cfg(not(feature = "production"))]
pub fn session_to_utxo_set(session: &SpendSession) -> blvm_protocol::UtxoSet {
    let mut map = std::collections::HashMap::with_capacity(session.details.len());
    session_fill_utxo_set_non_prod(session, &mut map);
    map
}

#[cfg(not(feature = "production"))]
pub fn session_fill_utxo_set(session: &SpendSession, out: &mut blvm_protocol::UtxoSet) {
    session_fill_utxo_set_non_prod(session, out);
}

#[cfg(not(feature = "production"))]
fn session_fill_utxo_set_non_prod(session: &SpendSession, map: &mut blvm_protocol::UtxoSet) {
    map.clear();
    map.reserve(session.details.len());
    for (key, idx) in &session.key_to_idx {
        let op = output_key_to_outpoint(key);
        map.insert(op, Arc::new(session.details[*idx].utxo.clone()));
    }
}

/// Copy only external coinbase prevouts into `out` (F75). The lookup arm does not fill
/// the scratch set. BIP30 still decrements a spent coinbase when that prevout
/// is present. Non-coinbase spends stay on the lookup path, and new coinbase
/// outputs still come from the overlay additions.
pub fn session_fill_coinbase_utxos(session: &SpendSession, out: &mut blvm_protocol::UtxoSet) {
    out.clear();
    for (key, idx) in &session.key_to_idx {
        let utxo = &session.details[*idx].utxo;
        if utxo.is_coinbase {
            out.insert(output_key_to_outpoint(key), Arc::new(utxo.clone()));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::database::UtxoDatabase;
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

    fn coinbase_tx(value: i64) -> Transaction {
        Transaction {
            version: 1,
            inputs: vec![TransactionInput {
                prevout: OutPoint {
                    hash: [0u8; 32],
                    index: 0xFFFFFFFF,
                },
                sequence: 0xFFFFFFFF,
                script_sig: vec![],
            }]
            .into(),
            outputs: vec![TransactionOutput {
                value,
                script_pubkey: vec![0x76, 0xa9, 0x14, 0xab],
            }]
            .into(),
            lock_time: 0,
        }
    }

    fn spend_tx(prev_hash: [u8; 32], prev_vout: u32, value: i64) -> Transaction {
        Transaction {
            version: 1,
            inputs: vec![TransactionInput {
                prevout: OutPoint {
                    hash: prev_hash,
                    index: prev_vout,
                },
                sequence: 0xFFFFFFFF,
                script_sig: vec![],
            }]
            .into(),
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

    #[test]
    fn test_resolve_simple_external() {
        let tmp = NamedTempFile::new().unwrap();
        let db = UtxoDatabase::open(tmp.path(), 0).unwrap();

        // Block 100: coinbase creates output.
        let txid100 = make_txid(100);
        let block100 = make_block(vec![coinbase_tx(5_000_000_000)]);
        let _pin = db.append(&block100, &[txid100], 100).unwrap();

        // Block 101: spend block100's coinbase output.
        let txid101_cb = make_txid(101);
        let txid101_spend = make_txid(102);
        let block101 = make_block(vec![
            coinbase_tx(5_000_000_000),
            spend_tx(txid100, 0, 4_999_000_000),
        ]);
        let tx_ids = vec![txid101_cb, txid101_spend];
        let session = SpendSession::resolve(&db, &block101, &tx_ids, 101).unwrap();

        // The session should have resolved txid100:0 externally.
        let mut key: OutputKey = [0u8; 36];
        key[..32].copy_from_slice(&txid100);
        // vout 0 in BE
        assert!(
            session.key_to_idx.contains_key(&key) || !session.local_spends.is_empty(),
            "should have resolved the external spend"
        );
    }

    #[test]
    fn test_session_to_utxo_set_has_entry() {
        let tmp = NamedTempFile::new().unwrap();
        let db = UtxoDatabase::open(tmp.path(), 0).unwrap();

        // Block 200: creates 2 outputs.
        let txid = make_txid(200);
        let block = make_block(vec![Transaction {
            version: 1,
            inputs: vec![TransactionInput {
                prevout: OutPoint {
                    hash: [0u8; 32],
                    index: 0xFFFFFFFF,
                },
                sequence: 0xFFFFFFFF,
                script_sig: vec![],
            }]
            .into(),
            outputs: vec![
                TransactionOutput {
                    value: 1_000,
                    script_pubkey: vec![0x51],
                },
                TransactionOutput {
                    value: 2_000,
                    script_pubkey: vec![0x52],
                },
            ]
            .into(),
            lock_time: 0,
        }]);
        let _pin = db.append(&block, &[txid], 200).unwrap();

        // Block 201: spend output 0 from block 200.
        let txid201_cb = make_txid(201);
        let txid201_sp = make_txid(202);
        let block201 = make_block(vec![coinbase_tx(5_000_000_000), spend_tx(txid, 0, 900)]);
        let tx_ids = vec![txid201_cb, txid201_sp];
        let session = SpendSession::resolve(&db, &block201, &tx_ids, 201).unwrap();

        let utxo_set = session_to_utxo_set(&session);
        // At least one UTXO should be in the set (txid:0 that block201 spends).
        assert!(
            !utxo_set.is_empty(),
            "utxo_set should have at least the spent output"
        );
        assert!(
            session_lookup_matches_fill(&session),
            "SpendSessionLookup must match fill (N28 gate)"
        );
    }

    #[test]
    fn coinbase_fill_keeps_only_coinbase_prevouts() {
        use super::super::types::{OutputHeader, output_detail_from_parts};
        let coinbase = output_detail_from_parts(
            OutputHeader {
                height: 1,
                flags: 1,
                amount: 50,
            },
            SharedByteString::from(vec![1]),
        );
        let other = output_detail_from_parts(
            OutputHeader {
                height: 1,
                flags: 0,
                amount: 10,
            },
            SharedByteString::from(vec![2]),
        );
        let coinbase_key = [1u8; 36];
        let other_key = [2u8; 36];
        let mut key_to_idx = FxHashMap::default();
        key_to_idx.insert(coinbase_key, 0);
        key_to_idx.insert(other_key, 1);
        let session = SpendSession {
            details: vec![coinbase, other],
            key_to_idx,
            local_spends: FxHashMap::default(),
            query_ms: 0,
            ages_ms: 0,
            disk_ms: 0,
            disk_preads: 0,
            disk_pread_kb: 0,
            disk_max_pread_kb: 0,
            disk_cands: 0,
            disk_segs: 0,
            fetch_ms: 0,
            map_ms: 0,
        };
        let mut set = blvm_protocol::UtxoSet::default();
        session_fill_coinbase_utxos(&session, &mut set);
        assert_eq!(set.len(), 1);
        let op = output_key_to_outpoint(&coinbase_key);
        assert!(set.get(&op).unwrap().is_coinbase);
    }

    #[cfg(feature = "production")]
    #[serial_test::serial(ibd)]
    #[test]
    fn spend_session_lookup_defaults_on_and_honors_opt_out() {
        let prev = std::env::var("BLVM_IBD_SPEND_LOOKUP").ok();
        unsafe {
            std::env::remove_var("BLVM_IBD_SPEND_LOOKUP");
        }
        assert!(spend_session_lookup_enabled());
        unsafe {
            std::env::set_var("BLVM_IBD_SPEND_LOOKUP", "0");
        }
        assert!(!spend_session_lookup_enabled());
        unsafe {
            match prev {
                Some(v) => std::env::set_var("BLVM_IBD_SPEND_LOOKUP", v),
                None => std::env::remove_var("BLVM_IBD_SPEND_LOOKUP"),
            }
        }
    }

    #[cfg(feature = "production")]
    #[test]
    fn test_sorted_spend_session_randomized_equivalence() {
        let tmp_map = NamedTempFile::new().unwrap();
        let tmp_sorted = NamedTempFile::new().unwrap();
        let db_map = Arc::new(UtxoDatabase::open(tmp_map.path(), 0).unwrap());
        let db_sorted = Arc::new(UtxoDatabase::open(tmp_sorted.path(), 0).unwrap());

        // Deterministic xorshift64 RNG for zero-flake randomized equivalence.
        let mut rng: u64 = 0x5EED_CAFE_BEEF_1234;
        let mut next_u64 = || -> u64 {
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            rng
        };

        let mut live_outpoints: Vec<([u8; 32], u32)> = Vec::new();
        let mut tx_seq: u64 = 1;

        for height in 1i32..=25 {
            let mut txs = Vec::new();
            let mut tx_ids = Vec::new();

            // Coinbase tx with 1..=2 outputs.
            let cb_id = {
                let mut id = [0u8; 32];
                id[..8].copy_from_slice(&tx_seq.to_le_bytes());
                tx_seq += 1;
                id
            };
            let cb_out_count = 1 + (next_u64() % 2) as usize;
            let mut cb_outs = Vec::with_capacity(cb_out_count);
            for oi in 0..cb_out_count {
                cb_outs.push(TransactionOutput {
                    value: 5_000_000_000 + (oi as i64 * 1000) + height as i64,
                    script_pubkey: vec![0x76, 0xa9, 0x14, (height as u8).wrapping_add(oi as u8)],
                });
                live_outpoints.push((cb_id, oi as u32));
            }
            txs.push(Transaction {
                version: 1,
                inputs: vec![TransactionInput {
                    prevout: OutPoint {
                        hash: [0u8; 32],
                        index: 0xFFFF_FFFF,
                    },
                    sequence: 0xFFFF_FFFF,
                    script_sig: vec![height as u8],
                }]
                .into(),
                outputs: cb_outs.into(),
                lock_time: 0,
            });
            tx_ids.push(cb_id);

            let mut intra_created: Vec<([u8; 32], u32)> = Vec::new();
            let num_txs = 4 + (next_u64() % 12) as usize;
            for _ in 0..num_txs {
                let mut inputs = Vec::new();
                // 1..=3 external spends if available.
                let ext_n = (1 + (next_u64() % 3) as usize).min(live_outpoints.len());
                for _ in 0..ext_n {
                    let pick = (next_u64() as usize) % live_outpoints.len();
                    let (prev_hash, prev_vout) = live_outpoints.swap_remove(pick);
                    inputs.push(TransactionInput {
                        prevout: OutPoint {
                            hash: prev_hash,
                            index: prev_vout,
                        },
                        sequence: 0xFFFF_FFFF,
                        script_sig: vec![],
                    });
                }
                // Occasionally spend an intra-block output from an earlier non-coinbase tx.
                if !intra_created.is_empty() && (next_u64() % 3 == 0) {
                    let pick = (next_u64() as usize) % intra_created.len();
                    let (prev_hash, prev_vout) = intra_created.swap_remove(pick);
                    inputs.push(TransactionInput {
                        prevout: OutPoint {
                            hash: prev_hash,
                            index: prev_vout,
                        },
                        sequence: 0xFFFF_FFFF,
                        script_sig: vec![],
                    });
                }
                // Occasionally include a non-existent prevout to exercise unresolved `u32::MAX` slots.
                if next_u64() % 7 == 0 {
                    let mut bogus = [0xEEu8; 32];
                    bogus[..8].copy_from_slice(&next_u64().to_le_bytes());
                    inputs.push(TransactionInput {
                        prevout: OutPoint {
                            hash: bogus,
                            index: 99,
                        },
                        sequence: 0xFFFF_FFFF,
                        script_sig: vec![],
                    });
                }
                if inputs.is_empty() {
                    continue;
                }

                let tid = {
                    let mut id = [0u8; 32];
                    id[..8].copy_from_slice(&tx_seq.to_le_bytes());
                    tx_seq += 1;
                    id
                };
                let out_n = 1 + (next_u64() % 3) as usize;
                let mut outs = Vec::with_capacity(out_n);
                for oi in 0..out_n {
                    outs.push(TransactionOutput {
                        value: 10_000 + (next_u64() % 1_000_000) as i64,
                        script_pubkey: vec![0x00, 0x14, (tid[0]).wrapping_add(oi as u8)],
                    });
                    intra_created.push((tid, oi as u32));
                }
                txs.push(Transaction {
                    version: 2,
                    inputs: inputs.into(),
                    outputs: outs.into(),
                    lock_time: 0,
                });
                tx_ids.push(tid);
            }
            live_outpoints.extend(intra_created);

            let block = make_block(txs);
            let partial_map =
                SpendSession::append(Arc::clone(&db_map), &block, &tx_ids, height).unwrap();
            let partial_sorted =
                SpendSession::append(Arc::clone(&db_sorted), &block, &tx_ids, height).unwrap();

            let map_session = partial_map.complete().unwrap();
            let sorted_session = partial_sorted.complete_sorted().unwrap();

            assert_eq!(
                sorted_session.map_ms, 0,
                "SortedSpendSession must not spend time building a per-block HashMap"
            );
            assert!(
                sorted_session_lookup_matches_fill(&sorted_session),
                "SortedSpendSessionLookup must match fill_utxo_set at height {height}"
            );

            let map_lookup = SpendSessionLookup(&map_session);
            let sorted_lookup = SortedSpendSessionLookup(&sorted_session);
            assert_eq!(
                sorted_lookup.len(),
                map_lookup.len(),
                "resolved input count mismatch at height {height}"
            );

            // Every input prevout in the block must match bit-for-bit.
            for tx in block.transactions.iter().skip(1) {
                for inp in &tx.inputs {
                    let a = map_lookup.get(&inp.prevout);
                    let b = sorted_lookup.get(&inp.prevout);
                    assert_eq!(
                        a.map(|u| (u.value, u.height, u.is_coinbase, u.script_pubkey.as_ref())),
                        b.map(|u| (u.value, u.height, u.is_coinbase, u.script_pubkey.as_ref())),
                        "lookup mismatch for {:?} at height {height}",
                        inp.prevout
                    );
                }
            }

            // 50 random absent keys must return None in both.
            for _ in 0..50 {
                let mut h = [0u8; 32];
                h[..8].copy_from_slice(&next_u64().to_le_bytes());
                h[8..16].copy_from_slice(&next_u64().to_le_bytes());
                let op = OutPoint {
                    hash: h,
                    index: (next_u64() % 10) as u32,
                };
                assert_eq!(
                    map_lookup.get(&op).is_some(),
                    sorted_lookup.get(&op).is_some()
                );
            }

            // Coinbase fill equivalence.
            let mut cb_map = blvm_protocol::UtxoSet::default();
            let mut cb_sorted = blvm_protocol::UtxoSet::default();
            session_fill_coinbase_utxos(&map_session, &mut cb_map);
            sorted_session.fill_coinbase_utxos(&mut cb_sorted);
            assert_eq!(cb_map.len(), cb_sorted.len());
            for (op, u) in &cb_map {
                let su = cb_sorted.get(op).expect("missing coinbase prevout");
                assert_eq!(u.value, su.value);
                assert_eq!(u.height, su.height);
                assert_eq!(u.is_coinbase, su.is_coinbase);
                assert_eq!(u.script_pubkey.as_ref(), su.script_pubkey.as_ref());
            }

            // MuHash fold equivalence.
            let mut mh_map = blvm_muhash::MuHash3072::new();
            let mut mh_sorted = blvm_muhash::MuHash3072::new();
            crate::storage::ibd_utxo_muhash::fold_block_engine_muhash(
                &block,
                &tx_ids,
                height as u64,
                &map_session,
                &mut mh_map,
            );
            crate::storage::ibd_utxo_muhash::fold_block_engine_muhash_sorted(
                &block,
                &tx_ids,
                height as u64,
                &sorted_session,
                &mut mh_sorted,
            );
            assert_eq!(
                mh_map.finalize(),
                mh_sorted.finalize(),
                "MuHash fold mismatch at height {height}"
            );
        }
    }

    #[cfg(feature = "production")]
    #[test]
    fn test_sorted_spend_session_unsorted_external_keys_fallback() {
        let tmp = NamedTempFile::new().unwrap();
        let db = Arc::new(UtxoDatabase::open(tmp.path(), 0).unwrap());

        let txid1 = make_txid(10);
        let txid2 = make_txid(20);
        let b1 = make_block(vec![coinbase_tx(5_000_000_000)]);
        let b2 = make_block(vec![coinbase_tx(4_000_000_000)]);
        let _p1 = db.append(&b1, &[txid1], 1).unwrap();
        let _p2 = db.append(&b2, &[txid2], 2).unwrap();

        let k1 = outpoint_to_output_key(&OutPoint {
            hash: txid1,
            index: 0,
        });
        let k2 = outpoint_to_output_key(&OutPoint {
            hash: txid2,
            index: 0,
        });
        // Hand-construct a PartialSpendSession with reversed + duplicate external_keys.
        let b3 = make_block(vec![coinbase_tx(3_000_000_000)]);
        let pin = db.append(&b3, &[make_txid(30)], 3).unwrap();
        let partial = PartialSpendSession {
            pin,
            external_keys: vec![k2, k1, k2],
            intra_block_keys: Vec::new(),
            height: 3,
            db: Arc::clone(&db),
        };
        let sorted = partial.complete_sorted().unwrap();
        let lookup = SortedSpendSessionLookup(&sorted);
        assert_eq!(lookup.len(), 2);
        assert_eq!(
            lookup
                .get(&OutPoint {
                    hash: txid1,
                    index: 0,
                })
                .unwrap()
                .value,
            5_000_000_000
        );
        assert_eq!(
            lookup
                .get(&OutPoint {
                    hash: txid2,
                    index: 0,
                })
                .unwrap()
                .value,
            4_000_000_000
        );
    }
}
