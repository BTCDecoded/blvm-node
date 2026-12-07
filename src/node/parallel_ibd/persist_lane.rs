//! R-348: batched, off-worker GAP_PERSIST.
//!
//! R-347 put a gauge on the inline persist (`[IBD_PARSE_LANE] persist_ms`) and it read
//! **1.07 / 1.26** of wall from 300k: every download worker was doing bincode + one LMDB
//! write txn per body under the env-wide writer lock, on a tokio runtime thread, 60 workers
//! deep. Block wire sat on ~65 MB/s in R-346 and R-347 regardless of busy (42 → 64).
//!
//! The lane moves the write to one std thread that drains a channel and stores up to
//! `BLVM_IBD_PERSIST_BATCH` bodies (default 32) or `BLVM_IBD_PERSIST_BATCH_MB` (default 16)
//! per LMDB txn. Workers only clone two `Arc`s and the wire payload handle. Disk is a
//! fallback for the coordinator (local inject / hole), so the few ms of lag are covered by
//! the in-memory `block_rx` path; `[IBD_FEEDER_MISS] store_absent` may tick up slightly.
//!
//! Off switch: `BLVM_IBD_PERSIST_LANE=0` → inline (R-347 behaviour).

use super::latch_env;
use super::local_block::{GapPersistGate, gap_persist_gate, gap_persist_write_one};
use super::types::{SharedBlock, SharedWitnesses};
use crate::storage::blockstore::BlockStore;
use blvm_protocol::{Hash, ProtocolVersion};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, SyncSender, TrySendError};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};
use tracing::{info, warn};

pub(crate) struct PersistJob {
    pub height: u64,
    pub hash: Hash,
    pub block: SharedBlock,
    pub witnesses: SharedWitnesses,
    pub wire: Option<Arc<Vec<u8>>>,
    /// Wire size (batch byte cap accounting; the payload itself is only carried when
    /// `BLVM_IBD_WIRE_BYTES_STORE=1`).
    pub bytes: u64,
}

struct Lane {
    tx: SyncSender<PersistJob>,
    max_jobs: usize,
    max_bytes: u64,
}

/// Wave 18: result of submitting a block body to the batched off-worker persist lane.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PersistSubmitOutcome {
    /// Accepted into `ibd-persist-lane` (under both job-count and heap-byte budgets).
    Queued,
    /// Best-effort gap-persist skipped because `ibd-persist-lane` hit its RAM byte/job cap
    /// or host memory pressure is `Critical`/`Emergency`. Callers must **not** fall back to
    /// inline LMDB writes (which stall Tokio workers on the checkpoint writer lock) and must
    /// **not** assume the body is on disk for deep-stage RAM drops.
    SkippedBackpressure,
    /// Lane is disabled (`BLVM_IBD_PERSIST_LANE=0`) or not started — caller may persist inline.
    FallbackInline,
}

static LANE: OnceLock<Option<Lane>> = OnceLock::new();
static QUEUED: AtomicUsize = AtomicUsize::new(0);
static QUEUED_BYTES: AtomicU64 = AtomicU64::new(0);
static STAT_BATCHES: AtomicU64 = AtomicU64::new(0);
static STAT_BLOCKS: AtomicU64 = AtomicU64::new(0);
static STAT_MS: AtomicU64 = AtomicU64::new(0);
static STAT_MAX_MS: AtomicU64 = AtomicU64::new(0);
static STAT_MAX_DEPTH: AtomicUsize = AtomicUsize::new(0);
static STAT_FALLBACK: AtomicU64 = AtomicU64::new(0);
static STAT_BACKPRESSURE_SKIP: AtomicU64 = AtomicU64::new(0);

