//! Block feeder thread for parallel IBD.
//!
//! Drains the ready queue into a shared buffer so validation can run while the buffer fills.
//! Feeder runs on a dedicated std::thread; crossbeam recv is blocking.
//!
//! The buffer can be **sharded** by height (`BLVM_IBD_FEEDER_SHARDS`, default 1) so the feeder
//! thread spends less time in one global map; validation still consumes strict height order.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use parking_lot::{Condvar, Mutex};

use crossbeam_channel::{Receiver, RecvTimeoutError};

// Static buffer limits passed at startup; no dynamic recalculation needed.
use super::types::{FeederBufferValue, ReadyItem, estimate_block_bytes};

/// Height-partitioned pending blocks. With one shard this matches a single `BTreeMap`.
pub(crate) struct FeederBuffer {
    shards: Vec<BTreeMap<u64, FeederBufferValue>>,
}

impl FeederBuffer {
    pub(crate) fn new(shard_count: usize) -> Self {
        let n = shard_count.max(1);
        Self {
            shards: (0..n).map(|_| BTreeMap::new()).collect(),
        }
    }

    #[inline]
    fn shard_idx(&self, height: u64) -> usize {
        (height as usize) % self.shards.len()
    }

    pub(crate) fn insert(
        &mut self,
        height: u64,
        value: FeederBufferValue,
    ) -> Option<FeederBufferValue> {
        let i = self.shard_idx(height);
        self.shards[i].insert(height, value)
    }

    pub(crate) fn remove(&mut self, height: u64) -> Option<FeederBufferValue> {
        let i = self.shard_idx(height);
        self.shards[i].remove(&height)
    }

    pub(crate) fn get(&self, height: u64) -> Option<&FeederBufferValue> {
        let i = self.shard_idx(height);
        self.shards[i].get(&height)
    }

