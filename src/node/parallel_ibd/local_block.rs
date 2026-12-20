//! Local block load for IBD replay and coordinator gap fill.
//!
//! Separated from [`super::download`] so diagnostics and coordinator injection share one path.

use super::latch_env;
use super::types::SharedBlock;
use crate::storage::blockstore::BlockStore;
use anyhow::Result;
use blvm_protocol::features::FeatureRegistry;
use blvm_protocol::types::ARC_BLOCK_CREATED;
use blvm_protocol::{Block, Hash, ProtocolVersion, segwit::Witness};
use std::collections::BTreeMap;
use std::fmt;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use tracing::{debug, info, warn};

type LegacySharedBlock = Arc<Block>;
type LegacySharedWitnesses = Arc<Vec<Vec<Witness>>>;

/// Contiguous on-disk body tip advanced on the flush write path.
/// Coordinator copies this into `live_body_tip`. Discovery walks are not
/// tip authorities (closed `body_tip` cascade).
static FLUSH_PATH_BODY_TIP: AtomicU64 = AtomicU64::new(0);

/// Incremental-prune keep boundary. `0` = archive (GAP_PERSIST unchanged).
/// Heights below this are not written and are not deleted on the validation thread.
static IBD_PRUNE_HORIZON: AtomicU64 = AtomicU64::new(0);
static IBD_UNDO_FLOOR: AtomicU64 = AtomicU64::new(0);

/// Default IBD undo-log retention horizon (blocks behind target tip).
///
/// One full difficulty epoch (`2016` blocks) is 84× deeper than the deepest historical
/// Bitcoin mainnet reorg (24 blocks) and 336× deeper than `STARTUP_VERIFY_DEPTH` (6).
/// Skipping uncompressed LMDB undo writes for older historical IBD blocks eliminates
/// hundreds of GB of B-tree write amplification while keeping full reorg safety near tip.
/// Override via `BLVM_IBD_UNDO_HORIZON=N` (`0` or `all` persists undo from height 1).
pub const DEFAULT_IBD_UNDO_HORIZON: u64 = 2016;

/// Inclusive range of heights inserted from the block store into reorder.
/// Packed as `(start << 32) | through`. `0` means nothing has been inserted.
///
/// Advanced only to the next height after `through`, or to the first insert
/// when unset. A later height does not cover a hole, so a network block in
/// that hole still takes `has_block_body`.
static DISK_LOADED_RANGE: AtomicU64 = AtomicU64::new(0);
static GAP_PERSIST_PRUNE_SKIP_LOGGED: AtomicBool = AtomicBool::new(false);

/// Process-latched [`FeatureRegistry`] — `for_protocol` rebuilds `Vec`+`String` feature
/// names on every call. Tip crawl hits persist/load/serve per body; cache by protocol.
pub fn cached_feature_registry(protocol_version: ProtocolVersion) -> &'static FeatureRegistry {
    static MAINNET: OnceLock<FeatureRegistry> = OnceLock::new();
    static TESTNET3: OnceLock<FeatureRegistry> = OnceLock::new();
    static REGTEST: OnceLock<FeatureRegistry> = OnceLock::new();
    static SIGNET: OnceLock<FeatureRegistry> = OnceLock::new();
    static TESTNET4: OnceLock<FeatureRegistry> = OnceLock::new();
    match protocol_version {
        ProtocolVersion::BitcoinV1 => {
            MAINNET.get_or_init(|| FeatureRegistry::for_protocol(ProtocolVersion::BitcoinV1))
        }
        ProtocolVersion::Testnet3 => {
            TESTNET3.get_or_init(|| FeatureRegistry::for_protocol(ProtocolVersion::Testnet3))
        }
        ProtocolVersion::Regtest => {
            REGTEST.get_or_init(|| FeatureRegistry::for_protocol(ProtocolVersion::Regtest))
        }
        ProtocolVersion::Signet => {
            SIGNET.get_or_init(|| FeatureRegistry::for_protocol(ProtocolVersion::Signet))
        }
        ProtocolVersion::Testnet4 => {
            TESTNET4.get_or_init(|| FeatureRegistry::for_protocol(ProtocolVersion::Testnet4))
        }
    }
}

/// Why a height with a known header could not be loaded from the local blockstore for IBD.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LocalBlockMiss {
    NotInStore,
    HashMismatch { computed: Hash },
    MerkleMismatch,
    WitnessMissing,
    WitnessEmptyStale,
    HeightHashUnavailable,
}

impl fmt::Display for LocalBlockMiss {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotInStore => write!(f, "block body not in store"),
            Self::HashMismatch { computed } => {
                write!(
                    f,
                    "block hash mismatch (computed {})",
                    hex::encode(computed)
                )
            }
            Self::MerkleMismatch => write!(f, "block merkle root does not match transactions"),
            Self::WitnessMissing => write!(f, "witness missing for segwit height"),
            Self::WitnessEmptyStale => write!(f, "witness blob all-empty (stale MSG_BLOCK fetch)"),
            Self::HeightHashUnavailable => write!(f, "height→hash index missing"),
        }
    }
}

/// Verify that a block's transactions hash to `block.header.merkle_root` and contain
/// no CVE-2012-2459 duplicate-tail merkle tree mutation.
///
/// Security boundary: runs on every untrusted WAN block before persistence (`persist_lane` /
/// `blockstore`) or pipeline admission, preventing a single corrupt or malicious peer from
/// poisoning `data.mdb` with a valid header + invalid body and aborting IBD at validation.
pub fn verify_block_merkle_root(block: &Block) -> bool {
    if block.transactions.is_empty() {
        return false;
    }
    // Compute txids serially via compute_block_tx_ids (reuses one thread-local scratch buffer
    // per thread) instead of blvm_protocol::mining::calculate_merkle_root, which allocates a
    // Vec<Vec<u8>> of 100 KiB prealloc_tx_buffer() slabs per tx (~344 MiB/block × N workers =
    // 1.5–2.2 GiB of 114688B live heap at h=350k+ and oversubscribes the global Rayon pool).
    let tx_ids = blvm_protocol::block::compute_block_tx_ids(block);
    matches!(
        blvm_protocol::mining::calculate_merkle_root_from_tx_ids(&tx_ids),
        Ok(root) if root == block.header.merkle_root
    )
}