/// Wave 18: RAM-tiered `(max_jobs, max_bytes)` for `ibd-persist-lane`.
///
/// Previously defaulted to `4,096` jobs with zero byte cap — during checkpoint LMDB write
/// locks (`h=864k/899k/953k`), `4,000+` full Ordinals blocks (~`16 GiB` heap) piled up in
/// this single channel while `ibd_engine` trimmed down to `< 1 GiB`.
pub(crate) fn persist_lane_limits_for_ram(total_mb: u64) -> (usize, u64) {
    let (default_jobs, default_mb): (usize, u64) = if total_mb == 0 {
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
    let jobs = std::env::var("BLVM_IBD_PERSIST_QUEUE")
        .ok()
        .and_then(|s| s.trim().parse::<usize>().ok())
        .unwrap_or(default_jobs)
        .clamp(32, 65_536);
    let max_mb = std::env::var("BLVM_IBD_PERSIST_MAX_MB")
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok())
        .unwrap_or(default_mb)
        .clamp(16, 4_096);
    (jobs, max_mb * 1024 * 1024)
}

/// Conservative heap bytes held by one queued `PersistJob` (`Arc<Block>` + `Arc<Witnesses>` ≈ 2×
/// wire bytes, plus optional cloned `wire` payload).
#[inline]
pub(crate) fn estimate_job_heap_bytes(bytes: u64, wire_len: usize) -> u64 {
    bytes
        .saturating_mul(2)
        .max(64 * 1024)
        .saturating_add(wire_len as u64)
}

pub(crate) fn enabled() -> bool {
    latch_env!(bool, {
        !matches!(
            std::env::var("BLVM_IBD_PERSIST_LANE").as_deref(),
            Ok("0") | Ok("false") | Ok("FALSE") | Ok("no") | Ok("NO")
        )
    })
}

fn batch_blocks() -> usize {
    std::env::var("BLVM_IBD_PERSIST_BATCH")
        .ok()
        .and_then(|s| s.trim().parse::<usize>().ok())
        .unwrap_or(32)
        .clamp(1, 512)
}

fn batch_bytes() -> usize {
    std::env::var("BLVM_IBD_PERSIST_BATCH_MB")
        .ok()
        .and_then(|s| s.trim().parse::<usize>().ok())
        .unwrap_or(16)
        .clamp(1, 512)
        * 1_000_000
}

/// Channel capacity (jobs), derived from host RAM tier (`persist_lane_limits_for_ram`).
fn queue_cap() -> usize {
    persist_lane_limits_for_ram(super::memory::ibd_host_total_ram_mb()).0
}

/// Coalescing window (ms) to batch staggered WAN block arrivals into one LMDB write txn
/// (`BLVM_IBD_PERSIST_COALESCE_MS`, default 25 ms; 0 = drain immediately with `try_recv` only).
fn coalesce_ms() -> u64 {
    std::env::var("BLVM_IBD_PERSIST_COALESCE_MS")
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok())
        .unwrap_or(25)
        .min(200)
}

/// Idempotent. Starts the writer thread on first call when the lane is enabled.
pub(crate) fn start(
    blockstore: Arc<BlockStore>,
    validation_height: Option<Arc<AtomicU64>>,
    protocol_version: ProtocolVersion,
) {
    LANE.get_or_init(|| {
        if !enabled() {
            info!("[IBD_PERSIST_LANE] off (BLVM_IBD_PERSIST_LANE=0) — inline persist");
            return None;
        }
        let (max_jobs, max_bytes) =
            persist_lane_limits_for_ram(super::memory::ibd_host_total_ram_mb());
        let (tx, rx) = std::sync::mpsc::sync_channel::<PersistJob>(max_jobs);
        let bb = batch_blocks();
        let bbytes = batch_bytes();
        let c_ms = coalesce_ms();
        match std::thread::Builder::new()
            .name("ibd-persist-lane".into())
            .spawn(move || {
                run(
                    rx,
                    blockstore,
                    validation_height,
                    protocol_version,
                    bb,
                    bbytes,
                    Duration::from_millis(c_ms),
                )
            }) {
            Ok(_) => {
                info!(
                    "[IBD_PERSIST_LANE] on batch={} batch_mb={} coalesce_ms={} queue={} max_mb={}",
                    bb,
                    bbytes / 1_000_000,
                    c_ms,
                    max_jobs,
                    max_bytes / (1024 * 1024)
                );
                Some(Lane {
                    tx,
                    max_jobs,
                    max_bytes,
                })
            }
            Err(e) => {
                warn!("[IBD_PERSIST_LANE] thread spawn failed ({e}) — inline persist");
                None
            }
        }
    });
}