    pub(crate) fn len(&self) -> usize {
        self.shards.iter().map(|m| m.len()).sum()
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Minimum height currently buffered (any shard). Used for backpressure when the buffer is full.
    pub(crate) fn min_buffered_height(&self) -> Option<u64> {
        self.shards
            .iter()
            .filter_map(|m| m.keys().next().copied())
            .min()
    }

    /// Drop heights strictly below `floor` (already validated). Returns (count, bytes_freed).
    ///
    /// W26d: try_emit direct-feeds the tip while flush pushes ahead onto the ready channel;
    /// validation can race ahead of the channel, then late channel deliveries refill the feeder
    /// with stale heights and backpressure-block the real tip (live: min=640009 need=642564).
    pub(crate) fn prune_below(&mut self, floor: u64) -> (usize, usize) {
        // N14: split_off keeps h >= floor without allocating a stale-key Vec under the Mutex.
        let mut n = 0usize;
        let mut bytes = 0usize;
        for shard in &mut self.shards {
            let keep = shard.split_off(&floor);
            let stale = std::mem::replace(shard, keep);
            n = n.saturating_add(stale.len());
            for v in stale.into_values() {
                bytes = bytes.saturating_add(v.6);
            }
        }
        (n, bytes)
    }
}

fn feeder_shard_count() -> usize {
    std::env::var("BLVM_IBD_FEEDER_SHARDS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(1)
        .clamp(1, 64)
}

/// Shared state between feeder thread and validation thread.
/// `(buffer, channel_closed, total_estimated_bytes)`
pub(crate) type FeederState = Arc<(Mutex<(FeederBuffer, bool, usize)>, Condvar)>;

/// Create new feeder state. Caller passes the Arc to both feeder and validation.
pub(crate) fn new_feeder_state() -> FeederState {
    let shards = feeder_shard_count();
    Arc::new((
        Mutex::new((FeederBuffer::new(shards), false, 0)),
        Condvar::new(),
    ))
}

/// Run the feeder thread. Drains ready_rx into feeder_state.
/// Returns the JoinHandle so the caller can join when IBD completes.
///
/// `shutdown`: set by the IBD teardown path (`ibd_pipeline_shutdown`) when validation has exited
/// (normally on error). Without it the feeder can wedge teardown forever: when validation stops
/// consuming, the feeder fills its buffer and parks on the backpressure condvar, and its blocking
/// `ready_rx.recv()` never returns because the detached coordinator task still holds prefetch-channel
/// clones that keep the workers — and thus the bridge → `ready` senders — alive. `feeder_handle.join()`
/// would then block indefinitely, swallowing the real validation error (observed as the node hanging
/// with the coordinator spamming "Coordinator stall" while no progress is made). Polling the flag (via
/// `recv_timeout`) and bailing out of the backpressure wait lets the feeder exit promptly so the error
/// surfaces.
pub(crate) fn run_feeder_thread(
    ready_rx: Receiver<ReadyItem>,
    feeder_state: FeederState,
    feeder_buffer_limit: usize,
    feeder_buffer_bytes_limit: usize,
    shutdown: Arc<AtomicBool>,
) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        // `b: SharedBlock = Arc<Block>` and `w: SharedWitnesses = Arc<Vec<Vec<Witness>>>` —
        // block bytes were allocated once at download; all pipeline stages share this Arc.
        loop {
            if shutdown.load(Ordering::Acquire) {
                break;
            }
            // Bounded wait so the feeder periodically re-checks `shutdown` even when no items
            // arrive (channel still open because the coordinator holds sender clones).
            let (h, b, w, keys, u, tx_ids, spec_adds) =
                match ready_rx.recv_timeout(Duration::from_millis(250)) {
                    Ok(item) => item,
                    Err(RecvTimeoutError::Timeout) => continue,
                    Err(RecvTimeoutError::Disconnected) => break,
                };
            let est_bytes = estimate_block_bytes(b.as_ref(), w.as_ref());
            let mut guard = feeder_state.0.lock();
            while (guard.0.len() >= feeder_buffer_limit
                || guard.2 + est_bytes > feeder_buffer_bytes_limit)
                && guard
                    .0
                    .min_buffered_height()
                    .is_some_and(|min_h| h >= min_h)
                && !shutdown.load(Ordering::Acquire)
            {
                // Time-bounded so a teardown `notify` is never missed even if it races the wait.
                feeder_state
                    .1
                    .wait_for(&mut guard, Duration::from_millis(250));
            }
            if shutdown.load(Ordering::Acquire) {
                break;
            }
            let buffer_was_empty = guard.0.is_empty();
            if let Some(old) = guard
                .0
                .insert(h, (b, w, keys, u, tx_ids, spec_adds, est_bytes))
            {
                guard.2 = guard.2.saturating_sub(old.6);
            }
            guard.2 = guard.2.saturating_add(est_bytes);
            // W26: keep TIP_CRAWL / gap_in_pipeline metrics honest — channel-path inserts
            // previously left IBD_FEEDER_BUFFER_BLOCKS stale at 0 while the buffer held tip.
            crate::node::parallel_ibd::IBD_FEEDER_BUFFER_BLOCKS
                .store(guard.0.len(), std::sync::atomic::Ordering::Relaxed);
            crate::node::parallel_ibd::tip_stage::mark_feeder(h);
            #[cfg(feature = "profile")]
            if buffer_was_empty {
                let ts_ms = crate::utils::time::current_timestamp_millis();
                blvm_protocol::profile_log!(
                    "[IBD_FEEDER_DELIVER] height={} ts_ms={} (buffer was empty, unblocking validation)",
                    h,
                    ts_ms
                );
            }
            // N13: tip-aware notify — ahead-only inserts skip wake (flush storms).
            // Synth bisect always-notify did not recover S10 champ (still ~189); keep N13.
            let wait_tip = crate::node::parallel_ibd::IBD_FEEDER_WAIT_TIP
                .load(std::sync::atomic::Ordering::Relaxed);
            if buffer_was_empty || h == wait_tip || wait_tip == 0 {
                feeder_state.1.notify_one();
            }
        }
        let mut guard = feeder_state.0.lock();
        guard.1 = true; // channel_closed
        feeder_state.1.notify_all();
    })
}

