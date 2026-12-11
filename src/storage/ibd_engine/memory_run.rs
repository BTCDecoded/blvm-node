//! `MemoryRun`: sorted, immutable-once-built slice of `OutputKV` with bloom + directory acceleration.
//!
//! Core read path for the IBD UTXO engine: sorted runs with bloom and directory acceleration.
//!
//! ## Acceleration structures
//! - **`Directory`**: prefix index → narrows binary search to ~4KB per bucket.
//! - **`BloomFilter`**: blocked bloom, 7 probes, ~12 bits/entry, ~1% FPR.
//!
//! ## Parallelism
//! `batch_lookup` uses rayon only when `keys.len() >= RAYON_BATCH_THRESHOLD`. Below that,
//! pool steal/pin overhead dominated early-height IBD (~300 BPS); sequential is faster.

use super::types::{OUTPUT_ID_DELETED, OutputId, OutputKV, OutputKey};
use std::sync::Arc;
use std::sync::atomic::{AtomicI32, AtomicI64, AtomicUsize, Ordering};

/// Live MemoryRun instance count (including the mutable tip). Counts the MemoryRun struct itself,
/// NOT the Arc wrapper. Incremented in build/build_presorted/new_mutable, decremented in Drop.
/// Using AtomicI64 so underflow is visible as a negative number (previous AtomicUsize wrapped).
pub static MEMORY_RUN_LIVE: AtomicI64 = AtomicI64::new(0);
/// Cumulative MemoryRun builds (for rate logging). Never decremented.
pub static MEMORY_RUN_TOTAL: AtomicUsize = AtomicUsize::new(0);

/// Below this key count, `batch_lookup` runs sequentially (rayon overhead >> work).
pub(super) const RAYON_BATCH_THRESHOLD: usize = 64;
/// Below this length, external-key sorts use `sort_unstable` instead of `par_sort_unstable`.
pub(super) const RAYON_SORT_THRESHOLD: usize = 128;

/// Default off: IBD already runs `N` concurrent validation workers across blocks, so nested
/// Rayon `par_iter`/`par_sort` per `MemoryRun` (~2,000 dispatches/sec) oversubscribes the
/// global pool and inflates `ages_ms` ~5x vs serial `DiskSegment::batch_lookup_hot`.
/// Opt in via `BLVM_IBD_QUERY_RAYON=1` for single-worker microbenches.
pub(super) fn query_rayon_enabled() -> bool {
    static CACHED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *CACHED.get_or_init(|| {
        matches!(
            std::env::var("BLVM_IBD_QUERY_RAYON")
                .ok()
                .as_deref()
                .map(str::trim),
            Some("1") | Some("true") | Some("yes") | Some("on")
        )
    })
}

/// Sort output keys for batch_query; parallel only when `BLVM_IBD_QUERY_RAYON=1` and large.
#[inline]
pub(super) fn sort_external_keys(keys: &mut [OutputKey]) {
    #[cfg(feature = "rayon")]
    {
        if keys.len() >= RAYON_SORT_THRESHOLD && query_rayon_enabled() {
            use rayon::prelude::*;
            keys.par_sort_unstable();
        } else {
            keys.sort_unstable();
        }
    }
    #[cfg(not(feature = "rayon"))]
    keys.sort_unstable();
}

/// GC fence for cross-checkpoint Add+Delete pair cancellation.
///
/// Starts at `i32::MAX`. No finite fence has been stored yet.
/// `advance_gc_fence_to` and `advance_gc_fence_between_exports` use `fetch_max`
/// and cannot leave `MAX`. `set_gc_fence` is the store. An export that never
/// starts leaves the fence at `MAX`.
///
/// `MAX` means no finite fence yet. It does not mean the oldest fan-in window
/// will shrink: that window does not contain Deletes that live in younger segments.
///
/// Once `set_gc_fence` has stored a checkpoint height, compaction may cancel an
/// Add+Delete pair only when `Delete.height <= fence`.
static CHECKPOINT_GC_FENCE: AtomicI32 = AtomicI32::new(i32::MAX);

/// Update the GC fence to `checkpoint_height`.
///
/// Call this **before** calling `run_checkpoint_export_replace` for the given height.
/// Any concurrent or future GC merge will refuse to cancel pairs where
/// `Delete.height > checkpoint_height`, keeping those Add entries visible to the
/// concurrent `scan_live_at_height(checkpoint_height)`.
pub fn set_gc_fence(checkpoint_height: i32) {
    CHECKPOINT_GC_FENCE.store(checkpoint_height, Ordering::Release);
    note_gc_fence_high_water(checkpoint_height);
    tracing::debug!(
        "IBD engine GC fence set to {} — cross-checkpoint GC disabled for Delete > {}",
        checkpoint_height,
        checkpoint_height
    );
}

/// Monotonically advance the GC fence during gap replay (export deferred to tip).
///
/// Without this, `CHECKPOINT_GC_FENCE` stays at the last export height while validation
/// runs millions of blocks ahead — disk compactions merge Add-only segments with `GC'd 0`
/// (15–30 s stalls, no space benefit). Advancing the fence lets compactions cancel spent
/// pairs for validated heights. Safe on SIGKILL: resume still re-seeds from last export.
pub fn advance_gc_fence_to(height: i32) {
    if height <= 0 {
        return;
    }
    let prev = CHECKPOINT_GC_FENCE.fetch_max(height, Ordering::AcqRel);
    note_gc_fence_high_water(height);
    if height > prev {
        tracing::info!(
            "IBD engine GC fence advanced {} → {} (gap replay — disk/memory compaction may GC spent pairs)",
            prev,
            height
        );
    }
}

/// Read the current GC fence value. Used by disk-level compaction to apply the
/// same GC rules as memory-level merges.
pub fn gc_fence_snapshot() -> i32 {
    CHECKPOINT_GC_FENCE.load(Ordering::Acquire)
}

/// A spend may cancel its create only after a checkpoint height has been stored
/// and the spend is at or below that height.
///
/// `i32::MAX` is the initial fence: no checkpoint has been stored. Comparing
/// `delete_height <= i32::MAX` is true for every block, so that value must not
/// cancel pairs.
#[inline]
pub fn delete_is_at_or_below_fence(delete_height: i32, fence: i32) -> bool {
    fence != i32::MAX && delete_height <= fence
}

/// Highest **finite** fence ever applied in this process (`i32::MAX` = "no fence" is not
/// recorded). Pairs with `Delete.height <= high_water` may already be gone, so no snapshot
/// may ever be labelled **below** this height — the export scheduler checks it (R-352).
static GC_FENCE_HIGH_WATER: AtomicI32 = AtomicI32::new(0);

fn note_gc_fence_high_water(height: i32) {
    if height > 0 && height != i32::MAX {
        GC_FENCE_HIGH_WATER.fetch_max(height, Ordering::AcqRel);
    }
}

/// See [`GC_FENCE_HIGH_WATER`]. `0` when no finite fence was ever set.
pub fn gc_fence_high_water() -> i32 {
    GC_FENCE_HIGH_WATER.load(Ordering::Acquire)
}

/// Next scheduled checkpoint height (`last_exported + interval`), published by the export
/// thread every tick. The between-export fence advance never passes it, so a lagged or
/// refused-and-retried export at that height still finds every Add it needs (R-351: every
/// export ran 20k behind validation via LAG_EXEMPT; with a 100k interval a refused persist
/// would otherwise retry below the high-water forever and the thread could never exit).
static NEXT_CHECKPOINT_TARGET: AtomicI32 = AtomicI32::new(0);

pub fn set_next_checkpoint_target(height: i32) {
    NEXT_CHECKPOINT_TARGET.store(height.max(0), Ordering::Release);
}

pub fn next_checkpoint_target() -> i32 {
    NEXT_CHECKPOINT_TARGET.load(Ordering::Acquire)
}

/// R-352: let the fence follow validation **between** exports, not only during gap replay.
///
/// With exports 100k apart (`BLVM_IBD_CHECKPOINT_INTERVAL`), a fence parked at the last
/// export height means every spend after it is un-GC-able: memory merges and disk
/// compactions report `GC'd 0`, the cold journal grows toward
/// `CHECKPOINT_COMPACT_INPUT_TARGET` and the journal scaler drags the interval back to 10k.
/// Advancing to the validated height is safe **only while no export scan is running** —
/// the caller passes that (`IBD_CHECKPOINT_EXPORT_ACTIVE`); during a scan the fence must
/// stay at the checkpoint height so Adds live at `ckpt` but spent later survive the scan.
/// The next export must then be labelled at or above [`gc_fence_high_water`].
pub fn advance_gc_fence_between_exports(height: i32, export_active: bool) -> bool {
    if export_active || height <= 0 {
        return false;
    }
    // Clamp to the next scheduled checkpoint; unknown target (thread not ticked yet) → wait.
    let target = next_checkpoint_target();
    if target <= 0 {
        return false;
    }
    let height = height.min(target);
    let prev = CHECKPOINT_GC_FENCE.fetch_max(height, Ordering::AcqRel);
    note_gc_fence_high_water(height);
    if height > prev {
        tracing::info!(
            "IBD engine GC fence advanced {} → {} (between exports — compaction may GC spent pairs)",
            prev,
            height
        );
        true
    } else {
        false
    }
}

// ─── Directory ───────────────────────────────────────────────────────────────