/// Wave 18: true when `ibd-persist-lane` is >= 75% of its RAM byte or job budget (e.g. blocked on
/// a checkpoint LMDB write lock). Used by `ChunkAssigner` to pause far-ahead deep-stage expansion
/// and by `download_parts::admit` to avoid inline LMDB stalls during trim.
pub(crate) fn is_backpressured() -> bool {
    let Some(Some(lane)) = LANE.get() else {
        return false;
    };
    let q_bytes = QUEUED_BYTES.load(Ordering::Relaxed);
    let q_jobs = QUEUED.load(Ordering::Relaxed);
    q_bytes >= lane.max_bytes.saturating_mul(3) / 4
        || q_jobs >= lane.max_jobs.saturating_mul(3) / 4
}

/// Current queued job count (for `[MEM_REPORT]` attribution).
#[inline]
pub(crate) fn queued_count() -> usize {
    QUEUED.load(Ordering::Relaxed)
}

/// Current estimated heap bytes held in `ibd-persist-lane` (for `[MEM_REPORT]` attribution).
#[inline]
pub(crate) fn queued_bytes() -> u64 {
    QUEUED_BYTES.load(Ordering::Relaxed)
}

/// Hand a body to the lane.
///
/// Wave 18: under `Critical`/`Emergency` pressure or when the lane's heap-byte/job cap is reached
/// (such as during a checkpoint LMDB write lock), returns [`PersistSubmitOutcome::SkippedBackpressure`]
/// so download workers neither pile up GiBs of `Arc<Block>`s nor block inline on LMDB.
pub(crate) fn submit(job: PersistJob) -> PersistSubmitOutcome {
    let Some(Some(lane)) = LANE.get() else {
        return PersistSubmitOutcome::FallbackInline;
    };
    if super::memory::ibd_pressure_is_critical_or_worse() {
        STAT_BACKPRESSURE_SKIP.fetch_add(1, Ordering::Relaxed);
        return PersistSubmitOutcome::SkippedBackpressure;
    }
    let job_bytes = estimate_job_heap_bytes(
        job.bytes,
        job.wire.as_ref().map(|w| w.len()).unwrap_or(0),
    );
    let cur_bytes = QUEUED_BYTES.load(Ordering::Relaxed);
    let cur_jobs = QUEUED.load(Ordering::Relaxed);
    if cur_jobs > 0 && cur_bytes.saturating_add(job_bytes) > lane.max_bytes {
        STAT_BACKPRESSURE_SKIP.fetch_add(1, Ordering::Relaxed);
        return PersistSubmitOutcome::SkippedBackpressure;
    }
    match lane.tx.try_send(job) {
        Ok(()) => {
            let d = QUEUED.fetch_add(1, Ordering::Relaxed) + 1;
            QUEUED_BYTES.fetch_add(job_bytes, Ordering::Relaxed);
            STAT_MAX_DEPTH.fetch_max(d, Ordering::Relaxed);
            PersistSubmitOutcome::Queued
        }
        Err(TrySendError::Full(_)) => {
            STAT_BACKPRESSURE_SKIP.fetch_add(1, Ordering::Relaxed);
            PersistSubmitOutcome::SkippedBackpressure
        }
        Err(TrySendError::Disconnected(_)) => {
            STAT_FALLBACK.fetch_add(1, Ordering::Relaxed);
            PersistSubmitOutcome::FallbackInline
        }
    }
}