/// Highest height with a stored block body (binary search over height index).
pub fn probe_confirmed_body_height(blockstore: &BlockStore) -> Result<u64> {
    let header_max = blockstore.highest_stored_height()?.unwrap_or(0);
    if header_max == 0 {
        return Ok(0);
    }
    let has_body = |h: u64| -> Result<bool> {
        if h == 0 {
            return Ok(false);
        }
        match blockstore.get_hash_by_height(h)? {
            Some(hash) => blockstore.has_block_body(&hash),
            None => Ok(false),
        }
    };
    if !has_body(1)? {
        return Ok(0);
    }
    let mut lo = 1u64;
    let mut hi = header_max;
    while lo < hi {
        let mid = lo + (hi - lo).div_ceil(2);
        if has_body(mid)? {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    Ok(lo)
}

/// Peer body warehouse: advance live `wan_body_tip` as bodies are persisted (always on).
#[inline]
pub fn body_warehouse_enabled() -> bool {
    true
}

/// Contiguous tip published by [`note_flush_path_bodies`].
pub fn flush_path_body_tip() -> u64 {
    FLUSH_PATH_BODY_TIP.load(Ordering::Relaxed)
}

fn flush_path_height_has_body(blockstore: &BlockStore, height: u64) -> Result<bool> {
    let Some(hash) = blockstore.get_hash_by_height(height)? else {
        return Ok(false);
    };
    blockstore.has_block_body(&hash)
}

fn bump_flush_path_if_next(height: u64) {
    let mut tip = FLUSH_PATH_BODY_TIP.load(Ordering::Relaxed);
    if height <= tip || height != tip.saturating_add(1) {
        return;
    }
    loop {
        match FLUSH_PATH_BODY_TIP.compare_exchange_weak(
            tip,
            height,
            Ordering::Release,
            Ordering::Relaxed,
        ) {
            Ok(_) => return,
            Err(actual) => {
                tip = actual;
                if height <= tip || height != tip.saturating_add(1) {
                    return;
                }
            }
        }
    }
}

fn catch_up_flush_path_on_disk(blockstore: &BlockStore) {
    let mut tip = FLUSH_PATH_BODY_TIP.load(Ordering::Relaxed);
    loop {
        let next = tip.saturating_add(1);
        match flush_path_height_has_body(blockstore, next) {
            Ok(true) => {}
            _ => break,
        }
        match FLUSH_PATH_BODY_TIP.compare_exchange(tip, next, Ordering::Release, Ordering::Relaxed)
        {
            Ok(_) => tip = next,
            Err(actual) => {
                if actual > tip {
                    tip = actual;
                } else {
                    break;
                }
            }
        }
    }
}

fn publish_flush_path_tip() {
    let tip = FLUSH_PATH_BODY_TIP.load(Ordering::Relaxed);
    if tip > 0 {
        super::tip_stage::publish_wan_body_tip(tip);
    }
}

/// Sequential bump only. **Tests.** Not a live publisher (arrival / feeder-take /
/// flush-commit experiments excluded).
pub fn note_available_body(height: u64) {
    if !body_warehouse_enabled() || height == 0 {
        return;
    }
    bump_flush_path_if_next(height);
    publish_flush_path_tip();
}

/// Disk-insert authority for `wan_body_tip`. Call after a body is in the
/// store (`store_block_with_witness` / wire-bytes / already-persisted skip).
/// Flush chunk **commit** is durability only and must not be the publisher.
///
/// Sequential heights bump without a disk walk. Out-of-order writes do not
/// jump holes. After the batch, catch-up fills successors already stored.
pub fn note_flush_path_bodies(blockstore: &BlockStore, heights: &[u64]) {
    if !body_warehouse_enabled() {
        return;
    }
    for &height in heights {
        if height == 0 {
            continue;
        }
        bump_flush_path_if_next(height);
    }
    catch_up_flush_path_on_disk(blockstore);
    publish_flush_path_tip();
}

#[cfg(test)]
pub(crate) fn reset_flush_path_body_tip_for_test() {
    FLUSH_PATH_BODY_TIP.store(0, Ordering::Relaxed);
}

/// Extend contiguous on-disk body tip from `from` forward (at most `max_steps` heights).
///
/// Used by spawn-range / unit tests. **Not** a live tip authority — the
/// coordinator must not walk this (closed `body_tip` cascade).
/// Does **not** jump sparse holes (unlike [`probe_highest_stored_body_height`]).
pub fn extend_contiguous_body_tip(
    blockstore: &BlockStore,
    from: u64,
    max_steps: u64,
) -> Result<u64> {
    if from == 0 || max_steps == 0 {
        return Ok(from);
    }
    let mut tip = from;
    // Apply-tracking backup: one tick may need to cover a 300+ BPS apply window.
    let limit = max_steps.min(4096);
    for _ in 0..limit {
        let next = tip.saturating_add(1);
        let Some(hash) = blockstore.get_hash_by_height(next)? else {
            break;
        };
        if !blockstore.has_block_body(&hash)? {
            break;
        }
        tip = next;
    }
    Ok(tip)
}

/// Contiguous on-disk body tip starting at `from` (inclusive). Stops at the first
/// missing body — does **not** jump leftover cheese the way
/// [`probe_confirmed_body_height`] / [`probe_highest_stored_body_height`] do.
///
/// After incremental prune + partial re-download, `has_body` is non-monotonic.
/// Binary search lands on the highest leftover (live: 185817) and hides holes
/// (70679 / 70713). New-user GetData must see the first hole.
/// Lowest height whose height-index row has a stored body.
///
/// Does **not** assume genesis. A height-key slice (first key 180001) or a dest
/// seeded at 500k returns that range start instead of 0. Empty store → 0.
pub fn first_stored_body_height(blockstore: &BlockStore) -> Result<u64> {
    let tree = blockstore.height_tree()?;
    for item in tree.iter() {
        let (key, _) = item?;
        if key.len() != 8 {
            continue;
        }
        let h = u64::from_be_bytes(key[..].try_into().unwrap_or([0u8; 8]));
        if h == 0 {
            continue;
        }
        let Some(hash) = blockstore.get_hash_by_height(h)? else {
            continue;
        };
        if blockstore.has_block_body(&hash)? {
            return Ok(h);
        }
    }
    Ok(0)
}

/// Contiguous on-disk body tip of the store's **actual** body range.
///
/// Finds the first stored body (any start height), then walks until the first
/// hole. Does not assume contiguity from height 1 and does not use sparse-max.
///
/// **Not for the IBD spawn critical path.** A cold walk of tens of thousands of
/// heights is O(contiguous_len) LMDB hits (`folio_wait`); mainnet resume blocked
/// validation spawn ~8 min while download workers spun tip-missing. Use
/// [`seed_wan_body_tip_at_ibd_start`] at spawn instead.
pub fn contiguous_body_range_tip(blockstore: &BlockStore) -> Result<u64> {
    let start = first_stored_body_height(blockstore)?;
    if start == 0 {
        return Ok(0);
    }
    contiguous_body_tip_from(blockstore, start)
}

/// Spawn seed for coordinator `live_body_tip` / LOCAL_AHEAD.
///
/// Mid-chain resume probes the island at `start_height` and extends at most
/// `SEED_MAX_STEPS` — enough to arm local-ahead without a full-store discovery
/// walk. Genesis (`start_height ≤ 1`) returns the flush-path tip (usually 0);
/// the warehouse publishes growth as bodies land.
///
/// Does **not** call [`contiguous_body_range_tip`] (closed body_tip cascade:
/// discovery walks are not tip authorities).
pub fn seed_wan_body_tip_at_ibd_start(blockstore: &BlockStore, start_height: u64) -> Result<u64> {
    // Cap cold LMDB probes on the validation-spawn path (~few ms even on HDD).
    const SEED_MAX_STEPS: u64 = 512;
    if start_height <= 1 {
        return Ok(flush_path_body_tip());
    }
    let Some(hash) = blockstore.get_hash_by_height(start_height)? else {
        return Ok(0);
    };
    if !blockstore.has_block_body(&hash)? {
        return Ok(0);
    }
    let tip = extend_contiguous_body_tip(blockstore, start_height, SEED_MAX_STEPS)?;
    if tip > start_height.saturating_add(SEED_MAX_STEPS.saturating_sub(1)) {
        // extend clamps to SEED_MAX_STEPS; tip == start + steps when the island
        // continues — log so operators know warehouse must finish the climb.
        info!(
            "[IBD_BODY_TIP_SEED] start_h={start_height} seed_tip={tip} (capped at {SEED_MAX_STEPS} steps; \
             warehouse catch-up extends further)"
        );
    }
    Ok(tip)
}

pub fn contiguous_body_tip_from(blockstore: &BlockStore, from: u64) -> Result<u64> {
    if from == 0 {
        return Ok(0);
    }
    let Some(hash) = blockstore.get_hash_by_height(from)? else {
        return Ok(from.saturating_sub(1));
    };
    if !blockstore.has_block_body(&hash)? {
        return Ok(from.saturating_sub(1));
    }
    let mut tip = from;
    loop {
        let next = tip.saturating_add(1);
        let Some(hash) = blockstore.get_hash_by_height(next)? else {
            break;
        };
        if !blockstore.has_block_body(&hash)? {
            break;
        }
        tip = next;
    }
    Ok(tip)
}

/// Highest height that has a stored block body. Unlike [`probe_confirmed_body_height`], does **not**
/// require a body at height 1 — sparse indexes (resume at h=260k with bodies only above the
/// checkpoint) still return the true max.
///
/// Scans backward from the height index tip: binary search fails when headers exist without bodies
/// below the highest stored body (non-monotonic `has_body`).
pub fn probe_highest_stored_body_height(blockstore: &BlockStore) -> Result<u64> {
    let header_max = blockstore.highest_stored_height()?.unwrap_or(0);
    if header_max == 0 {
        return Ok(0);
    }
    for h in (1..=header_max).rev() {
        let Some(hash) = blockstore.get_hash_by_height(h)? else {
            continue;
        };
        if blockstore.has_block_body(&hash)? {
            return Ok(h);
        }
    }
    Ok(0)
}

/// Lowest height that must still persist body+undo on a pruned dest.
///
/// `0` = archive / no window: never skip for prune. Otherwise skip flush when
/// `height < horizon` (i.e. `height + window < header_tip`). Persist
/// `[header_tip − window, header_tip]`. GAP_PERSIST uses the same horizon:
/// a body the keep window will not retain is not written.
pub fn pruned_midchain_skip_horizon(header_tip: u64, prune_window: u64) -> u64 {
    if prune_window == 0 || header_tip <= prune_window {
        return 0;
    }
    header_tip.saturating_sub(prune_window)
}

/// Sliding keep window for incremental prune on the parallel IBD path.
///
/// `0` leaves archive persist unchanged: pruning disabled, or
/// `incremental_prune_during_ibd` off. Otherwise the window is `keep_blocks`.
pub fn incremental_ibd_prune_window(
    incremental_during_ibd: bool,
    pruning_enabled: bool,
    keep_blocks: u64,
) -> u64 {
    if !incremental_during_ibd || !pruning_enabled || keep_blocks == 0 {
        return 0;
    }
    keep_blocks
}

/// Header-tip horizon for the validation flush. `0` means do not skip for prune.
pub fn ibd_prune_horizon(header_tip: u64, end_height: u64, window: u64) -> u64 {
    if window == 0 {
        return 0;
    }
    pruned_midchain_skip_horizon(header_tip.max(end_height), window)
}

/// Height whose GAP_PERSIST body just left the keep window. `0` means do not delete.
pub fn ibd_prune_gc_height(validated: u64, window: u64) -> u64 {
    if window == 0 || validated <= window {
        return 0;
    }
    validated.saturating_sub(window)
}

/// Skip heed3 block-store flush when the body is already on disk (cheap `contains_key` — no
/// deserialize), or when a pruned dest will delete it (`height < prune_horizon`).
///
/// Used during sparse local gap replay when [`probe_confirmed_body_height`] is 0.
/// `prune_horizon == 0` keeps archive / warehouse / synth persist unchanged.
///
/// `loaded_from_disk` is the coordinator insert range ([`disk_load_covers`]).
/// The drain probe otherwise opens a read transaction per lookup and faults
/// the body the coordinator just read. The binary-search confirmed tip is not
/// this range: that search skips holes.
pub fn should_skip_block_store_write(
    blockstore: &BlockStore,
    height: u64,
    block_hash: &Hash,
    local_replay_max_height: u64,
    prune_horizon: u64,
) -> Result<bool> {
    should_skip_block_store_write_loaded(
        blockstore,
        height,
        block_hash,
        local_replay_max_height,
        prune_horizon,
        false,
    )
}

pub(crate) fn should_skip_block_store_write_loaded(
    blockstore: &BlockStore,
    height: u64,
    block_hash: &Hash,
    local_replay_max_height: u64,
    prune_horizon: u64,
    loaded_from_disk: bool,
) -> Result<bool> {
    if loaded_from_disk {
        return Ok(true);
    }
    if height > 0 && height <= local_replay_max_height {
        return Ok(true);
    }
    if prune_horizon > 0 && height < prune_horizon {
        return Ok(true);
    }
    blockstore.has_block_body(block_hash)
}

fn pack_disk_loaded(start: u64, through: u64) -> u64 {
    (start << 32) | through
}

fn unpack_disk_loaded(packed: u64) -> (u64, u64) {
    (packed >> 32, packed & 0xffff_ffff)
}

/// Next contiguous insert. A gap leaves the range where it was.
pub(crate) fn advance_disk_loaded(start: u64, through: u64, height: u64) -> (u64, u64) {
    if height == 0 || height > u32::MAX as u64 {
        return (start, through);
    }
    if start == 0 {
        return (height, height);
    }
    if height == through.saturating_add(1) {
        return (start, height);
    }
    (start, through)
}

static DISK_READ_HEIGHTS: std::sync::OnceLock<std::sync::Mutex<std::collections::HashSet<u64>>> =
    std::sync::OnceLock::new();

fn disk_read_heights() -> &'static std::sync::Mutex<std::collections::HashSet<u64>> {
    DISK_READ_HEIGHTS.get_or_init(|| std::sync::Mutex::new(std::collections::HashSet::new()))
}

/// Heights whose block bodies were durably committed to `BlockStore` by the background
/// persist lane (or confirmed already on disk by `gap_persist_gate`), keyed by height and
/// verified by block hash so validation drain can skip redundant synchronous LMDB
/// `has_block_body` probes under write contention.
static PERSIST_LANE_COMMITTED: std::sync::OnceLock<
    std::sync::Mutex<rustc_hash::FxHashMap<u64, Hash>>,
> = std::sync::OnceLock::new();

fn persist_lane_committed() -> &'static std::sync::Mutex<rustc_hash::FxHashMap<u64, Hash>> {
    PERSIST_LANE_COMMITTED.get_or_init(|| std::sync::Mutex::new(rustc_hash::FxHashMap::default()))
}

const PERSIST_LANE_COMMITTED_MAX: usize = 65_536;

fn trim_persist_lane_committed(map: &mut rustc_hash::FxHashMap<u64, Hash>, newest_height: u64) {
    if map.len() > PERSIST_LANE_COMMITTED_MAX {
        let floor = newest_height.saturating_sub((PERSIST_LANE_COMMITTED_MAX / 2) as u64);
        map.retain(|&h, _| h >= floor);
    }
}

/// Record a block body committed to `BlockStore` by `persist_lane` / `gap_persist_write_one`.
pub(crate) fn note_block_persisted_by_lane(height: u64, hash: Hash) {
    if height == 0 {
        return;
    }
    let mut map = persist_lane_committed()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    map.insert(height, hash);
    trim_persist_lane_committed(&mut map, height);
}