/// Prefix index that narrows binary search from O(n) to O(bucket_size).
///
/// Stores one start offset per `1 << prefix_bits` prefix buckets.
/// `lookup_range` returns a `[lo, hi)` slice of `entries` containing all keys with the
/// given prefix — limiting binary search to ~4 KB of entries.
#[derive(Debug, Clone)]
pub struct Directory {
    /// `buckets[b]` = first index in entries[] where normalized prefix == b.
    /// Length = num_buckets + 1.
    buckets: Vec<u32>,
    min_prefix: u32,
    max_prefix: u32,
    shift: u32,
}

/// Ceiling on directory prefix bits — a **RAM bound**, not a sizing policy.
///
/// `directory_prefix_bits` self-sizes to ~85 entries per bucket; this only caps how far
/// it may go. Whenever the cap binds, bucket width — and therefore bytes pread per point
/// lookup — grows linearly with segment size.
///
/// **20 was still binding.** R-273 live 340–370k averaged **29.9 KiB per pread** (max 273
/// KiB) against the ~4.7 KB design target, which is 587 GB read between 180k and 370k and
/// 1.13 GB/s sustained through the last band. Synthetic sweep at 100M entries in one
/// segment, varying only this ceiling:
///
/// | bits | KiB/pread | disk_ms | directory RAM |
/// |------|-----------|---------|---------------|
/// | 16   | 83.5      | 11.5    | 0.25 MiB      |
/// | 18   | 20.9      |  4.1    | 1 MiB         |
/// | 20   |  5.2      |  2.3    | 4 MiB         |
/// | 21   |  2.6      |  1.4    | 8 MiB         |
///
/// Every bit halves bytes read. 24 lets the formula self-size to ~1.4B entries and costs
/// at most 64 MiB per mega segment (4 B per bucket); only mega segments ever reach it.
///
/// Safe to change: `prefix_bits` is derived from `entry_count` on every directory build,
/// including segment load, and is never persisted.
pub(crate) const DIRECTORY_PREFIX_BITS_MAX: u32 = 20;

/// Sweep override for [`DIRECTORY_PREFIX_BITS_MAX`] (`BLVM_IBD_DIR_PREFIX_BITS_MAX`).
///
/// Safe to retune: `prefix_bits` is **derived** from `entry_count` every time a
/// directory is built, including [`Directory::build_streaming`] on segment load, and is
/// never persisted - there is no on-disk format to migrate.
pub(crate) fn directory_prefix_bits_max() -> u32 {
    #[cfg(not(test))]
    {
        static CACHED: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
        *CACHED.get_or_init(|| {
            std::env::var("BLVM_IBD_DIR_PREFIX_BITS_MAX")
                .ok()
                .and_then(|s| s.parse().ok())
                .unwrap_or(DIRECTORY_PREFIX_BITS_MAX)
                .clamp(4, 28)
        })
    }
    #[cfg(test)]
    {
        std::env::var("BLVM_IBD_DIR_PREFIX_BITS_MAX")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(DIRECTORY_PREFIX_BITS_MAX)
            .clamp(4, 28)
    }
}

/// Target ~85 entries per bucket (85 × 56 B ≈ 4.7 KB).
pub(crate) fn directory_prefix_bits(entry_count: usize) -> u32 {
    if entry_count <= 128 {
        4
    } else {
        let ratio = (entry_count / 85).max(1);
        (usize::BITS - ratio.leading_zeros()).clamp(4, directory_prefix_bits_max())
    }
}

#[inline]
fn raw_prefix32(key: &[u8; 36]) -> u32 {
    u32::from_be_bytes([key[0], key[1], key[2], key[3]])
}

#[inline]
fn directory_range_params(
    entry_count: usize,
    key_range: Option<([u8; 36], [u8; 36])>,
) -> (u32, u32, u32, usize) {
    let prefix_bits = directory_prefix_bits(entry_count);
    let (min_prefix, max_prefix) = match key_range {
        Some((lo, hi)) => {
            let a = raw_prefix32(&lo);
            let b = raw_prefix32(&hi);
            if a <= b { (a, b) } else { (0, u32::MAX) }
        }
        None => (0, u32::MAX),
    };
    let span = max_prefix - min_prefix;
    let used_bits = 32 - span.leading_zeros();
    let shift = used_bits.saturating_sub(prefix_bits);
    let num_buckets = ((span >> shift) as usize + 1).min(1usize << prefix_bits);
    (min_prefix, max_prefix, shift, num_buckets)
}

impl Directory {
    fn empty() -> Self {
        Self {
            buckets: vec![0, 0],
            min_prefix: 1,
            max_prefix: 0,
            shift: 0,
        }
    }

    pub fn build(entries: &[OutputKV]) -> Self {
        if entries.is_empty() {
            return Self::empty();
        }
        let key_range = entries
            .first()
            .zip(entries.last())
            .map(|(a, b)| (a.key, b.key));
        let (min_prefix, max_prefix, shift, num_buckets) =
            directory_range_params(entries.len(), key_range);

        // Single linear scan over sorted entries: bucket_start[b] = first index with bucket == b.
        let mut bucket_start = vec![0u32; num_buckets + 1];
        let mut cur_bucket = 0usize;
        for (i, kv) in entries.iter().enumerate() {
            let p = raw_prefix32(&kv.key);
            let bucket = ((p.saturating_sub(min_prefix)) >> shift) as usize;
            let bucket = bucket.min(num_buckets - 1);
            while cur_bucket <= bucket {
                bucket_start[cur_bucket] = i as u32;
                cur_bucket += 1;
            }
        }
        while cur_bucket <= num_buckets {
            bucket_start[cur_bucket] = entries.len() as u32;
            cur_bucket += 1;
        }

        Self {
            buckets: bucket_start,
            min_prefix,
            max_prefix,
            shift,
        }
    }

    /// Approximate bytes occupied by this directory in RAM.
    pub(super) fn mem_bytes(&self) -> usize {
        self.buckets.capacity() * 4
    }

    /// Returns `(lo, hi)` index range in `entries` that may contain `key`.
    /// Caller does binary search within `entries[lo..hi]`.
    #[inline]
    pub fn lookup_range(&self, key: &[u8; 36]) -> (usize, usize) {
        let p = raw_prefix32(key);
        if p < self.min_prefix || p > self.max_prefix {
            return (0, 0);
        }
        let bucket = ((p - self.min_prefix) >> self.shift) as usize;
        let lo = self.buckets[bucket] as usize;
        let hi = self.buckets[bucket + 1] as usize;
        (lo, hi)
    }

    /// Build a directory by streaming `entry_count` entries from `reader`.
    /// The reader must be positioned at the first entry (i.e. just after the
    /// segment header). Uses O(`2^prefix_bits`) memory — at most 4 MiB at 20 bits.
    pub(super) fn build_streaming(
        reader: &mut super::disk_segment::SegmentReader,
        entry_count: usize,
        key_range: Option<([u8; 36], [u8; 36])>,
    ) -> anyhow::Result<Self> {
        if entry_count == 0 {
            return Ok(Self::empty());
        }
        let (min_prefix, max_prefix, shift, num_buckets) =
            directory_range_params(entry_count, key_range);
        let mut bucket_start = vec![0u32; num_buckets + 1];
        let mut cur_bucket = 0usize;
        let mut i = 0usize;
        while let Some(kv) = reader.advance()? {
            let p = raw_prefix32(&kv.key);
            let bucket = ((p.saturating_sub(min_prefix)) >> shift) as usize;
            let bucket = bucket.min(num_buckets - 1);
            while cur_bucket <= bucket {
                bucket_start[cur_bucket] = i as u32;
                cur_bucket += 1;
            }
            i += 1;
        }
        while cur_bucket <= num_buckets {
            bucket_start[cur_bucket] = entry_count as u32;
            cur_bucket += 1;
        }
        Ok(Self {
            buckets: bucket_start,
            min_prefix,
            max_prefix,
            shift,
        })
    }

    /// dest-bc pair GC: size the bloom to **actual** entries, not `COMPACT_MAX` capacity
    /// (20M-cap bloom for a 2M survivor chunk was leftover dest-bc index RAM).
    pub(super) fn build_streaming_with_bloom(
        reader: &mut super::disk_segment::SegmentReader,
        entry_count: usize,
        key_range: Option<([u8; 36], [u8; 36])>,
    ) -> anyhow::Result<(Self, BloomFilter)> {
        if entry_count == 0 {
            return Ok((Self::empty(), BloomFilter::new_for_capacity(1)));
        }
        let (min_prefix, max_prefix, shift, num_buckets) =
            directory_range_params(entry_count, key_range);
        let mut bucket_start = vec![0u32; num_buckets + 1];
        let mut cur_bucket = 0usize;
        let mut i = 0usize;
        let mut filter = BloomFilter::new_for_capacity(entry_count);
        while let Some(kv) = reader.advance()? {
            filter.insert(&kv.key);
            let p = raw_prefix32(&kv.key);
            let bucket = ((p.saturating_sub(min_prefix)) >> shift) as usize;
            let bucket = bucket.min(num_buckets - 1);
            while cur_bucket <= bucket {
                bucket_start[cur_bucket] = i as u32;
                cur_bucket += 1;
            }
            i += 1;
        }
        while cur_bucket <= num_buckets {
            bucket_start[cur_bucket] = entry_count as u32;
            cur_bucket += 1;
        }
        Ok((
            Self {
                buckets: bucket_start,
                min_prefix,
                max_prefix,
                shift,
            },
            filter,
        ))
    }
}

// ─── BloomFilter ─────────────────────────────────────────────────────────────