/// Snapshot for the `[IBD_PERSIST_LANE]` gauge: (batches, blocks, ms, max_ms, max_depth, fallback, depth_now).
pub(crate) fn stats() -> (u64, u64, u64, u64, usize, u64, usize) {
    (
        STAT_BATCHES.load(Ordering::Relaxed),
        STAT_BLOCKS.load(Ordering::Relaxed),
        STAT_MS.load(Ordering::Relaxed),
        STAT_MAX_MS.load(Ordering::Relaxed),
        STAT_MAX_DEPTH.swap(0, Ordering::Relaxed),
        STAT_FALLBACK.load(Ordering::Relaxed),
        QUEUED.load(Ordering::Relaxed),
    )
}

fn collect_batch<T>(
    rx: &Receiver<T>,
    first: T,
    item_bytes: impl Fn(&T) -> usize,
    batch_blocks: usize,
    batch_bytes: usize,
    coalesce: Duration,
    out: &mut Vec<T>,
) {
    let mut bytes = item_bytes(&first);
    out.push(first);
    let deadline = if coalesce.is_zero() {
        None
    } else {
        Some(Instant::now() + coalesce)
    };
    while out.len() < batch_blocks && bytes < batch_bytes {
        match rx.try_recv() {
            Ok(j) => {
                bytes += item_bytes(&j);
                out.push(j);
                continue;
            }
            Err(std::sync::mpsc::TryRecvError::Disconnected) => break,
            Err(std::sync::mpsc::TryRecvError::Empty) => {}
        }
        let Some(dl) = deadline else {
            break;
        };
        let Some(remaining) = dl.checked_duration_since(Instant::now()) else {
            break;
        };
        if remaining.is_zero() {
            break;
        }
        match rx.recv_timeout(remaining) {
            Ok(j) => {
                bytes += item_bytes(&j);
                out.push(j);
            }
            Err(RecvTimeoutError::Timeout) | Err(RecvTimeoutError::Disconnected) => break,
        }
    }
}

fn run(
    rx: Receiver<PersistJob>,
    blockstore: Arc<BlockStore>,
    validation_height: Option<Arc<AtomicU64>>,
    protocol_version: ProtocolVersion,
    batch_blocks: usize,
    batch_bytes: usize,
    coalesce: Duration,
) {
    let mut jobs: Vec<PersistJob> = Vec::with_capacity(batch_blocks);
    loop {
        // Block for the first job, then drain queued jobs (and briefly coalesce staggered WAN
        // arrivals when below cap) so LMDB commits amortize across multiple blocks.
        let Ok(first) = rx.recv() else {
            info!("[IBD_PERSIST_LANE] channel closed — exiting");
            return;
        };
        collect_batch(
            &rx,
            first,
            |j| j.bytes as usize,
            batch_blocks,
            batch_bytes,
            coalesce,
            &mut jobs,
        );
        let batch_heap_bytes: u64 = jobs
            .iter()
            .map(|j| {
                estimate_job_heap_bytes(
                    j.bytes,
                    j.wire.as_ref().map(|w| w.len()).unwrap_or(0),
                )
            })
            .sum();
        let batch_n = jobs.len();
        let t0 = Instant::now();
        persist_batch(
            &jobs,
            &blockstore,
            validation_height.as_ref(),
            protocol_version,
        );
        let ms = t0.elapsed().as_millis() as u64;
        STAT_BATCHES.fetch_add(1, Ordering::Relaxed);
        STAT_BLOCKS.fetch_add(batch_n as u64, Ordering::Relaxed);
        STAT_MS.fetch_add(ms, Ordering::Relaxed);
        STAT_MAX_MS.fetch_max(ms, Ordering::Relaxed);
        super::ms_breakdown::note_gap_persist_batch(batch_n as u64, ms);
        jobs.clear();
        let _ = QUEUED.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |v| {
            Some(v.saturating_sub(batch_n))
        });
        let _ = QUEUED_BYTES.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |v| {
            Some(v.saturating_sub(batch_heap_bytes))
        });
    }
}