/// Whether the direct blockstore read-ahead feeder is enabled.
///
/// Default **on**: streams contiguous `store=1` blocks straight from `blockstore` into
/// `FeederState` using parallel Rayon decode, bypassing the single-threaded coordinator
/// `LOCAL_GAP → reorder → bridge → ready_rx` round-trip and its 50 ms `timer_park`.
/// Opt out with `BLVM_IBD_STORE_AHEAD_FEEDER=0`.
pub(crate) fn store_ahead_feeder_enabled() -> bool {
    !matches!(
        std::env::var("BLVM_IBD_STORE_AHEAD_FEEDER").as_deref(),
        Ok("0") | Ok("false") | Ok("FALSE") | Ok("off") | Ok("no")
    )
}

/// Parameters for [`run_store_ahead_feeder_thread`].
pub(crate) struct StoreAheadFeederConfig {
    pub blockstore: Arc<crate::storage::blockstore::BlockStore>,
    pub protocol_version: blvm_protocol::ProtocolVersion,
    pub confirmed_body_height_at_start: u64,
    pub validation_height: Arc<std::sync::atomic::AtomicU64>,
    pub effective_end_live: Arc<std::sync::atomic::AtomicU64>,
    pub feeder_state: FeederState,
    pub feeder_buffer_limit: usize,
    pub feeder_buffer_bytes_limit: usize,
    pub shutdown: Arc<AtomicBool>,
}

/// Spawn a dedicated thread that streams contiguous already-persisted (`store=1`) blocks
/// from `blockstore` straight into `feeder_state` whenever validation is consuming faster
/// than the coordinator's `LOCAL_GAP` path can keep `feeder_state` topped up.
pub(crate) fn run_store_ahead_feeder_thread(
    cfg: StoreAheadFeederConfig,
) -> std::thread::JoinHandle<()> {
    std::thread::Builder::new()
        .name("ibd-store-ahead".to_string())
        .spawn(move || {
            const BATCH_BLOCKS: usize = 32;
            let target_blocks = (cfg.feeder_buffer_limit / 2)
                .clamp(32, 192)
                .min(cfg.feeder_buffer_limit.max(1));
            let target_bytes = (cfg.feeder_buffer_bytes_limit / 4)
                .saturating_mul(3)
                .max(16 * 1024 * 1024);
            let mut idle_ms: u64 = 1;
            let mut last_val_h: u64 = u64::MAX;

            loop {
                if cfg.shutdown.load(Ordering::Acquire) {
                    break;
                }
                let val_h = cfg.validation_height.load(Ordering::Acquire);
                let end_h = cfg.effective_end_live.load(Ordering::Relaxed);
                let wait_tip = crate::node::parallel_ibd::IBD_FEEDER_WAIT_TIP
                    .load(Ordering::Relaxed);
                let start_h = val_h.saturating_add(1).max(wait_tip);

                if val_h != last_val_h {
                    last_val_h = val_h;
                    idle_ms = 1;
                }

                if start_h > end_h {
                    std::thread::sleep(Duration::from_millis(10));
                    continue;
                }

                #[cfg(target_os = "linux")]
                let effective_target = if super::memory::ibd_pressure_is_emergency() {
                    target_blocks.min(8)
                } else {
                    target_blocks
                };
                #[cfg(not(target_os = "linux"))]
                let effective_target = target_blocks;

                // Snapshot feeder occupancy & existing heights in the target window under
                // a brief lock; never hold `feeder_state` across LMDB reads or Rayon decode.
                let (channel_closed, need_blocks, existing) = {
                    let guard = cfg.feeder_state.0.lock();
                    if guard.1 {
                        (true, 0usize, Vec::new())
                    } else if guard.0.len() >= effective_target || guard.2 >= target_bytes {
                        (false, 0usize, Vec::new())
                    } else {
                        let room = effective_target
                            .saturating_sub(guard.0.len())
                            .min(BATCH_BLOCKS);
                        let mut present = Vec::with_capacity(room * 2);
                        let scan_end = start_h
                            .saturating_add((room as u64).saturating_mul(4).min(256))
                            .min(end_h.saturating_add(1));
                        for h in start_h..scan_end {
                            if guard.0.get(h).is_some() {
                                present.push(h);
                            }
                        }
                        (false, room, present)
                    }
                };
                if channel_closed {
                    break;
                }
                if need_blocks == 0 {
                    std::thread::sleep(Duration::from_millis(idle_ms));
                    idle_ms = (idle_ms.saturating_mul(2)).min(8);
                    continue;
                }

                let loaded = match super::local_block::load_contiguous_store_batch(
                    cfg.blockstore.as_ref(),
                    start_h,
                    end_h,
                    need_blocks,
                    cfg.confirmed_body_height_at_start,
                    cfg.protocol_version,
                    |h| existing.binary_search(&h).is_ok(),
                ) {
                    Ok(v) => v,
                    Err(e) => {
                        tracing::debug!(
                            "[IBD_STORE_AHEAD] load error at h={}: {}",
                            start_h,
                            e
                        );
                        std::thread::sleep(Duration::from_millis(16));
                        continue;
                    }
                };

                if loaded.is_empty() {
                    std::thread::sleep(Duration::from_millis(idle_ms));
                    idle_ms = (idle_ms.saturating_mul(2)).min(16);
                    continue;
                }

                idle_ms = 1;
                let cur_val_h = cfg.validation_height.load(Ordering::Acquire);
                let mut inserted = 0usize;
                let mut should_notify = false;
                {
                    let mut guard = cfg.feeder_state.0.lock();
                    if guard.1 {
                        break;
                    }
                    let buffer_was_empty = guard.0.is_empty();
                    let cur_wait_tip = crate::node::parallel_ibd::IBD_FEEDER_WAIT_TIP
                        .load(Ordering::Relaxed);
                    for (h, arc_b, arc_w) in loaded {
                        if h <= cur_val_h || guard.0.get(h).is_some() {
                            continue;
                        }
                        if guard.0.len() >= cfg.feeder_buffer_limit {
                            break;
                        }
                        let est_bytes = estimate_block_bytes(arc_b.as_ref(), arc_w.as_ref());
                        if !guard.0.is_empty()
                            && guard.2.saturating_add(est_bytes) > cfg.feeder_buffer_bytes_limit
                        {
                            break;
                        }
                        guard.0.insert(
                            h,
                            (
                                arc_b,
                                arc_w,
                                Vec::new(),
                                super::prefetch::engine_empty_prefetch_arc(),
                                Vec::new(),
                                super::prefetch::engine_empty_spec_adds(),
                                est_bytes,
                            ),
                        );
                        guard.2 = guard.2.saturating_add(est_bytes);
                        crate::node::parallel_ibd::tip_stage::mark_feeder(h);
                        inserted += 1;
                        if buffer_was_empty || h == cur_wait_tip || cur_wait_tip == 0 {
                            should_notify = true;
                        }
                    }
                    if inserted > 0 {
                        crate::node::parallel_ibd::IBD_FEEDER_BUFFER_BLOCKS
                            .store(guard.0.len(), Ordering::Relaxed);
                    }
                }
                if should_notify {
                    cfg.feeder_state.1.notify_all();
                }
            }
        })
        .expect("spawn ibd-store-ahead thread")
}