/// Record a batch of committed `(height, hash)` pairs under a single lock acquisition.
pub(crate) fn note_blocks_persisted_by_lane(items: impl IntoIterator<Item = (u64, Hash)>) {
    let mut map = persist_lane_committed()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let mut max_h = 0u64;
    for (height, hash) in items {
        if height == 0 {
            continue;
        }
        max_h = max_h.max(height);
        map.insert(height, hash);
    }
    if max_h > 0 {
        trim_persist_lane_committed(&mut map, max_h);
    }
}

/// Consume the persist-lane commit mark for `(height, hash)`. Returns `true` only when
/// `persist_lane` committed the exact same block hash at `height`, avoiding a synchronous
/// LMDB `has_block_body` lookup on the validation orchestrator thread.
pub(crate) fn take_block_persisted_by_lane(height: u64, hash: &Hash) -> bool {
    let mut map = persist_lane_committed()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    match map.get(&height) {
        Some(committed) if committed == hash => {
            map.remove(&height);
            true
        }
        _ => false,
    }
}

/// A download worker read this height from the block store.
///
/// Validation is sequential and the loads are not, so this is a per-height set
/// rather than the contiguous coordinator range.
pub(crate) fn note_block_read_from_disk(height: u64) {
    if height == 0 {
        return;
    }
    let mut heights = disk_read_heights()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    heights.insert(height);
}

/// Take the disk-read mark for `height`. One validation of that height consumes it.
pub(crate) fn take_block_read_from_disk(height: u64) -> bool {
    let mut heights = disk_read_heights()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    heights.remove(&height)
}

/// True when `height` was inserted from the store, contiguously from the first insert.
pub fn disk_load_covers(height: u64) -> bool {
    let (start, through) = disk_loaded_span();
    start > 0 && height >= start && height <= through
}

static LAST_DISK_MISS_HEIGHT: AtomicU64 = AtomicU64::new(0);

/// Record a confirmed local-gap disk miss at `height` so single-reader local-replay
/// gates immediately release download workers and stall-store to recover over WAN.
pub(crate) fn note_disk_miss_height(height: u64) {
    if height > 0 {
        LAST_DISK_MISS_HEIGHT.store(height, Ordering::Release);
    }
}

/// Clear the recorded disk miss once `height` loads from disk.
pub(crate) fn clear_disk_miss_if_height(height: u64) {
    if height > 0 {
        let _ =
            LAST_DISK_MISS_HEIGHT.compare_exchange(height, 0, Ordering::Release, Ordering::Relaxed);
    }
}

/// True when the most recent disk miss was at `height`.
pub(crate) fn is_disk_miss_height(height: u64) -> bool {
    height > 0 && LAST_DISK_MISS_HEIGHT.load(Ordering::Acquire) == height
}

/// `(start, through)` of the coordinator's contiguous disk inserts. `(0, 0)` before any insert.
pub(crate) fn disk_loaded_span() -> (u64, u64) {
    unpack_disk_loaded(DISK_LOADED_RANGE.load(Ordering::Acquire))
}

/// Raise `live` only when the recorded range touches it. A range that starts
/// far above `live` is not proof the heights in between are stored.
pub(crate) fn connected_disk_tip(live: u64, start: u64, through: u64) -> Option<u64> {
    if start > 0 && start <= live.saturating_add(1) && through > live {
        Some(through)
    } else {
        None
    }
}

static DISK_LOADED_AHEAD: std::sync::OnceLock<std::sync::Mutex<std::collections::BTreeSet<u64>>> =
    std::sync::OnceLock::new();

fn disk_loaded_ahead() -> &'static std::sync::Mutex<std::collections::BTreeSet<u64>> {
    DISK_LOADED_AHEAD.get_or_init(|| std::sync::Mutex::new(std::collections::BTreeSet::new()))
}

#[cfg(test)]
pub(crate) fn reset_disk_loaded_for_test() {
    DISK_LOADED_RANGE.store(0, Ordering::Relaxed);
    disk_loaded_ahead()
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .clear();
    persist_lane_committed()
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .clear();
}

/// Seed the contiguous disk-loaded range from spawn's verified contiguous island
/// (`start..=through`). Allows `[IBD_DISK_TIP]` to advance `live_body_tip` past the
/// bounded `SEED_MAX_STEPS` seed as subsequent local loads extend contiguously past
/// `through` without any live discovery walk.
#[cfg_attr(test, allow(dead_code))]
pub(crate) fn seed_disk_loaded_span(start: u64, through: u64) {
    if start == 0 || through < start || through > u32::MAX as u64 {
        return;
    }
    let mut ahead = disk_loaded_ahead()
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    ahead.retain(|&h| h > through);
    DISK_LOADED_RANGE.store(pack_disk_loaded(start, through), Ordering::Release);
}

#[cfg_attr(test, allow(dead_code))]
pub(crate) fn note_disk_loaded_height(height: u64) {
    if height == 0 || height > u32::MAX as u64 {
        return;
    }
    let mut ahead = disk_loaded_ahead()
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    let cur = DISK_LOADED_RANGE.load(Ordering::Acquire);
    let (start, through) = unpack_disk_loaded(cur);
    let (next_start, mut next_through) = advance_disk_loaded(start, through, height);
    if start > 0 && height > through.saturating_add(1) {
        if ahead.len() < 1024 {
            ahead.insert(height);
        }
        return;
    }
    if next_start == start && next_through == through {
        return;
    }
    while ahead.remove(&next_through.saturating_add(1)) {
        next_through = next_through.saturating_add(1);
    }
    ahead.retain(|&h| h > next_through);
    if next_start > 0 && next_through <= u32::MAX as u64 {
        DISK_LOADED_RANGE.store(
            pack_disk_loaded(next_start, next_through),
            Ordering::Release,
        );
    }
}

/// Publish the keep boundary used by validation flush and GAP_PERSIST.
/// `0` leaves archive persist unchanged.
pub fn publish_ibd_prune_horizon(horizon: u64) {
    IBD_PRUNE_HORIZON.store(horizon, Ordering::Relaxed);
}

/// Horizon last published by the validation loop. `0` before publish, and on archive dests.
pub fn published_prune_horizon() -> u64 {
    IBD_PRUNE_HORIZON.load(Ordering::Relaxed)
}

/// Same bound as the validation flush: `horizon == 0` keeps archive persist,
/// and `height == horizon` is still inside the keep window.
pub(crate) fn height_below_prune_horizon(height: u64, horizon: u64) -> bool {
    horizon > 0 && height < horizon
}

/// Parse `BLVM_IBD_UNDO_HORIZON`:
/// - Unset / empty → `Some(DEFAULT_IBD_UNDO_HORIZON)` (`2016` blocks).
/// - `"0"` / `"all"` / `"off"` / `"none"` / `"false"` → `None` (persist undo from height 1).
/// - Positive `N` → `Some(N.max(STARTUP_VERIFY_DEPTH))`.
pub fn ibd_undo_horizon_window() -> Option<u64> {
    parse_ibd_undo_horizon_env(std::env::var("BLVM_IBD_UNDO_HORIZON").ok().as_deref())
}

pub(crate) fn parse_ibd_undo_horizon_env(raw: Option<&str>) -> Option<u64> {
    let Some(s) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Some(DEFAULT_IBD_UNDO_HORIZON);
    };
    if matches!(
        s.to_ascii_lowercase().as_str(),
        "0" | "all" | "off" | "none" | "false"
    ) {
        return None;
    }
    match s.parse::<u64>() {
        Ok(0) => None,
        Ok(n) => Some(n.max(crate::node::startup_verify::STARTUP_VERIFY_DEPTH)),
        Err(_) => Some(DEFAULT_IBD_UNDO_HORIZON),
    }
}

/// Minimum height whose IBD undo log must be persisted.
/// Returns `0` when `window` is `None` or when `tip <= window` (every height persists).
pub fn ibd_undo_floor(header_tip: u64, end_height: u64, window: Option<u64>) -> u64 {
    let Some(w) = window else {
        return 0;
    };
    header_tip.max(end_height).saturating_sub(w)
}

/// Publish the active IBD undo floor so both skip-undo and block-flush paths agree.
/// `0` means persist undo for all heights.
pub fn publish_ibd_undo_floor(floor: u64) {
    IBD_UNDO_FLOOR.store(floor, Ordering::Relaxed);
}

/// Undo floor last published by the validation loop (`0` = persist all heights).
pub fn published_undo_floor() -> u64 {
    IBD_UNDO_FLOOR.load(Ordering::Relaxed)
}

/// True when `height` is at or above `undo_floor` (always true when `undo_floor == 0`).
#[inline]
pub(crate) fn should_persist_ibd_undo(height: u64, undo_floor: u64) -> bool {
    height >= undo_floor
}

pub fn gc_pruned_window_gap_persist(blockstore: &BlockStore, gc_height: u64) -> Result<bool> {
    if gc_height == 0 {
        return Ok(false);
    }
    let Some(hash) = blockstore.get_hash_by_height(gc_height)? else {
        return Ok(false);
    };
    if !blockstore.has_block_body(&hash)? {
        return Ok(false);
    }
    blockstore.remove_block(&hash)?;
    let _ = blockstore.remove_witness(&hash);
    Ok(true)
}

/// True when at least one witness stack item is non-empty.
pub fn has_real_witnesses(w: &[Vec<Witness>]) -> bool {
    w.iter().any(|tx_w| tx_w.iter().any(|s| !s.is_empty()))
}

/// BIP141 witness commitment in coinbase (`OP_RETURN 0x24 aa21a9ed …`).
///
/// Blocks without this commitment may legitimately have empty witness stacks (no segwit
/// spends). W7 must not treat those as stripped `MSG_BLOCK` — live h=640022 is a 1-tx
/// coinbase-only block with no commitment; rejecting it pinned IBD forever.
pub fn coinbase_has_witness_commitment(block: &Block) -> bool {
    const MAGIC: [u8; 4] = [0xaa, 0x21, 0xa9, 0xed];
    let Some(coinbase) = block.transactions.first() else {
        return false;
    };
    coinbase.outputs.iter().any(|o| {
        let s = o.script_pubkey.as_slice();
        s.len() >= 38 && s[0] == 0x6a && s[1] == 0x24 && s[2..6] == MAGIC
    })
}

/// Empty witnesses are only unacceptable when segwit is active **and** the coinbase
/// commits to a witness merkle root (so a real `MSG_WITNESS_BLOCK` must carry data).
pub fn empty_witness_unacceptable(
    block: &Block,
    witnesses: &[Vec<Witness>],
    segwit_on: bool,
) -> bool {
    segwit_on && !has_real_witnesses(witnesses) && coinbase_has_witness_commitment(block)
}

/// One empty stack per input. A zero-length row is not a legacy block: the weight
/// check rejects `stacks.len() != inputs.len()`.
pub fn empty_witness_stacks_for_block(block: &Block) -> Vec<Vec<Witness>> {
    block
        .transactions
        .iter()
        .map(|tx| vec![Witness::new(); tx.inputs.len()])
        .collect()
}