/// Blocked bloom filter for negative lookup acceleration.
///
/// - 64-byte cache-aligned blocks, 7 probes per key, ~12 bits/entry → ~1% FPR.
/// - Hash: `block_idx` from txid[0..4], `bit_pattern` from txid[4..12] XOR (vout × GOLDEN_RATIO).
/// - `may_contain` returns `false` only when the key is definitely absent (no false negatives).
///
/// Note: F2 tried 16 bits/entry on DiskSegment only — no tip BPS win (HOLD/slight
/// regress vs 12-bit); kept at 12. Hot path cost is cold mega-segment I/O, not FPR.
#[derive(Debug, Clone)]
pub struct BloomFilter {
    /// Raw bits. Length = num_blocks × 64 bytes. Always a multiple of 64.
    data: Vec<u64>,
    /// Number of 64-byte (8 × u64) blocks.
    num_blocks: usize,
}

const BLOOM_WORDS_PER_BLOCK: usize = 8; // 64 bytes / 8 bytes per u64

impl BloomFilter {
    const GOLDEN_RATIO_64: u64 = 0x9e3779b97f4a7c15;

    pub fn build(entries: &[OutputKV]) -> Self {
        if entries.is_empty() {
            return Self {
                data: vec![0u64; BLOOM_WORDS_PER_BLOCK],
                num_blocks: 1,
            };
        }
        // ~12 bits/entry → num_blocks = ceil(entries.len() * 12 / (64 * 8))
        let bits_needed = entries.len() * 12;
        let num_blocks = bits_needed.div_ceil(512).max(1);
        let mut data = vec![0u64; num_blocks * BLOOM_WORDS_PER_BLOCK];

        #[cfg(feature = "rayon")]
        if entries.len() >= 65_536 {
            use rayon::prelude::*;
            use std::sync::atomic::{AtomicU64, Ordering};
            // SAFETY: AtomicU64 has identical size and alignment to u64; `&mut data` is
            // exclusively owned here and only accessed via Relaxed atomic ORs until the
            // parallel scope completes.
            let atomic_data: &[AtomicU64] = unsafe {
                std::slice::from_raw_parts(data.as_ptr() as *const AtomicU64, data.len())
            };
            entries.par_chunks(16_384).for_each(|chunk| {
                for kv in chunk {
                    let (block_idx, word_bits) = Self::hash_key(&kv.key, num_blocks);
                    let base = block_idx * BLOOM_WORDS_PER_BLOCK;
                    for probe in 0..7usize {
                        let bit = ((word_bits >> (probe * 9)) & 0x1FF) as usize;
                        let word = bit / 64;
                        let shift = bit % 64;
                        atomic_data[base + word % BLOOM_WORDS_PER_BLOCK]
                            .fetch_or(1u64 << shift, Ordering::Relaxed);
                    }
                }
            });
            return Self { data, num_blocks };
        }

        for kv in entries {
            let (block_idx, word_bits) = Self::hash_key(&kv.key, num_blocks);
            let base = block_idx * BLOOM_WORDS_PER_BLOCK;
            for probe in 0..7usize {
                let bit = ((word_bits >> (probe * 9)) & 0x1FF) as usize;
                let word = bit / 64;
                let shift = bit % 64;
                data[base + word % BLOOM_WORDS_PER_BLOCK] |= 1u64 << shift;
            }
        }

        Self { data, num_blocks }
    }

    /// Allocate a bloom filter sized for `capacity` entries (may be over-provisioned).
    /// Use `insert` to add entries one-by-one during streaming writes.
    pub fn new_for_capacity(capacity: usize) -> Self {
        let capacity = capacity.max(1);
        let bits_needed = capacity * 12;
        let num_blocks = bits_needed.div_ceil(512).max(1);
        Self {
            data: vec![0u64; num_blocks * BLOOM_WORDS_PER_BLOCK],
            num_blocks,
        }
    }

    /// Insert a single key. Used by streaming segment writers to build the filter
    /// incrementally without holding all entries in memory.
    #[inline]
    pub fn insert(&mut self, key: &[u8; 36]) {
        let (block_idx, word_bits) = Self::hash_key(key, self.num_blocks);
        let base = block_idx * BLOOM_WORDS_PER_BLOCK;
        for probe in 0..7usize {
            let bit = ((word_bits >> (probe * 9)) & 0x1FF) as usize;
            let word = bit / 64;
            let shift = bit % 64;
            self.data[base + word % BLOOM_WORDS_PER_BLOCK] |= 1u64 << shift;
        }
    }

    /// Returns `false` if the key is definitely not in the set. Returns `true` if it may be.
    #[inline]
    pub fn may_contain(&self, key: &[u8; 36]) -> bool {
        let (block_idx, word_bits) = Self::hash_key(key, self.num_blocks);
        self.may_contain_prehashed(block_idx, word_bits)
    }

    /// Precompute `(block_idx, word_bits)` and issue a non-faulting L1 prefetch for the
    /// single 64-byte blocked-bloom cache line (`8 × u64`) so batch lookups overlap DRAM
    /// latency across many keys.
    #[inline]
    pub(crate) fn prehash_and_prefetch(&self, key: &[u8; 36]) -> (usize, u64) {
        let (block_idx, word_bits) = Self::hash_key(key, self.num_blocks);
        #[cfg(target_arch = "x86_64")]
        {
            let base = block_idx * BLOOM_WORDS_PER_BLOCK;
            if base < self.data.len() {
                // SAFETY: `base < self.data.len()`, and `_mm_prefetch` is a pure
                // architectural cache hint that never dereferences or faults.
                unsafe {
                    let ptr = self.data.as_ptr().add(base) as *const i8;
                    std::arch::x86_64::_mm_prefetch(ptr, std::arch::x86_64::_MM_HINT_T0);
                }
            }
        }
        (block_idx, word_bits)
    }

    /// Evaluate the 7 probes against a cache line already hashed by [`Self::prehash_and_prefetch`].
    #[inline]
    pub(crate) fn may_contain_prehashed(&self, block_idx: usize, word_bits: u64) -> bool {
        let base = block_idx * BLOOM_WORDS_PER_BLOCK;
        for probe in 0..7usize {
            let bit = ((word_bits >> (probe * 9)) & 0x1FF) as usize;
            let word = bit / 64;
            let shift = bit % 64;
            if self.data[base + word % BLOOM_WORDS_PER_BLOCK] & (1u64 << shift) == 0 {
                return false;
            }
        }
        true
    }

    #[inline]
    /// Approximate bytes occupied by this bloom filter in RAM.
    pub(super) fn mem_bytes(&self) -> usize {
        self.data.capacity() * 8
    }

    fn hash_key(key: &[u8; 36], num_blocks: usize) -> (usize, u64) {
        // Mix the full key into two independent 64-bit hashes using a Murmur3/xxHash-style
        // finalizer. This gives good distribution even for degenerate keys (e.g., only the
        // first 4 bytes differ). LE interpretation gives better low-bit distribution than BE
        // when keys are sequential integers stored in the high bytes (i*2^32 pattern).
        let r0 = u64::from_le_bytes(key[0..8].try_into().unwrap());
        let r1 = u64::from_le_bytes(key[8..16].try_into().unwrap());
        let r2 = u64::from_le_bytes(key[16..24].try_into().unwrap());
        let r3 = u64::from_le_bytes(key[24..32].try_into().unwrap());
        let r4 = u32::from_le_bytes(key[32..36].try_into().unwrap()) as u64;

        // Combine all words into a single 64-bit accumulator.
        let acc = r0
            .wrapping_add(r1.rotate_left(17))
            .wrapping_add(r2.rotate_right(11))
            .wrapping_add(r3.rotate_left(29))
            .wrapping_add(r4.wrapping_mul(Self::GOLDEN_RATIO_64));

        // Apply Murmur3 64-bit finalizer (high quality, one-to-one mapping).
        let fmix = |mut x: u64| -> u64 {
            x ^= x >> 33;
            x = x.wrapping_mul(0xff51afd7ed558ccd);
            x ^= x >> 33;
            x = x.wrapping_mul(0xc4ceb9fe1a85ec53);
            x ^= x >> 33;
            x
        };

        let h0 = fmix(acc);
        let h1 = fmix(acc.wrapping_add(Self::GOLDEN_RATIO_64));

        let block_idx = (h0 % num_blocks as u64) as usize;
        (block_idx, h1)
    }
}

// ─── MemoryRun ───────────────────────────────────────────────────────────────

/// Result of a batch query against a `MemoryRun`.
#[derive(Debug, Default, Clone)]
pub struct QueryResult {
    /// Number of keys resolved (Add entry found, no covering Delete).
    pub resolved: usize,
    /// Number of keys with a Delete entry (spent in this run).
    pub deleted: usize,
    /// Number of keys definitely absent from this run (bloom negative or not found).
    pub absent: usize,
}

/// Sorted, immutable-once-built collection of `OutputKV` entries with bloom + directory.
///
/// Built by `MemoryAge::append`. Queried by `MemoryIndex::query`. Merged by `Compacter`.
#[derive(Debug)]
pub struct MemoryRun {
    pub(super) entries: Vec<OutputKV>,
    /// Sorted copy of the incoming append. Kept so the next block does not allocate it again.
    batch_scratch: Vec<OutputKV>,
    /// Destination of the tip merge. After `swap` with `entries` this holds the previous tip.
    merge_scratch: Vec<OutputKV>,
    pub(super) height_range: (i32, i32),
    pub(super) directory: Directory,
    pub(super) filter: BloomFilter,
    /// `true` while the run is the mutable tip (appends allowed). Frozen once pushed to `runs`.
    pub(super) is_mutable: bool,
}