#[cfg(test)]
mod tests {
    use super::*;
    use blvm_protocol::{Block, BlockHeader};

    fn dummy_feeder_value(height: u64) -> FeederBufferValue {
        let block = Arc::new(Block {
            header: BlockHeader {
                version: 1,
                prev_block_hash: [0u8; 32],
                merkle_root: [height as u8; 32],
                timestamp: 1,
                bits: 0x0f00ffff,
                nonce: 0,
            },
            transactions: vec![].into(),
        });
        (
            block,
            Arc::new(Vec::new()),
            Vec::new(),
            Arc::new(rustc_hash::FxHashMap::default()),
            Vec::new(),
            Arc::new(blvm_consensus::types::UtxoSet::default()),
            100,
        )
    }

    #[test]
    fn feeder_buffer_routes_by_height_modulo_shards() {
        let buf = FeederBuffer::new(3);
        assert_eq!(buf.shard_idx(0), 0);
        assert_eq!(buf.shard_idx(1), 1);
        assert_eq!(buf.shard_idx(3), 0);
        assert_eq!(buf.len(), 0);
    }

    #[test]
    fn feeder_buffer_insert_remove_and_min_height() {
        let mut buf = FeederBuffer::new(2);
        buf.insert(5, dummy_feeder_value(5));
        buf.insert(2, dummy_feeder_value(2));
        assert_eq!(buf.len(), 2);
        assert_eq!(buf.min_buffered_height(), Some(2));
        assert!(buf.get(5).is_some());
        buf.remove(2);
        assert_eq!(buf.min_buffered_height(), Some(5));
        assert!(!buf.is_empty());
        buf.remove(5);
        assert!(buf.is_empty());
    }