/// Backfill witness blob when block body is already on disk but witness row is missing/stale.
///
/// Prefer `block_in_memory` when the caller already has the block (download / validation) to
/// avoid deserializing the body from LMDB on the hot path.
pub fn try_repair_missing_witness(
    blockstore: &BlockStore,
    height: u64,
    block_hash: Hash,
    witnesses: &[Vec<Witness>],
    protocol_version: ProtocolVersion,
    block_in_memory: Option<&Block>,
) -> Result<bool> {
    if !has_real_witnesses(witnesses) {
        return Ok(false);
    }
    if !blockstore.has_witness_blob(&block_hash)? {
        // Only backfill when the body is already on disk as a non-wire bincode row.
        // Freshly downloaded blocks not yet persisted (even when `block_in_memory` is `Some`)
        // must NOT trigger an unbatched synchronous witness write before `persist_lane`; and
        // `BLVW` wire-body blobs already embed their witnesses.
        if !blockstore.has_block_body(&block_hash)?
            || blockstore.has_wire_block_body(&block_hash)?
        {
            return Ok(false);
        }
    } else if let Some(w) = blockstore.get_witness(&block_hash)?
        && has_real_witnesses(&w)
    {
        return Ok(false);
    }
    let header_ts = match block_in_memory {
        Some(b) => b.header.timestamp,
        None => {
            blockstore
                .get_block(&block_hash)?
                .ok_or_else(|| {
                    anyhow::anyhow!("block disappeared during witness repair at {height}")
                })?
                .header
                .timestamp
        }
    };
    let registry = cached_feature_registry(protocol_version);
    if !registry.is_feature_active("segwit", height, header_ts) {
        return Ok(false);
    }
    blockstore.store_witness_at_height(&block_hash, height, witnesses)?;
    debug!(
        "[IBD_WITNESS_REPAIR] stored missing witness for height {}",
        height
    );
    Ok(true)
}

/// How many heights ahead of `validation_height` to eagerly persist gap blocks to disk.
///
/// Workers download blocks in parallel: h=N+1, N+2, … arrive at roughly the same time.
/// Without lookahead, only h=val+1 is persisted; h=val+2..N evaporate and must be
/// re-fetched from WAN when validation reaches them (40-65s each in sparse zones).
/// With lookahead=10, blocks val+1..val+10 are all written to disk as they arrive, so
/// the coordinator inject loop can chain through them instantly — 1 WAN fetch covers
/// up to N consecutive heights.
#[inline]
fn gap_persist_lookahead() -> u64 {
    128
}

/// Whether GAP_PERSIST should write `height`.
///
/// On-disk predecessor (late desert fill after apply passed). Any height
/// strictly ahead of apply (farm / LEAD tiles). Height 0 never. The lookahead
/// env is not a refuse gate. Does not read `FLUSH_PATH_TIP`.
fn should_persist_gap_height(blockstore: &BlockStore, val_h: u64, height: u64) -> bool {
    if height == 0 {
        return false;
    }
    if height > val_h {
        return true;
    }
    // Late sequential hole fill after apply passed. Use on-disk predecessor,
    // not FLUSH_PATH_TIP (that atomic is leftover warehouse — R-196).
    if height == 1 {
        return true;
    }
    flush_path_height_has_body(blockstore, height.saturating_sub(1)).unwrap_or(false)
}

/// Persist body + witness for gap blocks that can extend the on-disk prefix.
///
/// Writes `flush_path_body_tip()+1` even after apply has passed, and any
/// height ahead of `validation_height`. Lookahead is not a refuse gate.
///
/// Download workers only repaired witnesses before; without the body on disk,
/// [`coordinator_inject_local_gap`] cannot recover after a stall even when the gap
/// block was received in memory.
///
/// The wider lookahead window (default: val+1..val+10) means that when workers
/// simultaneously deliver several consecutive gap heights, ALL of them are persisted.
/// The coordinator inject loop can then chain through them immediately without a
/// separate WAN round-trip (40-65s) for each height.
///
/// If the body is already on disk but the witness row is missing/stale, upgrades the
/// witness via [`try_repair_missing_witness`] so inject can succeed without a re-fetch.
///
/// **W1:** Never persist (or reinforce) a segwit-height body with empty/missing witnesses.
/// Live soak: body-on-disk + `WitnessMissing` broke LOCAL_GAP inject chains and forced
/// 25–30s WAN gap timeouts on the same heights (71% of gap timeouts ∩ witness-miss).
pub fn try_persist_gap_block_for_local_inject(
    blockstore: &BlockStore,
    validation_height: Option<&std::sync::Arc<std::sync::atomic::AtomicU64>>,
    height: u64,
    block_hash: Hash,
    block: &Block,
    witnesses: &[Vec<Witness>],
    protocol_version: ProtocolVersion,
) -> Result<bool> {
    try_persist_gap_block_for_local_inject_with_wire(
        blockstore,
        validation_height,
        height,
        block_hash,
        block,
        witnesses,
        protocol_version,
        None,
    )
}

/// GAP_PERSIST with optional original P2P payload (W5/N1).
pub fn try_persist_gap_block_for_local_inject_with_wire(
    blockstore: &BlockStore,
    validation_height: Option<&std::sync::Arc<std::sync::atomic::AtomicU64>>,
    height: u64,
    block_hash: Hash,
    block: &Block,
    witnesses: &[Vec<Witness>],
    protocol_version: ProtocolVersion,
    wire_payload: Option<&[u8]>,
) -> Result<bool> {
    match gap_persist_gate(
        blockstore,
        validation_height,
        height,
        block_hash,
        block,
        witnesses,
        protocol_version,
    )? {
        GapPersistGate::Skip => Ok(false),
        GapPersistGate::OnDisk(repaired) => Ok(repaired),
        GapPersistGate::Write => gap_persist_write_one(
            blockstore,
            height,
            block_hash,
            block,
            witnesses,
            wire_payload,
        ),
    }
}

/// R-348: outcome of the persist gate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum GapPersistGate {
    /// Outside the apply window, or W1 empty-witness-with-commitment: do not persist.
    Skip,
    /// Body already on disk; carries the witness-repair result (the old return value).
    OnDisk(bool),
    /// Body must be written (bincode or wire blob).
    Write,
}

/// R-348: the gate half of [`try_persist_gap_block_for_local_inject_with_wire`] — apply
/// window, W1 empty-witness check, and the body-already-on-disk repair path. Shared by the
/// inline path and the batched persist lane.
pub(crate) fn gap_persist_gate(
    blockstore: &BlockStore,
    validation_height: Option<&std::sync::Arc<std::sync::atomic::AtomicU64>>,
    height: u64,
    block_hash: Hash,
    block: &Block,
    witnesses: &[Vec<Witness>],
    protocol_version: ProtocolVersion,
) -> Result<GapPersistGate> {
    let Some(vh) = validation_height else {
        return Ok(GapPersistGate::Skip);
    };
    let val_h = vh.load(std::sync::atomic::Ordering::Relaxed);
    // Below the keep window the validation flush will not store this body, and
    // deleting it later takes the LMDB writer on the validation thread. Skip
    // before any blockstore call.
    let horizon = published_prune_horizon();
    if height_below_prune_horizon(height, horizon) {
        if !GAP_PERSIST_PRUNE_SKIP_LOGGED.swap(true, Ordering::Relaxed)
            || height.is_multiple_of(10_000)
        {
            info!("[IBD_GAP_PERSIST_PRUNE_SKIP] h={height} horizon={horizon} val={val_h}");
        }
        return Ok(GapPersistGate::Skip);
    }
    let lookahead = gap_persist_lookahead();
    // Persist-ahead (Phase 1): do not refuse on the apply window.
    // Step 0/1 already widened the clamp and still glued FLUSH_PATH_TIP to apply
    // (holes; inject chained 2). Two refuses made the prefix:
    //   * height > val+lookahead — farm / LEAD tiles never hit disk, so
    //     catch_up cannot walk when the desert fills.
    //   * height <= val — late tip+1 (apply outran GetData) never lands, so
    //     the contiguous store tip stays at stall−1.
    // GC is still behind val−144.
    //
    // Do **not** call `note_flush_path_bodies` here. Coordinator copies that
    // atomic into `live_body_tip` / leftover. R-196: persist published tip 32
    // at apply 1 → `LOCAL_AHEAD` + leftover inject + C1j abort; stall 11011.
    // Persist writes disk for LOCAL_GAP. It is not the leftover warehouse.
    if !should_persist_gap_height(blockstore, val_h, height) {
        return Ok(GapPersistGate::Skip);
    }
    if height > val_h.saturating_add(lookahead) {
        debug!(
            "[IBD_GAP_PERSIST] height {} outside lookahead {} (val={}) — persist-ahead",
            height, lookahead, val_h
        );
    }
    let registry = cached_feature_registry(protocol_version);
    let segwit_on = registry.is_feature_active("segwit", height, block.header.timestamp);
    // W1: stripped MSG_BLOCK (empty witness) of a block that *commits* to witnesses must
    // not create a local hole. Blocks without a BIP141 commitment may legitimately have
    // empty stacks (live: h=640022 coinbase-only) — allow persist/inject for those.
    if empty_witness_unacceptable(block, witnesses, segwit_on) {
        warn!(
            "[IBD_GAP_PERSIST_SKIP] height {} (hash {}): empty witness with commitment — not persisting",
            height,
            hex::encode(block_hash)
        );
        return Ok(GapPersistGate::Skip);
    }
    if blockstore.has_block_body(&block_hash)? {
        // Body present (prior MSG_BLOCK / partial persist) — still need a real witness
        // for segwit heights or inject returns WitnessMissing and the chain breaks.
        let repaired = try_repair_missing_witness(
            blockstore,
            height,
            block_hash,
            witnesses,
            protocol_version,
            Some(block),
        )?;
        return Ok(GapPersistGate::OnDisk(repaired));
    }
    Ok(GapPersistGate::Write)
}

/// Zero-copy BIP141 witness commitment check directly on a [`blvm_primitives::FlatBlock`].
pub(crate) fn coinbase_has_witness_commitment_flat(flat: &blvm_primitives::FlatBlock) -> bool {
    let Some(coinbase) = flat.tx(0) else {
        return false;
    };
    for out in coinbase.outputs() {
        let spk = out.script_pubkey();
        if spk.len() >= 38
            && spk[0] == 0x6a
            && spk[1] == 0x24
            && spk[2..6] == [0xaa, 0x21, 0xa9, 0xed]
        {
            return true;
        }
    }
    false
}

/// True when a [`blvm_primitives::FlatBlock`] carries at least one non-empty witness stack item.
#[inline]
pub(crate) fn flat_has_real_witnesses(flat: &blvm_primitives::FlatBlock) -> bool {
    flat.total_witness_items() > 0
}

/// True when a SegWit-era `FlatBlock` has a BIP141 witness commitment in coinbase but zero witness
/// items (stripped `MSG_BLOCK`), which must not be persisted or injected into IBD.
#[inline]
pub(crate) fn empty_witness_unacceptable_flat(
    flat: &blvm_primitives::FlatBlock,
    segwit_on: bool,
) -> bool {
    segwit_on && !flat_has_real_witnesses(flat) && coinbase_has_witness_commitment_flat(flat)
}

