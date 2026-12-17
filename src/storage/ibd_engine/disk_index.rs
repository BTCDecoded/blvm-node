//! `DiskIndex`: ordered collection of `DiskSegment`s for the age-overflow layer.
//!
//! Segments are accumulated as the deepest memory age overflows during IBD.
//! They are queried newest-to-oldest after all memory ages come up empty.
//!
//! ## Memory usage
//! Each segment stores only a bloom filter (~12 bits/entry) and directory in RAM;
//! the sorted entries live on disk. For a segment of 10M entries:
//!   - bloom: 10M × 1.5 bytes ≈ 15 MB
//!   - directory: negligible
//!
//! With ~10 segments over a full IBD: ~150 MB overhead — bounded and predictable.
//!
//! ## Correctness
//! `OUTPUT_ID_DELETED` (set by memory-age `lookup_key` when a Delete is found) prevents
//! disk lookup from returning a stale Add for a UTXO that was spent in memory.

use super::disk_segment::DiskSegment;
use super::memory_run::MemoryRun;
use super::types::{OutputId, OutputKV};
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, AtomicUsize, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

/// Default merge fan-in: compact when this many segments have accumulated.
///
/// With fan-in = 8, the index holds at most ~8 segments in steady state:
/// after the 8th push, the 8 oldest are merged (with GC) and written as one or
/// more chunks of `COMPACT_MAX_ENTRIES` (default 20M — dest-bc mega-seg cap).
/// Each subsequent push brings it to 2, 3, … up to 8, then compacts again.
///
/// R-268 358k: export GC'd then two spills left **5** overlapping segs. Background
/// compact required `len >= fan_in` so 5 sat; dest-bc checkpoint compact had
/// already collapsed to 1–2 (`cands ≈ 130 × segs`). After `GC'd>0`, compact the
/// mid-band `[stall_split_min, fan_in)` too. HP-M4: 1–3 segs still do not fold.
///
/// Memory bound: 8 bloom filters in RAM at ~8 MB each ≈ 64 MB max disk-tier overhead.
/// Lookup bound: O(8) pread64 calls per block instead of O(all-time evictions).
///
/// Override with `BLVM_IBD_DISK_FAN_IN` (clamped 2..=32) for tip A/B — mega ~100M
/// segments often stall at 5 segs and never hit the default threshold.
const K_DISK_FAN_IN: usize = 8;

/// Minimum seconds between background compactions when segment count is below `2 × fan_in`.
/// Reduced from 45s → 15s so late-height eviction bursts compact promptly instead of piling
/// up to ~15 segments; photocopy-skip already prevents count-neutral rewrites.
const COMPACT_MIN_INTERVAL_SECS: u64 = 15;

fn disk_fan_in_from_env() -> usize {
    #[cfg(not(test))]
    {
        static CACHED: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
        *CACHED.get_or_init(|| {
            std::env::var("BLVM_IBD_DISK_FAN_IN")
                .ok()
                .and_then(|s| s.parse::<usize>().ok())
                .map(|n| n.clamp(2, 32))
                .unwrap_or(K_DISK_FAN_IN)
        })
    }
    #[cfg(test)]
    {
        std::env::var("BLVM_IBD_DISK_FAN_IN")
            .ok()
            .and_then(|s| s.parse::<usize>().ok())
            .map(|n| n.clamp(2, 32))
            .unwrap_or(K_DISK_FAN_IN)
    }
}

/// Parse `BLVM_IBD_ASYNC_DISK_SPILL` with an explicit default.
///
/// Production builds default to `true` (P2: async spill on dedicated `ibd-disk-spill`
/// threads); set `0`/`false`/`no`/`off` to opt out.
pub(crate) fn parse_async_disk_spill_env(val: Option<&str>, default: bool) -> bool {
    match val.map(str::trim) {
        Some("1") | Some("true") | Some("yes") | Some("on") => true,
        Some("0") | Some("false") | Some("no") | Some("off") => false,
        _ => default,
    }
}

/// P2 (HP-M3): write DiskIndex spills on dedicated background `ibd-disk-spill` threads
/// so age-tier `is_merging` clears after merge instead of merge+write (~14s+12s).
/// Pending `MemoryRun`s stay queryable until the segment is registered.
/// Production default: **on** (opt-out via `BLVM_IBD_ASYNC_DISK_SPILL=0`).
/// Unit tests default off unless `BLVM_IBD_ASYNC_DISK_SPILL=1` is set so deterministic
/// segment-count assertions remain synchronous.
fn async_disk_spill_from_env() -> bool {
    #[cfg(not(test))]
    {
        static CACHED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *CACHED.get_or_init(|| {
            parse_async_disk_spill_env(
                std::env::var("BLVM_IBD_ASYNC_DISK_SPILL").ok().as_deref(),
                true,
            )
        })
    }
    #[cfg(test)]
    {
        parse_async_disk_spill_env(
            std::env::var("BLVM_IBD_ASYNC_DISK_SPILL").ok().as_deref(),
            false,
        )
    }
}

/// Dedicated `ibd-disk-spill` writer thread count (`BLVM_IBD_SPILL_WRITER_THREADS`,
/// default 2 on `>= 4` CPUs, else 1; clamped `1..=4`).
pub(crate) fn spill_writer_threads_for_cpus(cpus: usize, env_override: Option<&str>) -> usize {
    let default_n = if cpus >= 4 { 2 } else { 1 };
    env_override
        .and_then(|s| s.trim().parse::<usize>().ok())
        .unwrap_or(default_n)
        .clamp(1, 4)
}

/// Spill writer threads derived from host CPUs.
fn spill_writer_threads_from_env() -> usize {
    let cpus = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4);
    spill_writer_threads_for_cpus(cpus, None)
}

/// Spill-time entry split experiment retired (default 0 = one segment per merged run).
#[inline]
fn spill_max_entries_from_env() -> usize {
    0
}

/// dest-bc 650k: fan-in of 8 packed ~300M-entry megas (251 KiB directory buckets,
/// 3570 ms / 1.6 GiB HOTPATH). dest-ba same height kept ~15 KiB buckets across 5–8
/// smaller segs (33 ms / 31 MiB). HP-M4 `SPILL_MAX_ENTRIES` REVERT was spill-time
/// split (more cold segs at 300–400k tip). This cap is **compact-output only**.
/// `0` = unlimited (legacy one mega). Default 20M ≈ dest-ba / HotPin-min shape.
pub(crate) const COMPACT_MAX_ENTRIES_DEFAULT: usize = 20_000_000;

pub(crate) fn compact_max_entries_from_env() -> usize {
    #[cfg(not(test))]
    {
        static CACHED: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
        *CACHED.get_or_init(|| {
            std::env::var("BLVM_IBD_COMPACT_MAX_ENTRIES")
                .ok()
                .and_then(|s| {
                    let t = s.trim();
                    if t.is_empty() { None } else { t.parse().ok() }
                })
                .unwrap_or(COMPACT_MAX_ENTRIES_DEFAULT)
        })
    }
    #[cfg(test)]
    {
        std::env::var("BLVM_IBD_COMPACT_MAX_ENTRIES")
            .ok()
            .and_then(|s| {
                let t = s.trim();
                if t.is_empty() { None } else { t.parse().ok() }
            })
            .unwrap_or(COMPACT_MAX_ENTRIES_DEFAULT)
    }
}

/// Which cold segs a background/export compact pass merges.
enum CompactScope {
    /// Oldest `fan_in` cold segs (steady-state 20M chunks).
    FanIn,
    /// Youngest `fan_in` cold segs. Oldest window stayed a photocopy (R-366).
    FanInYoung,
    /// Oldest contiguous run of `fan_in` hot-pinned segments: compacts accumulated
    /// view-RAM hot spills so spent pairs GC promptly and segment fan-out stays bounded
    /// without ever unpinning or crossing cold segments.
    OldestHotRun,
    /// Every cold seg (checkpoint last pass / 1→1 tee). Writes output.
    AllCold,
    /// Every seg (hot-pinned + cold) during checkpoint export: merges, GCs spent pairs,
    /// tees live Adds, writes compacted 20M chunks, and re-caches up to view RAM budget.
    AllSegments,
    /// dest-bc 144G: k-way GC merge for the piggyback sink, **no** combined write.
    /// AllCold of leftover 20M chunks after mega drain is still ENOSPC (67G extra).
    TeeScan,
    /// dest-bc megas: oldest oversized + last oversized (eat 300M files; do not
    /// pair a mega with a trailing 20M spill — dest-bc Deletes live in later
    /// megas). If only one mega exists, pair oldest + that mega (or mega + newest
    /// when the mega is already cold[0]) so old Adds still GC (dest-bc 144G).
    OldestAndNewest,
}

/// Inputs for `[IBD_FANIN_PHOTOCOPY_SKIP]` — count-neutral FanIn that cannot GC.
struct FaninPhotocopySkip {
    n_in: usize,
    entries: usize,
    cap: usize,
    out_chunks: usize,
    fence: i32,
    last_fence: i32,
    min_h: i32,
}

/// Peak extra disk for an AllCold write: dest-ba-like leftover (≤`fan_in` × 20M).
fn checkpoint_allcold_write_ok(
    cold_len: usize,
    cold_entries: usize,
    fan: usize,
    max: usize,
) -> bool {
    if cold_len <= fan {
        return true;
    }
    if max == 0 {
        return cold_len <= fan;
    }
    cold_entries <= max.saturating_mul(fan.max(1))
}

/// Indices into a cold-seg entry-count list for [`CompactScope::OldestAndNewest`].
fn stall_pair_indices(entry_counts: &[usize], max: usize) -> Option<(usize, usize)> {
    let n = entry_counts.len();
    if n < 2 {
        return None;
    }
    let Some(oi) = entry_counts.iter().position(|&c| max > 0 && c > max) else {
        return Some((0, n - 1));
    };
    let last_over = entry_counts
        .iter()
        .rposition(|&c| max > 0 && c > max)
        .expect("oi exists");
    if oi == last_over {
        if oi == 0 {
            Some((0, n - 1))
        } else {
            Some((0, oi))
        }
    } else {
        Some((oi, last_over))
    }
}

fn height_range_of_entries(entries: &[OutputKV]) -> Option<(i32, i32)> {
    let mut min_h = i32::MAX;
    let mut max_h = i32::MIN;
    for e in entries {
        let h = e.height();
        min_h = min_h.min(h);
        max_h = max_h.max(h);
    }
    if min_h == i32::MAX {
        None
    } else {
        Some((min_h, max_h))
    }
}

static LAST_COMPACT_FINISH: AtomicU64 = AtomicU64::new(0);

#[cfg(test)]
static TEST_MAX_COMPACT_WRITE_INPUT: AtomicUsize = AtomicUsize::new(0);
#[cfg(test)]
static TEST_COMPACT_WRITE_CALLS: AtomicUsize = AtomicUsize::new(0);

fn note_compact_write_input(n: usize) {
    let _ = n;
    #[cfg(test)]
    {
        TEST_MAX_COMPACT_WRITE_INPUT.fetch_max(n, Ordering::Relaxed);
        TEST_COMPACT_WRITE_CALLS.fetch_add(1, Ordering::Relaxed);
    }
}

struct SpillWriteJob {
    seq: u64,
    disk: Arc<DiskIndex>,
    run: Arc<MemoryRun>,
}

struct CompletedSpill {
    run: Arc<MemoryRun>,
    seg: Option<Arc<DiskSegment>>,
    pin: bool,
    hot_pin: bool,
}

/// Strict-sequence reorder buffer for concurrent `ibd-disk-spill` writes.
///
/// Multiple writer threads run `DiskSegment::write_from_slice` in parallel, while
/// registration into `DiskIndex::segments` (and removal from `pending_spills`)
/// commits in exact enqueue `seq` order so newer deletes can never jump ahead of
/// older pending adds.
struct SpillOrderState {
    next_seq: u64,
    next_publish_seq: u64,
    completed: std::collections::BTreeMap<u64, CompletedSpill>,
}

/// Dedicated persistent background pool (`ibd-disk-spill`) for async `DiskSegment` writes.
///
/// Bounded concurrency (`max_in_flight = threads.len()`, default 1–2) keeps in-flight
/// `pending_spills` RAM strictly bounded inside the RSS budget while preventing spill
/// writes from blocking `MemoryAge` compacter threads.
struct SpillWriterPool {
    tx: Option<crossbeam_channel::Sender<SpillWriteJob>>,
    threads: Vec<std::thread::JoinHandle<()>>,
}

impl SpillWriterPool {
    fn start(n_threads: usize) -> anyhow::Result<Self> {
        let n_threads = n_threads.clamp(1, 4);
        // Zero-buffer rendezvous channel (capacity 0) or bounded(n_threads):
        // bounded(1) lets the next spill queue while `n_threads` write concurrently,
        // bounding peak pending RAM cleanly.
        let (tx, rx) = crossbeam_channel::bounded::<SpillWriteJob>(1);
        let mut threads = Vec::with_capacity(n_threads);
        for worker_idx in 0..n_threads {
            let rx = rx.clone();
            let handle = std::thread::Builder::new()
                .name(format!("ibd-disk-spill-{worker_idx}"))
                .spawn(move || {
                    while let Ok(job) = rx.recv() {
                        execute_async_spill_job(job.seq, job.disk, job.run);
                    }
                })
                .map_err(|e| anyhow::anyhow!("spawn ibd-disk-spill-{worker_idx}: {e}"))?;
            threads.push(handle);
        }
        Ok(Self {
            tx: Some(tx),
            threads,
        })
    }
}

impl Drop for SpillWriterPool {
    fn drop(&mut self) {
        drop(self.tx.take());
        let me = std::thread::current().id();
        for h in self.threads.drain(..) {
            if h.thread().id() != me {
                let _ = h.join();
            }
        }
    }
}

fn finish_ordered_async_spill(disk: &Arc<DiskIndex>, seq: u64, done: CompletedSpill) {
    let mut ready = Vec::new();
    {
        let mut order = disk.spill_order.lock();
        order.completed.insert(seq, done);
        loop {
            let next = order.next_publish_seq;
            let Some(item) = order.completed.remove(&next) else {
                break;
            };
            order.next_publish_seq = next.saturating_add(1);
            ready.push(item);
        }
    }
    let mut published_any = false;
    for item in ready {
        if let Some(seg) = item.seg {
            if item.hot_pin {
                disk.trim_hot_pins_for_new(super::disk_segment::hot_pin_max_segs());
            }
            // Publish segment BEFORE dropping pending — otherwise queries see a gap
            // (HP-M3 MISSING_UTXO @ first async spill, h=349546).
            {
                let mut p = disk.pending_spills.write();
                let mut w = disk.segments.write();
                if let Some(i) = p.iter().position(|r| Arc::ptr_eq(r, &item.run)) {
                    p.remove(i);
                }
                Arc::make_mut(&mut *w).push(Arc::clone(&seg));
            }
            published_any = true;
            if item.pin {
                if super::disk_segment::hot_body_mmap_from_env() {
                    drop(item.run);
                    if let Err(e) = seg.attach_hot_body_from_disk() {
                        tracing::warn!("DiskIndex: async spill mmap hot-body failed: {e:#}");
                    }
                } else {
                    match Arc::try_unwrap(item.run) {
                        Ok(mut owned) => {
                            let entries = std::mem::take(&mut owned.entries);
                            seg.attach_hot_pin(entries);
                        }
                        Err(shared) => {
                            tracing::warn!(
                                "DiskIndex: async spill hot-pin skipped (run still shared, strong={})",
                                Arc::strong_count(&shared)
                            );
                        }
                    }
                }
            } else {
                drop(item.run);
            }
        } else {
            let mut p = disk.pending_spills.write();
            if let Some(i) = p.iter().position(|r| Arc::ptr_eq(r, &item.run)) {
                p.remove(i);
            }
            drop(p);
            if let Ok(owned) = Arc::try_unwrap(item.run)
                && let Err(e2) = disk.push_run_no_compact_sync(owned)
            {
                tracing::error!("DiskIndex: async spill sync fallback failed: {e2:#}");
            }
        }
    }
    if published_any {
        disk.compact_oldest_async();
    }
}

fn execute_async_spill_job(seq: u64, disk: Arc<DiskIndex>, run: Arc<MemoryRun>) {
    let _io = disk.begin_spill_write();
    let t0 = std::time::Instant::now();
    let entry_count = run.len();
    let height_range = run.height_range();
    let idx = disk.next_idx.fetch_add(1, Ordering::Relaxed);
    let hot_pin = super::disk_segment::hot_pin_eligible(entry_count);
    let view_ram_pin =
        !hot_pin && disk.reserve_view_ram_for_new(entry_count.saturating_mul(OutputKV::SIZE));
    let pin = hot_pin || view_ram_pin;
    let write_res = DiskSegment::write_from_slice(&disk.seg_dir, idx, height_range, &run.entries);
    match write_res {
        Ok(seg) => {
            let write_ms = t0.elapsed().as_millis() as u64;
            tracing::info!(
                "DiskIndex: evicted segment {} — {} entries, heights {}–{} \
                 (write_ms={} hot_pin={} async=1 seq={})",
                idx,
                entry_count,
                height_range.0,
                height_range.1,
                write_ms,
                pin,
                seq,
            );
            finish_ordered_async_spill(
                &disk,
                seq,
                CompletedSpill {
                    run,
                    seg: Some(Arc::new(seg)),
                    pin,
                    hot_pin,
                },
            );
        }
        Err(e) => {
            tracing::error!(
                "DiskIndex: async spill FAILED — re-queue as sync risk; data may be lost: {e:#}"
            );
            finish_ordered_async_spill(
                &disk,
                seq,
                CompletedSpill {
                    run,
                    seg: None,
                    pin: false,
                    hot_pin: false,
                },
            );
        }
    }
    disk.async_spill_in_flight.fetch_sub(1, Ordering::Release);
}