    #[test]
    fn feeder_buffer_prune_below_drops_stale_keeps_tip_and_ahead() {
        let mut buf = FeederBuffer::new(2);
        for h in [10, 11, 12, 13] {
            buf.insert(h, dummy_feeder_value(h));
        }
        let (n, bytes) = buf.prune_below(12);
        assert_eq!(n, 2);
        assert_eq!(bytes, 200);
        assert_eq!(buf.len(), 2);
        assert_eq!(buf.min_buffered_height(), Some(12));
        assert!(buf.get(11).is_none());
        assert!(buf.get(12).is_some());
        assert!(buf.get(13).is_some());
    }

    #[test]
    fn feeder_shard_count_defaults_and_clamps() {
        unsafe {
            std::env::remove_var("BLVM_IBD_FEEDER_SHARDS");
        }
        assert_eq!(feeder_shard_count(), 1);
        unsafe {
            std::env::set_var("BLVM_IBD_FEEDER_SHARDS", "999");
        }
        assert_eq!(feeder_shard_count(), 64);
        unsafe {
            std::env::remove_var("BLVM_IBD_FEEDER_SHARDS");
        }
    }

    #[test]
    fn store_ahead_feeder_populates_feeder_state_and_exits_cleanly() {
        let dir = tempfile::TempDir::new().unwrap();
        let db = crate::storage::database::create_database(
            dir.path(),
            crate::storage::database::default_backend(),
            None,
        )
        .unwrap();
        let blockstore = Arc::new(crate::storage::blockstore::BlockStore::new(Arc::from(db)).unwrap());
        let mk = |ts| Block {
            header: BlockHeader {
                version: 4,
                timestamp: ts,
                ..Default::default()
            },
            transactions: vec![blvm_protocol::Transaction {
                version: 1,
                inputs: blvm_protocol::tx_inputs![],
                outputs: blvm_protocol::tx_outputs![blvm_protocol::TransactionOutput {
                    value: 50_0000_0000,
                    script_pubkey: vec![0x51],
                }],
                lock_time: 0,
            }]
            .into(),
        };
        for h in 10u64..=14 {
            let b = mk(1_700_000_000 + h);
            let hash = blockstore.get_block_hash(&b);
            blockstore.store_height(h, &hash).unwrap();
            blockstore.store_block_with_witness(&b, &[], h).unwrap();
        }
        let feeder_state = new_feeder_state();
        let val_h = Arc::new(std::sync::atomic::AtomicU64::new(9));
        let end_h = Arc::new(std::sync::atomic::AtomicU64::new(20));
        let shutdown = Arc::new(AtomicBool::new(false));
        let handle = run_store_ahead_feeder_thread(StoreAheadFeederConfig {
            blockstore: Arc::clone(&blockstore),
            protocol_version: blvm_protocol::ProtocolVersion::BitcoinV1,
            confirmed_body_height_at_start: 0,
            validation_height: Arc::clone(&val_h),
            effective_end_live: Arc::clone(&end_h),
            feeder_state: Arc::clone(&feeder_state),
            feeder_buffer_limit: 64,
            feeder_buffer_bytes_limit: 64 * 1024 * 1024,
            shutdown: Arc::clone(&shutdown),
        });
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        loop {
            let len = feeder_state.0.lock().0.len();
            if len >= 5 || std::time::Instant::now() >= deadline {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        {
            let guard = feeder_state.0.lock();
            for h in 10u64..=14 {
                assert!(guard.0.get(h).is_some(), "expected height {h} loaded by store-ahead");
            }
            assert!(guard.2 > 0, "estimated bytes must be tracked");
        }
        shutdown.store(true, Ordering::Release);
        feeder_state.1.notify_all();
        handle.join().expect("store-ahead thread exited cleanly");
    }
}