/// Zero-copy `gap_persist_gate` for `Arc<FlatBlock>` (`ibd-persist-lane`).
pub(crate) fn gap_persist_gate_flat(
    blockstore: &BlockStore,
    validation_height: Option<&std::sync::Arc<std::sync::atomic::AtomicU64>>,
    height: u64,
    block_hash: Hash,
    flat: &blvm_primitives::FlatBlock,
    protocol_version: ProtocolVersion,
) -> Result<GapPersistGate> {
    let Some(vh) = validation_height else {
        return Ok(GapPersistGate::Skip);
    };
    let val_h = vh.load(std::sync::atomic::Ordering::Relaxed);
    let horizon = published_prune_horizon();
    if height_below_prune_horizon(height, horizon) {
        if !GAP_PERSIST_PRUNE_SKIP_LOGGED.swap(true, Ordering::Relaxed)
            || height.is_multiple_of(10_000)
        {
            info!("[IBD_GAP_PERSIST_PRUNE_SKIP] h={height} horizon={horizon} val={val_h}");
        }
        return Ok(GapPersistGate::Skip);
    }
    let lookahead = gap_persist_lookahead();
    if !should_persist_gap_height(blockstore, val_h, height) {
        return Ok(GapPersistGate::Skip);
    }
    if height > val_h.saturating_add(lookahead) {
        debug!(
            "[IBD_GAP_PERSIST] height {} outside lookahead {} (val={}) — persist-ahead",
            height, lookahead, val_h
        );
    }
    let registry = cached_feature_registry(protocol_version);
    let segwit_on = registry.is_feature_active("segwit", height, flat.header().timestamp);
    if empty_witness_unacceptable_flat(flat, segwit_on) {
        warn!(
            "[IBD_GAP_PERSIST_SKIP] height {} (hash {}): empty witness with commitment — not persisting",
            height,
            hex::encode(block_hash)
        );
        return Ok(GapPersistGate::Skip);
    }
    if blockstore.has_block_body(&block_hash)? {
        // Wire-format body already on disk. If it is missing witnesses for a segwit block,
        // overwriting via `store_flat_block` replaces it cleanly with the witness-bearing wire blob.
        if segwit_on
            && flat_has_real_witnesses(flat)
            && !blockstore.has_witness_blob(&block_hash)?
        {
            if let Ok(Some(existing)) = blockstore.get_flat_block_at_height(height, &block_hash)
                && flat_has_real_witnesses(&existing)
            {
                return Ok(GapPersistGate::OnDisk(false));
            }
            blockstore.store_flat_block(flat, height)?;
            return Ok(GapPersistGate::OnDisk(true));
        }
        return Ok(GapPersistGate::OnDisk(false));
    }
    Ok(GapPersistGate::Write)
}

/// Zero-copy single-block gap-persist write for `FlatBlock`.
pub(crate) fn gap_persist_write_one_flat(
    blockstore: &BlockStore,
    height: u64,
    block_hash: Hash,
    flat: &blvm_primitives::FlatBlock,
) -> Result<bool> {
    blockstore.store_flat_block(flat, height)?;
    note_block_persisted_by_lane(height, block_hash);
    debug!(
        "[IBD_GAP_PERSIST] stored flat wire gap block height {} ({} payload bytes)",
        height,
        flat.raw_bytes().len()
    );
    Ok(true)
}

/// R-348: the write half — wire blob when `BLVM_IBD_WIRE_BYTES_STORE=1` and the payload is
/// here, else bincode via `store_block_with_witness` (one LMDB txn).
pub(crate) fn gap_persist_write_one(
    blockstore: &BlockStore,
    height: u64,
    block_hash: Hash,
    block: &Block,
    witnesses: &[Vec<Witness>],
    wire_payload: Option<&[u8]>,
) -> Result<bool> {
    if wire_bytes_store_enabled() {
        if let Some(payload) = wire_payload.filter(|p| !p.is_empty()) {
            blockstore.store_block_wire_bytes(block, height, payload)?;
            // Wire blob path does not store witnesses — write them when stacks are real
            // (download no longer pre-repairs before persist).
            if has_real_witnesses(witnesses) {
                blockstore.store_witness_at_height(&block_hash, height, witnesses)?;
            }
            note_block_persisted_by_lane(height, block_hash);
            debug!(
                "[IBD_GAP_PERSIST] stored wire-bytes gap block height {} ({} payload bytes)",
                height,
                payload.len()
            );
            return Ok(true);
        }
        // Env on but no original payload — keep legacy bincode (never re-encode as "wire").
        warn!(
            "[IBD_GAP_PERSIST] WIRE_BYTES_STORE=1 but no payload at height {} — falling back to bincode",
            height
        );
    }
    blockstore.store_block_with_witness(block, witnesses, height)?;
    note_block_persisted_by_lane(height, block_hash);
    debug!(
        "[IBD_GAP_PERSIST] stored gap block height {} for coordinator local inject",
        height
    );
    Ok(true)
}

/// True when the body is on disk but local IBD load fails for a witness reason
/// (`WitnessMissing` / `WitnessEmptyStale`). Used by download to extend micro-chunk
/// timeouts (W2) — body is local; only a witness-bearing fetch is needed.
pub fn is_local_witness_hole(
    blockstore: &BlockStore,
    height: u64,
    block_hash: Hash,
    protocol_version: ProtocolVersion,
) -> Result<bool> {
    if !blockstore.has_block_body(&block_hash)? {
        return Ok(false);
    }
    match try_load_local_ibd_block_with_reason(blockstore, height, block_hash, protocol_version)? {
        Ok(_) => Ok(false),
        Err(LocalBlockMiss::WitnessMissing | LocalBlockMiss::WitnessEmptyStale) => Ok(true),
        Err(_) => Ok(false),
    }
}

/// Opt-in W5/N1 wire-bytes GAP_PERSIST (`BLVM_IBD_WIRE_BYTES_STORE=1`).
pub fn wire_bytes_store_enabled() -> bool {
    latch_env!(bool, {
        matches!(
            std::env::var("BLVM_IBD_WIRE_BYTES_STORE").as_deref(),
            Ok("1") | Ok("true") | Ok("TRUE") | Ok("yes") | Ok("YES")
        )
    })
}

fn finish_disk_load(
    loaded: Result<(Block, Vec<Vec<Witness>>), LocalBlockMiss>,
    height: u64,
) -> Result<Result<(Block, Vec<Vec<Witness>>), LocalBlockMiss>> {
    match loaded {
        Ok(pair) => {
            // Tests share this process. The release drain is the only reader.
            #[cfg(not(test))]
            {
                note_block_read_from_disk(height);
                note_disk_loaded_height(height);
            }
            Ok(Ok(pair))
        }
        Err(miss) => Ok(Err(miss)),
    }
}

/// Load block + witnesses from disk; returns structured miss reason on failure.
pub fn try_load_local_ibd_block_with_reason(
    blockstore: &BlockStore,
    height: u64,
    expected_hash: Hash,
    protocol_version: ProtocolVersion,
) -> Result<Result<(Block, Vec<Vec<Witness>>), LocalBlockMiss>> {
    // W5: one wire deser when body is a wire blob (avoids get_block + get_witness double parse).
    let Some((block, witnesses)) = blockstore.get_block_and_witnesses(&expected_hash)? else {
        return Ok(Err(LocalBlockMiss::NotInStore));
    };
    finish_disk_load(
        accept_loaded_block(
            blockstore,
            height,
            expected_hash,
            protocol_version,
            block,
            witnesses,
        ),
        height,
    )
}

fn accept_loaded_block(
    blockstore: &BlockStore,
    height: u64,
    expected_hash: Hash,
    protocol_version: ProtocolVersion,
    block: Block,
    witnesses: Vec<Vec<Witness>>,
) -> Result<(Block, Vec<Vec<Witness>>), LocalBlockMiss> {
    let computed = blockstore.get_block_hash(&block);
    if computed != expected_hash {
        return Err(LocalBlockMiss::HashMismatch { computed });
    }
    #[cfg(not(test))]
    match super::wire_txids::verify_block_merkle_root_and_tx_ids(&block, None) {
        Some(tx_ids) => {
            super::wire_txids::stash_wire_tx_ids(height, block.header.merkle_root, tx_ids);
        }
        None => return Err(LocalBlockMiss::MerkleMismatch),
    }
    blockstore.cache_canonical_header_at_height(height, expected_hash, &block.header);
    let registry = cached_feature_registry(protocol_version);
    let segwit_on = registry.is_feature_active("segwit", height, block.header.timestamp);

    match (witnesses.is_empty(), has_real_witnesses(&witnesses)) {
        (_, true) => Ok((block, witnesses)),
        (false, false) if segwit_on && coinbase_has_witness_commitment(&block) => {
            Err(LocalBlockMiss::WitnessEmptyStale)
        }
        (false, false)
            if witnesses
                .iter()
                .zip(block.transactions.iter())
                .any(|(row, tx)| row.len() != tx.inputs.len()) =>
        {
            // Stored pre-segwit rows are sometimes zero-length. Weight checks need
            // one empty stack per input. A row that already holds witness items
            // was returned above.
            let stacks = empty_witness_stacks_for_block(&block);
            Ok((block, stacks))
        }
        (false, false) => Ok((block, witnesses)),
        (true, _) if !segwit_on => Ok((block, Vec::new())),
        (true, _) if coinbase_has_witness_commitment(&block) => Err(LocalBlockMiss::WitnessMissing),
        (true, _) => {
            let empty = empty_witness_stacks_for_block(&block);
            Ok((block, empty))
        }
    }
}

/// Store-apply experiment retired (always off).
#[inline]
pub fn store_apply_enabled() -> bool {
    false
}

static STORE_APPLY_N: AtomicU64 = AtomicU64::new(0);

pub fn store_apply_count() -> u64 {
    STORE_APPLY_N.load(Ordering::Relaxed)
}

pub fn note_store_apply(height: u64) {
    let n = STORE_APPLY_N
        .fetch_add(1, Ordering::Relaxed)
        .saturating_add(1);
    if n <= 3 || n.is_multiple_of(256) {
        info!("[IBD_STORE_APPLY] h={} n={}", height, n);
    }
}

/// Load block + witnesses from disk when complete for IBD replay (skips network).
pub fn leftover_stall_try_load(
    blockstore: &BlockStore,
    height: u64,
    protocol_version: ProtocolVersion,
) -> Result<Option<(LegacySharedBlock, LegacySharedWitnesses)>> {
    let Some(expected_hash) = blockstore.get_hash_by_height(height)? else {
        return Ok(None);
    };
    // Header-without-body must miss on contains_key (live 70736 heed3 get hang).
    if !blockstore.has_block_body(&expected_hash)? {
        return Ok(None);
    }
    Ok(
        try_load_local_ibd_block(blockstore, height, expected_hash, protocol_version)?
            .map(|(block, witnesses)| (Arc::new(block), Arc::new(witnesses))),
    )
}