impl Clone for MemoryRun {
    fn clone(&self) -> Self {
        // Derived Clone skipped Drop/build counters → MEMORY_RUN_LIVE went deeply negative
        // (observed −193k) while total kept climbing. Count clones as live instances.
        MEMORY_RUN_LIVE.fetch_add(1, Ordering::Relaxed);
        MEMORY_RUN_TOTAL.fetch_add(1, Ordering::Relaxed);
        // Slow-path append clones the tip outside the lock. The scratches are spare
        // capacity, not run state — copying them would allocate another tip buffer.
        Self {
            entries: self.entries.clone(),
            batch_scratch: Vec::new(),
            merge_scratch: Vec::new(),
            height_range: self.height_range,
            directory: self.directory.clone(),
            filter: self.filter.clone(),
            is_mutable: self.is_mutable,
        }
    }
}

impl Drop for MemoryRun {
    fn drop(&mut self) {
        MEMORY_RUN_LIVE.fetch_sub(1, Ordering::Relaxed);
    }
}

impl MemoryRun {
    /// Build a new `MemoryRun` from entries that may not be sorted.
    pub fn build(mut entries: Vec<OutputKV>) -> Self {
        entries.sort_unstable();
        let height_range = height_range_of(&entries);
        let directory = Directory::build(&entries);
        let filter = BloomFilter::build(&entries);
        MEMORY_RUN_LIVE.fetch_add(1, Ordering::Relaxed);
        MEMORY_RUN_TOTAL.fetch_add(1, Ordering::Relaxed);
        Self {
            entries,
            batch_scratch: Vec::new(),
            merge_scratch: Vec::new(),
            height_range,
            directory,
            filter,
            is_mutable: false,
        }
    }

    /// Build a `MemoryRun` from entries that are **already sorted**.
    ///
    /// Skips the `sort_unstable` step. Used by the compacter after k-way merge, which
    /// produces sorted output by construction.
    pub fn build_presorted(entries: Vec<OutputKV>) -> Self {
        debug_assert!(
            entries.windows(2).all(|w| w[0] <= w[1]),
            "build_presorted: entries must be sorted"
        );
        let height_range = height_range_of(&entries);
        let directory = Directory::build(&entries);
        let filter = BloomFilter::build(&entries);
        MEMORY_RUN_LIVE.fetch_add(1, Ordering::Relaxed);
        MEMORY_RUN_TOTAL.fetch_add(1, Ordering::Relaxed);
        Self {
            entries,
            batch_scratch: Vec::new(),
            merge_scratch: Vec::new(),
            height_range,
            directory,
            filter,
            is_mutable: false,
        }
    }

    /// Build a frozen `MemoryRun` from pre-sorted single-height entries whose
    /// `Directory` and `BloomFilter` were already built off the serial append thread
    /// (both structures depend only on `kv.key` and sort order, never on `kv.id`).
    pub fn build_presorted_with_accel(
        entries: Vec<OutputKV>,
        height: i32,
        directory: Directory,
        filter: BloomFilter,
    ) -> Self {
        debug_assert!(
            entries.windows(2).all(|w| w[0] <= w[1]),
            "build_presorted_with_accel: entries must be sorted"
        );
        let height_range = if entries.is_empty() {
            (i32::MAX, i32::MIN)
        } else {
            (height, height)
        };
        MEMORY_RUN_LIVE.fetch_add(1, Ordering::Relaxed);
        MEMORY_RUN_TOTAL.fetch_add(1, Ordering::Relaxed);
        Self {
            entries,
            batch_scratch: Vec::new(),
            merge_scratch: Vec::new(),
            height_range,
            directory,
            filter,
            is_mutable: false,
        }
    }

