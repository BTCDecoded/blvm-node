//! R-326: a body that arrives after its GetData receiver was dropped is
//! admitted into reorder when the hash is in the header index and the
//! height is still inside `[next_needed, next_needed + max_ahead]`.
//!
//! Default **on**. `BLVM_IBD_LATE_BODY_ADMIT=0|false|off|no` restores discard.
//! Network → IBD: unknown hashes are never admitted. The engine still
//! validates block content.

use super::insert_reorder_gap_aware;
use super::types::{SharedBlock, estimate_flat_block_bytes, shared_block_from_owned};
use super::wire_hash_gate;
use blvm_protocol::segwit::Witness;
use blvm_protocol::{Block, Hash};
use std::collections::VecDeque;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use tracing::info;

struct QueuedLateBody {
    height: u64,
    block: SharedBlock,
    est_bytes: u64,
}

static QUEUE: Mutex<VecDeque<QueuedLateBody>> = Mutex::new(VecDeque::new());
static QUEUED_COUNT: AtomicUsize = AtomicUsize::new(0);
static QUEUED_BYTES: AtomicU64 = AtomicU64::new(0);
static MAX_AHEAD: OnceLock<Arc<AtomicU64>> = OnceLock::new();

/// Wave 18: RAM-tiered `(max_blocks, max_bytes)` for `late_body::QUEUE`.
///
/// Previously hardcoded `QUEUE_CAP = 8192` with no byte cap and no pressure gate — up to
/// ~24–32 GiB of deserialized `Arc<Block>`s even on a 4–8 GiB weak-hardware host.
pub(crate) fn late_body_caps_for_ram(total_mb: u64) -> (usize, u64) {
    let (blocks, mb): (usize, u64) = if total_mb == 0 {
        (256, 128)
    } else if total_mb <= 4_608 {
        (64, 32)
    } else if total_mb <= 9_216 {
        (128, 64)
    } else if total_mb <= super::memory::MemoryGuard::EXTENDED_SIXTEEN_CLASS_MB {
        (256, 128)
    } else if total_mb <= 32 * 1024 {
        (512, 256)
    } else {
        (1_024, 512)
    };
    (blocks, mb * 1024 * 1024)
}

#[inline]
pub(crate) fn queued_count() -> usize {
    QUEUED_COUNT.load(Ordering::Relaxed)
}

#[inline]
pub(crate) fn queued_bytes() -> u64 {
    QUEUED_BYTES.load(Ordering::Relaxed)
}

pub(crate) fn bind_max_ahead(ahead: Arc<AtomicU64>) {
    let _ = MAX_AHEAD.set(ahead);
}

fn max_ahead() -> u64 {
    if let Some(a) = MAX_AHEAD.get() {
        let v = a.load(Ordering::Relaxed);
        if v > 0 {
            return v;
        }
    }
    super::wan_bulk_tip_gap_ahead_cap()
}

/// Late-body admission is always on.
pub(crate) fn enabled() -> bool {
    #[cfg(not(test))]
    {
        static LOGGED: std::sync::Once = std::sync::Once::new();
        LOGGED.call_once(|| {
            info!("[IBD_LATE_BODY_ADMIT] enabled=true");
        });
    }
    true
}

fn log_admit(h: u64, peer: SocketAddr, next_needed: u64) {
    static LAST_MS: AtomicU64 = AtomicU64::new(0);
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    let prev = LAST_MS.load(Ordering::Relaxed);
    if now.saturating_sub(prev) < 2000 {
        return;
    }
    if LAST_MS
        .compare_exchange(prev, now, Ordering::Relaxed, Ordering::Relaxed)
        .is_err()
    {
        return;
    }
    info!("[IBD_LATE_BODY_ADMIT] h={h} peer={peer} next_needed={next_needed} (late arrival used)");
}

/// Fast check used by the P2P wire layer to decide whether an unsolicited `"block"` frame
/// belongs to the active IBD window and should be parsed zero-copy into `Arc<FlatBlock>`.
pub(crate) fn wants_hash(block_hash: Hash) -> bool {
    if !enabled() {
        return false;
    }
    let Some(h) = wire_hash_gate::lookup_want(block_hash) else {
        return false;
    };
    let Some(next_needed) = wire_hash_gate::current_next_needed() else {
        return false;
    };
    h >= next_needed && h <= next_needed.saturating_add(max_ahead())
}