pub fn try_load_local_ibd_block(
    blockstore: &BlockStore,
    height: u64,
    expected_hash: Hash,
    protocol_version: ProtocolVersion,
) -> Result<Option<(Block, Vec<Vec<Witness>>)>> {
    match try_load_local_ibd_block_with_reason(blockstore, height, expected_hash, protocol_version)?
    {
        Ok(pair) => Ok(Some(pair)),
        Err(_) => Ok(None),
    }
}

pub fn ibd_stall_abort_gap_fetch_on_confirmed_bodies() -> bool {
    matches!(
        std::env::var("BLVM_IBD_STALL_ABORT_GAP_FETCH")
            .ok()
            .as_deref(),
        Some("1") | Some("true") | Some("TRUE")
    )
}

/// Whether a coordinator stall broadcast should cancel an in-flight gap block download.
///
/// Default policy (no env override):
/// - **Critical/Emergency RSS:** abort stuck gap fetches so assigner can requeue micro-chunks.
/// - **WAN multi-peer (calm):** do **not** abort — let soft-retry + tip SLA rotate the owner.
///   Live A6h (2026-07-12): W25e tip-abort at coord_stall (~15–30s) killed deep tip pipes
///   mid soft-retry (25s×3), owner tenure p50≈5s, park wall ~37%, WAN ~4.5 blk/s vs
///   breakthrough ~14 with sticky tenure minutes. Tip SLA (90s) + soft-retry handle silent peers.
/// - **LAN / single-peer:** abort so assigner can requeue quickly (legacy behavior).
/// - **Local replay gap** (`gap_height <= confirmed_body_height`): do not abort unless
///   `BLVM_IBD_STALL_ABORT_GAP_FETCH=1`.
pub fn ibd_stall_aborts_inflight_gap_fetch(
    wan_multi_peer: bool,
    confirmed_body_height: u64,
    gap_height: u64,
) -> bool {
    match std::env::var("BLVM_IBD_STALL_ABORT_GAP_FETCH")
        .ok()
        .as_deref()
    {
        Some("1") | Some("true") | Some("TRUE") => true,
        Some("0") | Some("false") | Some("FALSE") => false,
        _ => {
            if super::memory::ibd_pressure_is_critical_or_worse() {
                static LAST: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
                let now = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_secs())
                    .unwrap_or(0);
                let prev = LAST.load(std::sync::atomic::Ordering::Relaxed);
                if now.saturating_sub(prev) >= 15 {
                    LAST.store(now, std::sync::atomic::Ordering::Relaxed);
                    super::memory::log_pressure_behavior(
                        "stall_abort_gap_fetch",
                        "abort",
                        "reason=pressure_critical_or_worse",
                    );
                }
                return true;
            }
            if wan_multi_peer {
                // A6i: never abort calm WAN gap fetches (local replay or tip crawl).
                let _ = (confirmed_body_height, gap_height);
                false
            } else {
                !(confirmed_body_height > 0 && gap_height <= confirmed_body_height)
            }
        }
    }
}

#[inline]
pub fn ibd_local_gap_fill_enabled() -> bool {
    true
}

#[inline]
pub fn ibd_local_gap_fill_max_height(_confirmed_body_height_at_start: u64) -> u64 {
    u64::MAX
}

fn height_eligible_for_local_gap_fill(height: u64, confirmed_body_height_at_start: u64) -> bool {
    if !ibd_local_gap_fill_enabled() || height == 0 {
        return false;
    }
    height <= ibd_local_gap_fill_max_height(confirmed_body_height_at_start)
}

/// How many consecutive heights beyond `val+1` to pre-inject from disk in one coordinator loop.
pub fn gap_inject_lookahead_pub() -> u64 {
    gap_inject_lookahead()
}

#[inline]
fn gap_inject_lookahead() -> u64 {
    128
}

fn accept_loaded_flat_block(
    blockstore: &BlockStore,
    height: u64,
    expected_hash: Hash,
    protocol_version: ProtocolVersion,
    flat: SharedBlock,
) -> Result<SharedBlock, LocalBlockMiss> {
    let actual_hash = blockstore.get_header_hash(flat.header());
    if actual_hash != expected_hash {
        return Err(LocalBlockMiss::HashMismatch {
            computed: actual_hash,
        });
    }
    #[cfg(not(test))]
    {
        if flat.tx_count() == 0 {
            return Err(LocalBlockMiss::MerkleMismatch);
        }
        let tx_ids = flat.compute_tx_ids();
        match blvm_protocol::mining::calculate_merkle_root_from_tx_ids(&tx_ids) {
            Ok(root) if root == flat.header().merkle_root => {
                super::wire_txids::stash_wire_tx_ids(height, flat.header().merkle_root, tx_ids);
            }
            _ => return Err(LocalBlockMiss::MerkleMismatch),
        }
    }
    blockstore.cache_canonical_header_at_height(height, expected_hash, flat.header());
    let registry = cached_feature_registry(protocol_version);
    let segwit_on = registry.is_feature_active("segwit", height, flat.header().timestamp);
    if empty_witness_unacceptable_flat(&flat, segwit_on) {
        return Err(LocalBlockMiss::WitnessEmptyStale);
    }
    Ok(flat)
}

pub(crate) fn try_load_local_ibd_flat_block_with_reason(
    blockstore: &BlockStore,
    height: u64,
    expected_hash: Hash,
    protocol_version: ProtocolVersion,
) -> Result<Result<SharedBlock, LocalBlockMiss>> {
    let Some(flat) = blockstore.get_flat_block_at_height(height, &expected_hash)? else {
        return Ok(Err(LocalBlockMiss::NotInStore));
    };
    let accepted =
        accept_loaded_flat_block(blockstore, height, expected_hash, protocol_version, flat);
    finish_disk_load_flat(accepted, height)
}

fn finish_disk_load_flat(
    accepted: Result<SharedBlock, LocalBlockMiss>,
    height: u64,
) -> Result<Result<SharedBlock, LocalBlockMiss>> {
    if accepted.is_ok() {
        // Same isolation as `finish_disk_load`. Unit tests share this process,
        // and the disk-read mark is keyed only by height. A fixture load of
        // height 101 must not make another test skip storing that body.
        #[cfg(not(test))]
        note_block_read_from_disk(height);
    }
    Ok(accepted)
}

pub(crate) fn try_load_local_ibd_flat_block(
    blockstore: &BlockStore,
    height: u64,
    expected_hash: Hash,
    protocol_version: ProtocolVersion,
) -> Result<Option<SharedBlock>> {
    match try_load_local_ibd_flat_block_with_reason(
        blockstore,
        height,
        expected_hash,
        protocol_version,
    )? {
        Ok(flat) => Ok(Some(flat)),
        Err(_) => Ok(None),
    }
}

pub(crate) fn leftover_stall_try_load_flat(
    blockstore: &BlockStore,
    height: u64,
    protocol_version: ProtocolVersion,
) -> Result<Option<SharedBlock>> {
    let Some(expected_hash) = blockstore.get_hash_by_height(height)? else {
        return Ok(None);
    };
    if !blockstore.has_block_body(&expected_hash)? {
        return Ok(None);
    }
    try_load_local_ibd_flat_block(blockstore, height, expected_hash, protocol_version)
}

fn decode_flat_from_gap_rows(
    blockstore: &BlockStore,
    rows: &crate::storage::blockstore::GapRows,
    height: u64,
    protocol_version: ProtocolVersion,
) -> Result<Result<SharedBlock, LocalBlockMiss>> {
    let Some(expected_hash) = rows.hashes.get(&height).copied() else {
        return Ok(Err(LocalBlockMiss::HeightHashUnavailable));
    };
    let Some(body) = rows.bodies.get(&height) else {
        return Ok(Err(LocalBlockMiss::NotInStore));
    };
    let witness_row = rows.witnesses.get(&height).map(Vec::as_slice);
    let flat = if witness_row.is_none()
        && crate::storage::blockstore::decode_wire_body_blob(body).is_none()
    {
        match blockstore.get_flat_block_at_height(height, &expected_hash)? {
            Some(f) => f,
            None => return Ok(Err(LocalBlockMiss::NotInStore)),
        }
    } else {
        crate::storage::blockstore::BlockStore::flat_from_stored_rows(body, witness_row)?
    };
    Ok(accept_loaded_flat_block(
        blockstore,
        height,
        expected_hash,
        protocol_version,
        flat,
    ))
}

#[allow(clippy::too_many_arguments)]
fn coordinator_inject_local_gap_one_flat(
    blockstore: &BlockStore,
    protocol_version: ProtocolVersion,
    height: u64,
    confirmed_body_height_at_start: u64,
    reorder_buffer: &mut BTreeMap<u64, SharedBlock>,
    already_dispatched: &rustc_hash::FxHashSet<u64>,
    log_miss: &mut rustc_hash::FxHashSet<u64>,
    reload_if_dispatched: bool,
    rows: Option<&crate::storage::blockstore::GapRows>,
) -> Result<bool> {
    if reorder_buffer.contains_key(&height) {
        log_miss.remove(&height);
        return Ok(true);
    }
    if already_dispatched.contains(&height) && !reload_if_dispatched {
        log_miss.remove(&height);
        return Ok(true);
    }
    if !height_eligible_for_local_gap_fill(height, confirmed_body_height_at_start) {
        return Ok(false);
    }
    let loaded = if let Some(rows) = rows {
        let dec = decode_flat_from_gap_rows(blockstore, rows, height, protocol_version)?;
        finish_disk_load_flat(dec, height)?
    } else {
        let Some(expected_hash) = blockstore.get_hash_by_height(height)? else {
            if log_miss.insert(height) {
                warn!(
                    "[IBD_LOCAL_GAP] height {}: {}",
                    height,
                    LocalBlockMiss::HeightHashUnavailable
                );
            }
            return Ok(false);
        };
        try_load_local_ibd_flat_block_with_reason(
            blockstore,
            height,
            expected_hash,
            protocol_version,
        )?
    };
    match loaded {
        Ok(flat) => {
            reorder_buffer.insert(height, flat);
            crate::node::parallel_ibd::tip_stage::mark_reorder(height);
            log_miss.remove(&height);
            debug!(
                "[IBD_LOCAL_GAP] injected local flat block height {}",
                height
            );
            Ok(true)
        }
        Err(miss) => {
            if log_miss.insert(height) {
                warn!("[IBD_LOCAL_GAP] height {}: {miss}", height);
            }
            Ok(false)
        }
    }
}