pub struct DiskIndex {
    /// Segments oldest-to-newest. New segments are pushed to the back.
    /// Outer `Arc` lets readers snapshot with one refcount bump (batch_query / export scan).
    pub(super) segments: parking_lot::RwLock<Arc<Vec<Arc<DiskSegment>>>>,
    /// In-flight async spills: merged runs queryable until the segment file is registered.
    pub(super) pending_spills: parking_lot::RwLock<Vec<Arc<MemoryRun>>>,
    /// Directory for segment files.
    seg_dir: PathBuf,
    /// Monotonically increasing segment index (never reused, avoids filename collisions).
    next_idx: AtomicUsize,
    /// CAS guard: only one compaction runs at a time.
    is_compacting: AtomicBool,
    /// Number of background spills currently queued or writing on `spill_pool`.
    async_spill_in_flight: AtomicUsize,
    /// Dedicated persistent background spill writer pool (lazily initialized on first async spill).
    spill_pool: parking_lot::Mutex<Option<SpillWriterPool>>,
    /// Sequence reorder state ensuring concurrent async spills commit in strict enqueue order.
    spill_order: parking_lot::Mutex<SpillOrderState>,
    /// Active segment file write refcount (sync, split, or async).
    /// Used by `BLVM_IBD_SPILL_IO_GATE` to park validation dispatch during mega writes.
    spill_write_active: AtomicUsize,
    /// GC fence applied by the last successful `compact_for_checkpoint_sync` pass.
    /// Used to skip redundant re-compaction when segment count is already 1.
    last_checkpoint_compact_fence: AtomicI32,
    /// GC fence observed at the last background FanIn that actually ran.
    /// `i32::MIN` = no fan-in yet. Used with [`Self::fanin_photocopy_skip`] so a
    /// stuck fence cannot schedule an 8→8 rewrite of at-cap chunks.
    last_fanin_gc_fence: AtomicI32,
    /// Anonymous-RAM budget (`BLVM_IBD_VIEW_RAM_MB` slice) for keeping on-disk
    /// segment bodies resident in `hot_body` across `kswapd0` reclaim and fresh spills.
    pub(super) view_ram_budget_bytes: AtomicUsize,
    /// True while a checkpoint export is waiting for (or running) compaction so
    /// background multi-pass `run_fanin_and_stall_split` yields after its current pass.
    checkpoint_waiting: AtomicBool,
    /// True once IBD shutdown is requested: halts background compaction, skips
    /// hot-pin re-promotion, and routes shutdown checkpoint export through TeeScan.
    shutdown_requested: AtomicBool,
    /// Segment filenames (`seg_NNNNNN.bin`) referenced by the active commit slot(s)
    /// or currently being sealed. Compaction must never unlink a protected file;
    /// it moves it to `deferred_unlink` until superseded by a later commit publish.
    protected_segments: parking_lot::Mutex<std::collections::HashSet<String>>,
    /// Compacted-away segment paths waiting for their commit slot(s) to be superseded.
    deferred_unlink: parking_lot::Mutex<Vec<PathBuf>>,
    /// Highest block height ever pushed into `segments` or `pending_spills` (`-1` = empty).
    /// Used by `RamUtxoHashIndex` to prove no op `> W_retired` has left in-memory ages.
    max_pushed_height: AtomicI32,
}

/// RAII: holds an active count in `spill_write_active` for the duration of a segment file write.
struct SpillWriteGuard<'a>(&'a AtomicUsize);

impl Drop for SpillWriteGuard<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Release);
    }
}

impl DiskIndex {
    pub fn new(seg_dir: &Path) -> anyhow::Result<(Self, i32)> {
        Self::new_impl(seg_dir, true, None)
    }

    /// Load only the segment file names a commit record lists. Other `seg_*.bin`
    /// files stay on disk and are not queried. `next_idx` still skips them.
    pub fn new_named(seg_dir: &Path, names: &[String]) -> anyhow::Result<(Self, i32)> {
        let allow: std::collections::HashSet<&str> = names.iter().map(String::as_str).collect();
        Self::new_impl(seg_dir, true, Some(allow))
    }

    /// Create an empty index (no segment load). Used before checkpoint re-seed to avoid
    /// reading hundreds of millions of on-disk entries that will be wiped immediately.
    pub fn new_empty(seg_dir: &Path) -> anyhow::Result<(Self, i32)> {
        Self::new_impl(seg_dir, false, None)
    }