/// Admit a late zero-copy `FlatBlock`. `true` means it is queued for the same
/// `insert_reorder_gap_aware` path a normal receive uses.
pub(crate) fn try_admit(peer_addr: SocketAddr, block_hash: Hash, block: SharedBlock) -> bool {
    if !enabled() {
        return false;
    }
    let Some(h) = wire_hash_gate::lookup_want(block_hash) else {
        return false;
    };
    let Some(next_needed) = wire_hash_gate::current_next_needed() else {
        return false;
    };
    if h < next_needed {
        return false;
    }
    if h > next_needed.saturating_add(max_ahead()) {
        return false;
    }
    // Wave 18: always allow exact tip `h == next_needed` so late tip-gap arrivals can unblock
    // validation; reject non-tip late admits under Critical/Emergency or over RAM-tier caps.
    let is_exact_tip = h == next_needed;
    if !is_exact_tip && super::memory::ibd_pressure_is_critical_or_worse() {
        return false;
    }
    let (max_blocks, max_bytes) = late_body_caps_for_ram(super::memory::ibd_host_total_ram_mb());
    let est_bytes = (estimate_flat_block_bytes(block.as_ref()) as u64).max(4 * 1024);
    let mut q = QUEUE.lock().unwrap_or_else(|e| e.into_inner());
    if !is_exact_tip
        && (q.len() >= max_blocks
            || (!q.is_empty()
                && QUEUED_BYTES
                    .load(Ordering::Relaxed)
                    .saturating_add(est_bytes)
                    > max_bytes))
    {
        return false;
    }
    q.push_back(QueuedLateBody {
        height: h,
        block,
        est_bytes,
    });
    QUEUED_COUNT.store(q.len(), Ordering::Relaxed);
    QUEUED_BYTES.fetch_add(est_bytes, Ordering::Relaxed);
    drop(q);
    log_admit(h, peer_addr, next_needed);
    true
}

/// Legacy owned-block adapter used only by non-IBD `complete_block_request_with_wire` callers.
pub(crate) fn try_admit_owned(
    peer_addr: SocketAddr,
    block_hash: Hash,
    block: Block,
    witnesses: Vec<Vec<Witness>>,
    wire_payload: Option<Vec<u8>>,
) -> bool {
    if !wants_hash(block_hash) {
        return false;
    }
    let flat = match wire_payload
        .and_then(|bytes| blvm_primitives::FlatBlock::parse(Arc::from(bytes)).ok())
        .map(Arc::new)
    {
        Some(f) => f,
        None => match shared_block_from_owned(&block, &witnesses) {
            Ok(f) => f,
            Err(_) => return false,
        },
    };
    try_admit(peer_addr, block_hash, flat)
}

/// Coordinator drain. Present/evict accounting stays in `insert_reorder_gap_aware`.
pub(crate) fn drain_late_admits(
    reorder_buffer: &mut std::collections::BTreeMap<u64, SharedBlock>,
    next_needed: u64,
    buffer_limit: usize,
    window: u64,
    bridge_pending_max: usize,
) {
    let batch: Vec<QueuedLateBody> = {
        let mut q = QUEUE.lock().unwrap_or_else(|e| e.into_inner());
        let drained: Vec<QueuedLateBody> = q.drain(..).collect();
        QUEUED_COUNT.store(0, Ordering::Relaxed);
        QUEUED_BYTES.store(0, Ordering::Relaxed);
        drained
    };
    for item in batch {
        let _ = insert_reorder_gap_aware(
            reorder_buffer,
            item.height,
            item.block,
            next_needed,
            buffer_limit,
            window,
            bridge_pending_max,
        );
    }
}

#[cfg(test)]
pub(crate) fn clear_queue_for_test() {
    QUEUE.lock().unwrap_or_else(|e| e.into_inner()).clear();
    QUEUED_COUNT.store(0, Ordering::Relaxed);
    QUEUED_BYTES.store(0, Ordering::Relaxed);
}