/// Zero-copy `FlatBlock` variant of [`coordinator_inject_local_gap`] used by the IBD coordinator.
#[allow(clippy::too_many_arguments)]
pub(crate) fn coordinator_inject_local_gap_flat(
    blockstore: &BlockStore,
    protocol_version: ProtocolVersion,
    height: u64,
    confirmed_body_height_at_start: u64,
    validation_height: u64,
    reorder_buffer: &mut BTreeMap<u64, SharedBlock>,
    already_dispatched: &rustc_hash::FxHashSet<u64>,
    log_miss: &mut rustc_hash::FxHashSet<u64>,
    tip_in_pipeline: bool,
    reorder_limit: usize,
) -> Result<bool> {
    if height != validation_height.saturating_add(1) {
        return Ok(false);
    }
    log_miss.retain(|h| *h >= height);
    let lookahead = gap_inject_lookahead();
    const NEW_LOADS_PER_CALL: u64 = 64;
    let mut prefetch_heights: Vec<u64> = Vec::with_capacity(NEW_LOADS_PER_CALL as usize);
    let mut prefetch_lo: Option<u64> = None;
    let mut prefetch_hi = height;
    let mut projected_len = reorder_buffer.len();
    let mut evictable_far_ahead: usize = reorder_buffer
        .range(height.saturating_add(NEW_LOADS_PER_CALL).saturating_add(1)..)
        .count();
    let mut scheduled_loads = 0u64;
    for i in 0..lookahead {
        let h = height + i;
        if !reorder_buffer.contains_key(&h) && projected_len >= reorder_limit {
            if i < NEW_LOADS_PER_CALL && evictable_far_ahead > 0 {
                evictable_far_ahead -= 1;
                projected_len = projected_len.saturating_sub(1);
            } else {
                break;
            }
        }
        let reload_if_dispatched = i == 0 && !tip_in_pipeline;
        if !reorder_buffer.contains_key(&h)
            && (!already_dispatched.contains(&h) || reload_if_dispatched)
            && height_eligible_for_local_gap_fill(h, confirmed_body_height_at_start)
        {
            if prefetch_lo.is_none() {
                prefetch_lo = Some(h);
            }
            prefetch_hi = h + 1;
            prefetch_heights.push(h);
            projected_len += 1;
            scheduled_loads += 1;
            if scheduled_loads >= NEW_LOADS_PER_CALL {
                break;
            }
        }
    }
    let rows = match prefetch_lo {
        Some(lo) => blockstore.read_gap_rows(lo, prefetch_hi)?,
        None => None,
    };
    let mut predecoded: std::collections::HashMap<u64, Result<SharedBlock, LocalBlockMiss>> =
        if let Some(ref gap_rows) = rows
            && prefetch_heights.len() >= 4
        {
            use rayon::prelude::*;
            let decoded: Result<Vec<(u64, Result<SharedBlock, LocalBlockMiss>)>> = prefetch_heights
                .par_iter()
                .map(|&h| {
                    let res = decode_flat_from_gap_rows(blockstore, gap_rows, h, protocol_version)?;
                    Ok((h, res))
                })
                .collect();
            decoded?.into_iter().collect()
        } else {
            std::collections::HashMap::new()
        };
    let mut any_success = false;
    let mut newly_injected = 0u64;
    let mut last_new_h = height;
    for i in 0..lookahead {
        let h = height + i;
        let had_in_reorder = reorder_buffer.contains_key(&h);
        if !had_in_reorder && reorder_buffer.len() >= reorder_limit {
            if i < NEW_LOADS_PER_CALL
                && reorder_buffer
                    .last_key_value()
                    .is_some_and(|(&hi, _)| hi > h.saturating_add(NEW_LOADS_PER_CALL))
            {
                reorder_buffer.pop_last();
            } else {
                break;
            }
        }
        let reload_if_dispatched = i == 0 && !tip_in_pipeline;
        let step_ok = if let Some(accepted) = predecoded.remove(&h) {
            if reorder_buffer.contains_key(&h)
                || (already_dispatched.contains(&h) && !reload_if_dispatched)
            {
                log_miss.remove(&h);
                true
            } else {
                match finish_disk_load_flat(accepted, h)? {
                    Ok(flat) => {
                        reorder_buffer.insert(h, flat);
                        crate::node::parallel_ibd::tip_stage::mark_reorder(h);
                        log_miss.remove(&h);
                        debug!("[IBD_LOCAL_GAP] injected local flat block height {}", h);
                        true
                    }
                    Err(miss) => {
                        if log_miss.insert(h) {
                            warn!("[IBD_LOCAL_GAP] height {}: {miss}", h);
                        }
                        false
                    }
                }
            }
        } else {
            coordinator_inject_local_gap_one_flat(
                blockstore,
                protocol_version,
                h,
                confirmed_body_height_at_start,
                reorder_buffer,
                already_dispatched,
                log_miss,
                reload_if_dispatched,
                rows.as_ref(),
            )?
        };
        if !step_ok {
            break;
        }
        any_success = true;
        if !had_in_reorder && reorder_buffer.contains_key(&h) {
            newly_injected += 1;
            last_new_h = h;
            if newly_injected >= NEW_LOADS_PER_CALL {
                break;
            }
        }
    }
    if newly_injected > 1 {
        info!(
            "[IBD_INJECT_CHAIN] injected {} consecutive on-disk flat blocks ({}..={})",
            newly_injected, height, last_new_h
        );
    }
    Ok(any_success)
}

/// Decode and validate a height from `GapRows` without mutating disk-loaded watermarks.
/// Safe to invoke concurrently across heights via `rayon::par_iter`.
fn decode_from_gap_rows(
    blockstore: &BlockStore,
    rows: &crate::storage::blockstore::GapRows,
    height: u64,
    protocol_version: ProtocolVersion,
) -> Result<Result<(Block, Vec<Vec<Witness>>), LocalBlockMiss>> {
    let Some(expected_hash) = rows.hashes.get(&height).copied() else {
        return Ok(Err(LocalBlockMiss::HeightHashUnavailable));
    };
    let Some(body) = rows.bodies.get(&height) else {
        return Ok(Err(LocalBlockMiss::NotInStore));
    };
    let witness_row = rows.witnesses.get(&height).map(Vec::as_slice);
    let (block, witnesses) = if witness_row.is_none()
        && crate::storage::blockstore::decode_wire_body_blob(body).is_none()
    {
        // Legacy rows keyed only by hash are outside the height cursor.
        match blockstore.get_block_and_witnesses(&expected_hash)? {
            Some(pair) => pair,
            None => return Ok(Err(LocalBlockMiss::NotInStore)),
        }
    } else {
        crate::storage::blockstore::BlockStore::pair_from_stored_rows(body, witness_row)?
    };
    Ok(accept_loaded_block(
        blockstore,
        height,
        expected_hash,
        protocol_version,
        block,
        witnesses,
    ))
}

/// Decode a height already copied by [`BlockStore::read_gap_rows`].
///
/// A bincode body with no height-keyed witness row falls back to one hash get so
/// legacy witness rows still load. Wire bodies carry their witnesses in the body.
fn load_from_gap_rows(
    blockstore: &BlockStore,
    rows: &crate::storage::blockstore::GapRows,
    height: u64,
    protocol_version: ProtocolVersion,
) -> Result<Result<(Block, Vec<Vec<Witness>>), LocalBlockMiss>> {
    let accepted = decode_from_gap_rows(blockstore, rows, height, protocol_version)?;
    finish_disk_load(accepted, height)
}

/// Try to load exactly `height` from disk and insert into the coordinator reorder buffer.
///
/// Returns `true` when a block was injected (dispatch can proceed on the next loop pass).
/// Use [`coordinator_inject_local_gap`] from coordinator call sites — it wraps this
/// function and chains up to `gap_inject_lookahead()` consecutive on-disk heights.
///
/// `already_dispatched`: heights already handed to prefetch/bridge. Must not be re-loaded
/// from disk — under COMPACTER_GATE / RSS pauses the reorder buffer is empty while the
/// block is still alive in the OrderedReadyBridge/feeder; re-injecting allocated a fresh
/// `Arc<Block>` thousands of times per height (observed: 1753× at h≈539651 → OOM).
///
/// `rows`: when set, the height was prefetched in one read transaction per tree.
fn coordinator_inject_one(
    blockstore: &BlockStore,
    protocol_version: ProtocolVersion,
    height: u64,
    confirmed_body_height_at_start: u64,
    reorder_buffer: &mut BTreeMap<u64, (LegacySharedBlock, LegacySharedWitnesses)>,
    already_dispatched: &rustc_hash::FxHashSet<u64>,
    log_miss: &mut rustc_hash::FxHashSet<u64>,
    // When true, ignore `already_dispatched` and attempt a disk load (W24 tip recovery).
    reload_if_dispatched: bool,
    rows: Option<&crate::storage::blockstore::GapRows>,
) -> Result<bool> {
    if reorder_buffer.contains_key(&height) {
        log_miss.remove(&height);
        return Ok(true); // already queued; caller can continue chaining
    }
    if already_dispatched.contains(&height) && !reload_if_dispatched {
        // Still in the pipeline (bridge/feeder/validation). Do not reload from disk.
        log_miss.remove(&height);
        return Ok(true);
    }
    if !height_eligible_for_local_gap_fill(height, confirmed_body_height_at_start) {
        return Ok(false);
    }
    let loaded = if let Some(rows) = rows {
        load_from_gap_rows(blockstore, rows, height, protocol_version)?
    } else {
        let Some(expected_hash) = blockstore.get_hash_by_height(height)? else {
            if log_miss.insert(height) {
                warn!(
                    "[IBD_LOCAL_GAP] height {}: {}",
                    height,
                    LocalBlockMiss::HeightHashUnavailable
                );
            }
            return Ok(false);
        };
        try_load_local_ibd_block_with_reason(blockstore, height, expected_hash, protocol_version)?
    };
    match loaded {
        Ok((block, witnesses)) => {
            ARC_BLOCK_CREATED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            reorder_buffer.insert(height, (Arc::new(block), Arc::new(witnesses)));
            crate::node::parallel_ibd::tip_stage::mark_reorder(height);
            log_miss.remove(&height);
            debug!("[IBD_LOCAL_GAP] injected local block height {}", height);
            Ok(true)
        }
        Err(miss) => {
            if log_miss.insert(height) {
                warn!("[IBD_LOCAL_GAP] height {}: {miss}", height);
            }
            Ok(false)
        }
    }
}