    /// Build an empty mutable run for the tip age (block-by-block append target).
    pub fn new_mutable() -> Self {
        MEMORY_RUN_LIVE.fetch_add(1, Ordering::Relaxed);
        MEMORY_RUN_TOTAL.fetch_add(1, Ordering::Relaxed);
        Self {
            entries: Vec::new(),
            batch_scratch: Vec::new(),
            merge_scratch: Vec::new(),
            height_range: (i32::MAX, i32::MIN),
            directory: Directory::build(&[]),
            filter: BloomFilter::build(&[]),
            is_mutable: true,
        }
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn height_range(&self) -> (i32, i32) {
        self.height_range
    }

    /// Approximate resident memory in bytes: entries Vec + merge scratches + bloom + directory.
    pub fn mem_bytes(&self) -> usize {
        let entries_bytes = (self.entries.capacity()
            + self.batch_scratch.capacity()
            + self.merge_scratch.capacity())
            * super::types::OutputKV::SIZE;
        entries_bytes + self.filter.mem_bytes() + self.directory.mem_bytes()
    }

    /// Build a mutable run initialized from entries that are already sorted.
    pub fn new_mutable_from_presorted(entries: Vec<OutputKV>, height: i32) -> Self {
        debug_assert!(
            entries.windows(2).all(|w| w[0] <= w[1]),
            "new_mutable_from_presorted: entries must be sorted"
        );
        let height_range = if entries.is_empty() {
            (i32::MAX, i32::MIN)
        } else {
            (height, height)
        };
        MEMORY_RUN_LIVE.fetch_add(1, Ordering::Relaxed);
        MEMORY_RUN_TOTAL.fetch_add(1, Ordering::Relaxed);
        Self {
            entries,
            batch_scratch: Vec::new(),
            merge_scratch: Vec::new(),
            height_range,
            directory: Directory::build(&[]),
            filter: BloomFilter::build(&[]),
            is_mutable: true,
        }
    }

    /// Append already-sorted entries for a single height into the mutable tip run.
    ///
    /// Skips both `batch_scratch` copy and `sort_unstable()`, and updates `height_range`
    /// in O(1) instead of re-scanning `self.entries`.
    pub fn append_and_rebuild_presorted(&mut self, sorted_entries: &[OutputKV], height: i32) {
        debug_assert!(self.is_mutable, "cannot append to frozen run");
        debug_assert!(
            sorted_entries.windows(2).all(|w| w[0] <= w[1]),
            "append_and_rebuild_presorted: entries must be sorted"
        );
        if sorted_entries.is_empty() {
            return;
        }
        if self.entries.is_empty() {
            self.entries.extend_from_slice(sorted_entries);
        } else {
            merge_presorted_output_kvs(&mut self.entries, &mut self.merge_scratch, sorted_entries);
        }
        self.height_range = (
            self.height_range.0.min(height),
            self.height_range.1.max(height),
        );
    }

    /// Append entries (for the mutable tip run only). Sorts in place and rebuilds acceleration structures.
    ///
    /// Called from `MemoryAge::append` while holding the write lock.
    pub fn append_and_rebuild(&mut self, new_entries: &[OutputKV]) {
        debug_assert!(self.is_mutable, "cannot append to frozen run");
        if new_entries.is_empty() {
            return;
        }
        if self.entries.is_empty() {
            self.entries.extend_from_slice(new_entries);
            self.entries.sort_unstable();
        } else {
            merge_sorted_output_kvs(
                &mut self.entries,
                &mut self.batch_scratch,
                &mut self.merge_scratch,
                new_entries,
            );
        }
        self.height_range = height_range_of(&self.entries);
        // Mutable tip: skip directory/bloom rebuild every block — lookup uses direct
        // binary search on sorted entries. Structures are built once on freeze().
    }

    /// Freeze the mutable run (called by `MemoryAge` before creating a new mutable run).
    pub fn freeze(&mut self) {
        self.is_mutable = false;
        self.directory = Directory::build(&self.entries);
        self.filter = BloomFilter::build(&self.entries);
        // Spare buffers are only for the mutable tip. Drop them so a frozen run
        // does not keep a second copy of the tip.
        self.batch_scratch.clear();
        self.batch_scratch.shrink_to_fit();
        self.merge_scratch.clear();
        self.merge_scratch.shrink_to_fit();
    }

    /// Look up `key` in this run within `[since, before)` height window.
    ///
    /// Returns `Some(id)` if an Add entry is found (non-deleted), `None` otherwise.
    #[inline]
    pub fn lookup_key(&self, key: &[u8; 36], since: i32, before: i32) -> Option<OutputId> {
        // Fast exits
        if self.height_range.1 < since || self.height_range.0 >= before {
            return None;
        }
        let slice = if self.is_mutable {
            // Mutable tip: entries are sorted; bloom/dir are stale until freeze().
            &self.entries
        } else {
            if !self.filter.may_contain(key) {
                return None;
            }
            let (lo, hi) = self.directory.lookup_range(key);
            if lo >= hi {
                return None;
            }
            &self.entries[lo..hi]
        };
        // Binary search for first entry with key >= target.
        let pos = slice.partition_point(|e| e.key < *key);
        // Scan entries with matching key, newest-to-oldest.
        // Sort order: (key, height desc, Add before Delete at same height).
        // For same (key, height): Add appears before Delete. If we see an Add then
        // immediately a Delete at the same height, the UTXO was created and spent at
        // the same height (intra-block) — should not happen after intra-block filtering,
        // but handled defensively: Delete invalidates the paired Add.
        let mut result: Option<OutputId> = None;
        let mut i = pos;
        while i < slice.len() {
            let e = &slice[i];
            if e.key != *key {
                break;
            }
            if e.height() < since || e.height() >= before {
                i += 1;
                continue;
            }
            if e.is_add() {
                // Peek at next entry: if it's a Delete at the same height, both cancel.
                let next = slice.get(i + 1);
                if let Some(n) = next
                    && n.key == *key
                    && n.height() == e.height()
                    && n.is_delete()
                {
                    i += 2; // skip both (same-height create+spend)
                    continue;
                }
                result = Some(e.id);
                break;
            } else if e.is_delete() {
                // Delete at a newer height than any Add below — key is spent.
                // Return OUTPUT_ID_DELETED so callers (batch_query) know to skip
                // the disk fallback for this key. UtxoIndex filters the sentinel
                // to None before returning to external callers.
                result = Some(OUTPUT_ID_DELETED);
                break;
            }
            i += 1;
        }
        result
    }

    /// Batch lookup for a sorted slice of keys. Fills `ids[i]` with the Add id for `keys[i]`,
    /// or leaves it as `OutputId::MAX` (sentinel for "not found in this run").
    ///
    /// Parallel when `keys.len() >= RAYON_BATCH_THRESHOLD` and rayon is enabled.
    /// `OUTPUT_ID_DELETED` is treated as resolved (same as a real id ≠ MAX).
    ///
    /// N22 `remaining` counter REVERT on synth dens (S10 floor ~189 vs champ 197.9) —
    /// callers early-exit with short-circuit `any(MAX)` instead.
    pub fn batch_lookup(&self, keys: &[[u8; 36]], ids: &mut [OutputId], since: i32, before: i32) {
        debug_assert_eq!(keys.len(), ids.len());
        let lookup_one = |key: &[u8; 36], id: &mut OutputId| {
            if *id == OutputId::MAX
                && let Some(found) = self.lookup_key(key, since, before)
            {
                *id = found; // real id or OUTPUT_ID_DELETED
            }
        };
        // Opt out: `BLVM_IBD_QUERY_RAYON=0` — serial lookup.
        #[cfg(feature = "rayon")]
        if keys.len() >= RAYON_BATCH_THRESHOLD && query_rayon_enabled() {
            use rayon::prelude::*;
            keys.par_iter()
                .zip(ids.par_iter_mut())
                .for_each(|(key, id)| lookup_one(key, id));
            return;
        }
        for (key, id) in keys.iter().zip(ids.iter_mut()) {
            lookup_one(key, id);
        }
    }

    /// Serial batch lookup visiting ONLY indices currently in `unresolved`, shrinking
    /// `unresolved` in-place as keys resolve. Avoids rescanning already-resolved keys
    /// across older runs and eliminates `ids.contains(&OutputId::MAX)` scans.
    ///
    /// For frozen runs with `> 16` unresolved keys, pipelines blocked-bloom hashing and
    /// cache-line prefetches 16 keys ahead so random DRAM misses overlap in flight.
    #[inline]
    pub fn batch_lookup_indexed(
        &self,
        keys: &[[u8; 36]],
        ids: &mut [OutputId],
        unresolved: &mut Vec<usize>,
        since: i32,
        before: i32,
    ) {
        debug_assert_eq!(keys.len(), ids.len());
        if unresolved.is_empty() || self.height_range.1 < since || self.height_range.0 >= before {
            return;
        }
        const PREFETCH_DIST: usize = 16;
        if self.is_mutable || unresolved.len() <= PREFETCH_DIST {
            unresolved.retain(|&idx| {
                if let Some(found) = self.lookup_key(&keys[idx], since, before) {
                    ids[idx] = found;
                    false
                } else {
                    true
                }
            });
            return;
        }

        let n = unresolved.len();
        let mut ring = [(0usize, 0u64); PREFETCH_DIST];
        for (slot, &idx) in ring.iter_mut().zip(unresolved.iter().take(PREFETCH_DIST)) {
            *slot = self.filter.prehash_and_prefetch(&keys[idx]);
        }

        let mut write = 0usize;
        for read in 0..n {
            let idx = unresolved[read];
            let (block_idx, word_bits) = ring[read & (PREFETCH_DIST - 1)];
            let pf = read + PREFETCH_DIST;
            if pf < n {
                ring[pf & (PREFETCH_DIST - 1)] =
                    self.filter.prehash_and_prefetch(&keys[unresolved[pf]]);
            }
            let key = &keys[idx];
            if self.filter.may_contain_prehashed(block_idx, word_bits) {
                let (lo, hi) = self.directory.lookup_range(key);
                if lo < hi
                    && let Some(found) = Self::scan_slice(&self.entries[lo..hi], key, since, before)
                {
                    ids[idx] = found;
                    continue;
                }
            }
            unresolved[write] = idx;
            write += 1;
        }
        unresolved.truncate(write);
    }

    #[inline]
    fn scan_slice(slice: &[OutputKV], key: &[u8; 36], since: i32, before: i32) -> Option<OutputId> {
        let pos = slice.partition_point(|e| e.key < *key);
        let mut result: Option<OutputId> = None;
        let mut i = pos;
        while i < slice.len() {
            let e = &slice[i];
            if e.key != *key {
                break;
            }
            if e.height() < since || e.height() >= before {
                i += 1;
                continue;
            }
            if e.is_add() {
                let next = slice.get(i + 1);
                if let Some(n) = next
                    && n.key == *key
                    && n.height() == e.height()
                    && n.is_delete()
                {
                    i += 2;
                    continue;
                }
                result = Some(e.id);
                break;
            } else if e.is_delete() {
                result = Some(OUTPUT_ID_DELETED);
                break;
            }
            i += 1;
        }
        result
    }

    /// K-way merge of multiple `MemoryRun`s into one frozen run.
    ///
    /// Entries with matching (key, height, op=Add) and a corresponding (key, height, op=Delete)
    /// in the same merge set are cancelled (both dropped) — removing spent UTXOs from frozen storage.
    pub fn merge(inputs: &[Arc<MemoryRun>]) -> Self {
        if inputs.is_empty() {
            return Self::build(vec![]);
        }

        // Single-pass streaming K-way merge + GC into one Vec (avoids holding both an
        // un-GC'd `merged` Vec and a second `gc` Vec simultaneously — cuts merge peak by ~33%).
        let total: usize = inputs.iter().map(|r| r.entries.len()).sum();
        let mut gc: Vec<OutputKV> = Vec::with_capacity((total * 2) / 3);
        gc.extend(MemoryRunMergeGcIter::new(inputs));

        // GC often cancels a large fraction of entries; without shrink, capacity stays at
        // sum(source lengths) and inflates ENGINE_MEM / jemalloc large bins for the life of
        // the frozen run (and any slow-path tip clones that copy that Vec).
        gc.shrink_to_fit();

        // gc is sorted (GC only removes pairs, preserving relative order).
        Self::build_presorted(gc)
    }

    /// Remove all entries with `height >= since`. Mutable runs only (reorg recovery).
    ///
    /// Rebuilds directory and filter after removal.
    pub fn erase_since(&mut self, since: i32) {
        debug_assert!(self.is_mutable, "erase_since on frozen run");
        self.entries.retain(|e| e.height() < since);
        self.height_range = height_range_of(&self.entries);
        self.directory = Directory::build(&self.entries);
        self.filter = BloomFilter::build(&self.entries);
    }
}

/// Merge `new_entries` into sorted `base` without a full re-sort of `base`.
///
/// `batch_scratch` and `merge_scratch` are reused across appends. Callers must not
/// shrink them here — the next block needs the capacity. `freeze` drops them.
fn merge_sorted_output_kvs(
    base: &mut Vec<OutputKV>,
    batch_scratch: &mut Vec<OutputKV>,
    merge_scratch: &mut Vec<OutputKV>,
    new_entries: &[OutputKV],
) {
    if new_entries.is_empty() {
        return;
    }
    batch_scratch.clear();
    batch_scratch.extend_from_slice(new_entries);
    batch_scratch.sort_unstable();
    if base.is_empty() {
        std::mem::swap(base, batch_scratch);
        return;
    }
    merge_scratch.clear();
    merge_scratch.reserve(base.len() + batch_scratch.len());
    let (mut i, mut j) = (0usize, 0usize);
    while i < base.len() && j < batch_scratch.len() {
        if base[i] <= batch_scratch[j] {
            merge_scratch.push(base[i]);
            i += 1;
        } else {
            merge_scratch.push(batch_scratch[j]);
            j += 1;
        }
    }
    if i < base.len() {
        merge_scratch.extend_from_slice(&base[i..]);
    }
    if j < batch_scratch.len() {
        merge_scratch.extend_from_slice(&batch_scratch[j..]);
    }
    std::mem::swap(base, merge_scratch);
}

/// Merge already-sorted `sorted_new` into sorted `base` without copying into `batch_scratch`
/// or sorting `sorted_new`.
fn merge_presorted_output_kvs(
    base: &mut Vec<OutputKV>,
    merge_scratch: &mut Vec<OutputKV>,
    sorted_new: &[OutputKV],
) {
    if sorted_new.is_empty() {
        return;
    }
    if base.is_empty() {
        base.extend_from_slice(sorted_new);
        return;
    }
    merge_scratch.clear();
    merge_scratch.reserve(base.len() + sorted_new.len());
    let (mut i, mut j) = (0usize, 0usize);
    while i < base.len() && j < sorted_new.len() {
        if base[i] <= sorted_new[j] {
            merge_scratch.push(base[i]);
            i += 1;
        } else {
            merge_scratch.push(sorted_new[j]);
            j += 1;
        }
    }
    if i < base.len() {
        merge_scratch.extend_from_slice(&base[i..]);
    }
    if j < sorted_new.len() {
        merge_scratch.extend_from_slice(&sorted_new[j..]);
    }
    std::mem::swap(base, merge_scratch);
}

fn height_range_of(entries: &[OutputKV]) -> (i32, i32) {
    if entries.is_empty() {
        return (i32::MAX, i32::MIN);
    }
    let min = entries.iter().map(|e| e.height()).min().unwrap_or(i32::MAX);
    let max = entries.iter().map(|e| e.height()).max().unwrap_or(i32::MIN);
    (min, max)
}

#[derive(PartialEq, Eq)]
struct MergeHeapItem {
    entry: OutputKV,
    run_idx: usize,
    entry_idx: usize,
}

impl Ord for MergeHeapItem {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        // Min-heap: smallest entry first. OutputKV::Ord: key asc, height desc, Add before Delete.
        other.entry.cmp(&self.entry)
    }
}