#[cfg(test)]
pub(crate) fn set_max_ahead_for_test(n: u64) {
    if let Some(a) = MAX_AHEAD.get() {
        a.store(n, Ordering::Relaxed);
    } else {
        let _ = MAX_AHEAD.set(Arc::new(AtomicU64::new(n)));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use blvm_protocol::{BlockHeader, Transaction, TransactionOutput};
    use std::collections::BTreeMap;
    use std::sync::Mutex as StdMutex;

    static TEST_LOCK: StdMutex<()> = StdMutex::new(());

    fn dummy_block() -> SharedBlock {
        let blk = Block {
            header: BlockHeader {
                version: 1,
                timestamp: 1,
                ..Default::default()
            },
            transactions: vec![Transaction {
                version: 1,
                inputs: blvm_protocol::tx_inputs![],
                outputs: blvm_protocol::tx_outputs![TransactionOutput {
                    value: 50,
                    script_pubkey: vec![0x51],
                }],
                lock_time: 0,
            }]
            .into(),
        };
        crate::node::parallel_ibd::types::test_shared_block(blk.header.clone())
    }

    fn peer() -> SocketAddr {
        "127.0.0.1:8333".parse().unwrap()
    }

    fn arm(hash: Hash, height: u64, synced_tip: u64, ahead: u64) {
        clear_queue_for_test();
        wire_hash_gate::note_want(hash, height);
        wire_hash_gate::test_set_synced_tip(synced_tip);
        set_max_ahead_for_test(ahead);
    }

    #[test]
    fn r326_needed_height_in_window_is_admitted() {
        let _g = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let hash = [0xA1u8; 32];
        arm(hash, 110, 99, 64);
        assert!(try_admit(peer(), hash, dummy_block()));
        let mut reorder = BTreeMap::new();
        drain_late_admits(&mut reorder, 100, 4096, 64, 0);
        assert!(reorder.contains_key(&110), "reorder has h");
        wire_hash_gate::forget_want(hash);
        clear_queue_for_test();
    }

    #[test]
    fn r326_below_next_needed_is_false() {
        let _g = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let hash = [0xA2u8; 32];
        arm(hash, 50, 99, 64);
        assert!(!try_admit(peer(), hash, dummy_block()));
        wire_hash_gate::forget_want(hash);
    }

    #[test]
    fn r326_unknown_hash_is_false() {
        let _g = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        clear_queue_for_test();
        wire_hash_gate::test_set_synced_tip(99);
        set_max_ahead_for_test(64);
        let hash = [0xA3u8; 32];
        wire_hash_gate::forget_want(hash);
        assert!(!try_admit(peer(), hash, dummy_block()));
    }

    #[test]
    fn wave18_late_body_pressure_and_ram_caps_keep_exact_tip() {
        let _g = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        assert_eq!(late_body_caps_for_ram(4 * 1024), (64, 32 * 1024 * 1024));
        assert_eq!(late_body_caps_for_ram(8 * 1024), (128, 64 * 1024 * 1024));
        assert_eq!(late_body_caps_for_ram(16 * 1024), (256, 128 * 1024 * 1024));
        assert_eq!(
            late_body_caps_for_ram(96 * 1024),
            (1_024, 512 * 1024 * 1024)
        );

        // Under Critical pressure: ahead late body is rejected, exact tip h == next_needed is admitted.
        let h_ahead = [0xB1u8; 32];
        let h_tip = [0xB2u8; 32];
        arm(h_ahead, 110, 99, 64);
        wire_hash_gate::note_want(h_tip, 100);
        super::super::memory::publish_ibd_pressure(super::super::memory::PressureLevel::Critical);
        assert!(
            !try_admit(peer(), h_ahead, dummy_block()),
            "ahead late body must be rejected under Critical pressure"
        );
        assert!(
            try_admit(peer(), h_tip, dummy_block()),
            "exact tip h == next_needed must still be admitted under Critical pressure"
        );
        assert_eq!(queued_count(), 1);
        assert!(queued_bytes() >= 4 * 1024);

        super::super::memory::publish_ibd_pressure(super::super::memory::PressureLevel::None);
        clear_queue_for_test();
        assert_eq!(queued_count(), 0);
        assert_eq!(queued_bytes(), 0);
        wire_hash_gate::forget_want(h_ahead);
        wire_hash_gate::forget_want(h_tip);
    }
}