    /// Scan segment headers only — max block height durably on disk (no bloom load).
    pub fn peek_segment_dir_max_height(seg_dir: &Path) -> i32 {
        let mut max_height = -1i32;
        let Ok(entries) = std::fs::read_dir(seg_dir) else {
            return max_height;
        };
        for entry in entries.filter_map(|e| e.ok()) {
            let path = entry.path();
            let is_seg = path
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("seg_") && n.ends_with(".bin"));
            if !is_seg {
                continue;
            }
            if let Ok(h) = DiskSegment::peek_max_height(&path) {
                max_height = max_height.max(h);
            }
        }
        max_height
    }

    fn new_impl(
        seg_dir: &Path,
        load_segments: bool,
        only: Option<std::collections::HashSet<&str>>,
    ) -> anyhow::Result<(Self, i32)> {
        super::disk_segment::log_compact_dontneed_once();
        std::fs::create_dir_all(seg_dir)?;
        let mut loaded: Vec<Arc<DiskSegment>> = Vec::new();
        let mut max_height = -1i32;
        let mut next_idx = 0usize;
        if load_segments {
            if let Ok(entries) = std::fs::read_dir(seg_dir) {
                let mut paths: Vec<PathBuf> = entries
                    .filter_map(|e| e.ok().map(|e| e.path()))
                    .filter(|p| {
                        p.file_name()
                            .and_then(|n| n.to_str())
                            .is_some_and(|n| n.starts_with("seg_") && n.ends_with(".bin"))
                    })
                    .collect();
                paths.sort();
                for path in paths {
                    let Some(idx) = path
                        .file_name()
                        .and_then(|n| n.to_str())
                        .and_then(|n| n.strip_prefix("seg_"))
                        .and_then(|n| n.strip_suffix(".bin"))
                        .and_then(|n| n.parse::<usize>().ok())
                    else {
                        continue;
                    };
                    next_idx = next_idx.max(idx + 1);
                    let fname = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
                    if only.as_ref().is_some_and(|allow| !allow.contains(fname)) {
                        continue;
                    }
                    let seg = DiskSegment::open(&path)?;
                    max_height = max_height.max(seg.height_range().1);
                    loaded.push(Arc::new(seg));
                }
            }
            if !loaded.is_empty() {
                tracing::info!(
                    "DiskIndex: loaded {} on-disk segment(s) from {} (max_height={})",
                    loaded.len(),
                    seg_dir.display(),
                    max_height,
                );
            }
        }
        let initial_protected: std::collections::HashSet<String> = only
            .as_ref()
            .map(|allow| allow.iter().map(|s| (*s).to_string()).collect())
            .unwrap_or_default();
        Ok((
            Self {
                segments: parking_lot::RwLock::new(Arc::new(loaded)),
                pending_spills: parking_lot::RwLock::new(Vec::new()),
                seg_dir: seg_dir.to_owned(),
                next_idx: AtomicUsize::new(next_idx),
                is_compacting: AtomicBool::new(false),
                async_spill_in_flight: AtomicUsize::new(0),
                spill_pool: parking_lot::Mutex::new(None),
                spill_order: parking_lot::Mutex::new(SpillOrderState {
                    next_seq: 0,
                    next_publish_seq: 0,
                    completed: std::collections::BTreeMap::new(),
                }),
                spill_write_active: AtomicUsize::new(0),
                last_checkpoint_compact_fence: AtomicI32::new(-1),
                last_fanin_gc_fence: AtomicI32::new(i32::MIN),
                view_ram_budget_bytes: AtomicUsize::new(0),
                checkpoint_waiting: AtomicBool::new(false),
                shutdown_requested: AtomicBool::new(false),
                protected_segments: parking_lot::Mutex::new(initial_protected),
                deferred_unlink: parking_lot::Mutex::new(Vec::new()),
                max_pushed_height: AtomicI32::new(max_height),
            },
            max_height,
        ))
    }

    /// Highest block height ever pushed into on-disk segments or `pending_spills` (`-1` if empty).
    #[inline]
    pub fn max_pushed_height(&self) -> i32 {
        self.max_pushed_height.load(Ordering::Acquire)
    }

    #[inline]
    fn note_pushed_height(&self, max_h: i32) {
        self.max_pushed_height.fetch_max(max_h, Ordering::Release);
    }

    /// Seed the protected segment set (e.g., union of both commit slots on open)
    /// and schedule any stray on-disk `seg_*.bin` files outside `keep_names` for
    /// deferred unlink after the next commit publish.
    pub fn seed_protected_segments(&self, keep_names: &std::collections::HashSet<String>) {
        {
            let mut prot = self.protected_segments.lock();
            prot.extend(keep_names.iter().cloned());
        }
        if let Ok(entries) = std::fs::read_dir(&self.seg_dir) {
            let mut orphans = Vec::new();
            for entry in entries.flatten() {
                let path = entry.path();
                let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                    continue;
                };
                if name.starts_with("seg_") && name.ends_with(".bin") && !keep_names.contains(name)
                {
                    orphans.push(path);
                }
            }
            if !orphans.is_empty() {
                let mut def = self.deferred_unlink.lock();
                def.extend(orphans);
            }
        }
    }

    /// Snapshot live on-disk segment filenames with `height_range.1 <= max_height`
    /// and atomically insert them into `protected_segments` before `commit::publish()`.
    ///
    /// Returns `(protected_names, excluded_min_height)` where `excluded_min_height`
    /// is the lowest `height_range.0` of any live segment excluded because it contains
    /// entries above `max_height` (`None` when all live segments are `<= max_height`).
    pub fn snapshot_and_protect_live_segments(
        &self,
        max_height: i32,
    ) -> anyhow::Result<(Vec<String>, Option<i32>)> {
        let (to_sync, mut names, excluded_min) = {
            let segs = self.segments.read();
            let mut prot = self.protected_segments.lock();
            let mut to_sync = Vec::with_capacity(segs.len());
            let mut names = Vec::with_capacity(segs.len());
            let mut excluded_min: Option<i32> = None;
            for seg in segs.iter() {
                let (lo, hi) = seg.height_range();
                if hi > max_height {
                    excluded_min = Some(excluded_min.map_or(lo, |cur| cur.min(lo)));
                    continue;
                }
                if let Some(name) = seg.path.file_name().and_then(|n| n.to_str()) {
                    let owned = name.to_string();
                    prot.insert(owned.clone());
                    names.push(owned);
                    to_sync.push(Arc::clone(seg));
                }
            }
            (to_sync, names, excluded_min)
        };
        // Ensure every segment's bytes are durable on disk before the commit slot points at
        // them and before `.commit_wal`'s prefix is punched.
        for seg in &to_sync {
            seg.ensure_synced()?;
        }
        names.sort();
        // Ensure segment directory entries are durable before the commit slot points at them.
        if !names.is_empty()
            && let Ok(dir) = std::fs::File::open(&self.seg_dir)
        {
            dir.sync_all()?;
        }
        Ok((names, excluded_min))
    }

    /// Replace the protected set after `commit::publish()` (passing the union of
    /// both ping-pong commit slots) and unlink any deferred compacted segments no
    /// longer referenced by either slot. Returns the number of files unlinked.
    pub fn update_protected_segments(
        &self,
        keep_names: &std::collections::HashSet<String>,
    ) -> usize {
        let to_remove: Vec<PathBuf> = {
            let mut prot = self.protected_segments.lock();
            *prot = keep_names.clone();
            let mut def = self.deferred_unlink.lock();
            let mut remaining = Vec::new();
            let mut remove = Vec::new();
            for path in def.drain(..) {
                let keep = path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|name| prot.contains(name));
                if keep {
                    remaining.push(path);
                } else {
                    remove.push(path);
                }
            }
            *def = remaining;
            remove
        };
        let mut unlinked = 0usize;
        let mut seen = std::collections::HashSet::with_capacity(to_remove.len());
        for path in to_remove {
            if !seen.insert(path.clone()) {
                continue;
            }
            match std::fs::remove_file(&path) {
                Ok(()) => unlinked += 1,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => {
                    tracing::warn!(
                        "DiskIndex: could not remove superseded segment {:?}: {e}",
                        path
                    );
                }
            }
        }
        unlinked
    }

    /// Minimum `height_range.0` across in-flight async spills not yet registered in `segments`.
    pub fn min_pending_spill_height(&self) -> Option<i32> {
        let pending = self.pending_spills.read();
        pending
            .iter()
            .filter(|r| !r.is_empty())
            .map(|r| r.height_range.0)
            .min()
    }

    /// Number of compacted segment paths currently awaiting commit-slot retirement.
    pub fn deferred_unlink_len(&self) -> usize {
        self.deferred_unlink.lock().len()
    }

    /// Current protected segment count (for diagnostics/tests).
    pub fn protected_segment_count(&self) -> usize {
        self.protected_segments.lock().len()
    }

    /// Signal IBD shutdown: background compactions yield after their current pass,
    /// post-compaction hot-pin re-promotion is skipped, and shutdown checkpoint export
    /// streams via read-only `TeeScan` instead of writing throwaway disk segments.
    pub fn request_shutdown(&self) {
        self.shutdown_requested.store(true, Ordering::Release);
    }

    #[inline]
    fn should_yield_background_compact(&self) -> bool {
        self.checkpoint_waiting.load(Ordering::Acquire)
            || self.shutdown_requested.load(Ordering::Acquire)
    }

    fn begin_spill_write(&self) -> SpillWriteGuard<'_> {
        self.spill_write_active.fetch_add(1, Ordering::AcqRel);
        SpillWriteGuard(&self.spill_write_active)
    }

    /// True while a DiskIndex spill segment file is being written (HP-M5 gate).
    pub fn spill_io_busy(&self) -> bool {
        self.spill_write_active.load(Ordering::Acquire) > 0
            || self.async_spill_in_flight.load(Ordering::Acquire) > 0
    }

    /// Write a pre-sorted entry Vec directly to a new disk segment.
    ///
    /// Does **not** trigger `compact_oldest_if_needed`. Used by `seed_checkpoint` so that
    /// a large initial UTXO set (e.g. 250M entries = 14 GB) bypasses the memory-age cascade
    /// entirely, keeping peak RSS at O(1) rather than O(cascade_copies × UTXO_count).
    ///
    /// When `BLVM_IBD_HOT_PIN=1` and the seed is mega-eligible, keeps the body in RAM
    /// (same residency as spill eviction — seed previously skipped HotPin and left ages
    /// empty → cold DiskIndex `pread` from the first post-resume block).
    pub fn push_sorted_segment_owned(&self, entries: Vec<OutputKV>) -> anyhow::Result<()> {
        if entries.is_empty() {
            return Ok(());
        }
        let entry_count = entries.len();
        let mut min_h = i32::MAX;
        let mut max_h = i32::MIN;
        for e in &entries {
            let h = e.height();
            min_h = min_h.min(h);
            max_h = max_h.max(h);
        }
        let height_range = (min_h, max_h);
        let idx = self.next_idx.fetch_add(1, Ordering::Relaxed);
        let pin = super::disk_segment::hot_pin_eligible(entry_count);
        let seg = DiskSegment::write_owned(&self.seg_dir, idx, height_range, entries, pin)?;
        tracing::info!(
            "DiskIndex: seed segment {} — {} entries written directly to disk (hot_pin={})",
            idx,
            entry_count,
            pin,
        );
        // Trim prior pins before publish (same order as spill eviction).
        if pin {
            self.trim_hot_pins_for_new(super::disk_segment::hot_pin_max_segs());
        }
        self.note_pushed_height(seg.height_range().1);
        {
            let mut w = self.segments.write();
            Arc::make_mut(&mut *w).push(Arc::new(seg));
        }
        Ok(())
    }

    /// Slice wrapper — clones when HotPin is eligible (prefer [`Self::push_sorted_segment_owned`]).
    pub fn push_sorted_segment(&self, entries: &[OutputKV]) -> anyhow::Result<()> {
        self.push_sorted_segment_owned(entries.to_vec())
    }

    /// If HotPin is enabled and `seg` is mega-eligible, load entries into `hot_body`.
    /// Used after streaming seed (`register_seg`) where no in-RAM Vec survived the write.
    ///
    /// Call **before** publishing `seg` into `self.segments` (trim clears pins already
    /// in the list; the new pin must not be visible yet).
    fn maybe_hot_pin_segment_before_publish(&self, seg: &DiskSegment) {
        if seg.has_hot_body() {
            return;
        }
        let hot_pin = super::disk_segment::hot_pin_eligible(seg.entry_count);
        let view_ram = !hot_pin && self.reserve_view_ram_for_new(seg.body_bytes());
        if !hot_pin && !view_ram {
            return;
        }
        let t0 = std::time::Instant::now();
        if hot_pin {
            self.trim_hot_pins_for_new(super::disk_segment::hot_pin_max_segs());
        }
        match seg.attach_hot_body_from_disk() {
            Ok(()) => {
                tracing::info!(
                    "DiskIndex: seed {} attached entries={} in {:.1}s (mmap={})",
                    if hot_pin { "HotPin" } else { "view-RAM" },
                    seg.entry_count,
                    t0.elapsed().as_secs_f64(),
                    super::disk_segment::hot_body_mmap_from_env(),
                );
            }
            Err(e) => {
                tracing::warn!(
                    "DiskIndex: seed HotPin/view-RAM load failed (entries={}): {e:#} — staying on pread",
                    seg.entry_count
                );
            }
        }
    }

    /// Allocate a segment slot (index + directory path) for use by a caller that will write
    /// the segment file itself (e.g. the streaming seed writer thread).
    ///
    /// The caller must eventually pass the finished `DiskSegment` to `register_seg`.
    pub fn alloc_seg(&self) -> (usize, PathBuf) {
        let idx = self.next_idx.fetch_add(1, Ordering::Relaxed);
        (idx, self.seg_dir.clone())
    }

    /// Register a pre-built `DiskSegment` that was written externally (e.g. by the streaming
    /// seed writer thread). Does **not** trigger compaction.
    ///
    /// When `BLVM_IBD_HOT_PIN=1` and the segment is mega-eligible, loads the body into RAM
    /// so post-reseed queries hit HotPin instead of cold DiskIndex `pread` (AV=0 @400k cliff).
    pub fn register_seg(&self, seg: DiskSegment) {
        self.maybe_hot_pin_segment_before_publish(&seg);
        self.note_pushed_height(seg.height_range().1);
        {
            let mut w = self.segments.write();
            Arc::make_mut(&mut *w).push(Arc::new(seg));
        }
    }

    /// Evict `run` to a new disk segment **without** running segment compaction.
    ///
    /// Callers that hold a memory-age `is_merging` lock must use this, then
    /// release the age lock via `complete_merge`, then call
    /// [`Self::compact_oldest_async`]. Compacting 8×~30M-entry segments can take
    /// minutes; doing it while age-3 holds `is_merging` freezes spill drain
    /// (`COMPACTER_GATE` 79–180s pauses observed at h≈394k–490k).
    ///
    /// With `BLVM_IBD_ASYNC_DISK_SPILL=1`, the file write runs on a background thread
    /// while `run` stays in [`Self::pending_spills`] for queries (HP-M3). Falls back to
    /// sync if another async spill is already in flight.
    ///
    /// `BLVM_IBD_SPILL_MAX_ENTRIES` (HP-M4) takes precedence over async: oversized runs
    /// are size-split synchronously so each chunk is published before the next write.
    /// True when a spill-tier merge can stream straight into a cold `DiskSegment` without
    /// materializing an intermediate `MemoryRun` (`Vec<OutputKV>` + throwaway bloom/dir).
    ///
    /// Activates both when `view_ram == 0` AND dynamically whenever `MemoryGuard` pressure
    /// is `Elevated+` (when `reserve_view_ram_for_segment_with_snap` refuses hot-body pins
    /// anyway), cutting merge spikes from ~3× to ~1× right when memory gets tight.
    pub(super) fn can_stream_spill_direct(&self) -> bool {
        let cold_by_budget_or_pressure = self.view_ram_budget_bytes.load(Ordering::Relaxed) == 0
            || crate::node::parallel_ibd::memory::ibd_pressure_level_snapshot() as u8 >= 1;
        cold_by_budget_or_pressure
            && !super::disk_segment::hot_pin_from_env()
            && spill_max_entries_from_env() == 0
    }

    /// Stream K-way merged + GC'd `runs` straight into a cold `DiskSegment` without
    /// materializing an intermediate `MemoryRun` (`Vec<OutputKV>` + throwaway bloom/dir).
    ///
    /// Returns the number of surviving entries written (`0` if GC cancelled everything).
    pub fn push_runs_streaming_no_compact(&self, runs: &[Arc<MemoryRun>]) -> anyhow::Result<usize> {
        let mut iter = super::memory_run::MemoryRunMergeGcIter::new(runs).peekable();
        if iter.peek().is_none() {
            return Ok(0);
        }
        let _io = self.begin_spill_write();
        let t0 = std::time::Instant::now();
        let idx = self.next_idx.fetch_add(1, Ordering::Relaxed);
        let seg = DiskSegment::write_from_iter(&self.seg_dir, idx, 0, iter)?;
        let entry_count = seg.entry_count;
        let height_range = seg.height_range;
        let write_ms = t0.elapsed().as_millis() as u64;
        tracing::info!(
            "DiskIndex: streamed evicted segment {} — {} entries, heights {}–{} (write_ms={})",
            idx,
            entry_count,
            height_range.0,
            height_range.1,
            write_ms,
        );
        self.note_pushed_height(height_range.1);
        {
            let mut w = self.segments.write();
            Arc::make_mut(&mut *w).push(Arc::new(seg));
        }
        Ok(entry_count)
    }

    pub fn push_run_no_compact(self: &Arc<Self>, run: MemoryRun) -> anyhow::Result<()> {
        let max = spill_max_entries_from_env();
        if max > 0 && run.entries.len() > max {
            return self.push_run_no_compact_split(run, max);
        }
        // P2: enqueue onto dedicated `ibd-disk-spill` writer pool when async spill is
        // enabled and RSS pressure is below Critical. Bounded concurrency (`max_in_flight`)
        // falls back to sync write under backpressure so `pending_spills` RAM stays bounded.
        let pressure_u8 = crate::node::parallel_ibd::memory::ibd_pressure_level_snapshot() as u8;
        if async_disk_spill_from_env() && pressure_u8 < 2 {
            match self.try_enqueue_async_spill(run) {
                None => return Ok(()),
                Some(returned_run) => {
                    self.wait_pending_spills();
                    return self.push_run_no_compact_sync(returned_run);
                }
            }
        }
        if self.async_spill_in_flight.load(Ordering::Acquire) > 0 {
            self.wait_pending_spills();
        }
        self.push_run_no_compact_sync(run)
    }

    fn push_run_no_compact_sync(&self, mut run: MemoryRun) -> anyhow::Result<()> {
        let _io = self.begin_spill_write();
        let t0 = std::time::Instant::now();
        let idx = self.next_idx.fetch_add(1, Ordering::Relaxed);
        let entry_count = run.entries.len();
        let height_range = run.height_range;
        let hot_pin = super::disk_segment::hot_pin_eligible(entry_count);
        let view_ram_pin =
            !hot_pin && self.reserve_view_ram_for_new(entry_count.saturating_mul(OutputKV::SIZE));
        let pin = hot_pin || view_ram_pin;
        let entries = std::mem::take(&mut run.entries);
        let seg = DiskSegment::write_owned(&self.seg_dir, idx, height_range, entries, pin)?;
        let write_ms = t0.elapsed().as_millis() as u64;
        tracing::info!(
            "DiskIndex: evicted segment {} — {} entries, heights {}–{} (write_ms={} hot_pin={} view_ram={})",
            idx,
            entry_count,
            height_range.0,
            height_range.1,
            write_ms,
            pin,
            view_ram_pin,
        );
        if hot_pin {
            self.trim_hot_pins_for_new(super::disk_segment::hot_pin_max_segs());
        }
        self.note_pushed_height(height_range.1);
        {
            let mut w = self.segments.write();
            Arc::make_mut(&mut *w).push(Arc::new(seg));
        }
        Ok(())
    }

    /// Write `run` as consecutive segments of at most `max` entries each (HP-M4).
    fn push_run_no_compact_split(&self, mut run: MemoryRun, max: usize) -> anyhow::Result<()> {
        debug_assert!(max > 0);
        let parent_hr = run.height_range;
        let mut entries = std::mem::take(&mut run.entries);
        let total = entries.len();
        let parts = total.div_ceil(max);
        tracing::info!(
            "DiskIndex: size-split spill — {} entries into {} part(s) (max={})",
            total,
            parts,
            max,
        );
        let _io = self.begin_spill_write();
        let t_all = std::time::Instant::now();
        let mut part = 0usize;
        while !entries.is_empty() {
            part += 1;
            let chunk = if entries.len() <= max {
                std::mem::take(&mut entries)
            } else {
                let rest = entries.split_off(max);
                std::mem::replace(&mut entries, rest)
            };
            let entry_count = chunk.len();
            let height_range = height_range_of_entries(&chunk).unwrap_or(parent_hr);
            let hot_pin = super::disk_segment::hot_pin_eligible(entry_count);
            let view_ram_pin = !hot_pin
                && self.reserve_view_ram_for_new(entry_count.saturating_mul(OutputKV::SIZE));
            let pin = hot_pin || view_ram_pin;
            let t0 = std::time::Instant::now();
            let idx = self.next_idx.fetch_add(1, Ordering::Relaxed);
            let seg = DiskSegment::write_owned(&self.seg_dir, idx, height_range, chunk, pin)?;
            let write_ms = t0.elapsed().as_millis() as u64;
            tracing::info!(
                "DiskIndex: evicted segment {} — {} entries, heights {}–{} \
                 (write_ms={} hot_pin={} view_ram={} split={}/{})",
                idx,
                entry_count,
                height_range.0,
                height_range.1,
                write_ms,
                pin,
                view_ram_pin,
                part,
                parts,
            );
            if hot_pin {
                self.trim_hot_pins_for_new(super::disk_segment::hot_pin_max_segs());
            }
            self.note_pushed_height(seg.height_range().1);
            {
                let mut w = self.segments.write();
                Arc::make_mut(&mut *w).push(Arc::new(seg));
            }
        }
        tracing::info!(
            "DiskIndex: size-split spill done — {} part(s), total_write_ms={}",
            parts,
            t_all.elapsed().as_millis() as u64,
        );
        Ok(())
    }

    /// Hand `run` off to the dedicated `ibd-disk-spill` pool.
    ///
    /// Bounded channel (`bounded(1)` + `N` dedicated writers) provides natural
    /// backpressure when all writers are busy while preserving strict enqueue
    /// ordering via `spill_order`. Returns `None` if enqueued, or `Some(run)`
    /// only if the pool could not be initialized.
    fn try_enqueue_async_spill(self: &Arc<Self>, run: MemoryRun) -> Option<MemoryRun> {
        let tx = {
            let mut pool_guard = self.spill_pool.lock();
            if pool_guard.is_none() {
                let n = spill_writer_threads_from_env();
                match SpillWriterPool::start(n) {
                    Ok(pool) => *pool_guard = Some(pool),
                    Err(e) => {
                        tracing::warn!("DiskIndex: failed to start spill writer pool: {e:#}");
                        return Some(run);
                    }
                }
            }
            match pool_guard.as_ref().and_then(|p| p.tx.as_ref()) {
                Some(tx) => tx.clone(),
                None => return Some(run),
            }
        };

        let entry_count = run.len();
        let height_range = run.height_range();
        let run_arc = Arc::new(run);
        let seq = {
            let mut order = self.spill_order.lock();
            let seq = order.next_seq;
            order.next_seq = order.next_seq.saturating_add(1);
            self.note_pushed_height(height_range.1);
            self.pending_spills.write().push(Arc::clone(&run_arc));
            self.async_spill_in_flight.fetch_add(1, Ordering::AcqRel);
            seq
        };
        match tx.send(SpillWriteJob {
            seq,
            disk: Arc::clone(self),
            run: Arc::clone(&run_arc),
        }) {
            Ok(()) => {
                tracing::info!(
                    "DiskIndex: async spill queued — {} entries, heights {}–{} (seq={} in_flight={})",
                    entry_count,
                    height_range.0,
                    height_range.1,
                    seq,
                    self.async_spill_in_flight.load(Ordering::Relaxed),
                );
                None
            }
            Err(_) => {
                // Channel closed: undo sequence reservation cleanly via ordered no-op publish.
                finish_ordered_async_spill(
                    self,
                    seq,
                    CompletedSpill {
                        run: Arc::clone(&run_arc),
                        seg: None,
                        pin: false,
                        hot_pin: false,
                    },
                );
                self.async_spill_in_flight.fetch_sub(1, Ordering::Release);
                None
            }
        }
    }

    /// Block until in-flight async spills finish (checkpoint / wipe paths).
    pub fn wait_pending_spills(&self) {
        for _ in 0..6000 {
            // up to ~60s
            if self.pending_spills.read().is_empty()
                && self.async_spill_in_flight.load(Ordering::Acquire) == 0
            {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        tracing::warn!(
            "DiskIndex: wait_pending_spills timed out (pending={} in_flight={})",
            self.pending_spills.read().len(),
            self.async_spill_in_flight.load(Ordering::Relaxed)
        );
    }

    /// Before installing a new pin, drop pins so that after the push
    /// `pinned_count ≤ max_segs`.
    ///
    /// Retain **seed (oldest) + newest** among existing pins; drop the middle.
    /// F16 dropped oldest (seed thrash). S1 largest-first dropped seed when
    /// spill entry_count > seed. Plain keep-oldest with `MAX_SEGS>2` would
    /// retain the first spill forever instead of recent megas.
    fn trim_hot_pins_for_new(&self, max_segs: usize) {
        let keep_prior = max_segs.saturating_sub(1);
        let snapshot = Arc::clone(&*self.segments.read());
        // Segment list order = age (oldest first).
        let pinned: Vec<&Arc<DiskSegment>> = snapshot.iter().filter(|s| s.has_hot_body()).collect();
        if pinned.len() <= keep_prior {
            return;
        }
        let n = pinned.len();
        // Keep index 0 (seed) + the last (keep_prior-1) newest; clear middle.
        let mut keep = vec![false; n];
        keep[0] = true;
        let mut slots = keep_prior.saturating_sub(1);
        for i in (1..n).rev() {
            if slots == 0 {
                break;
            }
            keep[i] = true;
            slots -= 1;
        }
        for (i, seg) in pinned.iter().enumerate() {
            if !keep[i] {
                seg.clear_hot_body();
            }
        }
    }

    /// Load on-disk segment bodies into anonymous RAM (`hot_body`) while they fit
    /// within `budget_bytes`. Protects cold view lookups from Linux clean page-cache
    /// eviction (`kswapd0`). Returns `(files_cached, bytes_cached)`.
    /// Make room inside `view_ram_budget_bytes` for a newly evicted segment of
    /// `new_bytes`, dropping oldest `hot_body` segments FIFO so the newest (hottest)
    /// evicted segments stay in anonymous RAM without exceeding budget.
    pub(super) fn reserve_view_ram_for_new(&self, new_bytes: usize) -> bool {
        self.reserve_view_ram_for_segment(new_bytes, None)
    }

    /// View-RAM anon-RSS ceiling percentage of `live_limit_mb`, strictly below the
    /// active `elev_line` (`65%` when swap-constrained, `82%` otherwise) so view-RAM
    /// allocations and cold re-promotions never self-trigger `Critical` hot-pin trims.
    #[inline]
    pub(super) fn view_ram_headroom_pct(swap_constrained: bool) -> u64 {
        if swap_constrained { 62 } else { 78 }
    }

    /// Pure decision helper for [`Self::view_ram_headroom_allows`] — takes an explicit
    /// live `/proc` snapshot so weak-hardware (4–16 GiB) and tight-co-tenant scenarios
    /// can be unit-tested deterministically.
    pub(super) fn view_ram_headroom_allows_with_snap(
        new_bytes: usize,
        evicted_bytes: usize,
        live_limit_mb: u64,
        swap_constrained_hint: bool,
        pressure_u8: u8,
        mmap_hot_body: bool,
        snap: &crate::node::parallel_ibd::memory::MemorySnapshot,
    ) -> bool {
        if pressure_u8 >= 1 {
            return false;
        }
        let net_add_bytes = new_bytes.saturating_sub(evicted_bytes);
        let net_add_mb = (net_add_bytes as u64).div_ceil(1024 * 1024);

        // Hard live host-MemAvailable floor: even if `validation_loop` is stalled on a
        // network gap and `IBD_PRESSURE_LEVEL` / `IBD_LIVE_RSS_LIMIT_MB` are stale,
        // never allocate optional view-RAM into the host OOM reserve safety band
        // (`2 × host_oom_reserve_mb`: 1 GiB on 4–8 GiB hosts, ~2 GiB on 16 GiB, 8 GiB on 96 GiB).
        if snap.sys_avail_mb > 0 {
            let reserve_mb =
                crate::node::parallel_ibd::memory::host_oom_reserve_mb(snap.mem_total_mb);
            let min_avail_mb = reserve_mb.saturating_mul(2).saturating_add(net_add_mb);
            if snap.sys_avail_mb < min_avail_mb {
                return false;
            }
        }

        // File-backed read-only mmap (`HotBody::Mmap`) uses OS page cache (`RssFile`)
        // and adds 0 bytes of `RssAnon`, so anon-RSS headroom does not constrain it.
        if mmap_hot_body {
            return true;
        }
        if live_limit_mb == 0 {
            return true;
        }
        let dynamic_limit_mb =
            crate::node::parallel_ibd::memory::effective_live_limit_mb(live_limit_mb, snap);
        let swap_tight = swap_constrained_hint
            || crate::node::parallel_ibd::memory::swap_is_constrained(false, snap);
        let pct = Self::view_ram_headroom_pct(swap_tight);
        let headroom_limit_mb = dynamic_limit_mb.saturating_mul(pct) / 100;
        snap.rss_anon_mb
            .saturating_add(snap.vm_swap_mb)
            .saturating_add(net_add_mb)
            <= headroom_limit_mb
    }

    /// True when the process is under memory pressure or lacks anonymous-RSS / host
    /// `MemAvailable` headroom for an optional `new_bytes` view-RAM allocation.
    fn view_ram_headroom_allows(new_bytes: usize, evicted_bytes: usize) -> bool {
        let pressure = crate::node::parallel_ibd::memory::ibd_pressure_level_snapshot() as u8;
        if pressure >= 1 {
            return false;
        }
        let live_limit_mb = crate::node::parallel_ibd::memory::live_rss_limit_mb_snapshot();
        let swap_hint = crate::node::parallel_ibd::memory::ibd_swap_constrained_snapshot();
        let snap = crate::node::parallel_ibd::memory::read_proc_live_memory_snapshot();
        Self::view_ram_headroom_allows_with_snap(
            new_bytes,
            evicted_bytes,
            live_limit_mb,
            swap_hint,
            pressure,
            super::disk_segment::hot_body_mmap_from_env(),
            &snap,
        )
    }

    /// Reserve view-RAM headroom for `new_bytes` ONLY if free budget remains without
    /// evicting any existing `hot_body` segment.
    ///
    /// Used after background cold compaction (`checkpoint_height < 0`): older compacted
    /// cold segments must never evict newer, hotter spilled segments out of view-RAM
    /// (which previously caused a 30s `FanInYoung` + 5 GiB `load_all_entries()` thrash).
    ///
    /// Wave 17: on real hosts (`budget >= 512 MiB`), keep a `min(budget/8, 256 MiB)`
    /// headroom cushion so background compacted / re-promoted segments do not consume
    /// the last bytes before `headroom_limit_mb` and starve upcoming hot spills.
    fn reserve_view_ram_without_evicting(&self, new_bytes: usize, freed_hot_bytes: usize) -> bool {
        let budget = self.view_ram_budget_bytes.load(Ordering::Relaxed);
        if budget == 0 || new_bytes == 0 || new_bytes > budget {
            return false;
        }
        if crate::node::parallel_ibd::memory::ibd_pressure_level_snapshot() as u8 >= 1 {
            return false;
        }
        let pinned_bytes: usize = self
            .segments
            .read()
            .iter()
            .filter(|s| s.has_hot_body())
            .map(|s| s.body_bytes())
            .sum();
        let spill_cushion = if budget >= 512 * 1024 * 1024 {
            (budget / 8).min(256 * 1024 * 1024)
        } else {
            0
        };
        pinned_bytes.saturating_add(new_bytes) <= budget
            && Self::view_ram_headroom_allows(
                new_bytes.saturating_add(spill_cushion),
                freed_hot_bytes,
            )
    }

    /// Pure-snapshot core of [`Self::reserve_view_ram_for_segment`] (Wave 17).
    ///
    /// When a brand-new hot segment spills out of `MemoryAge`, rotates out oldest
    /// non-seed hot-pins (`index 1` forward) if needed to satisfy **both**
    /// `view_ram_budget_bytes` AND the live `/proc/meminfo` + `RssAnon` headroom
    /// ceiling. That guarantees zero net RAM growth when operating at the anon
    /// headroom ceiling on weak (4–16 GiB) or tight shared hosts, while keeping
    /// the newest, hottest UTXO segments pinned in RAM instead of writing them cold.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn reserve_view_ram_for_segment_with_snap(
        &self,
        new_bytes: usize,
        skip_ptr: Option<*const DiskSegment>,
        live_limit_mb: u64,
        swap_constrained_hint: bool,
        pressure_u8: u8,
        mmap_hot_body: bool,
        snap: &crate::node::parallel_ibd::memory::MemorySnapshot,
    ) -> bool {
        let budget = self.view_ram_budget_bytes.load(Ordering::Relaxed);
        if budget == 0 || new_bytes == 0 || new_bytes > budget {
            return false;
        }
        // Never fight MemoryGuard by installing optional view-RAM bodies under
        // Elevated/Critical/Emergency pressure.
        if pressure_u8 >= 1 {
            return false;
        }
        let reserve_mb = if snap.sys_avail_mb > 0 {
            crate::node::parallel_ibd::memory::host_oom_reserve_mb(snap.mem_total_mb)
        } else {
            0
        };
        let min_host_avail_mb = reserve_mb.saturating_mul(2);
        if snap.sys_avail_mb > 0 && snap.sys_avail_mb < min_host_avail_mb {
            return false;
        }

        let snapshot = Arc::clone(&*self.segments.read());
        let mut pinned_bytes: usize = snapshot
            .iter()
            .filter(|s| s.has_hot_body() && skip_ptr != Some(Arc::as_ptr(s)))
            .map(|s| s.body_bytes())
            .sum();
        let new_mb = (new_bytes as u64).div_ceil(1024 * 1024);

        let headroom_limit_mb = if !mmap_hot_body && live_limit_mb > 0 {
            let dynamic_limit_mb =
                crate::node::parallel_ibd::memory::effective_live_limit_mb(live_limit_mb, snap);
            let swap_tight = swap_constrained_hint
                || crate::node::parallel_ibd::memory::swap_is_constrained(false, snap);
            let pct = Self::view_ram_headroom_pct(swap_tight);
            dynamic_limit_mb.saturating_mul(pct) / 100
        } else {
            u64::MAX
        };

        let budget_excess = pinned_bytes
            .saturating_add(new_bytes)
            .saturating_sub(budget);
        let anon_excess_bytes: usize = if !mmap_hot_body && live_limit_mb > 0 {
            let excess_mb = snap
                .rss_anon_mb
                .saturating_add(snap.vm_swap_mb)
                .saturating_add(new_mb)
                .saturating_sub(headroom_limit_mb);
            usize::try_from(excess_mb.saturating_mul(1024 * 1024)).unwrap_or(usize::MAX)
        } else {
            0
        };
        let host_avail_excess_bytes: usize = if snap.sys_avail_mb > 0 {
            let avail_headroom_mb = snap.sys_avail_mb.saturating_sub(min_host_avail_mb);
            let excess_mb = new_mb.saturating_sub(avail_headroom_mb);
            usize::try_from(excess_mb.saturating_mul(1024 * 1024)).unwrap_or(usize::MAX)
        } else {
            0
        };
        let headroom_evict_bytes = anon_excess_bytes.max(host_avail_excess_bytes);
        let need_evict_bytes = budget_excess.max(headroom_evict_bytes);

        if headroom_evict_bytes > 0 {
            // Pre-flight check: never evict seed [0] or destructively clear hot pins
            // unless non-seed hot pins alone can satisfy the live anon/host headroom.
            let non_seed_evictable: usize = snapshot
                .iter()
                .skip(1)
                .filter(|s| s.has_hot_body() && skip_ptr != Some(Arc::as_ptr(s)))
                .map(|s| s.body_bytes())
                .sum();
            if headroom_evict_bytes > non_seed_evictable {
                return false;
            }
        }

        let mut evicted_bytes: usize = 0;
        if need_evict_bytes > 0 {
            // Pass 1: evict oldest non-seed pinned segments starting from index 1 so the
            // oldest base/compacted segment (index 0) stays hot while keeping cold
            // segments in a single contiguous run [1..k].
            for seg in snapshot.iter().skip(1) {
                if !seg.has_hot_body() || skip_ptr == Some(Arc::as_ptr(seg)) {
                    continue;
                }
                let sz = seg.body_bytes();
                seg.clear_hot_body();
                pinned_bytes = pinned_bytes.saturating_sub(sz);
                evicted_bytes = evicted_bytes.saturating_add(sz);
                if evicted_bytes >= need_evict_bytes
                    && pinned_bytes.saturating_add(new_bytes) <= budget
                {
                    break;
                }
            }
        }
        if pinned_bytes.saturating_add(new_bytes) > budget {
            // Pass 2: fallback — evict index 0 too if needed to stay within budget.
            if let Some(first) = snapshot.first()
                && first.has_hot_body()
                && skip_ptr != Some(Arc::as_ptr(first))
            {
                let sz = first.body_bytes();
                first.clear_hot_body();
                pinned_bytes = pinned_bytes.saturating_sub(sz);
                evicted_bytes = evicted_bytes.saturating_add(sz);
            }
        }
        if pinned_bytes.saturating_add(new_bytes) > budget {
            return false;
        }
        let net_add_mb = (new_bytes.saturating_sub(evicted_bytes) as u64).div_ceil(1024 * 1024);
        if snap.sys_avail_mb > 0 && snap.sys_avail_mb < min_host_avail_mb.saturating_add(net_add_mb)
        {
            return false;
        }
        if !mmap_hot_body && live_limit_mb > 0 {
            let evicted_mb = (evicted_bytes as u64) / (1024 * 1024);
            let projected_anon_mb = snap
                .rss_anon_mb
                .saturating_add(snap.vm_swap_mb)
                .saturating_add(new_mb)
                .saturating_sub(evicted_mb);
            if projected_anon_mb > headroom_limit_mb {
                return false;
            }
        }
        true
    }

    fn reserve_view_ram_for_segment(
        &self,
        new_bytes: usize,
        skip_ptr: Option<*const DiskSegment>,
    ) -> bool {
        let pressure = crate::node::parallel_ibd::memory::ibd_pressure_level_snapshot() as u8;
        if pressure >= 1 {
            return false;
        }
        let live_limit_mb = crate::node::parallel_ibd::memory::live_rss_limit_mb_snapshot();
        let swap_hint = crate::node::parallel_ibd::memory::ibd_swap_constrained_snapshot();
        let snap = crate::node::parallel_ibd::memory::read_proc_live_memory_snapshot();
        self.reserve_view_ram_for_segment_with_snap(
            new_bytes,
            skip_ptr,
            live_limit_mb,
            swap_hint,
            pressure,
            super::disk_segment::hot_body_mmap_from_env(),
            &snap,
        )
    }

    pub fn cache_segments_in_ram(&self, budget_bytes: usize) -> (u32, u64) {
        self.view_ram_budget_bytes
            .store(budget_bytes, Ordering::Relaxed);
        if budget_bytes == 0 {
            return (0, 0);
        }
        let snapshot = Arc::clone(&*self.segments.read());
        let mut files = 0u32;
        let mut used = 0usize;
        for seg in snapshot.iter() {
            if seg.entry_count == 0 {
                continue;
            }
            let sz = seg.body_bytes();
            if seg.has_hot_body() {
                used = used.saturating_add(sz);
                continue;
            }
            if used.saturating_add(sz) > budget_bytes {
                continue;
            }
            if !Self::view_ram_headroom_allows(sz, 0) {
                break;
            }
            match seg.attach_hot_body_from_disk() {
                Ok(()) => {
                    files += 1;
                    used = used.saturating_add(sz);
                }
                Err(e) => {
                    tracing::warn!(
                        "DiskIndex: RAM cache load failed path={}: {e:#}",
                        seg.path.display()
                    );
                }
            }
        }
        (files, used as u64)
    }

    /// Drop all HotPin bodies (Critical/Emergency pressure). Segments stay on disk.
    pub fn clear_all_hot_pins(&self) {
        let snapshot = Arc::clone(&*self.segments.read());
        for seg in snapshot.iter() {
            seg.clear_hot_body();
        }
    }

    /// Pressure clear that keeps the seed (oldest) HotPin — dens late-view needle.
    /// Confirm re-score after first fair-Q miss wall 183.9≺185 (view gate passed).
    pub fn clear_hot_pins_keep_seed(&self) {
        let snapshot = Arc::clone(&*self.segments.read());
        // Keep only index 0 (the true seed/oldest base) if it is hot; never leave
        // a middle segment pinned between cold segments (which would break
        // contiguous cold compaction ordering).
        for seg in snapshot.iter().skip(1) {
            seg.clear_hot_body();
        }
    }

    /// Wave 16: incremental `Critical`-pressure view-RAM trim that sheds only the
    /// oldest non-seed `hot_body` segments (`index 1..`) until ~25% of pinned
    /// non-seed bytes (clamped to `[min_free_bytes, max_free_bytes]`) are released.
    ///
    /// Preserves both the seed base (`index 0`) and the newest/hottest spilled
    /// segments at the tail, keeps cold segments in a single contiguous prefix
    /// `[1..=k]` for compaction, and avoids the nuclear wipe -> cold pread storm ->
    /// 553x re-promotion sawtooth loop observed on `Critical` flickers.
    pub(super) fn trim_hot_pins_for_critical_with_bounds(
        &self,
        min_free_bytes: usize,
        max_free_bytes: usize,
    ) -> (usize, usize) {
        let snapshot = Arc::clone(&*self.segments.read());
        let non_seed_pinned: usize = snapshot
            .iter()
            .skip(1)
            .filter(|s| s.has_hot_body())
            .map(|s| s.body_bytes())
            .sum();
        if non_seed_pinned == 0 {
            return (0, 0);
        }
        let target_free = (non_seed_pinned / 4)
            .clamp(min_free_bytes, max_free_bytes)
            .min(non_seed_pinned);
        let mut cleared = 0usize;
        let mut freed = 0usize;
        for seg in snapshot.iter().skip(1) {
            if !seg.has_hot_body() {
                continue;
            }
            let sz = seg.body_bytes();
            seg.clear_hot_body();
            cleared += 1;
            freed = freed.saturating_add(sz);
            if freed >= target_free {
                break;
            }
        }
        if cleared > 0 {
            let remaining = non_seed_pinned.saturating_sub(freed);
            tracing::info!(
                "DiskIndex: Critical incremental hot-pin trim cleared {} segment(s) ({:.1} MiB freed, {:.1} MiB non-seed remaining)",
                cleared,
                freed as f64 / (1024.0 * 1024.0),
                remaining as f64 / (1024.0 * 1024.0),
            );
        }
        (cleared, freed)
    }

    /// Production `Critical` hot-pin trim: 25% of non-seed pinned view-RAM, clamped to
    /// `128 MiB..=2 GiB` so both 4–8 GiB weak hosts and 96 GiB servers shed smoothly.
    /// Emergency pressure still calls [`Self::clear_hot_pins_keep_seed`].
    pub fn trim_hot_pins_for_critical(&self) -> (usize, usize) {
        const MIN_FREE: usize = 128 * 1024 * 1024;
        const MAX_FREE: usize = 2 * 1024 * 1024 * 1024;
        self.trim_hot_pins_for_critical_with_bounds(MIN_FREE, MAX_FREE)
    }

    /// Evict `run` to disk and kick async segment compaction (legacy combined path).
    ///
    /// Prefer [`Self::push_run_no_compact`] + [`Self::compact_oldest_async`] from the
    /// age-tiered compacter so the age merge lock is not held across multi-minute compact.
    pub fn push_run(self: &Arc<Self>, run: MemoryRun) -> anyhow::Result<()> {
        self.push_run_no_compact(run)?;
        // Sync path used by tests / non-compacter callers — keep blocking compact.
        // Async spill already kicks compact_oldest_async when the write finishes.
        if !async_disk_spill_from_env()
            && let Err(e) = self.compact_oldest_if_needed()
        {
            tracing::error!("DiskIndex: segment compaction failed: {e}");
        }
        Ok(())
    }

    /// Whether a background / sync disk-segment compaction is in progress.
    pub fn is_compacting(&self) -> bool {
        self.is_compacting.load(Ordering::Relaxed)
    }

    /// Current on-disk segment count (for COMPACTER_GATE diagnostics).
    pub fn segment_count(&self) -> usize {
        self.segments.read().len()
    }

    /// Cold (non-HotPin) journal entries across on-disk segments.
    /// Slice A: TeeScan input is this sum; 313M returned, 448M was still scanning at SIGKILL.
    pub fn cold_entry_count(&self) -> u64 {
        self.cold_len_and_entries().1 as u64
    }

    /// Segments eligible for fan-in merge (not currently HotPinned).
    ///
    /// S2 keep-seed HotPin was destroyed by fan-in merging the seed into a ~590M cold
    /// mega (compact_ms≈260s @~466k). Never merge a live HotPin body (seed or newest).
    fn compactable_count(&self) -> usize {
        self.segments
            .read()
            .iter()
            .filter(|s| !s.has_hot_body())
            .count()
    }

    fn cold_len_and_entries(&self) -> (usize, usize) {
        let r = self.segments.read();
        let mut n = 0usize;
        let mut entries = 0usize;
        for s in r.iter() {
            if s.has_hot_body() {
                continue;
            }
            n += 1;
            entries += s.entry_count;
        }
        (n, entries)
    }

    fn has_oversized_cold(&self) -> bool {
        let max = compact_max_entries_from_env();
        if max == 0 {
            return false;
        }
        let fan = disk_fan_in_from_env();
        // HP-M4: 1–3 segs must not fold. dest-bc 9 megas @666k is n≥fan_in — still fold
        // pairs (do not 8-way 300M files; peak extra disk).
        if self.compactable_count() < Self::stall_split_min_compactable(fan) {
            return false;
        }
        self.oldest_oversized_cold(max).is_some()
    }

    /// dest-bc sat at 5–7 megas (`fan_in=8` never fired). Do **not** fold a lone
    /// mega spill at 1–3 segs — that is HP-M4 (REVERT, 300–400k tip).
    fn stall_split_min_compactable(fan_in: usize) -> usize {
        fan_in.div_ceil(2).max(2)
    }

    /// Minimum cold segments for mid-band compaction.
    ///
    /// When `view_ram_budget_bytes > 0`, compact as soon as 2 cold segments exist
    /// so ~65%-dead uncompacted spills are GC'd promptly and the compact output
    /// fits back into view RAM before 3–4 cold segments pile up on rotational disk.
    /// Without a view-RAM budget, preserves `stall_split_min_compactable(fan_in)` (HP-M4).
    fn midband_min_compactable(&self, fan_in: usize) -> usize {
        if self.view_ram_budget_bytes.load(Ordering::Relaxed) > 0 {
            2
        } else {
            Self::stall_split_min_compactable(fan_in)
        }
    }

    /// Maximal contiguous `[start..end)` ranges of cold (non-hot-pinned) segments.
    /// Never spans across an intervening hot segment so replacing `[start..end)` at
    /// `insert_pos = start` preserves newest-to-oldest visibility order across all runs.
    fn contiguous_cold_runs(segs: &[Arc<DiskSegment>]) -> Vec<(usize, usize)> {
        let mut runs = Vec::new();
        let mut i = 0usize;
        while i < segs.len() {
            while i < segs.len() && segs[i].has_hot_body() {
                i += 1;
            }
            let start = i;
            while i < segs.len() && !segs[i].has_hot_body() {
                i += 1;
            }
            if i > start {
                runs.push((start, i));
            }
        }
        runs
    }

    /// Photocopy-skip predicate evaluated on an exact contiguous slice of cold segments.
    fn slice_photocopy_skip(
        inputs: &[Arc<DiskSegment>],
        cap: usize,
        fence: i32,
        last_fence: i32,
    ) -> Option<FaninPhotocopySkip> {
        if cap == 0 || inputs.is_empty() {
            return None;
        }
        let n_in = inputs.len();
        let entries: usize = inputs.iter().map(|s| s.entry_count).sum();
        let min_h = inputs
            .iter()
            .map(|s| s.height_range().0)
            .min()
            .unwrap_or(i32::MIN);
        let out_chunks = entries.div_ceil(cap);
        if out_chunks < n_in {
            return None;
        }
        let fence_stuck = last_fence != i32::MIN && fence == last_fence;
        let journal_above_fence = min_h > fence;
        if !fence_stuck && !journal_above_fence {
            return None;
        }
        Some(FaninPhotocopySkip {
            n_in,
            entries,
            cap,
            out_chunks,
            fence,
            last_fence,
            min_h,
        })
    }

    /// Select the first non-photocopy-skipped contiguous `fan_in`-segment cold slice across
    /// **all** contiguous cold runs (never orphaned behind a hot-pinned segment).
    ///
    /// Returns `Ok((slice, is_young))` when a compactable slice exists, or `Err(first_skip)`
    /// when every `>= fan_in` cold run is photocopy-skipped (or `Err(None)` if no cold run
    /// reaches `fan_in`).
    fn select_cold_fanin_slice(
        &self,
        fan_in: usize,
        cap: usize,
    ) -> Result<(Vec<Arc<DiskSegment>>, bool), Option<FaninPhotocopySkip>> {
        if fan_in == 0 {
            return Err(None);
        }
        let fence = super::memory_run::gc_fence_snapshot();
        let last = self.last_fanin_gc_fence.load(Ordering::Acquire);
        let r = self.segments.read();
        let mut first_skip: Option<FaninPhotocopySkip> = None;

        for (start, end) in Self::contiguous_cold_runs(&r) {
            let run = &r[start..end];
            if run.len() < fan_in {
                continue;
            }
            // Prefer compacting a full `fan_in` slice of young segments behind leading
            // at-cap base segments BEFORE dragging those 20M-entry base segments through
            // a multi-second rewrite just to fold a few young spills (prevents the
            // 95M-entry / 17s-per-pass write-amplification spiral when spilling fast).
            if cap > 0 {
                let leading_at_cap = run.iter().take_while(|s| s.entry_count >= cap).count();
                if leading_at_cap > 0 && run.len().saturating_sub(leading_at_cap) >= fan_in {
                    let young = &run[leading_at_cap..leading_at_cap + fan_in];
                    if Self::slice_photocopy_skip(young, cap, fence, last).is_none() {
                        return Ok((young.to_vec(), true));
                    }
                }
            }
            let oldest = &run[..fan_in];
            if let Some(skip) = Self::slice_photocopy_skip(oldest, cap, fence, last) {
                if first_skip.is_none() {
                    first_skip = Some(skip);
                }
                // R-366: oldest `fan_in` stays on disk. Compact a young `fan_in` window
                // behind leading at-cap base segments (or whenever >= 2*fan_in exist)
                // without rewriting the at-cap prefix.
                let leading_at_cap = if cap > 0 {
                    run.iter().take_while(|s| s.entry_count >= cap).count()
                } else {
                    0
                };
                let young_window = if run.len() >= fan_in.saturating_mul(2) {
                    Some(&run[run.len() - fan_in..])
                } else if run.len().saturating_sub(leading_at_cap) >= fan_in {
                    Some(&run[leading_at_cap..leading_at_cap + fan_in])
                } else {
                    None
                };
                if let Some(young) = young_window
                    && Self::slice_photocopy_skip(young, cap, fence, last).is_none()
                {
                    return Ok((young.to_vec(), true));
                }
            } else {
                return Ok((oldest.to_vec(), false));
            }
        }
        Err(first_skip)
    }

    /// Select the first compactable contiguous mid-band cold slice (`min <= len < fan_in`)
    /// across **all** contiguous cold runs, including a young non-full tail behind leading
    /// at-cap segments in a photocopy-skipped run.
    fn select_cold_midband_slice(
        &self,
        min: usize,
        fan_in: usize,
        cap: usize,
    ) -> Result<Vec<Arc<DiskSegment>>, Option<FaninPhotocopySkip>> {
        if min == 0 || fan_in <= min {
            return Err(None);
        }
        let fence = super::memory_run::gc_fence_snapshot();
        let last = self.last_fanin_gc_fence.load(Ordering::Acquire);
        let r = self.segments.read();
        let mut first_skip: Option<FaninPhotocopySkip> = None;

        for (start, end) in Self::contiguous_cold_runs(&r) {
            let run = &r[start..end];
            let candidate = if run.len() >= min && run.len() < fan_in {
                run
            } else if run.len() >= fan_in && cap > 0 {
                let leading_at_cap = run.iter().take_while(|s| s.entry_count >= cap).count();
                let tail = &run[leading_at_cap..];
                if tail.len() >= min && tail.len() < fan_in {
                    tail
                } else {
                    continue;
                }
            } else {
                continue;
            };
            let entries: usize = candidate.iter().map(|s| s.entry_count).sum();
            let two_seg_over_cap = candidate.len() == 2 && cap > 0 && entries > cap;
            if two_seg_over_cap {
                continue;
            }
            if let Some(skip) = Self::slice_photocopy_skip(candidate, cap, fence, last) {
                if first_skip.is_none() {
                    first_skip = Some(skip);
                }
                continue;
            }
            return Ok(candidate.to_vec());
        }
        Err(first_skip)
    }

    /// `(count, total_entries)` of the first contiguous run of cold segments.
    /// Matches the slice `CompactScope::AllCold` / `FanIn` actually merges.
    fn contiguous_cold_stats(&self) -> (usize, usize) {
        let r = self.segments.read();
        let mut count = 0usize;
        let mut entries = 0usize;
        for seg in r
            .iter()
            .skip_while(|s| s.has_hot_body())
            .take_while(|s| !s.has_hot_body())
        {
            count += 1;
            entries = entries.saturating_add(seg.entry_count);
        }
        (count, entries)
    }

    /// Oldest cold (non-HotPin) segment larger than `max` — dest-bc 7-mega stall.
    fn oldest_oversized_cold(&self, max: usize) -> Option<Arc<DiskSegment>> {
        self.segments
            .read()
            .iter()
            .find(|s| !s.has_hot_body() && s.entry_count > max)
            .cloned()
    }

    fn total_len_and_entries(&self) -> (usize, usize) {
        let r = self.segments.read();
        (r.len(), r.iter().map(|s| s.entry_count).sum())
    }

    /// True when hot-pinned segments have consumed >= 75% of `view_ram_budget_bytes`.
    /// Used to trigger oldest-base hot compaction BEFORE `reserve_view_ram_for_new`
    /// has to FIFO-evict base segments to cold disk.
    fn hot_view_ram_pressured(&self, segs: &[Arc<DiskSegment>]) -> bool {
        let budget = self.view_ram_budget_bytes.load(Ordering::Relaxed);
        if budget == 0 {
            return false;
        }
        let pinned_bytes: usize = segs
            .iter()
            .filter(|s| s.has_hot_body())
            .map(|s| s.body_bytes())
            .sum();
        pinned_bytes >= budget.saturating_mul(3) / 4
    }

    /// Locate a contiguous hot-pinned range `[start..end)` to compact.
    ///
    /// To avoid write-amplification loops that re-copy full `cap`-sized base segments
    /// (`>= 75%` of `cap`), compact young uncompacted spills first while view RAM is not
    /// under pressure. Never select a slice of ONLY full base segments (zero young Delete
    /// segments): once live UTXOs exceed `fan_in` 20M-entry base chunks (~height 830k),
    /// picking `r[0..fan_in]` photocopies disjoint base segments (`GC'd 0`) in a loop while
    /// young tombstones pile up to 28+ segments / 496M entries. When base GC is needed
    /// (`budget_pressure` or many segments accumulated), include all leading full base
    /// segments TOGETHER WITH young Delete segments so tombstones cancel in one pass.
    fn oldest_hot_run_range(
        segs: &[Arc<DiskSegment>],
        fan_in: usize,
        cap: usize,
        budget_pressure: bool,
    ) -> Option<(usize, usize)> {
        if fan_in == 0 || segs.len() < fan_in {
            return None;
        }
        let full_thresh = if cap > 0 {
            cap.saturating_mul(3) / 4
        } else {
            usize::MAX
        };
        // Scan maximal contiguous hot runs; pick the first run that is eligible.
        let mut i = 0;
        while i < segs.len() {
            if !segs[i].has_hot_body() {
                i += 1;
                continue;
            }
            let run_start = i;
            while i < segs.len() && segs[i].has_hot_body() {
                i += 1;
            }
            let run_len = i - run_start;
            if run_len < fan_in {
                continue;
            }
            // Count the leading prefix of disjoint base chunks (e.g. a 20M-entry key-range
            // split from an earlier compaction, including its final `< full_thresh` tail
            // chunk when strictly higher in key range). A segment whose key range overlaps
            // the previous chunk's max_key belongs to a newer era (carrying Deletes against
            // those base chunks) even if it is itself near-full.
            let mut leading_full = 0usize;
            let mut prev_max_key: Option<[u8; 36]> = None;
            for seg in &segs[run_start..i] {
                let strictly_disjoint = match (prev_max_key, seg.key_range()) {
                    (Some(prev_max), Some((min_k, _))) => min_k > prev_max,
                    (None, _) => true,
                    (Some(_), None) => false,
                };
                if !strictly_disjoint {
                    break;
                }
                if seg.entry_count < full_thresh {
                    if leading_full == 0 {
                        break;
                    }
                    // Final tail chunk of a key-split base compaction (`min_k > prev_max`).
                    // Include it in the base prefix so `young_len` does not treat it as a
                    // young spill, then stop so subsequent small spills are not absorbed.
                    leading_full += 1;
                    break;
                }
                prev_max_key = seg.key_range().map(|(_, max_k)| max_k);
                leading_full += 1;
            }
            let young_len = run_len - leading_full;
            if young_len == 0 {
                // All segments in this hot run are already near-full base chunks with no
                // young Delete segments to cancel against them.
                continue;
            }
            if leading_full == 0 {
                return Some((run_start, run_start + fan_in));
            }
            if budget_pressure {
                if leading_full < fan_in {
                    // `fan_in` already spans the base segments plus >=1 young Delete segment.
                    return Some((run_start, run_start + fan_in));
                }
                // `leading_full >= fan_in`: include the full base prefix plus young Delete
                // segments so spent Adds actually GC instead of photocopying base-only chunks.
                if young_len >= 2 {
                    let take_young = young_len.min(fan_in);
                    return Some((run_start, run_start + leading_full + take_young));
                }
                continue;
            }
            let young_fan = fan_in.min(6);
            if young_len >= young_fan {
                // Compact young spills promptly without re-copying full base segs.
                return Some((
                    run_start + leading_full,
                    run_start + leading_full + young_fan,
                ));
            }
            if leading_full < fan_in && run_len >= fan_in.saturating_add(4) {
                // Enough spills accumulated on top of base segs: fold oldest to GC old Adds.
                return Some((run_start, run_start + fan_in));
            }
            if leading_full >= fan_in && run_len >= leading_full.saturating_add(4) && run_len >= 12
            {
                // Even when view RAM is ample, periodically fold young Deletes into the
                // base segments once total segment count grows so tombstones don't pile up
                // until Phase 3.
                return Some((run_start, i));
            }
        }
        None
    }

    /// True when view-RAM hot-pinning has accumulated a contiguous run of hot-pinned
    /// segments that can genuinely shrink (either fewer output chunks or GC below the
    /// current fence). Without this, hot-pinned segments never trigger cold-only `FanIn`,
    /// causing 24–30 uncompacted segments (4–8× spent-pair RAM bloat) to pile up until
    /// they overflow RAM.
    fn hot_compact_ready(&self, fan_in: usize, max: usize) -> bool {
        if self.view_ram_budget_bytes.load(Ordering::Relaxed) == 0 {
            return false;
        }
        let r = self.segments.read();
        let pressured = self.hot_view_ram_pressured(&r);
        if Self::oldest_hot_run_range(&r, fan_in, max, pressured).is_none() {
            return false;
        }
        drop(r);
        self.hot_run_photocopy_skip(fan_in, max).is_none()
    }

    /// Photocopy check on the selected contiguous hot-pinned range.
    fn hot_run_photocopy_skip(&self, fan_in: usize, cap: usize) -> Option<FaninPhotocopySkip> {
        if cap == 0 || fan_in == 0 {
            return None;
        }
        let fence = super::memory_run::gc_fence_snapshot();
        let last = self.last_fanin_gc_fence.load(Ordering::Acquire);
        let r = self.segments.read();
        let pressured = self.hot_view_ram_pressured(&r);
        let (start, end) = Self::oldest_hot_run_range(&r, fan_in, cap, pressured)?;
        let inputs = &r[start..end];
        let n_in = inputs.len();
        let entries: usize = inputs.iter().map(|s| s.entry_count).sum();
        let min_h = inputs
            .iter()
            .map(|s| s.height_range().0)
            .min()
            .unwrap_or(i32::MIN);
        let out_chunks = entries.div_ceil(cap);
        let fence_stuck = last != i32::MIN && fence == last;
        let journal_above_fence = min_h > fence;
        if !fence_stuck && !journal_above_fence {
            return None;
        }
        // When no GC is possible (fence unchanged or all entries above fence), allow
        // consolidating small spills (`out_chunks * 2 <= n_in` or `< 3 * cap` total entries)
        // or forced consolidation under RAM pressure, but skip 40s 100M-entry rewrites
        // that merely repack 8 large chunks into 6 chunks with `GC'd 0`.
        if out_chunks < n_in
            && (pressured
                || entries < cap.saturating_mul(3)
                || out_chunks.saturating_mul(2) <= n_in)
        {
            return None;
        }
        Some(FaninPhotocopySkip {
            n_in,
            entries,
            cap,
            out_chunks,
            fence,
            last_fence: last,
            min_h,
        })
    }

    /// Kick segment compaction on a dedicated thread so age-tier merge workers stay free.
    ///
    /// dest-bc 660k sat at 7 megas (`fan_in=8` never fired). Stall-band oversized
    /// cold folds **oldest oversized + last oversized** (GC + 20M cap). Peak extra
    /// disk is two segs — take-all of dest-bc 144G would ENOSPC on 65G free.
    /// HP-M4: 1–3 stay.
    pub fn compact_oldest_async(self: &Arc<Self>) {
        if self.should_yield_background_compact() {
            return;
        }
        let fan_in = disk_fan_in_from_env();
        let max = compact_max_entries_from_env();
        let len = self.compactable_count();
        let total = self.segments.read().len();
        let oversize = self.has_oversized_cold();
        let min_midband = self.midband_min_compactable(fan_in);
        let hot_ready = self.hot_compact_ready(fan_in, max);
        // HP-M4: 1–3 stay when view_ram_budget==0; with view_ram_budget>0 compact at >=2 cold
        // or when >=fan_in total (including hot-pinned) segments have accumulated.
        if !oversize && len < min_midband && !hot_ready {
            return;
        }
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let last = LAST_COMPACT_FINISH.load(Ordering::Relaxed);
        if !oversize
            && len < fan_in * 2
            && total < fan_in * 2
            && now.saturating_sub(last) < COMPACT_MIN_INTERVAL_SECS
        {
            return;
        }
        if self
            .is_compacting
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Relaxed)
            .is_err()
        {
            return;
        }
        let disk = Arc::clone(self);
        if let Err(e) = std::thread::Builder::new()
            .name("utxo-disk-compact".into())
            .spawn(move || {
                let t0 = std::time::Instant::now();
                let result = disk.run_fanin_and_stall_split();
                disk.is_compacting.store(false, Ordering::Release);
                let compact_ms = t0.elapsed().as_millis() as u64;
                match result {
                    Err(e) => tracing::error!(
                        "DiskIndex: async compact failed ({}ms): {e:#}",
                        compact_ms
                    ),
                    Ok((passes, stall_alls)) if passes > 0 || stall_alls > 0 => {
                        tracing::info!(
                            "DiskIndex: async compact finished passes={} stall_all={} segs_now={} compact_ms={}",
                            passes,
                            stall_alls,
                            disk.segments.read().len(),
                            compact_ms,
                        );
                    }
                    Ok(_) => {}
                }
            })
        {
            self.is_compacting.store(false, Ordering::Release);
            tracing::error!("DiskIndex: failed to spawn async compact thread: {e}");
        }
    }

    /// Merge the oldest `fan_in` segments into one when enough have accumulated.
    ///
    /// Reads entries from the oldest segments, performs a K-way merge with the same
    /// Add+Delete GC used by the memory tier, writes the merged result as a new segment,
    /// and deletes the old files. Only one compaction runs at a time (CAS guard).
    ///
    /// Called synchronously from `push_run` — since `push_run` is always called from a
    /// background compacter thread, this does not block IBD validation.
    /// Compact the segments that exist right now into one, blocking until done.
    ///
    /// Called by the checkpoint exporter *before* scanning so that GC (via the
    /// `CHECKPOINT_GC_FENCE` already set to `checkpoint_height`) has been applied
    /// to the existing disk segments.  After this call those segments have been
    /// merged and GC'd; segments that validation adds *during* this compaction
    /// contain only entries with height > checkpoint_height and will be filtered
    /// out by `scan_live_at_height` anyway — they do not need pre-scan GC.
    ///
    /// **Termination guarantee**: we run exactly as many passes as are needed to
    /// merge the *initial* segment count down to 1, then stop.  We do NOT loop
    /// on the live segment count; that would absorb newly-pushed validation
    /// segments indefinitely, growing the merged result and causing OOMs.
    pub fn compact_for_checkpoint_sync(&self) {
        self.wait_pending_spills();
        if let Err(e) = self
            .compact_for_checkpoint_sync_with_sink(-1, None::<fn(OutputKV) -> anyhow::Result<()>>)
        {
            tracing::warn!("compact_for_checkpoint_sync failed: {e:#}");
        }
    }

    /// Like [`Self::compact_for_checkpoint_sync`], but on the final re-GC pass optionally
    /// invokes `on_live` for each live `Add` entry written to the merged segment (piggyback export).
    ///
    /// Returns `Err` if the piggyback sink fails (e.g. `MDB_MAP_FULL`) — callers must not
    /// treat a failed sink as a successful export (live 2026-07-13: warn-only hang for 11h).
    /// Returns `(tee_merged_entries, cold_segs_at_start)`.
    ///
    /// `tee_merged_entries` is the number of live `Add`s the piggyback sink actually
    /// saw. dest-bc: last pass no-op'd under `fan_in=8` → tee 0 → persist was memory overlay.
    pub fn compact_for_checkpoint_sync_with_sink<F>(
        &self,
        checkpoint_height: i32,
        on_live: Option<F>,
    ) -> anyhow::Result<(u64, usize)>
    where
        F: FnMut(super::types::OutputKV) -> anyhow::Result<()>,
    {
        struct CheckpointWaitingGuard<'a>(&'a AtomicBool);
        impl Drop for CheckpointWaitingGuard<'_> {
            fn drop(&mut self) {
                self.0.store(false, Ordering::Release);
            }
        }
        self.checkpoint_waiting.store(true, Ordering::Release);
        let _ckpt_wait_guard = CheckpointWaitingGuard(&self.checkpoint_waiting);

        self.wait_pending_spills();
        // Do not clear HotPin. The tee reads those files in place; dropping the
        // pin forces every lookup back to pread for the whole export wall.
        let fence = super::memory_run::gc_fence_snapshot();
        let cold_segs_at_start = self.compactable_count();
        let initial_count = self.segments.read().len();
        let need_tee = on_live.is_some();
        // Need the 1→1 rewrite whenever a sink must visit disk Adds. Skipping when
        // fence is unchanged is why C1's 1-seg tee never ran (dest-bc overlay-only persists).
        if !need_tee
            && initial_count <= 1
            && self.last_checkpoint_compact_fence.load(Ordering::Acquire) == fence
            && !self.is_compacting.load(Ordering::Relaxed)
        {
            tracing::info!(
                "compact_for_checkpoint_sync: skipped ({} segment(s), fence={} unchanged)",
                initial_count.max(1),
                fence
            );
            return Ok((0, cold_segs_at_start));
        }
        // Spin until we own the CAS lock exclusively, waiting for any concurrent
        // background compaction to complete first.
        loop {
            if self
                .is_compacting
                .compare_exchange(false, true, Ordering::AcqRel, Ordering::Relaxed)
                .is_ok()
            {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }

        // Snapshot segment count *after* acquiring the lock so we see the result
        // of any background compaction that just finished.
        let initial_count = self.segments.read().len();

        tracing::debug!(
            "compact_for_checkpoint_sync: {} segments (fence={}, dest-bc pair drain then tee)",
            initial_count,
            super::memory_run::gc_fence_snapshot(),
        );

        let t_fanin = std::time::Instant::now();
        let still_hold = std::cell::Cell::new(true);
        let result = (|| -> anyhow::Result<u64> {
            // Decide before the stall drain. A set that is already a tee must not
            // hold the compact lock while stall pairs try to shrink it into AllCold.
            // AllCold omits HotPin segments, and those UTXOs are not in the memory
            // overlay, so a pin forces TeeScan.
            let shutdown_req = self.shutdown_requested.load(Ordering::Acquire);
            let max = compact_max_entries_from_env();
            let fan = disk_fan_in_from_env();
            let fits_allcold = !shutdown_req && {
                let r = self.segments.read();
                let any_hot = r.iter().any(|s| s.has_hot_body());
                let cold: Vec<_> = r.iter().filter(|s| !s.has_hot_body()).collect();
                let cold_entries = cold.iter().map(|s| s.entry_count).sum::<usize>();
                !any_hot && checkpoint_allcold_write_ok(cold.len(), cold_entries, fan, max)
            };
            // dest-bc 91s / ENOSPC: stall pairs only when AllCold will rewrite.
            // TeeScan does not write segments, so it does not need the shrink.
            if fits_allcold && max > 0 {
                for _ in 0..128 {
                    let over = self
                        .segments
                        .read()
                        .iter()
                        .filter(|s| !s.has_hot_body() && s.entry_count > max)
                        .count();
                    if over == 0 {
                        break;
                    }
                    self.do_compact_stall_pair_plain()?;
                    let over_after = self
                        .segments
                        .read()
                        .iter()
                        .filter(|s| !s.has_hot_body() && s.entry_count > max)
                        .count();
                    // Pair of old Adds vs new Deletes can tee 0 (all GC'd / leftover
                    // Deletes). Stopping on wrote==0 left dest-bc middle megas.
                    if over_after >= over {
                        break;
                    }
                }
            }
            let fanin_ms = t_fanin.elapsed().as_millis() as u64;
            let (last, preset) = {
                let r = self.segments.read();
                if r.is_empty() {
                    (CompactScope::TeeScan, Some(Vec::new()))
                } else if shutdown_req && need_tee {
                    // Shutdown snapshot marks the engine dirty after persisting — stream
                    // directly via read-only TeeScan instead of writing throwaway disk
                    // segments and hot-pinning hundreds of MiB right before exiting.
                    (CompactScope::TeeScan, Some(r.iter().cloned().collect()))
                } else {
                    let any_hot = r.iter().any(|s| s.has_hot_body());
                    let cold: Vec<_> = r.iter().filter(|s| !s.has_hot_body()).collect();
                    let cold_entries = cold.iter().map(|s| s.entry_count).sum::<usize>();
                    let total_entries: usize = r.iter().map(|s| s.entry_count).sum();
                    if !any_hot && checkpoint_allcold_write_ok(cold.len(), cold_entries, fan, max) {
                        (CompactScope::AllCold, None)
                    } else if any_hot
                        && (checkpoint_allcold_write_ok(r.len(), total_entries, fan, max)
                            || (r.len() >= 12
                                && max >= 1_000_000
                                && total_entries <= max.saturating_mul(30)))
                    {
                        (CompactScope::AllSegments, None)
                    } else {
                        // Clone while the compact lock is still held. Background
                        // compact may unlink these files after we release it.
                        (CompactScope::TeeScan, Some(r.iter().cloned().collect()))
                    }
                }
            };
            if preset.as_ref().is_some_and(|v| v.is_empty()) {
                return Ok(0);
            }
            if matches!(last, CompactScope::TeeScan) {
                self.is_compacting.store(false, Ordering::Release);
                still_hold.set(false);
                tracing::info!(
                    "[IBD_CKPT_TEE] compact lock released before tee-scan ckpt={} segs={}",
                    checkpoint_height,
                    preset.as_ref().map(|v| v.len()).unwrap_or(0)
                );
            }
            match on_live {
                Some(cb) => self.do_compact_impl(checkpoint_height, cb, fanin_ms, last, preset),
                None => {
                    if matches!(last, CompactScope::AllCold | CompactScope::AllSegments) {
                        let _ = self.do_compact_impl(-1, |_| Ok(()), fanin_ms, last, None)?;
                    }
                    tracing::info!(
                        "[IBD_COMPACT_S0] ckpt={} fanin_ms={} merge_ms=0 sink_ms=0 \
                         seg_pass1_ms=0 bloom_write_ms=0 directory_ms=0 swap_ms=0 \
                         (no piggyback sink)",
                        checkpoint_height,
                        fanin_ms,
                    );
                    Ok(0)
                }
            }
        })();

        self.last_checkpoint_compact_fence
            .store(fence, Ordering::Release);
        // TeeScan handed the lock to the background compacter. Clearing it
        // here would drop a lock that compact now owns.
        if still_hold.get() {
            self.is_compacting.store(false, Ordering::Release);
        }
        result.map(|tee| (tee, cold_segs_at_start))
    }

    /// Compact oldest segments when compactable count ≥ `fan_in` (default 8). Also
    /// fold dest-bc megas (oldest+last oversized GC) when compactable ≥ stall min (`7` @660k).
    /// Safe to call after releasing any memory-age `is_merging` lock.
    pub fn compact_oldest_if_needed(&self) -> anyhow::Result<()> {
        if self.should_yield_background_compact() {
            return Ok(());
        }
        let fan_in = disk_fan_in_from_env();
        let max = compact_max_entries_from_env();
        let len = self.compactable_count();
        let total = self.segments.read().len();
        let oversize = self.has_oversized_cold();
        let min_midband = self.midband_min_compactable(fan_in);
        let hot_ready = self.hot_compact_ready(fan_in, max);
        // HP-M4: 1–3 stay when view_ram_budget==0; with view_ram_budget>0 compact at >=2 cold
        // or when >=fan_in total (including hot-pinned) segments have accumulated.
        if !oversize && len < min_midband && !hot_ready {
            return Ok(());
        }
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let last = LAST_COMPACT_FINISH.load(Ordering::Relaxed);
        if !oversize
            && len < fan_in * 2
            && total < fan_in * 2
            && now.saturating_sub(last) < COMPACT_MIN_INTERVAL_SECS
        {
            return Ok(());
        }
        // CAS: only one compaction runs at a time. Skip if another is in progress —
        // that compaction will re-check after finishing.
        if self
            .is_compacting
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Relaxed)
            .is_err()
        {
            tracing::debug!(
                "DiskIndex: compact deferred (already in progress, compactable={})",
                len
            );
            return Ok(());
        }
        let t0 = std::time::Instant::now();
        let result = self.run_fanin_and_stall_split();
        self.is_compacting.store(false, Ordering::Release);
        let compact_ms = t0.elapsed().as_millis() as u64;
        if let Ok((passes, stall_alls)) = &result
            && (*passes > 0 || *stall_alls > 0)
        {
            tracing::info!(
                "DiskIndex: compact finished passes={} stall_all={} segs_now={} compact_ms={}",
                passes,
                stall_alls,
                self.segments.read().len(),
                compact_ms,
            );
        }
        result.map(|_| ())
    }

    /// dest-bc 7-mega stall: take-all of 144G dest would ENOSPC (65G free). Fold
    /// oldest oversized + last oversized until no mega remains, then fan-in 20M
    /// chunks. dest-bc 01:31Z FanIn of 8×776M is forbidden while oversized; after
    /// 20M-cap drain, fan-in of at-cap chunks with no GC must not rewrite 32×.
    fn run_fanin_and_stall_split(&self) -> anyhow::Result<(u32, u32)> {
        let fan_in = disk_fan_in_from_env();
        let max = compact_max_entries_from_env();
        let mut passes = 0u32;
        let mut stall_alls = 0u32;
        for _ in 0..128 {
            if self.should_yield_background_compact() {
                break;
            }
            if self.has_oversized_cold() {
                let over = self
                    .segments
                    .read()
                    .iter()
                    .filter(|s| !s.has_hot_body() && max > 0 && s.entry_count > max)
                    .count();
                self.do_compact_stall_pair_plain()?;
                stall_alls += 1;
                let over_after = self
                    .segments
                    .read()
                    .iter()
                    .filter(|s| !s.has_hot_body() && max > 0 && s.entry_count > max)
                    .count();
                if over_after >= over {
                    break;
                }
                continue;
            }
            if self.compactable_count() >= fan_in {
                match self.select_cold_fanin_slice(fan_in, max) {
                    Ok((slice, is_young)) => {
                        let (n0, e0) = self.cold_len_and_entries();
                        if is_young {
                            let n_in = slice.len();
                            let entries: usize = slice.iter().map(|s| s.entry_count).sum();
                            let out_chunks = if max == 0 {
                                n_in
                            } else {
                                entries.div_ceil(max)
                            };
                            tracing::info!(
                                "[IBD_FANIN_YOUNG] n_in={} entries={} out_chunks={} segs_before={}",
                                n_in,
                                entries,
                                out_chunks,
                                n0,
                            );
                        }
                        let scope = if is_young {
                            CompactScope::FanInYoung
                        } else {
                            CompactScope::FanIn
                        };
                        self.do_compact_impl(-1, |_| Ok(()), 0, scope, Some(slice))?;
                        self.last_fanin_gc_fence
                            .store(super::memory_run::gc_fence_snapshot(), Ordering::Release);
                        passes += 1;
                        let (n1, e1) = self.cold_len_and_entries();
                        // 8×20M with no GC: n and entries unchanged — dest-bc 7.4 must not
                        // rewrite that 32 times (32 × 160M × 56B). Pre-check should have
                        // skipped; this is the last line of defense.
                        if n1 >= n0 && e1 >= e0 {
                            break;
                        }
                        continue;
                    }
                    Err(Some(skip)) => {
                        tracing::info!(
                            "[IBD_FANIN_PHOTOCOPY_SKIP] n_in={} entries={} cap={} out_chunks={} \
                             fence={} last_fanin_fence={} min_h={} — count-neutral without GC, not running",
                            skip.n_in,
                            skip.entries,
                            skip.cap,
                            skip.out_chunks,
                            skip.fence,
                            skip.last_fence,
                            skip.min_h,
                        );
                        break;
                    }
                    Err(None) => {
                        // Cold segments are split across hot-pinned runs so no single contiguous
                        // cold run reaches `fan_in`; fall through to mid-band compaction.
                        break;
                    }
                }
            }
            break;
        }
        // R-268 358k: 5 overlapping segs sat below fan_in=8 after export GC + re-spill.
        // dest-bc checkpoint compact had already collapsed to 1–2. HP-M4 1–3 stay.
        // Do not chain after a mega stall-pair drain (middle tinies must remain).
        if stall_alls == 0 && !self.should_yield_background_compact() {
            let min = self.midband_min_compactable(fan_in);
            for _ in 0..8 {
                if self.should_yield_background_compact() {
                    break;
                }
                match self.select_cold_midband_slice(min, fan_in, max) {
                    Ok(slice) => {
                        let (n0, e0) = self.cold_len_and_entries();
                        tracing::info!(
                            "DiskIndex: mid-band compact n={} (below fan_in={}, dest-bc 358k 2-seg shape)",
                            slice.len(),
                            fan_in,
                        );
                        self.do_compact_impl(
                            -1,
                            |_| Ok(()),
                            0,
                            CompactScope::AllCold,
                            Some(slice),
                        )?;
                        self.last_fanin_gc_fence
                            .store(super::memory_run::gc_fence_snapshot(), Ordering::Release);
                        passes += 1;
                        let (n1, e1) = self.cold_len_and_entries();
                        if n1 >= n0 && e1 >= e0 {
                            break;
                        }
                    }
                    Err(Some(skip)) => {
                        tracing::info!(
                            "[IBD_FANIN_PHOTOCOPY_SKIP] n_in={} entries={} cap={} out_chunks={} \
                             fence={} last_fanin_fence={} min_h={} — mid-band count-neutral without GC, not running",
                            skip.n_in,
                            skip.entries,
                            skip.cap,
                            skip.out_chunks,
                            skip.fence,
                            skip.last_fence,
                            skip.min_h,
                        );
                        break;
                    }
                    Err(None) => break,
                }
            }
        }
        // Compact accumulated hot-pinned (or mixed hot+cold) segments when total_segs >= fan_in
        // so spent pairs GC promptly and view RAM stays compact (≤ fan_in segs) instead of
        // piling 24–30 uncompacted spills until RAM overflows to cold disk.
        if stall_alls == 0 && !self.should_yield_background_compact() {
            for _ in 0..8 {
                if self.should_yield_background_compact() || !self.hot_compact_ready(fan_in, max) {
                    break;
                }
                let (n0, e0) = self.total_len_and_entries();
                tracing::info!(
                    "DiskIndex: hot-run fan-in compact n={} total_segs={} total_entries={}",
                    fan_in,
                    n0,
                    e0,
                );
                self.do_compact_impl(-1, |_| Ok(()), 0, CompactScope::OldestHotRun, None)?;
                self.last_fanin_gc_fence
                    .store(super::memory_run::gc_fence_snapshot(), Ordering::Release);
                passes += 1;
                let (n1, e1) = self.total_len_and_entries();
                if n1 >= n0 && e1 >= e0 {
                    break;
                }
            }
        }
        Ok((passes, stall_alls))
    }

    /// Skip FanIn when output chunk count cannot fall and GC cannot shrink the inputs.
    ///
    /// 400k apply: 142111092 / 20e6 = 7.11 → 8 files, fence stuck at 180000, nine
    /// 50s photocopies. The leftover after a 20M split is ~2.1M, so "every file
    /// near cap" misses that shape. Load-bearing test: `ceil(sum/cap) >= n_in`.
    ///
    /// GC-can't-help: all input `min_height > fence` (journal entirely above the
    /// snapshot export), or fence equals the last fan-in that already ran.
    /// Unlimited cap (`0`) still 8→1 and is never skipped here.
    fn fanin_photocopy_skip(&self, fan_in: usize, cap: usize) -> Option<FaninPhotocopySkip> {
        self.fanin_photocopy_skip_window(fan_in, cap, false)
    }

    /// `young`: last `fan_in` cold segs. Oldest window is `cold[..fan_in]`.
    fn fanin_window_chunk_stat(
        &self,
        fan_in: usize,
        cap: usize,
        young: bool,
    ) -> Option<(usize, usize, usize)> {
        let r = self.segments.read();
        let cold: Vec<&Arc<DiskSegment>> = r.iter().filter(|s| !s.has_hot_body()).collect();
        if cold.len() < fan_in || fan_in == 0 {
            return None;
        }
        let inputs = if young {
            &cold[cold.len() - fan_in..]
        } else {
            &cold[..fan_in]
        };
        let n_in = inputs.len();
        let entries: usize = inputs.iter().map(|s| s.entry_count).sum();
        let out_chunks = if cap == 0 {
            n_in
        } else {
            entries.div_ceil(cap)
        };
        Some((n_in, entries, out_chunks))
    }

    /// Same predicate as [`Self::fanin_photocopy_skip`], on the oldest or youngest slice.
    fn fanin_photocopy_skip_window(
        &self,
        fan_in: usize,
        cap: usize,
        young: bool,
    ) -> Option<FaninPhotocopySkip> {
        if cap == 0 {
            return None;
        }
        let fence = super::memory_run::gc_fence_snapshot();
        let last = self.last_fanin_gc_fence.load(Ordering::Acquire);
        let r = self.segments.read();
        let cold: Vec<&Arc<DiskSegment>> = r.iter().filter(|s| !s.has_hot_body()).collect();
        if cold.len() < fan_in {
            return None;
        }
        let inputs = if young {
            &cold[cold.len() - fan_in..]
        } else {
            &cold[..fan_in]
        };
        let n_in = inputs.len();
        let entries: usize = inputs.iter().map(|s| s.entry_count).sum();
        let min_h = inputs
            .iter()
            .map(|s| s.height_range().0)
            .min()
            .unwrap_or(i32::MIN);
        let out_chunks = entries.div_ceil(cap);
        if out_chunks < n_in {
            return None;
        }
        let fence_stuck = last != i32::MIN && fence == last;
        let journal_above_fence = min_h > fence;
        if !fence_stuck && !journal_above_fence {
            return None;
        }
        Some(FaninPhotocopySkip {
            n_in,
            entries,
            cap,
            out_chunks,
            fence,
            last_fence: last,
            min_h,
        })
    }

    fn do_compact_plain(&self) -> anyhow::Result<u64> {
        // Plain fan-in: noop sink; ckpt=-1 means ExportTee still visits Adds (legacy).
        self.do_compact_impl(-1, |_| Ok(()), 0, CompactScope::FanIn, None)
    }

    /// dest-bc megas: merge oldest oversized + last oversized (GC + 20M cap). Leaves HotPin.
    fn do_compact_stall_pair_plain(&self) -> anyhow::Result<u64> {
        self.do_compact_impl(-1, |_| Ok(()), 0, CompactScope::OldestAndNewest, None)
    }

    fn do_compact_impl<F>(
        &self,
        checkpoint_height: i32,
        mut on_live: F,
        fanin_ms: u64,
        scope: CompactScope,
        preset: Option<Vec<Arc<DiskSegment>>>,
    ) -> anyhow::Result<u64>
    where
        F: FnMut(OutputKV) -> anyhow::Result<()>,
    {
        let tee_only = matches!(scope, CompactScope::TeeScan);
        // `preset` is the checkpoint tee list, cloned while `is_compacting` was held.
        // Do not re-read `self.segments` for that scan: the lock is already released.
        // Otherwise snapshot cold (non-HotPin) segments; pinned seed/newest stay queryable.
        let to_compact: Vec<Arc<DiskSegment>> = if let Some(preset) = preset {
            preset
        } else {
            let r = self.segments.read();
            let fan = disk_fan_in_from_env();
            // First contiguous run of cold segments: never compact across an
            // intervening hot segment, because inserting the merged output at
            // `insert_pos` would move newer Deletes ahead of the skipped segment's Adds.
            let contiguous_cold: Vec<Arc<DiskSegment>> = r
                .iter()
                .skip_while(|s| s.has_hot_body())
                .take_while(|s| !s.has_hot_body())
                .cloned()
                .collect();
            let cold: Vec<Arc<DiskSegment>> =
                r.iter().filter(|s| !s.has_hot_body()).cloned().collect();
            match scope {
                CompactScope::AllCold => contiguous_cold,
                CompactScope::AllSegments => r.iter().cloned().collect(),
                // Include HotPin segments. Their UTXOs are not in the memory
                // overlay. stream() reads the file; the pin stays for lookups.
                CompactScope::TeeScan => r.iter().cloned().collect(),
                CompactScope::FanIn | CompactScope::FanInYoung => {
                    if contiguous_cold.len() < fan {
                        Vec::new()
                    } else if matches!(scope, CompactScope::FanInYoung) {
                        contiguous_cold[contiguous_cold.len() - fan..].to_vec()
                    } else {
                        contiguous_cold[..fan].to_vec()
                    }
                }
                CompactScope::OldestHotRun => {
                    let cap = compact_max_entries_from_env();
                    let pressured = self.hot_view_ram_pressured(&r);
                    if let Some((start, end)) = Self::oldest_hot_run_range(&r, fan, cap, pressured)
                    {
                        r[start..end].to_vec()
                    } else {
                        Vec::new()
                    }
                }
                CompactScope::OldestAndNewest => {
                    let max = compact_max_entries_from_env();
                    let counts: Vec<usize> = cold.iter().map(|s| s.entry_count).collect();
                    match stall_pair_indices(&counts, max) {
                        Some((i, j)) if i != j => {
                            vec![cold[i].clone(), cold[j].clone()]
                        }
                        _ => Vec::new(),
                    }
                }
            }
        };
        // Never photocopy a single cold segment (`20M -> 20M, GC'd 0` burned 98.5s live
        // at 322k when a hot segment split the cold run into a lone leading cold segment).
        // `TeeScan` (checkpoint export) is the only scope allowed on 1 segment.
        let min_inputs = if tee_only || checkpoint_height >= 0 {
            1
        } else {
            2
        };
        if to_compact.len() < min_inputs {
            return Ok(0);
        }

        let total_in: usize = to_compact.iter().map(|s| s.entry_count).sum();
        tracing::info!(
            "DiskIndex: compacting {} segments ({} entries total)...",
            to_compact.len(),
            total_in,
        );

        // ── Streaming k-way merge with GC ────────────────────────────────────
        //
        // Peak memory is now O(bloom_filter) ≈ 300 MB regardless of input size.
        //
        // Previously: load all entries from every segment into RAM, then merge.
        //   8 segs × 30 M entries × 56 B = 13 GB  (OOM, or worse during Vec doubling).
        //
        // Now: one SegmentReader per segment (~500 KB buffers total), k-way merge
        // entry-by-entry, GC applied per-key-group, survivors streamed directly to the
        // output file via DiskSegment::write_from_iter.  No output Vec is ever
        // accumulated; the bloom filter (~300 MB for 200 M entries) is the only
        // significant allocation.  Vec-doubling OOMs are permanently eliminated.

        // ── GcMergeIter: k-way merge + GC, streaming to disk ─────────────────
        //
        // Processes one key group at a time (at most 2 entries: one Add, one Delete).
        // Survivors are streamed directly to the output file via write_from_iter.
        // No large Vec is ever accumulated — peak RAM is the bloom filter alone (~300 MB).

        struct GcMergeIter {
            readers: Vec<super::disk_segment::SegmentReader>,
            fence: i32,
            lookahead: Option<OutputKV>, // one-slot buffer for key-group handling
            out_buf: VecDeque<OutputKV>, // at most 2 entries (one key group)
            exhausted: bool,
        }

        impl GcMergeIter {
            /// Pop the globally minimum entry from all readers (plus lookahead).
            fn pop_raw(&mut self) -> Option<OutputKV> {
                if let Some(e) = self.lookahead.take() {
                    return Some(e);
                }
                let mut min_e: Option<OutputKV> = None;
                let mut min_i = 0usize;
                for (i, r) in self.readers.iter_mut().enumerate() {
                    match r.peek() {
                        Ok(Some(h)) if min_e.is_none_or(|m| h < m) => {
                            min_e = Some(h);
                            min_i = i;
                        }
                        Err(e) => {
                            tracing::warn!("GcMergeIter: read error on segment {i}: {e:#}");
                            return None;
                        }
                        _ => {}
                    }
                }
                if min_e.is_some()
                    && let Err(e) = self.readers[min_i].advance()
                {
                    tracing::warn!("GcMergeIter: advance error: {e:#}");
                    return None;
                }
                min_e
            }

            /// Collect all entries for the key group starting at `first`, apply GC,
            /// push survivors to `out_buf`.
            fn process_group(&mut self, first: OutputKV) {
                let key = first.key;
                // Collect up to 4 entries for this key (normally 1-2).
                let mut group = [None::<OutputKV>; 4];
                group[0] = Some(first);
                let mut count = 1usize;
                loop {
                    match self.pop_raw() {
                        Some(e) if e.key == key && count < 4 => {
                            group[count] = Some(e);
                            count += 1;
                        }
                        other => {
                            self.lookahead = other; // save non-key entry (or None)
                            break;
                        }
                    }
                }
                // Apply GC per the same rules as MemoryRun::merge.
                match count {
                    1 => {
                        // Single entry — keep unconditionally.
                        self.out_buf.push_back(group[0].unwrap());
                    }
                    2 => {
                        let a = group[0].unwrap();
                        let b = group[1].unwrap();
                        // Sort order: key ASC, height DESC, Add before Delete for same h.
                        // Case 1: same-height Add + Delete  →  [Add(h), Delete(h)]
                        // Case 2: cross-height Delete + Add  →  [Delete(hd), Add(ha)] hd>ha
                        if a.is_add() && b.is_delete() && a.height() == b.height() {
                            // Created and spent in one block: dead at the end of that block.
                        } else if a.is_delete()
                            && b.is_add()
                            && a.height() > b.height()
                            && !super::memory_run::delete_is_at_or_below_fence(
                                a.height(),
                                self.fence,
                            )
                        {
                            // Spend is after the stored fence, or no fence is stored yet.
                            self.out_buf.push_back(a);
                            self.out_buf.push_back(b);
                        } else if !(a.is_delete() && b.is_add() && a.height() > b.height()) {
                            // Unexpected ordering — keep both defensively.
                            self.out_buf.push_back(a);
                            self.out_buf.push_back(b);
                        }
                    }
                    _ => {
                        // More than 2 entries for the same key (shouldn't happen in a
                        // valid UTXO index). Keep all defensively.
                        for slot in group.iter().take(count) {
                            if let Some(e) = *slot {
                                self.out_buf.push_back(e);
                            }
                        }
                    }
                }
            }
        }

        impl Iterator for GcMergeIter {
            type Item = OutputKV;

            fn next(&mut self) -> Option<OutputKV> {
                // Drain buffered output from the last key group first.
                if let Some(e) = self.out_buf.pop_front() {
                    return Some(e);
                }
                if self.exhausted {
                    return None;
                }
                // Fetch the first entry of the next key group.
                loop {
                    let first = match self.pop_raw() {
                        Some(e) => e,
                        None => {
                            self.exhausted = true;
                            return None;
                        }
                    };
                    self.process_group(first);
                    if let Some(e) = self.out_buf.pop_front() {
                        return Some(e);
                    }
                    // Group was fully GC'd — continue to next key.
                }
            }
        }

        let readers: Vec<super::disk_segment::SegmentReader> =
            to_compact.iter().map(|s| s.stream()).collect();
        let fence = super::memory_run::gc_fence_snapshot();

        let merge_iter = GcMergeIter {
            readers,
            fence,
            lookahead: None,
            out_buf: VecDeque::with_capacity(4),
            exhausted: false,
        };

        struct ExportTee<I, F> {
            inner: I,
            ckpt: i32,
            on_live: F,
            /// Shared with caller: first piggyback sink failure (e.g. MDB_MAP_FULL).
            /// When set, iteration stops so compact does not spin for hours while writes fail.
            sink_err: std::sync::Arc<std::sync::Mutex<Option<anyhow::Error>>>,
            merge_ns: std::sync::Arc<AtomicU64>,
            sink_ns: std::sync::Arc<AtomicU64>,
            tee_merged: std::sync::Arc<AtomicU64>,
        }

        impl<I, F> Iterator for ExportTee<I, F>
        where
            I: Iterator<Item = OutputKV>,
            F: FnMut(OutputKV) -> anyhow::Result<()>,
        {
            type Item = OutputKV;

            fn next(&mut self) -> Option<Self::Item> {
                if self.sink_err.lock().ok()?.is_some() {
                    return None;
                }
                let t_merge = std::time::Instant::now();
                let e = self.inner.next()?;
                self.merge_ns
                    .fetch_add(t_merge.elapsed().as_nanos() as u64, Ordering::Relaxed);
                if e.is_add() && e.id != 0 && (self.ckpt < 0 || e.height() <= self.ckpt) {
                    let t_sink = std::time::Instant::now();
                    let sink_res = (self.on_live)(e);
                    self.sink_ns
                        .fetch_add(t_sink.elapsed().as_nanos() as u64, Ordering::Relaxed);
                    if let Err(err) = sink_res {
                        tracing::error!(
                            "checkpoint piggyback export sink failed — aborting compact: {err:#}"
                        );
                        if let Ok(mut g) = self.sink_err.lock() {
                            *g = Some(err);
                        }
                        return None;
                    }
                    self.tee_merged.fetch_add(1, Ordering::Relaxed);
                }
                Some(e)
            }
        }

        // Stream survivors to one or more segment files (dest-bc compact-output cap).
        let sink_err = std::sync::Arc::new(std::sync::Mutex::new(None));
        super::disk_segment::reset_write_from_iter_stats();
        let merge_ns = std::sync::Arc::new(AtomicU64::new(0));
        let sink_ns = std::sync::Arc::new(AtomicU64::new(0));
        let tee_merged = std::sync::Arc::new(AtomicU64::new(0));
        let compact_max = compact_max_entries_from_env();
        let chunk_max = if compact_max == 0 {
            usize::MAX
        } else {
            compact_max
        };
        if tee_only {
            let iter = ExportTee {
                inner: merge_iter,
                ckpt: checkpoint_height,
                on_live,
                sink_err: std::sync::Arc::clone(&sink_err),
                merge_ns: std::sync::Arc::clone(&merge_ns),
                sink_ns: std::sync::Arc::clone(&sink_ns),
                tee_merged: std::sync::Arc::clone(&tee_merged),
            };
            for _ in iter {}
            if let Some(err) = sink_err.lock().ok().and_then(|mut g| g.take()) {
                return Err(err.context(
                    "piggyback export sink failed during dest-bc tee-scan (often MDB_MAP_FULL)",
                ));
            }
            let tee = tee_merged.load(Ordering::Relaxed);
            tracing::info!(
                "[IBD_COMPACT_S0] ckpt={} fanin_ms={} merge_ms={} sink_ms={} \
                 dest-bc tee-scan (no AllCold write, {} entries in {} segs) tee_merged={}",
                checkpoint_height,
                fanin_ms,
                merge_ns.load(Ordering::Relaxed) / 1_000_000,
                sink_ns.load(Ordering::Relaxed) / 1_000_000,
                total_in,
                to_compact.len(),
                tee,
            );
            return Ok(tee);
        }
        note_compact_write_input(total_in);
        let mut new_segs: Vec<Arc<DiskSegment>> = Vec::new();
        {
            let iter = ExportTee {
                inner: merge_iter,
                ckpt: checkpoint_height,
                on_live,
                sink_err: std::sync::Arc::clone(&sink_err),
                merge_ns: std::sync::Arc::clone(&merge_ns),
                sink_ns: std::sync::Arc::clone(&sink_ns),
                tee_merged: std::sync::Arc::clone(&tee_merged),
            };
            let mut peekable = iter.peekable();
            while peekable.peek().is_some() {
                let idx = self.next_idx.fetch_add(1, Ordering::Relaxed);
                let cap = if chunk_max == usize::MAX {
                    total_in.max(1)
                } else {
                    chunk_max
                };
                match DiskSegment::write_from_iter(
                    &self.seg_dir,
                    idx,
                    cap,
                    peekable.by_ref().take(chunk_max),
                ) {
                    Ok(seg) => {
                        if seg.entry_count == 0 {
                            let _ = std::fs::remove_file(&seg.path);
                            break;
                        }
                        new_segs.push(Arc::new(seg));
                    }
                    Err(e) => {
                        for s in &new_segs {
                            let _ = std::fs::remove_file(&s.path);
                        }
                        return Err(e);
                    }
                }
            }
        };
        let merge_ns = merge_ns.load(Ordering::Relaxed);
        let sink_ns = sink_ns.load(Ordering::Relaxed);
        if let Some(err) = sink_err.lock().ok().and_then(|mut g| g.take()) {
            for seg in &new_segs {
                let _ = std::fs::remove_file(&seg.path);
            }
            return Err(err.context(
                "piggyback export sink failed during disk compact (often MDB_MAP_FULL — \
                 grow LMDB map / free freelist before Phase 3)",
            ));
        }

        let total_out: usize = new_segs.iter().map(|s| s.entry_count).sum();
        let (seg_pass1_ms, directory_ms) = super::disk_segment::take_write_from_iter_stats();
        let merge_ms = merge_ns / 1_000_000;
        let sink_ms = sink_ns / 1_000_000;
        let bloom_write_ms = seg_pass1_ms.saturating_sub(merge_ms + sink_ms);

        // Atomically swap old segments for the new merged chunk(s).
        let t_swap = std::time::Instant::now();
        let published_segs = new_segs.clone();
        {
            let mut w = self.segments.write();
            let segs = Arc::make_mut(&mut *w);
            let compact_ptrs: std::collections::HashSet<*const DiskSegment> =
                to_compact.iter().map(Arc::as_ptr).collect();
            let insert_pos = segs
                .iter()
                .position(|s| compact_ptrs.contains(&Arc::as_ptr(s)))
                .unwrap_or(0);
            segs.retain(|s| !compact_ptrs.contains(&Arc::as_ptr(s)));
            for (i, seg) in new_segs.into_iter().enumerate() {
                segs.insert(insert_pos + i, seg);
            }
        }

        // Delete old segment files and drop `to_compact` before caching new
        // compacted bodies in view RAM so old handles/buffers are released first.
        let freed_hot_bytes: usize = to_compact
            .iter()
            .filter(|s| s.has_hot_body())
            .map(|s| s.body_bytes())
            .sum();
        let mut to_unlink_now = Vec::with_capacity(to_compact.len());
        {
            let prot = self.protected_segments.lock();
            let mut deferred = self.deferred_unlink.lock();
            for seg in &to_compact {
                let is_protected = seg
                    .path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|name| prot.contains(name));
                if is_protected {
                    deferred.push(seg.path.clone());
                } else {
                    to_unlink_now.push(seg.path.clone());
                }
            }
        }
        for path in &to_unlink_now {
            if let Err(e) = std::fs::remove_file(path) {
                tracing::warn!("DiskIndex: could not remove old segment {:?}: {e}", path);
            }
        }
        drop(to_compact);
        // Wave 17: purge jemalloc dirty pages when compaction drops ≥64 MiB of hot
        // bodies so live `/proc/self/status` `RssAnon` reflects the true freed RAM
        // before deciding whether to pin compacted segments — and pass `0` for
        // `freed_hot_bytes` so already-dropped segments are never double-counted.
        if freed_hot_bytes >= 64 * 1024 * 1024 {
            crate::node::parallel_ibd::memory::purge_jemalloc_arenas();
        }

        let view_budget = if self.shutdown_requested.load(Ordering::Acquire) {
            0
        } else {
            self.view_ram_budget_bytes.load(Ordering::Relaxed)
        };
        let mut batch_cached_bytes = 0usize;
        for seg in &published_segs {
            if seg.entry_count == 0 || seg.has_hot_body() {
                continue;
            }
            let seg_bytes = seg.body_bytes();
            // Stop once this compaction batch has already filled the view-RAM budget
            // instead of evicting segments we just loaded milliseconds ago.
            if view_budget == 0 || batch_cached_bytes.saturating_add(seg_bytes) > view_budget {
                break;
            }
            let reserved = if checkpoint_height >= 0 {
                self.reserve_view_ram_for_segment(seg_bytes, Some(Arc::as_ptr(seg)))
            } else {
                self.reserve_view_ram_without_evicting(seg_bytes, 0)
            };
            if !reserved {
                break;
            }
            let t_load = std::time::Instant::now();
            match seg.attach_hot_body_from_disk() {
                Ok(()) => {
                    batch_cached_bytes = batch_cached_bytes.saturating_add(seg_bytes);
                    tracing::info!(
                        "DiskIndex: compacted segment cached in view RAM (entries={}, mb={:.1}, load_ms={}, mmap={})",
                        seg.entry_count,
                        seg_bytes as f64 / (1024.0 * 1024.0),
                        t_load.elapsed().as_millis(),
                        super::disk_segment::hot_body_mmap_from_env(),
                    );
                }
                Err(e) => {
                    tracing::warn!(
                        "DiskIndex: compacted segment view-RAM load failed (entries={}): {e:#} — staying on pread",
                        seg.entry_count,
                    );
                }
            }
        }
        // Opportunistically re-promote any existing cold segments (newest-first) if GC
        // compaction freed view-RAM headroom, so transient spills never stay permanently cold.
        // Wave 16: prioritize segment compaction when segment backlog is high (`> 16` total
        // segments or another fan-in batch is already ready) and cap re-promotion per pass
        // at 512 MiB so the single compaction thread cannot stall for minutes re-reading
        // evicted segments while new spills pile up behind it.
        const MAX_REPROMOTE_BYTES_PER_PASS: usize = 512 * 1024 * 1024;
        if view_budget > 0 {
            let current_segs = Arc::clone(&*self.segments.read());
            let backlog_high =
                current_segs.len() > 16 || self.compactable_count() >= disk_fan_in_from_env();
            if !backlog_high {
                let mut repromoted_bytes = 0usize;
                for seg in current_segs.iter().rev() {
                    if seg.entry_count == 0 || seg.has_hot_body() {
                        continue;
                    }
                    let seg_bytes = seg.body_bytes();
                    if repromoted_bytes > 0
                        && repromoted_bytes.saturating_add(seg_bytes) > MAX_REPROMOTE_BYTES_PER_PASS
                    {
                        break;
                    }
                    if !self.reserve_view_ram_without_evicting(seg_bytes, 0) {
                        continue;
                    }
                    let t_load = std::time::Instant::now();
                    match seg.attach_hot_body_from_disk() {
                        Ok(()) => {
                            repromoted_bytes = repromoted_bytes.saturating_add(seg_bytes);
                            tracing::info!(
                                "DiskIndex: cold segment re-promoted to view RAM (entries={}, mb={:.1}, load_ms={}, mmap={})",
                                seg.entry_count,
                                seg_bytes as f64 / (1024.0 * 1024.0),
                                t_load.elapsed().as_millis(),
                                super::disk_segment::hot_body_mmap_from_env(),
                            );
                        }
                        Err(e) => {
                            tracing::warn!(
                                "DiskIndex: cold segment view-RAM re-promotion failed (entries={}): {e:#}",
                                seg.entry_count,
                            );
                        }
                    }
                }
            }
        }
        let swap_ms = t_swap.elapsed().as_millis() as u64;

        if checkpoint_height >= 0 {
            tracing::info!(
                "[IBD_COMPACT_S0] ckpt={} fanin_ms={} merge_ms={} sink_ms={} \
                 seg_pass1_ms={} bloom_write_ms={} directory_ms={} swap_ms={} \
                 entries_in={} entries_out={}",
                checkpoint_height,
                fanin_ms,
                merge_ms,
                sink_ms,
                seg_pass1_ms,
                bloom_write_ms,
                directory_ms,
                swap_ms,
                total_in,
                total_out,
            );
        }

        tracing::info!(
            "DiskIndex: compaction done — {total_in} entries in, {total_out} out (GC'd {})",
            total_in.saturating_sub(total_out),
        );
        LAST_COMPACT_FINISH.store(
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs(),
            Ordering::Relaxed,
        );
        Ok(tee_merged.load(Ordering::Relaxed))
    }

    /// Batch query all disk segments (newest-to-oldest) for unresolved keys.
    ///
    /// Only called for keys with `ids[i] == OutputId::MAX` after all memory ages.
    /// Keys with `OUTPUT_ID_DELETED` are skipped (already resolved as spent in memory).
    pub fn batch_query(&self, keys: &[[u8; 36]], ids: &mut [OutputId], before: i32) {
        thread_local! {
            static TLS_DISK_UNRESOLVED: std::cell::RefCell<Vec<usize>> =
                const { std::cell::RefCell::new(Vec::new()) };
        }
        TLS_DISK_UNRESOLVED.with(|cell| {
            let mut unresolved = cell.borrow_mut();
            unresolved.clear();
            unresolved.extend(
                ids.iter()
                    .enumerate()
                    .filter_map(|(idx, &id)| (id == OutputId::MAX).then_some(idx)),
            );
            self.batch_query_indexed(keys, ids, &mut unresolved, before);
        });
    }

    /// Indexed batch query across pending spills and disk segments (newest-to-oldest),
    /// visiting only indices in `unresolved` and compacting `unresolved` in-place.
    ///
    /// Eliminates per-segment `ids.contains(&OutputId::MAX)` scans and per-call
    /// `Vec<&DiskSegment>` heap allocations.
    pub fn batch_query_indexed(
        &self,
        keys: &[[u8; 36]],
        ids: &mut [OutputId],
        unresolved: &mut Vec<usize>,
        before: i32,
    ) {
        debug_assert_eq!(keys.len(), ids.len());
        // F5a: attribute pread fan-out for HOTPATH timers (reset every query).
        super::disk_segment::reset_disk_io_stats();
        // Skip segment lookup when all keys are already resolved (none remaining as MAX).
        if !unresolved.is_empty() {
            // HP-M3: pending async spills are newer than on-disk segments — query first.
            {
                let pending = self.pending_spills.read();
                for run in pending.iter().rev() {
                    if unresolved.is_empty() {
                        break;
                    }
                    run.batch_lookup_indexed(keys, ids, unresolved, 0, before);
                }
            }
            if !unresolved.is_empty() {
                let snapshot = Arc::clone(&*super::timed_segments_read(&self.segments));

                // Query newest-to-oldest directly over `snapshot` (no temporary Vec alloc):
                // last segment first (most recent overflow data). Hot segments resolve
                // immediately in RAM (shrinking `unresolved` before cold I/O), while
                // contiguous runs of >= 2 cold segments execute in ONE cross-segment
                // `io_uring` batch instead of N sequential NVMe round-trips.
                let mut end = snapshot.len();
                while end > 0 && !unresolved.is_empty() {
                    let newest_idx = end - 1;
                    if snapshot[newest_idx].is_cold_uring_eligible() {
                        let mut start = newest_idx;
                        while start > 0 && snapshot[start - 1].is_cold_uring_eligible() {
                            start -= 1;
                        }
                        if end - start >= 2 {
                            if let Err(e) = DiskSegment::batch_lookup_cold_multi_rev_indexed(
                                &snapshot[start..end],
                                keys,
                                ids,
                                unresolved,
                                0,
                                before,
                            ) {
                                tracing::error!("DiskIndex: cross-segment read error: {}", e);
                            }
                            end = start;
                            continue;
                        }
                    }
                    if let Err(e) =
                        snapshot[newest_idx].batch_lookup_indexed(keys, ids, unresolved, 0, before)
                    {
                        tracing::error!("DiskIndex: segment read error: {}", e);
                        // Continue — partial results are better than none.
                    }
                    end = newest_idx;
                }
            }
        }

        // Always normalize OUTPUT_ID_DELETED → OutputId::MAX for callers, even when the
        // segment lookup was skipped. Callers (SpendSession) filter MAX as "not found";
        // a spent-in-memory sentinel must not reach UtxoTable::fetch.
        use super::types::OUTPUT_ID_DELETED;
        for id in ids.iter_mut() {
            if *id == OUTPUT_ID_DELETED {
                *id = OutputId::MAX;
            }
        }
    }

    /// Total approximate resident bytes for in-RAM bloom filters + directories across all segments.
    pub fn bloom_bytes_total(&self) -> usize {
        self.segments.read().iter().map(|s| s.ram_bytes()).sum()
    }

    /// Call `f` with a snapshot of all segments (oldest-to-newest) for scanning.
    ///
    /// Used by `UtxoIndex::scan_all_live` and `scan_live_at_height` for checkpoint exports.
    ///
    /// **Critical**: the read lock is released **before** calling `f`. Checkpoint exports
    /// hold `with_segments` for minutes; if the read lock were held throughout, compacter
    /// threads trying to push evicted segments (`push_run` → write lock) would block
    /// indefinitely, allowing age-3 to accumulate unbounded frozen runs (40+ GB of RSS).
    ///
    /// Safety: `Arc<DiskSegment>` keeps each segment file open even if compaction removes
    /// its path entry — callers must use `seg.read_all_entries()` (existing `Arc<File>`
    /// handle) rather than `File::open(&seg.path)` to avoid TOCTOU races.
    pub fn with_segments<F>(&self, f: F)
    where
        F: FnOnce(&[Arc<DiskSegment>]),
    {
        // Clone the Vec<Arc<DiskSegment>> (cheap: only Arc refcount bumps) then drop the guard.
        let snapshot = Arc::clone(&*self.segments.read());
        f(snapshot.as_slice());
    }
}

impl std::fmt::Debug for DiskIndex {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DiskIndex")
            .field("seg_dir", &self.seg_dir)
            .field("segment_count", &self.segment_count())
            .finish()
    }
}

#[cfg(test)]
#[path = "disk_index_tests.rs"]
mod tests;