fn persist_batch(
    jobs: &[PersistJob],
    blockstore: &BlockStore,
    validation_height: Option<&Arc<AtomicU64>>,
    protocol_version: ProtocolVersion,
) {
    let mut to_write: Vec<&PersistJob> = Vec::with_capacity(jobs.len());
    let mut on_disk: Vec<(u64, blvm_protocol::Hash)> = Vec::new();
    for j in jobs {
        match gap_persist_gate(
            blockstore,
            validation_height,
            j.height,
            j.hash,
            j.block.as_ref(),
            j.witnesses.as_ref(),
            protocol_version,
        ) {
            Ok(GapPersistGate::Write) => to_write.push(j),
            Ok(GapPersistGate::OnDisk(_)) => on_disk.push((j.height, j.hash)),
            Ok(GapPersistGate::Skip) => {}
            Err(e) => warn!("[IBD_GAP_PERSIST] height {}: gate failed: {e}", j.height),
        }
    }
    if !on_disk.is_empty() {
        super::local_block::note_blocks_persisted_by_lane(on_disk);
    }
    if to_write.is_empty() {
        return;
    }
    if super::local_block::wire_bytes_store_enabled() {
        let mut wire_jobs: Vec<&PersistJob> = Vec::with_capacity(to_write.len());
        let mut bincode_jobs: Vec<&PersistJob> = Vec::new();
        for j in &to_write {
            if j.wire.as_deref().is_some_and(|w| !w.is_empty()) {
                wire_jobs.push(j);
            } else {
                bincode_jobs.push(j);
            }
        }
        if !wire_jobs.is_empty() {
            let wire_items: Vec<(&blvm_protocol::Block, u64, &[u8])> = wire_jobs
                .iter()
                .map(|j| {
                    (
                        j.block.as_ref(),
                        j.height,
                        j.wire.as_deref().map(|v| v.as_slice()).unwrap_or(&[]),
                    )
                })
                .collect();
            if let Err(e) = blockstore.store_blocks_wire_bytes_batch(&wire_items) {
                warn!(
                    "[IBD_GAP_PERSIST] wire batch of {} ({}..{}) failed: {e} — retrying one by one",
                    wire_items.len(),
                    wire_items.first().map(|i| i.1).unwrap_or(0),
                    wire_items.last().map(|i| i.1).unwrap_or(0)
                );
                for j in &wire_jobs {
                    if let Err(e) = gap_persist_write_one(
                        blockstore,
                        j.height,
                        j.hash,
                        j.block.as_ref(),
                        j.witnesses.as_ref(),
                        j.wire.as_deref().map(|v| v.as_slice()),
                    ) {
                        warn!("[IBD_GAP_PERSIST] height {}: persist failed: {e}", j.height);
                    }
                }
            } else {
                super::local_block::note_blocks_persisted_by_lane(
                    wire_jobs.iter().map(|j| (j.height, j.hash)),
                );
            }
        }
        if !bincode_jobs.is_empty() {
            let items: Vec<(
                &blvm_protocol::Block,
                &[Vec<blvm_protocol::segwit::Witness>],
                u64,
            )> = bincode_jobs
                .iter()
                .map(|j| (j.block.as_ref(), j.witnesses.as_ref().as_slice(), j.height))
                .collect();
            if let Err(e) = blockstore.store_blocks_with_witness_batch(&items) {
                warn!(
                    "[IBD_GAP_PERSIST] fallback bincode batch of {} failed: {e} — retrying one by one",
                    items.len()
                );
                for j in &bincode_jobs {
                    if let Err(e) = gap_persist_write_one(
                        blockstore,
                        j.height,
                        j.hash,
                        j.block.as_ref(),
                        j.witnesses.as_ref(),
                        None,
                    ) {
                        warn!("[IBD_GAP_PERSIST] height {}: persist failed: {e}", j.height);
                    }
                }
            } else {
                super::local_block::note_blocks_persisted_by_lane(
                    bincode_jobs.iter().map(|j| (j.height, j.hash)),
                );
            }
        }
        return;
    }
    let items: Vec<(
        &blvm_protocol::Block,
        &[Vec<blvm_protocol::segwit::Witness>],
        u64,
    )> = to_write
        .iter()
        .map(|j| (j.block.as_ref(), j.witnesses.as_ref().as_slice(), j.height))
        .collect();
    if let Err(e) = blockstore.store_blocks_with_witness_batch(&items) {
        warn!(
            "[IBD_GAP_PERSIST] batch of {} ({}..{}) failed: {e} — retrying one by one",
            items.len(),
            items.first().map(|i| i.2).unwrap_or(0),
            items.last().map(|i| i.2).unwrap_or(0)
        );
        for j in &to_write {
            if let Err(e) = gap_persist_write_one(
                blockstore,
                j.height,
                j.hash,
                j.block.as_ref(),
                j.witnesses.as_ref(),
                None,
            ) {
                warn!("[IBD_GAP_PERSIST] height {}: persist failed: {e}", j.height);
            }
        }
    } else {
        super::local_block::note_blocks_persisted_by_lane(
            to_write.iter().map(|j| (j.height, j.hash)),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn r348_batch_caps_clamp() {
        assert!((1..=512).contains(&batch_blocks()));
        assert!(batch_bytes() >= 1_000_000);
        assert!(queue_cap() >= 64);
        assert!(coalesce_ms() <= 200);
    }

    #[test]
    fn collect_batch_coalesces_staggered_arrivals_and_respects_caps() {
        let (tx, rx) = std::sync::mpsc::sync_channel::<usize>(16);
        let producer = std::thread::spawn(move || {
            for sz in [100usize, 100, 100, 100] {
                tx.send(sz).unwrap();
                std::thread::sleep(Duration::from_millis(5));
            }
        });
        let first = rx.recv().unwrap();
        let mut out = Vec::new();
        collect_batch(
            &rx,
            first,
            |&b| b,
            3,
            10_000,
            Duration::from_millis(80),
            &mut out,
        );
        assert_eq!(out.len(), 3, "should coalesce up to batch_blocks=3");
        let last = rx.recv().unwrap();
        out.clear();
        collect_batch(&rx, last, |&b| b, 3, 10_000, Duration::ZERO, &mut out);
        assert_eq!(out.len(), 1);
        producer.join().unwrap();
    }

    #[test]
    fn wave18_persist_lane_limits_scale_across_ram_tiers() {
        let (j4, b4) = persist_lane_limits_for_ram(4 * 1024);
        let (j8, b8) = persist_lane_limits_for_ram(8 * 1024);
        let (j16, b16) = persist_lane_limits_for_ram(16 * 1024);
        let (j32, b32) = persist_lane_limits_for_ram(32 * 1024);
        let (j96, b96) = persist_lane_limits_for_ram(96 * 1024);

        assert_eq!((j4, b4), (64, 32 * 1024 * 1024));
        assert_eq!((j8, b8), (128, 64 * 1024 * 1024));
        assert_eq!((j16, b16), (256, 128 * 1024 * 1024));
        assert_eq!((j32, b32), (512, 256 * 1024 * 1024));
        assert_eq!((j96, b96), (1_024, 512 * 1024 * 1024));

        // 3 MiB wire block + 3 MiB wire clone => ~9 MiB heap estimate (bounded by 32 MiB on 4 GiB).
        assert_eq!(
            estimate_job_heap_bytes(3 * 1024 * 1024, 3 * 1024 * 1024),
            9 * 1024 * 1024
        );
        assert_eq!(estimate_job_heap_bytes(500, 0), 64 * 1024);
    }
}