impl PartialOrd for MergeHeapItem {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

/// Single-pass streaming K-way merge + Add/Delete GC iterator over sorted `MemoryRun`s.
///
/// Reproduces the exact same-height and cross-height Add/Delete GC semantics (including
/// `CHECKPOINT_GC_FENCE`) as the legacy two-pass `Vec<OutputKV>` merge using O(K) scratch
/// memory instead of materializing an intermediate un-GC'd `Vec<OutputKV>`.
pub(crate) struct MemoryRunMergeGcIter<'a> {
    inputs: &'a [Arc<MemoryRun>],
    heap: std::collections::BinaryHeap<MergeHeapItem>,
    pending_del: Option<OutputKV>,
    /// Last entry emitted into the GC stream; held by 1 slot so an immediately following
    /// same-height `Delete` can cancel it without buffering the full output.
    tail: Option<OutputKV>,
    ready: [Option<OutputKV>; 4],
    ready_head: usize,
    ready_len: usize,
    finished: bool,
}

impl<'a> MemoryRunMergeGcIter<'a> {
    pub(crate) fn new(inputs: &'a [Arc<MemoryRun>]) -> Self {
        let mut heap = std::collections::BinaryHeap::with_capacity(inputs.len());
        for (ri, run) in inputs.iter().enumerate() {
            if let Some(e) = run.entries.first() {
                heap.push(MergeHeapItem {
                    entry: *e,
                    run_idx: ri,
                    entry_idx: 0,
                });
            }
        }
        Self {
            inputs,
            heap,
            pending_del: None,
            tail: None,
            ready: [None; 4],
            ready_head: 0,
            ready_len: 0,
            finished: inputs.is_empty(),
        }
    }

    #[inline]
    fn push_ready(&mut self, item: OutputKV) {
        let idx = (self.ready_head + self.ready_len) & 3;
        debug_assert!(self.ready_len < 4);
        self.ready[idx] = Some(item);
        self.ready_len += 1;
    }

    #[inline]
    fn pop_ready(&mut self) -> Option<OutputKV> {
        if self.ready_len == 0 {
            return None;
        }
        let item = self.ready[self.ready_head].take();
        self.ready_head = (self.ready_head + 1) & 3;
        self.ready_len -= 1;
        item
    }

    #[inline]
    fn push_gc(&mut self, item: OutputKV) {
        if let Some(prev) = self.tail.replace(item) {
            self.push_ready(prev);
        }
    }
}