/// Inject `validation_height + 1` from disk and chain up to `gap_inject_lookahead()` more
/// consecutive heights that are already available on disk.
///
/// **Why chaining matters**: after the wider GAP_PERSIST window persists val+1..val+N to disk,
/// this function injects all of them in one coordinator loop pass rather than one per loop
/// (each pass can take 5-10 s under load). A 10-height chain resolves a dense sparse cluster
/// 10× faster than the single-height path.
///
/// Heights that are already in the reorder_buffer are skipped (not re-fetched from disk).
/// The chain stops at the first height that is not on disk — that height needs WAN delivery.
///
/// Returns `true` if at least one block was injected **or** is already in-pipeline
/// (`already_dispatched` / reorder). Callers must **not** clear `dispatched` for these
/// heights — that was the LOCAL_GAP re-inject storm (reload → clear dispatched → re-dispatch).
///
/// `tip_in_pipeline`: caller confirms the validation tip is in bridge/feeder (or already
/// emitted). When false, a tip marked `already_dispatched` is **not** treated as success —
/// we try disk (or fail) so we do not chain H+1.. over a lost tip (W24 live: INJECT_CHAIN 24
/// while tip missing → covering collapse).
///
/// **W99 REVERTED (2026-07-18):** tip-only lookahead when `!tip_in_pipeline` correlated
/// with early tip freezes (@313k–321k) and did not recover W95 tip60. Call sites already
/// gate chain inject on bridge/feeder (`tip_in_pipeline`); restore full
/// [`gap_inject_lookahead`] for both paths (W24 still reloads tip when `!tip_in_pipeline`).
pub fn coordinator_inject_local_gap(
    blockstore: &BlockStore,
    protocol_version: ProtocolVersion,
    height: u64,
    confirmed_body_height_at_start: u64,
    validation_height: u64,
    reorder_buffer: &mut BTreeMap<u64, (LegacySharedBlock, LegacySharedWitnesses)>,
    already_dispatched: &rustc_hash::FxHashSet<u64>,
    log_miss: &mut rustc_hash::FxHashSet<u64>,
    tip_in_pipeline: bool,
    reorder_limit: usize,
) -> Result<bool> {
    if height != validation_height.saturating_add(1) {
        return Ok(false);
    }
    log_miss.retain(|h| *h >= height);
    let lookahead = gap_inject_lookahead();
    // One cursor of a pipeline-sized run, then return so the caller can dispatch
    // those heights before the next read. The engine pipeline default is 16.
    // Copying the whole lookahead (128) before return left the feeder empty for
    // the copy (live chain gap median 2.3s). One height per call made the
    // validation thread do the per-key read instead.
    const NEW_LOADS_PER_CALL: u64 = 64;
    // Cursor only heights this pass will actually load. Already queued or dispatched
    // heights are stepped over without a disk read; including them would re-fault
    // a full lookahead on every coordinator loop once the reorder buffer is full.
    let mut prefetch_heights: Vec<u64> = Vec::with_capacity(NEW_LOADS_PER_CALL as usize);
    let mut prefetch_lo: Option<u64> = None;
    let mut prefetch_hi = height;
    let mut projected_len = reorder_buffer.len();
    let mut evictable_far_ahead: usize = reorder_buffer
        .range(height.saturating_add(NEW_LOADS_PER_CALL).saturating_add(1)..)
        .count();
    let mut scheduled_loads = 0u64;
    for i in 0..lookahead {
        let h = height + i;
        if !reorder_buffer.contains_key(&h) && projected_len >= reorder_limit {
            if i < NEW_LOADS_PER_CALL && evictable_far_ahead > 0 {
                evictable_far_ahead -= 1;
                projected_len = projected_len.saturating_sub(1);
            } else {
                break;
            }
        }
        let reload_if_dispatched = i == 0 && !tip_in_pipeline;
        let skip = reorder_buffer.contains_key(&h)
            || (already_dispatched.contains(&h) && !reload_if_dispatched);
        if skip {
            continue;
        }
        if !height_eligible_for_local_gap_fill(h, confirmed_body_height_at_start) {
            break;
        }
        if prefetch_lo.is_none() {
            prefetch_lo = Some(h);
        }
        prefetch_hi = h.saturating_add(1);
        prefetch_heights.push(h);
        projected_len = projected_len.saturating_add(1);
        scheduled_loads = scheduled_loads.saturating_add(1);
        if scheduled_loads >= NEW_LOADS_PER_CALL {
            break;
        }
    }
    let rows = match prefetch_lo {
        Some(lo) => blockstore.read_gap_rows(lo, prefetch_hi)?,
        None => None,
    };
    // Decode prefetched rows in parallel across rayon workers (pure deserialization +
    // header hash/segwit check), then apply watermarks and reorder insertion in exact
    // ascending height order below.
    let mut predecoded: std::collections::HashMap<
        u64,
        Result<(Block, Vec<Vec<Witness>>), LocalBlockMiss>,
    > = if let Some(ref gap_rows) = rows
        && prefetch_heights.len() >= 4
    {
        use rayon::prelude::*;
        let decoded: Result<Vec<(u64, Result<(Block, Vec<Vec<Witness>>), LocalBlockMiss>)>> =
            prefetch_heights
                .par_iter()
                .map(|&h| {
                    let res = decode_from_gap_rows(blockstore, gap_rows, h, protocol_version)?;
                    Ok((h, res))
                })
                .collect();
        decoded?.into_iter().collect()
    } else {
        std::collections::HashMap::new()
    };
    let mut any_success = false;
    // Only count heights newly inserted into reorder. Already-dispatched / already-queued
    // heights also return Ok(true) from inject_one (so chaining can continue past them), but
    // counting those as "chained" made Case D log `[IBD_INJECT_CHAIN]` every coordinator
    // loop (~80k lines/s live 2026-07-15) while validation was stuck — drowning tip metrics
    // and burning CPU/disk on logging.
    let mut newly_injected = 0u64;
    let mut last_new_h = height;
    for i in 0..lookahead {
        let h = height + i;
        let had_in_reorder = reorder_buffer.contains_key(&h);
        // F72 + Wave 10: the reorder cap is the memory bound. A height already in the buffer
        // can still be stepped over so a chain can pass it. When the tip window (`i < 64`)
        // is already persisted on local disk while `reorder_buffer` is full of far-ahead
        // blocks (`hi > h + 64`), evict the highest-height ahead block so `next_needed..+64`
        // loads immediately without exceeding `reorder_limit`.
        if !had_in_reorder && reorder_buffer.len() >= reorder_limit {
            if i < NEW_LOADS_PER_CALL
                && reorder_buffer
                    .last_key_value()
                    .is_some_and(|(&hi, _)| hi > h.saturating_add(NEW_LOADS_PER_CALL))
            {
                reorder_buffer.pop_last();
            } else {
                break;
            }
        }
        // Tip only: reload when not confirmed in-pipeline. Lookahead heights keep skip-on-dispatched.
        let reload_if_dispatched = i == 0 && !tip_in_pipeline;
        let step_ok = if let Some(accepted) = predecoded.remove(&h) {
            if reorder_buffer.contains_key(&h)
                || (already_dispatched.contains(&h) && !reload_if_dispatched)
            {
                log_miss.remove(&h);
                true
            } else {
                match finish_disk_load(accepted, h)? {
                    Ok((block, witnesses)) => {
                        ARC_BLOCK_CREATED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        reorder_buffer.insert(h, (Arc::new(block), Arc::new(witnesses)));
                        crate::node::parallel_ibd::tip_stage::mark_reorder(h);
                        log_miss.remove(&h);
                        debug!("[IBD_LOCAL_GAP] injected local block height {}", h);
                        true
                    }
                    Err(miss) => {
                        if log_miss.insert(h) {
                            warn!("[IBD_LOCAL_GAP] height {}: {miss}", h);
                        }
                        false
                    }
                }
            }
        } else {
            coordinator_inject_one(
                blockstore,
                protocol_version,
                h,
                confirmed_body_height_at_start,
                reorder_buffer,
                already_dispatched,
                log_miss,
                reload_if_dispatched,
                rows.as_ref(),
            )?
        };
        match step_ok {
            true => {
                any_success = true;
                if !had_in_reorder && reorder_buffer.contains_key(&h) {
                    newly_injected += 1;
                    last_new_h = h;
                    // Unit tests share this process and insert fixture heights.
                    // The release drain is the only reader.
                    #[cfg(not(test))]
                    note_disk_loaded_height(h);
                    if newly_injected >= NEW_LOADS_PER_CALL {
                        break;
                    }
                }
                // Continue chaining: next height might also be on disk.
            }
            false => break, // height not on disk; stop — WAN fetch must fill the gap.
        }
    }
    super::feeder_miss::note_inject(newly_injected, height, tip_in_pipeline);
    if newly_injected > 1 {
        debug!(
            "[IBD_INJECT_CHAIN] from {} chained {} height(s) (lookahead={}, stopped_at={})",
            height,
            newly_injected,
            lookahead,
            last_new_h.saturating_add(1)
        );
    }
    Ok(any_success)
}

/// Load a contiguous run of up to `max_count` blocks starting at `start_height` directly
/// from `blockstore` (skipping heights where `already_have(h)` returns `true`), decoding
/// the batch in parallel across Rayon workers.
///
/// Stops at the first eligible height that is absent from `blockstore` so callers never
/// skip over a missing WAN gap or fill the feeder with unreachable out-of-order blocks.
pub(crate) fn load_contiguous_store_batch<F>(
    blockstore: &BlockStore,
    start_height: u64,
    max_height: u64,
    max_count: usize,
    confirmed_body_height_at_start: u64,
    protocol_version: ProtocolVersion,
    mut already_have: F,
) -> Result<Vec<(u64, SharedBlock)>>
where
    F: FnMut(u64) -> bool,
{
    if max_count == 0 || start_height == 0 || start_height > max_height {
        return Ok(Vec::new());
    }
    if !ibd_local_gap_fill_enabled() {
        return Ok(Vec::new());
    }
    let scan_cap = (max_count as u64).saturating_mul(4).clamp(256, 512);
    let mut missing: Vec<u64> = Vec::with_capacity(max_count);
    let mut scan_lo: Option<u64> = None;
    let mut scan_hi = start_height;
    let mut h = start_height;
    let end_scan = start_height
        .saturating_add(scan_cap)
        .min(max_height.saturating_add(1));
    while h < end_scan && missing.len() < max_count {
        if already_have(h) {
            h = h.saturating_add(1);
            continue;
        }
        if !height_eligible_for_local_gap_fill(h, confirmed_body_height_at_start) {
            break;
        }
        if scan_lo.is_none() {
            scan_lo = Some(h);
        }
        scan_hi = h.saturating_add(1);
        missing.push(h);
        h = h.saturating_add(1);
    }
    let Some(lo) = scan_lo else {
        return Ok(Vec::new());
    };
    let Some(gap_rows) = blockstore.read_gap_rows(lo, scan_hi)? else {
        return Ok(Vec::new());
    };

    // Only decode the contiguous prefix actually present in `gap_rows.bodies`.
    let mut present: Vec<u64> = Vec::with_capacity(missing.len());
    for &mh in &missing {
        if gap_rows.bodies.contains_key(&mh) && gap_rows.hashes.contains_key(&mh) {
            present.push(mh);
        } else {
            break;
        }
    }
    if present.is_empty() {
        return Ok(Vec::new());
    }

    let decoded: Vec<(u64, Result<SharedBlock, LocalBlockMiss>)> = if present.len() >= 4 {
        use rayon::prelude::*;
        let res: Result<Vec<_>> = present
            .par_iter()
            .map(|&mh| {
                let dec = decode_flat_from_gap_rows(blockstore, &gap_rows, mh, protocol_version)?;
                Ok((mh, dec))
            })
            .collect();
        res?
    } else {
        let mut out = Vec::with_capacity(present.len());
        for &mh in &present {
            let dec = decode_flat_from_gap_rows(blockstore, &gap_rows, mh, protocol_version)?;
            out.push((mh, dec));
        }
        out
    };

    let mut out = Vec::with_capacity(decoded.len());
    for (mh, accepted) in decoded {
        match finish_disk_load_flat(accepted, mh)? {
            Ok(flat) => {
                #[cfg(not(test))]
                note_disk_loaded_height(mh);
                out.push((mh, flat));
            }
            Err(_) => break,
        }
    }
    Ok(out)
}

#[cfg(test)]
#[path = "local_block_tests.rs"]
mod tests;