impl Iterator for MemoryRunMergeGcIter<'_> {
    type Item = OutputKV;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            if let Some(out) = self.pop_ready() {
                return Some(out);
            }
            if self.finished {
                return None;
            }
            let Some(MergeHeapItem {
                entry: e,
                run_idx,
                entry_idx,
            }) = self.heap.pop()
            else {
                self.finished = true;
                if let Some(d) = self.pending_del.take() {
                    self.push_gc(d);
                }
                if let Some(t) = self.tail.take() {
                    self.push_ready(t);
                }
                continue;
            };

            let next_idx = entry_idx + 1;
            if let Some(next) = self.inputs[run_idx].entries.get(next_idx) {
                self.heap.push(MergeHeapItem {
                    entry: *next,
                    run_idx,
                    entry_idx: next_idx,
                });
            }

            // Key boundary: flush any pending cross-height Delete.
            if let Some(d) = self.pending_del
                && d.key != e.key
            {
                self.push_gc(d);
                self.pending_del = None;
            }

            if e.is_delete() {
                // Case 1 (same-height): Add was already pushed to gc last (`self.tail`).
                if let Some(last) = self.tail
                    && last.key == e.key
                    && last.height() == e.height()
                    && last.is_add()
                {
                    self.tail = None;
                    continue;
                }
                // Case 2 (cross-height): Add comes later. Stash this Delete.
                self.pending_del = Some(e);
            } else if let Some(d) = self.pending_del.take() {
                if d.key == e.key && d.height() > e.height() {
                    let fence = CHECKPOINT_GC_FENCE.load(Ordering::Acquire);
                    if delete_is_at_or_below_fence(d.height(), fence) {
                        continue; // drop both (spent at or before a stored checkpoint)
                    }
                    self.push_gc(d);
                    self.push_gc(e);
                    continue;
                }
                // Unexpected ordering (defensive): keep both.
                self.push_gc(d);
                self.push_gc(e);
            } else {
                self.push_gc(e); // live UTXO
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_key(n: u8) -> [u8; 36] {
        let mut k = [0u8; 36];
        k[0] = n;
        k
    }

    #[serial_test::serial(ibd)]
    #[test]
    fn test_advance_gc_fence_monotonic() {
        set_gc_fence(260_000);
        advance_gc_fence_to(250_000);
        assert_eq!(gc_fence_snapshot(), 260_000);
        advance_gc_fence_to(270_000);
        assert_eq!(gc_fence_snapshot(), 270_000);
        advance_gc_fence_to(265_000);
        assert_eq!(gc_fence_snapshot(), 270_000);
        set_gc_fence(i32::MAX);
    }

    /// R-352: between exports the fence follows validation unless an export scan is active;
    /// the high-water mark remembers the highest finite fence so a later export cannot be
    /// labelled below a height whose spent pairs may already be GC'd.
    #[serial_test::serial(ibd)]
    #[test]
    fn r352_fence_follows_validation_between_exports_and_keeps_high_water() {
        set_gc_fence(300_000);
        let hw0 = gc_fence_high_water();
        assert!(hw0 >= 300_000);
        // Export scan running: no advance.
        set_next_checkpoint_target(400_000);
        assert!(!advance_gc_fence_between_exports(310_000, true));
        assert_eq!(gc_fence_snapshot(), 300_000);
        // Unknown target: no advance.
        set_next_checkpoint_target(0);
        assert!(!advance_gc_fence_between_exports(310_000, false));
        assert_eq!(gc_fence_snapshot(), 300_000);
        // No export: advance, and the high-water follows.
        set_next_checkpoint_target(400_000);
        assert!(advance_gc_fence_between_exports(310_000, false));
        assert_eq!(gc_fence_snapshot(), 310_000);
        assert!(gc_fence_high_water() >= 310_000);
        // Never past the next scheduled checkpoint (lagged export at 400k must stay valid).
        assert!(advance_gc_fence_between_exports(450_000, false));
        assert_eq!(gc_fence_snapshot(), 400_000);
        assert!(!advance_gc_fence_between_exports(460_000, false));
        assert_eq!(gc_fence_snapshot(), 400_000);
        set_gc_fence(310_000);
        // Monotonic.
        assert!(!advance_gc_fence_between_exports(305_000, false));
        assert_eq!(gc_fence_snapshot(), 310_000);
        // A refused export lowers the live fence but not the high-water.
        set_gc_fence(300_000);
        assert_eq!(gc_fence_snapshot(), 300_000);
        assert!(gc_fence_high_water() >= 310_000);
        // "No fence" is not a high-water.
        set_gc_fence(i32::MAX);
        assert!(gc_fence_high_water() < i32::MAX);
    }

    #[serial_test::serial(ibd)]
    #[test]
    fn test_bloom_no_false_negatives() {
        let keys: Vec<[u8; 36]> = (0..100).map(make_key).collect();
        let entries: Vec<OutputKV> = keys.iter().map(|k| OutputKV::new_add(*k, 1, 42)).collect();
        let bloom = BloomFilter::build(&entries);
        for k in &keys {
            assert!(bloom.may_contain(k), "false negative for key {:?}", k[0]);
        }
    }

    #[serial_test::serial(ibd)]
    #[test]
    fn test_bloom_fpr_under_2pct() {
        // Build with 1000 entries, check 10000 random non-overlapping keys.
        let entries: Vec<OutputKV> = (0u32..1000)
            .map(|i| {
                let mut k = [0u8; 36];
                k[..4].copy_from_slice(&i.to_be_bytes());
                OutputKV::new_add(k, 1, i as u64)
            })
            .collect();
        let bloom = BloomFilter::build(&entries);
        let mut false_positives = 0usize;
        for i in 1000u32..11000u32 {
            let mut k = [0u8; 36];
            k[..4].copy_from_slice(&i.to_be_bytes());
            if bloom.may_contain(&k) {
                false_positives += 1;
            }
        }
        let fpr = false_positives as f64 / 10000.0;
        assert!(fpr < 0.02, "FPR too high: {:.2}%", fpr * 100.0);
    }

    #[serial_test::serial(ibd)]
    #[test]
    fn test_directory_matches_linear_scan() {
        let entries: Vec<OutputKV> = (0u32..500)
            .map(|i| {
                let mut k = [0u8; 36];
                k[..4].copy_from_slice(&i.to_be_bytes());
                OutputKV::new_add(k, 1, i as u64)
            })
            .collect();
        let run = MemoryRun::build(entries);
        for i in 0u32..500 {
            let mut k = [0u8; 36];
            k[..4].copy_from_slice(&i.to_be_bytes());
            let (lo, hi) = run.directory.lookup_range(&k);
            // Key must be within [lo, hi)
            let found = run.entries[lo..hi].iter().any(|e| e.key == k);
            assert!(found, "directory missed key {i}");
        }
    }

    /// dest-bc 660k avg 251 KiB pread with `preads≈cands` is a 16-bit mega-seg bucket,
    /// not F19 glue. 20 bits brings that size back to dest-ba ~16 KiB.
    #[test]
    fn dest_bc_660k_megaseg_prefix_bits_20_matches_dest_ba_bucket() {
        let kv = OutputKV::SIZE;
        // dest-ba 660k ~15 KiB buckets stay under the old 16-bit clamp.
        let small = directory_prefix_bits(10_000);
        assert!(
            small <= 16,
            "10k-entry segs must not take the dest-bc mega clamp"
        );

        // dest-bc 251 KiB avg ≈ 300M uniform entries at 16 bits.
        let n = 300_000_000usize;
        // R-276 raised this ceiling to 24 so 300M would self-size to 22 instead of
        // clamping. Live 340-370k went the wrong way (29.9 -> 34.1 KiB/pread, wall
        // 1580s -> 1900s): the ceiling was not what bound the live mega-seg, so the
        // synthetic model above does not describe it. Back at 20, which clamps.
        assert_eq!(DIRECTORY_PREFIX_BITS_MAX, 20);
        assert_eq!(directory_prefix_bits(n), DIRECTORY_PREFIX_BITS_MAX);
        let bucket_16 = n / (1usize << 16);
        let bucket_20 = n / (1usize << 20);
        let kb_16 = bucket_16 * kv / 1024;
        let kb_20 = bucket_20 * kv / 1024;
        assert!(
            kb_16 >= 200,
            "16-bit clamp must reproduce dest-bc 251 KiB buckets, got {kb_16}"
        );
        assert!(
            kb_20 <= 20,
            "20-bit clamp must match dest-ba ~15 KiB buckets, got {kb_20}"
        );
        // 20M-entry spill (common mega) was 17 KiB @16 bits; 20 bits keeps ~4 KiB target.
        let n20m = 20_000_000usize;
        let bits_20m = directory_prefix_bits(n20m);
        assert!(bits_20m >= 18);
        let kb_20m = n20m / (1usize << bits_20m) * kv / 1024;
        assert!(kb_20m <= 8, "20M-entry mega must stay ~4 KiB, got {kb_20m}");

        // dest-bc leftover index RAM: 7×300M blooms vs dest-ba-like 20M chunks.
        let bloom_mega = BloomFilter::new_for_capacity(n).mem_bytes();
        let bloom_20m = BloomFilter::new_for_capacity(n20m).mem_bytes();
        let bloom_2m = BloomFilter::new_for_capacity(2_000_000).mem_bytes();
        assert!(
            bloom_mega >= 400 * 1024 * 1024,
            "300M dest-bc mega bloom must be ~450 MiB, got {bloom_mega}"
        );
        assert!(
            bloom_20m * 10 < bloom_mega,
            "20M compact-cap bloom must be ≪ mega bloom: 20M={bloom_20m} mega={bloom_mega}"
        );
        assert!(
            bloom_2m < bloom_20m,
            "pair-GC survivor bloom must not inherit 20M cap: 2M={bloom_2m} 20M={bloom_20m}"
        );
    }

    #[test]
    fn range_normalized_directory_keeps_narrow_buckets_on_disjoint_chunk() {
        // Simulate a 1/8th key-space compacted chunk: key[0..4] uniformly spans [0x2000_0000 .. 0x3fff_ffff].
        let n = 4096usize;
        let step: u32 = (0x2000_0000u32) / (n as u32);
        let entries: Vec<OutputKV> = (0..n)
            .map(|i| {
                let mut k = [0u8; 36];
                let p = 0x2000_0000u32 + (i as u32) * step;
                k[..4].copy_from_slice(&p.to_be_bytes());
                OutputKV::new_add(k, 100, (i + 1) as u64)
            })
            .collect();
        let dir = Directory::build(&entries);
        // Every entry must be found inside its directory bucket, and max bucket width must stay
        // close to the ~85-entry target (with global prefix indexing, 7/8 of buckets would be empty
        // and widths would blow up by 8x).
        let mut max_width = 0usize;
        for (idx, kv) in entries.iter().enumerate() {
            let (lo, hi) = dir.lookup_range(&kv.key);
            assert!(
                lo <= idx && idx < hi,
                "key {idx} missing from range {lo}..{hi}"
            );
            max_width = max_width.max(hi - lo);
        }
        assert!(
            max_width <= 128,
            "normalized chunk bucket width should stay near ~85, got {max_width}"
        );

        // Keys outside [min_prefix, max_prefix] must return an empty range immediately.
        let mut below = [0u8; 36];
        below[0] = 0x1f;
        assert_eq!(dir.lookup_range(&below), (0, 0));
        let mut above = [0u8; 36];
        above[0] = 0x40;
        assert_eq!(dir.lookup_range(&above), (0, 0));
    }

    #[serial_test::serial(ibd)]
    #[test]
    fn test_lookup_key_basic() {
        let k1 = make_key(1);
        let k2 = make_key(2);
        let entries = vec![
            OutputKV::new_add(k1, 100, 42),
            OutputKV::new_add(k2, 200, 99),
        ];
        let run = MemoryRun::build(entries);
        assert_eq!(run.lookup_key(&k1, 0, i32::MAX), Some(42));
        assert_eq!(run.lookup_key(&k2, 0, i32::MAX), Some(99));
        assert_eq!(run.lookup_key(&make_key(3), 0, i32::MAX), None);
    }

    #[serial_test::serial(ibd)]
    #[test]
    fn test_lookup_height_window() {
        let k = make_key(1);
        let entries = vec![OutputKV::new_add(k, 100, 42)];
        let run = MemoryRun::build(entries);
        assert_eq!(run.lookup_key(&k, 0, 101), Some(42));
        // Height 100 is outside [101, MAX) window — should not be found.
        assert_eq!(run.lookup_key(&k, 101, i32::MAX), None);
    }

    #[serial_test::serial(ibd)]
    #[test]
    fn test_delete_hides_add() {
        let k = make_key(1);
        // Add at h=100, Delete at h=200 — Delete is newer so lookup returns OUTPUT_ID_DELETED
        // (not None). The sentinel tells disk-index callers to skip the disk fallback.
        let entries = vec![OutputKV::new_delete(k, 200), OutputKV::new_add(k, 100, 42)];
        let run = MemoryRun::build(entries);
        // sorted: delete (h=200, newest) before add (h=100)
        assert_eq!(run.lookup_key(&k, 0, i32::MAX), Some(OUTPUT_ID_DELETED));
    }

    #[serial_test::serial(ibd)]
    #[test]
    fn test_merge_cancellation_same_height() {
        let k = make_key(1);
        let run_a = Arc::new(MemoryRun::build(vec![OutputKV::new_add(k, 100, 42)]));
        let run_b = Arc::new(MemoryRun::build(vec![OutputKV::new_delete(k, 100)]));
        let merged = MemoryRun::merge(&[run_a, run_b]);
        assert!(
            merged.entries.is_empty(),
            "same-height cancel failed: {:?}",
            merged.entries.len()
        );
    }

    #[serial_test::serial(ibd)]
    #[test]
    fn test_merge_cancellation_cross_height() {
        // Other --lib tests mutate the process-wide fence (`set_gc_fence` / `UtxoDatabase::open`).
        set_gc_fence(i32::MAX);
        let k = make_key(1);
        // Created at 100, spent at 290000. No stored fence must not drop the coin.
        let run_a = Arc::new(MemoryRun::build(vec![OutputKV::new_add(k, 100, 42)]));
        let run_b = Arc::new(MemoryRun::build(vec![OutputKV::new_delete(k, 290_000)]));
        let open = MemoryRun::merge(&[Arc::clone(&run_a), Arc::clone(&run_b)]);
        assert_eq!(open.entries.len(), 2, "open fence keeps the pair");
        set_gc_fence(290_000);
        let merged = MemoryRun::merge(&[run_a, run_b]);
        assert!(
            merged.entries.is_empty(),
            "spend at the fence cancels, got {}",
            merged.entries.len()
        );
        set_gc_fence(i32::MAX);
    }

    #[serial_test::serial(ibd)]
    #[test]
    fn a_spend_above_the_next_checkpoint_survives_when_the_fence_is_set_first() {
        // 2026-11-18: export labeled 200000 while the engine was already at
        // 200562. An unset fence must keep Delete(200100). Fence 200000 keeps
        // the Add so the snapshot at 200000 still contains the coin block 200001 spends.
        struct RestoreFence;
        impl Drop for RestoreFence {
            fn drop(&mut self) {
                set_gc_fence(i32::MAX);
            }
        }
        let _restore = RestoreFence;
        let k = make_key(1);
        let add = Arc::new(MemoryRun::build(vec![OutputKV::new_add(k, 100_000, 7)]));
        let delete = Arc::new(MemoryRun::build(vec![OutputKV::new_delete(k, 200_100)]));

        set_gc_fence(i32::MAX);
        let open = MemoryRun::merge(&[Arc::clone(&add), Arc::clone(&delete)]);
        assert_eq!(
            open.entries.len(),
            2,
            "fence MAX is unset and must keep the spend, got {:?}",
            open.entries.len()
        );

        set_gc_fence(200_000);
        let kept = MemoryRun::merge(&[add, delete]);
        assert_eq!(
            kept.entries.len(),
            2,
            "fence at the checkpoint must keep the Add"
        );
        assert!(
            kept.entries
                .iter()
                .any(|e| e.is_add() && e.height() == 100_000)
        );
        assert!(
            kept.entries
                .iter()
                .any(|e| e.is_delete() && e.height() == 200_100)
        );
    }

    #[serial_test::serial(ibd)]
    #[test]
    fn test_merge_cross_height_with_recreation() {
        // Other lib tests store a checkpoint fence and do not always put it
        // back. A delete above that fence must be kept; the live-UTXO case
        // below requires the open fence.
        struct RestoreFence;
        impl Drop for RestoreFence {
            fn drop(&mut self) {
                set_gc_fence(i32::MAX);
            }
        }
        let _restore = RestoreFence;
        let k = make_key(1);
        // UTXO created h=100, spent h=200, recreated h=300 (early Bitcoin P2PKH reuse).
        let run_a = Arc::new(MemoryRun::build(vec![
            OutputKV::new_add(k, 100, 11),
            OutputKV::new_delete(k, 200),
            OutputKV::new_add(k, 300, 99),
        ]));
        set_gc_fence(50);
        let blocked = MemoryRun::merge(&[Arc::clone(&run_a)]);
        assert_eq!(
            blocked.entries.len(),
            3,
            "delete above the fence stays, got {:?}",
            blocked.entries
        );
        set_gc_fence(200);
        let merged = MemoryRun::merge(&[run_a]);
        // Add(h=100) + Delete(h=200) cancel; Add(h=300) survives as the live UTXO.
        assert_eq!(
            merged.entries.len(),
            1,
            "expected 1 live entry, got {:?}",
            merged.entries
        );
        assert_eq!(merged.entries[0].height(), 300);
        assert_eq!(merged.entries[0].id, 99);
        assert!(merged.entries[0].is_add());
    }

    #[serial_test::serial(ibd)]
    #[test]
    fn test_merge_dangling_delete_preserved() {
        let k = make_key(1);
        // Delete only (Add was already evicted to disk) — must survive to shadow disk Add.
        let run_a = Arc::new(MemoryRun::build(vec![OutputKV::new_delete(k, 200)]));
        let merged = MemoryRun::merge(&[run_a]);
        assert_eq!(merged.entries.len(), 1);
        assert!(merged.entries[0].is_delete());
    }

    #[serial_test::serial(ibd)]
    #[test]
    fn test_erase_since() {
        let k1 = make_key(1);
        let k2 = make_key(2);
        let mut run = MemoryRun::new_mutable();
        run.append_and_rebuild(&[OutputKV::new_add(k1, 50, 1), OutputKV::new_add(k2, 100, 2)]);
        run.erase_since(75);
        assert_eq!(run.entries.len(), 1);
        assert_eq!(run.entries[0].key, k1);
    }

    #[serial_test::serial(ibd)]
    #[test]
    fn test_mutable_append_reuses_merge_scratch() {
        fn add(n: u8, height: i32) -> OutputKV {
            OutputKV::new_add(make_key(n), height, n as u64)
        }

        let mut run = MemoryRun::new_mutable();
        // Empty tip sorts in place and does not merge.
        run.append_and_rebuild(&[add(30, 1), add(10, 1), add(20, 1)]);
        assert!(run.entries.windows(2).all(|w| w[0] <= w[1]));
        assert_eq!(run.merge_scratch.capacity(), 0);

        // `reserve` doubles. Once `merge_scratch` already fits the next tip, that
        // buffer is swapped into `entries` and its capacity must stay put.
        let mut saw_stable = false;
        for n in 4u8..40 {
            let batch = [add(n.wrapping_mul(7).wrapping_add(1), i32::from(n))];
            let spare = run.merge_scratch.capacity();
            let need = run.entries.len() + batch.len();
            run.append_and_rebuild(&batch);
            assert!(
                run.entries.windows(2).all(|w| w[0] <= w[1]),
                "append {n} broke sort"
            );
            if spare >= need {
                assert_eq!(
                    run.entries.capacity(),
                    spare,
                    "spare fit ({spare} >= {need}) but the merge buffer grew"
                );
                saw_stable = true;
                break;
            }
        }
        assert!(saw_stable, "no merge reused merge_scratch");

        let cloned = run.clone();
        assert_eq!(cloned.entries, run.entries);
        assert_eq!(cloned.batch_scratch.capacity(), 0);
        assert_eq!(cloned.merge_scratch.capacity(), 0);

        assert!(run.merge_scratch.capacity() > 0 || run.batch_scratch.capacity() > 0);
        run.freeze();
        assert!(!run.is_mutable);
        assert_eq!(run.batch_scratch.capacity(), 0);
        assert_eq!(run.merge_scratch.capacity(), 0);
        assert_eq!(run.lookup_key(&make_key(10), 0, i32::MAX), Some(10));
    }

    #[test]
    fn test_batch_lookup_indexed_prefetch_matches_lookup_key() {
        let mut entries = Vec::new();
        for i in 0u32..120 {
            let mut k = [0u8; 36];
            k[0..4].copy_from_slice(&i.to_be_bytes());
            entries.push(OutputKV::new_add(k, 100, u64::from(i) + 1));
            if i % 7 == 0 {
                entries.push(OutputKV::new_delete(k, 200));
            }
        }
        let run = MemoryRun::build(entries);
        assert!(!run.is_mutable);

        // Query 160 keys (> PREFETCH_DIST=16): mix of live Adds, spent Deletes, and absent keys.
        let keys: Vec<[u8; 36]> = (0u32..160)
            .map(|i| {
                let mut k = [0u8; 36];
                k[0..4].copy_from_slice(&i.to_be_bytes());
                k
            })
            .collect();
        let mut ids = vec![OutputId::MAX; keys.len()];
        let mut unresolved: Vec<usize> = (0..keys.len()).collect();
        run.batch_lookup_indexed(&keys, &mut ids, &mut unresolved, 0, i32::MAX);

        let mut expected_unresolved = Vec::new();
        for (i, k) in keys.iter().enumerate() {
            match run.lookup_key(k, 0, i32::MAX) {
                Some(id) => assert_eq!(ids[i], id, "mismatch at key {i}"),
                None => {
                    assert_eq!(ids[i], OutputId::MAX, "absent key {i} must stay MAX");
                    expected_unresolved.push(i);
                }
            }
        }
        assert_eq!(unresolved, expected_unresolved);
    }

    #[test]
    fn test_bloom_large_parallel_no_false_negatives() {
        // >= 65_536 entries exercises the parallel atomic Rayon build path when `rayon` is enabled.
        let n = 70_000u32;
        let entries: Vec<OutputKV> = (0..n)
            .map(|i| {
                let mut k = [0u8; 36];
                k[0..4].copy_from_slice(&i.to_le_bytes());
                k[32..36].copy_from_slice(&(i.wrapping_mul(2654435761)).to_le_bytes());
                OutputKV::new_add(k, 1, u64::from(i))
            })
            .collect();
        let bloom = BloomFilter::build(&entries);
        for e in &entries {
            assert!(
                bloom.may_contain(&e.key),
                "false negative in parallel bloom"
            );
        }
        // Spot-check false positive rate stays well below 2%.
        let mut fps = 0u32;
        for i in n..(n + 5_000) {
            let mut k = [0u8; 36];
            k[0..4].copy_from_slice(&i.to_le_bytes());
            k[32..36].copy_from_slice(&(i.wrapping_mul(2654435761)).to_le_bytes());
            if bloom.may_contain(&k) {
                fps += 1;
            }
        }
        assert!(
            fps < 150,
            "unexpectedly high FPR in parallel bloom: {fps}/5000"
        );
    }

    #[serial_test::serial(ibd)]
    #[test]
    fn wave21_streaming_merge_gc_iter_handles_all_gc_cases() {
        // Fence at height 15: cross-height spends at <= 15 cancel; spends at > 15 keep both.
        set_gc_fence(15);

        let k_same = make_key(1); // Add(10) + Del(10) -> same-height cancel
        let k_cross_cancel = make_key(2); // Add(5) + Del(12) -> cross-height cancel (12 <= fence)
        let k_cross_keep = make_key(3); // Add(5) + Del(20) -> kept (20 > fence)
        let k_dangling = make_key(4); // Del(18) only -> kept to shadow disk
        let k_live = make_key(5); // Add(9) only -> kept

        let r1 = Arc::new(MemoryRun::build(vec![
            OutputKV::new_add(k_same, 10, 101),
            OutputKV::new_add(k_cross_cancel, 5, 102),
            OutputKV::new_add(k_cross_keep, 5, 103),
            OutputKV::new_add(k_live, 9, 105),
        ]));
        let r2 = Arc::new(MemoryRun::build(vec![
            OutputKV::new_delete(k_same, 10),
            OutputKV::new_delete(k_cross_cancel, 12),
            OutputKV::new_delete(k_cross_keep, 20),
            OutputKV::new_delete(k_dangling, 18),
        ]));

        let inputs = [r1, r2];
        let streamed: Vec<OutputKV> = MemoryRunMergeGcIter::new(&inputs).collect();
        let merged = MemoryRun::merge(&inputs);
        assert_eq!(streamed, merged.entries);

        // Verify exact survivors: k_same & k_cross_cancel dropped; k_cross_keep kept (both),
        // k_dangling kept, k_live kept.
        assert_eq!(streamed.len(), 4);
        assert_eq!(streamed[0], OutputKV::new_delete(k_cross_keep, 20));
        assert_eq!(streamed[1], OutputKV::new_add(k_cross_keep, 5, 103));
        assert_eq!(streamed[2], OutputKV::new_delete(k_dangling, 18));
        assert_eq!(streamed[3], OutputKV::new_add(k_live, 9, 105));

        set_gc_fence(i32::MAX);
    }
}
