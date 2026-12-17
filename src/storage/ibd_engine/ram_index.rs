//! P9: Opt-in RAM UTXO Hash Index (`RamUtxoHashIndex`).
//!
//! 64-shard open-addressed SwissTable-style hash index mapping `OutputKey` (36 B)
//! to `OutputId` (8 B) with a 1-byte control tag per slot (`45 B/slot` total).
//!
//! # Two-Tier Height-Versioned Consistency
//!
//! BLVM's speculative pipeline appends heights `h+1 .. h+64` into `MemoryAge[0]`
//! while validation workers resolve inputs at arbitrary `before = h`.
//! `RamUtxoHashIndex` holds the **exact single-version UTXO set at `W_retired`**
//! (blocks retired in strict ascending consensus-validated height order):
//!
//! 1. Queries check in-memory ages (`MemoryAge[0..K_AGES]`) for `(W_retired, before)`.
//! 2. Remaining misses probe `RamUtxoHashIndex` in O(1) (single shard read-lock per
//!    contiguous key run, 16-byte SSE2 control-tag scan on x86_64).
//! 3. When `full_resident == true`, `before > W_retired_after`, and
//!    `disk_max_pushed_height <= W_retired_before`, any remaining miss is
//!    authoritatively NOT FOUND — **zero `DiskIndex` probes or preads**.
//! 4. Under `MemoryGuard` `Critical` / `Emergency` pressure, or in `BoundedCache`
//!    mode, `full_resident` drops to `false` and misses fall through seamlessly
//!    to `DiskIndex` without aborting IBD.
//!
//! # Activation
//!
//! Opt-in via `BLVM_IBD_RAM_INDEX` (default **off** until benchmarked):
//! - `0` / `false` / `off` / unset: disabled
//! - `1` / `true` / `on` / `auto`: auto-tiered from host RAM (`<16 GiB` disabled,
//!   `16–32 GiB` bounded hot cache, `>=32 GiB` full-resident)
//! - `full`: force full-resident mode
//! - `cache`: force bounded hot-cache mode
//! - `BLVM_IBD_RAM_INDEX_MAX_MB`: optional explicit byte budget cap in MiB
//! - `BLVM_IBD_RAM_INDEX_SHADOW=1`: run shadow equivalence check against full LSM

use super::types::{OUTPUT_ID_DELETED, OutputId, OutputKey};
use parking_lot::{Mutex, RwLock};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, AtomicUsize, Ordering};

/// Number of independent shards (top 6 bits of `OutputKey[0]`, uniform SHA256d txid).
pub const NUM_SHARDS: usize = 64;

/// Number of control bytes probed per SIMD / SWAR group.
const GROUP_WIDTH: usize = 16;

/// Control tag for an empty slot (high bit set, distinct from `CTRL_DELETED`).
const CTRL_EMPTY: u8 = 0x80;

/// Control tag for a deleted (tombstone) slot (high bit set, distinct from `CTRL_EMPTY`).
const CTRL_DELETED: u8 = 0xFE;

/// Minimum non-empty shard slot capacity (must be a power of two >= `GROUP_WIDTH`).
const MIN_SHARD_CAPACITY: usize = 64;

/// Fixed 44-byte packed entry (alignment 1, zero padding, safe Rust).
/// Combined with 1-byte `ctrl` tag = **45 bytes/slot**.
#[repr(C)]
#[derive(Clone, Copy)]
struct RamSlot {
    key: OutputKey,
    id_le: [u8; 8],
}

const _: () = assert!(std::mem::size_of::<RamSlot>() == 44);
const _: () = assert!(std::mem::align_of::<RamSlot>() == 1);

impl RamSlot {
    #[inline]
    const fn empty() -> Self {
        Self {
            key: [0u8; 36],
            id_le: [0u8; 8],
        }
    }

    #[inline]
    fn new(key: OutputKey, id: OutputId) -> Self {
        Self {
            key,
            id_le: id.to_le_bytes(),
        }
    }

    #[inline]
    fn id(&self) -> OutputId {
        OutputId::from_le_bytes(self.id_le)
    }

    #[inline]
    fn set_id(&mut self, id: OutputId) {
        self.id_le = id.to_le_bytes();
    }
}

/// Operating mode selected for [`RamUtxoHashIndex`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RamIndexMode {
    /// Disabled — pure LSM fallback, zero RAM allocated.
    Disabled,
    /// Bounded hot cache (`16–32 GiB` tier): hits return in 1 probe, misses fall back to LSM.
    BoundedCache { max_bytes: usize },
    /// Full-resident live UTXO index (`>=32 GiB` tier): misses skip `DiskIndex` completely.
    FullResident { max_bytes: usize },
}

/// Configuration for [`RamUtxoHashIndex`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RamIndexConfig {
    pub mode: RamIndexMode,
    /// When true, `UtxoIndex::batch_query` compares the RAM-accelerated result against
    /// the full LSM reference path on every query and panics on any mismatch.
    pub shadow_verify: bool,
}

impl RamIndexConfig {
    /// Parse configuration from `BLVM_IBD_RAM_INDEX` / `BLVM_IBD_RAM_INDEX_MAX_MB`
    /// / `BLVM_IBD_RAM_INDEX_SHADOW` and available host RAM (`avail_mb`).
    ///
    /// Default (unset or empty `BLVM_IBD_RAM_INDEX`) behaves as `"auto"` (selects
    /// `Disabled` below 16 GiB, `BoundedCache` at 16–32 GiB, `FullResident` at >= 32 GiB).
    /// Set `BLVM_IBD_RAM_INDEX=0` (or `false`/`off`) to opt out explicitly.
    pub fn from_env(avail_mb: u64) -> Self {
        let raw = std::env::var("BLVM_IBD_RAM_INDEX").ok();
        let max_mb_override = std::env::var("BLVM_IBD_RAM_INDEX_MAX_MB")
            .ok()
            .and_then(|s| s.trim().parse::<u64>().ok())
            .filter(|&mb| mb > 0);
        let shadow_verify = std::env::var("BLVM_IBD_RAM_INDEX_SHADOW")
            .ok()
            .is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "on"));
        Self::from_spec(raw.as_deref(), avail_mb, max_mb_override, shadow_verify)
    }

    /// Deterministic tier selector (pure function, directly unit-testable).
    pub fn from_spec(
        spec: Option<&str>,
        avail_mb: u64,
        max_mb_override: Option<u64>,
        shadow_verify: bool,
    ) -> Self {
        let mode_str = spec.map(|s| s.trim().to_ascii_lowercase());
        let effective_mb = if avail_mb > 0 {
            avail_mb
        } else {
            crate::utils::ram_tier::probe_avail_ram_mib()
        };
        let mb_to_bytes = |mb: u64| (mb as usize).saturating_mul(1024 * 1024);

        let mode = match mode_str.as_deref() {
            Some("0") | Some("false") | Some("off") => RamIndexMode::Disabled,
            Some("full") => {
                let default_mb = (effective_mb / 2).clamp(512, 16_384);
                let mb = max_mb_override.unwrap_or(default_mb);
                RamIndexMode::FullResident {
                    max_bytes: mb_to_bytes(mb),
                }
            }
            Some("cache") => {
                let default_mb = (effective_mb / 4).clamp(256, 6_144);
                let mb = max_mb_override.unwrap_or(default_mb);
                RamIndexMode::BoundedCache {
                    max_bytes: mb_to_bytes(mb),
                }
            }
            None | Some("") | Some("1") | Some("true") | Some("on") | Some("auto") => {
                if effective_mb < 16_384 {
                    RamIndexMode::Disabled
                } else if effective_mb < 32_768 {
                    let scaled_mb = ((effective_mb.saturating_sub(12_288)) / 3).clamp(2_048, 6_144);
                    let mb = max_mb_override.unwrap_or(scaled_mb);
                    RamIndexMode::BoundedCache {
                        max_bytes: mb_to_bytes(mb),
                    }
                } else {
                    let scaled_mb = (effective_mb / 2).clamp(8_192, 16_384);
                    let mb = max_mb_override.unwrap_or(scaled_mb);
                    RamIndexMode::FullResident {
                        max_bytes: mb_to_bytes(mb),
                    }
                }
            }
            Some(other) => {
                tracing::warn!(
                    "BLVM_IBD_RAM_INDEX={other:?} unrecognized (expected 0/1/auto/full/cache) — disabling"
                );
                RamIndexMode::Disabled
            }
        };
        if shadow_verify && matches!(mode, RamIndexMode::Disabled) {
            tracing::warn!(
                "BLVM_IBD_RAM_INDEX_SHADOW is set but the RAM index is off; the shadow check does not run"
            );
        }

        Self {
            mode,
            shadow_verify,
        }
    }
}

/// Snapshot of runtime statistics for [`RamUtxoHashIndex`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RamIndexStats {
    pub live_entries: usize,
    pub total_slots: usize,
    pub mem_bytes: usize,
    pub retired_height: i32,
    pub full_resident: bool,
    pub hits: u64,
    pub misses: u64,
    pub disk_skips: u64,
    pub evictions: u64,
    pub pressure_sheds: u64,
}

#[inline]
pub fn shard_for_key(key: &OutputKey) -> usize {
    (key[0] >> 2) as usize
}

/// Fast 64-bit hash of a 36-byte `OutputKey` (`txid[32] || vout_be[4]`).
///
/// Mixes multiple 64-bit lanes of the SHA256d txid with the vout index so
/// same-txid outputs (`vout = 0, 1, 2, ...`) avalanche into completely distinct
/// slots and `h2` control tags.
#[inline]
fn hash_output_key(key: &OutputKey) -> u64 {
    let w0 = u64::from_le_bytes(key[0..8].try_into().unwrap());
    let w1 = u64::from_le_bytes(key[8..16].try_into().unwrap());
    let w2 = u64::from_le_bytes(key[16..24].try_into().unwrap());
    let w3 = u64::from_le_bytes(key[24..32].try_into().unwrap());
    let vout = u64::from(u32::from_be_bytes(key[32..36].try_into().unwrap()));

    let mut h = w0
        ^ w1.rotate_left(17)
        ^ w2.rotate_left(37)
        ^ w3.rotate_left(51)
        ^ vout.wrapping_mul(0x9E37_79B9_7F4A_7C15);
    h ^= h >> 30;
    h = h.wrapping_mul(0xBF58_476D_1CE4_E5B9);
    h ^= h >> 27;
    h = h.wrapping_mul(0x94D0_49BB_1331_11EB);
    h ^ (h >> 31)
}

#[inline]
fn split_hash(hash: u64) -> (usize, u8) {
    let h1 = (hash >> 7) as usize;
    let h2 = (hash & 0x7F) as u8; // always in 0x00..=0x7F (high bit 0)
    (h1, h2)
}

/// Compare 16 contiguous control bytes against `tag`, returning a 16-bit bitmask.
#[inline]
fn group_match_byte(group: &[u8], tag: u8) -> u16 {
    debug_assert!(group.len() >= GROUP_WIDTH);
    #[cfg(target_arch = "x86_64")]
    {
        // SAFETY: SSE2 is architecturally mandatory on all x86_64 targets and
        // `group` is guaranteed to have length >= 16 bytes.
        unsafe {
            use std::arch::x86_64::{
                _mm_cmpeq_epi8, _mm_loadu_si128, _mm_movemask_epi8, _mm_set1_epi8,
            };
            let v = _mm_loadu_si128(group.as_ptr().cast());
            let needle = _mm_set1_epi8(tag as i8);
            _mm_movemask_epi8(_mm_cmpeq_epi8(v, needle)) as u16
        }
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        let mut mask = 0u16;
        for (i, &b) in group.iter().take(GROUP_WIDTH).enumerate() {
            if b == tag {
                mask |= 1u16 << i;
            }
        }
        mask
    }
}

/// Return a 16-bit mask of slots in `group` that are either `CTRL_EMPTY` or `CTRL_DELETED`
/// (both have high bit 1, while occupied `h2` tags have high bit 0).
#[inline]
fn group_match_empty_or_deleted(group: &[u8]) -> u16 {
    debug_assert!(group.len() >= GROUP_WIDTH);
    #[cfg(target_arch = "x86_64")]
    {
        // SAFETY: SSE2 is baseline on x86_64 and `group.len() >= 16`.
        // `_mm_movemask_epi8` extracts bit 7 of each byte: 1 for EMPTY/DELETED, 0 for FULL.
        unsafe {
            use std::arch::x86_64::{_mm_loadu_si128, _mm_movemask_epi8};
            let v = _mm_loadu_si128(group.as_ptr().cast());
            _mm_movemask_epi8(v) as u16
        }
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        let mut mask = 0u16;
        for (i, &b) in group.iter().take(GROUP_WIDTH).enumerate() {
            if (b & 0x80) != 0 {
                mask |= 1u16 << i;
            }
        }
        mask
    }
}

/// Best-effort transparent hugepage hint for large (>= 2 MiB) hash-table shard buffers.
///
/// Reduces 4 KiB dTLB misses on random outpoint probes under `transparent_hugepage=madvise`
/// (the default on Debian/Ubuntu/RHEL servers). Only advises page-aligned subranges strictly
/// contained inside `slice`.
#[cfg(target_os = "linux")]
fn hint_hugepage_slice<T>(slice: &[T]) {
    const HUGE_THRESHOLD_BYTES: usize = 2 * 1024 * 1024;
    let byte_len = std::mem::size_of_val(slice);
    if byte_len < HUGE_THRESHOLD_BYTES {
        return;
    }
    let page = {
        let p = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
        if p > 0 { p as usize } else { 4096 }
    };
    let start = slice.as_ptr() as usize;
    let end = start.saturating_add(byte_len);
    let aligned_start = (start.saturating_add(page - 1)) & !(page - 1);
    let aligned_end = end & !(page - 1);
    if aligned_end > aligned_start {
        // SAFETY: `[aligned_start, aligned_end)` is page-aligned and strictly contained inside
        // the live allocation `slice`; `MADV_HUGEPAGE` is a kernel backing-page hint only.
        unsafe {
            let _ = libc::madvise(
                aligned_start as *mut libc::c_void,
                aligned_end - aligned_start,
                libc::MADV_HUGEPAGE,
            );
        }
    }
}

#[cfg(not(target_os = "linux"))]
#[inline]
fn hint_hugepage_slice<T>(_slice: &[T]) {}

/// Single open-addressed SwissTable shard (`45 B/slot`).
struct RamShard {
    /// Control tags: length `cap + GROUP_WIDTH` when `cap > 0` (trailing 16 bytes
    /// mirror `ctrl[0..16]` for branchless wraparound group loads), else empty.
    ctrl: Vec<u8>,
    /// Contiguous 44-byte slots: length `cap`.
    entries: Vec<RamSlot>,
    /// Number of currently occupied slots.
    live: usize,
    /// Number of `CTRL_DELETED` tombstone slots.
    tombstones: usize,
    /// Hard power-of-two slot cap for this shard derived from the byte budget.
    max_slots: usize,
    /// Rolling cursor for bounded-cache eviction sweeps.
    evict_cursor: usize,
}

impl RamShard {
    fn new(max_slots: usize) -> Self {
        Self {
            ctrl: Vec::new(),
            entries: Vec::new(),
            live: 0,
            tombstones: 0,
            max_slots,
            evict_cursor: 0,
        }
    }

    #[inline]
    fn capacity(&self) -> usize {
        self.entries.len()
    }

    #[inline]
    fn mem_bytes(&self) -> usize {
        self.ctrl.capacity() + self.entries.capacity() * std::mem::size_of::<RamSlot>()
    }

    #[inline]
    fn max_load(cap: usize) -> usize {
        // 75% load factor keeps average probe length ~1.05 groups.
        (cap * 3) / 4
    }

    #[inline]
    fn set_ctrl(&mut self, idx: usize, tag: u8) {
        let cap = self.entries.len();
        self.ctrl[idx] = tag;
        if idx < GROUP_WIDTH {
            self.ctrl[cap + idx] = tag;
        }
    }

    fn allocate_empty(cap: usize) -> (Vec<u8>, Vec<RamSlot>) {
        debug_assert!(cap >= GROUP_WIDTH && cap.is_power_of_two());
        let ctrl = vec![CTRL_EMPTY; cap + GROUP_WIDTH];
        let entries = vec![RamSlot::empty(); cap];
        hint_hugepage_slice(&ctrl);
        hint_hugepage_slice(&entries);
        (ctrl, entries)
    }

    #[inline]
    fn get(&self, key: &OutputKey) -> Option<OutputId> {
        let cap = self.entries.len();
        if cap == 0 || self.live == 0 {
            return None;
        }
        let mask = cap - 1;
        let (h1, h2) = split_hash(hash_output_key(key));
        let mut group_pos = h1 & mask;
        let mut step = 0usize;
        loop {
            let group = &self.ctrl[group_pos..group_pos + GROUP_WIDTH];
            let mut m = group_match_byte(group, h2);
            while m != 0 {
                let bit = m.trailing_zeros() as usize;
                let slot = (group_pos + bit) & mask;
                if self.entries[slot].key == *key {
                    return Some(self.entries[slot].id());
                }
                m &= m - 1;
            }
            if group_match_byte(group, CTRL_EMPTY) != 0 {
                return None;
            }
            step += GROUP_WIDTH;
            group_pos = (group_pos + step) & mask;
        }
    }

    /// Insert or update `(key, id)`.
    ///
    /// Returns the number of unrelated entries evicted if the shard hit its
    /// `max_slots` budget cap (0 in the normal non-evicting path).
    fn insert(&mut self, key: OutputKey, id: OutputId) -> usize {
        if self.max_slots < MIN_SHARD_CAPACITY {
            return 1;
        }
        let mut evicted = 0usize;
        let cap = self.entries.len();
        if cap == 0 {
            let init_cap = MIN_SHARD_CAPACITY.min(self.max_slots);
            let (ctrl, entries) = Self::allocate_empty(init_cap);
            self.ctrl = ctrl;
            self.entries = entries;
        } else if self.live + self.tombstones + 1 > Self::max_load(cap) {
            evicted = self.rehash_or_evict();
        }

        let cap = self.entries.len();
        let mask = cap - 1;
        let (h1, h2) = split_hash(hash_output_key(&key));
        let mut group_pos = h1 & mask;
        let mut step = 0usize;
        let mut first_deleted: Option<usize> = None;

        loop {
            let group = &self.ctrl[group_pos..group_pos + GROUP_WIDTH];
            let mut m = group_match_byte(group, h2);
            while m != 0 {
                let bit = m.trailing_zeros() as usize;
                let slot = (group_pos + bit) & mask;
                if self.entries[slot].key == key {
                    self.entries[slot].set_id(id);
                    return evicted;
                }
                m &= m - 1;
            }

            if first_deleted.is_none() {
                let del_mask = group_match_byte(group, CTRL_DELETED);
                if del_mask != 0 {
                    first_deleted = Some((group_pos + del_mask.trailing_zeros() as usize) & mask);
                }
            }

            let empty_mask = group_match_byte(group, CTRL_EMPTY);
            if empty_mask != 0 {
                let target = match first_deleted {
                    Some(del_slot) => {
                        self.tombstones -= 1;
                        del_slot
                    }
                    None => (group_pos + empty_mask.trailing_zeros() as usize) & mask,
                };
                self.entries[target] = RamSlot::new(key, id);
                self.set_ctrl(target, h2);
                self.live += 1;
                return evicted;
            }

            step += GROUP_WIDTH;
            group_pos = (group_pos + step) & mask;
        }
    }

    /// Delete `key` if present. Returns `true` if a live entry was removed.
    fn remove(&mut self, key: &OutputKey) -> bool {
        let cap = self.entries.len();
        if cap == 0 || self.live == 0 {
            return false;
        }
        let mask = cap - 1;
        let (h1, h2) = split_hash(hash_output_key(key));
        let mut group_pos = h1 & mask;
        let mut step = 0usize;

        loop {
            let group = &self.ctrl[group_pos..group_pos + GROUP_WIDTH];
            let mut m = group_match_byte(group, h2);
            while m != 0 {
                let bit = m.trailing_zeros() as usize;
                let slot = (group_pos + bit) & mask;
                if self.entries[slot].key == *key {
                    self.set_ctrl(slot, CTRL_DELETED);
                    self.live -= 1;
                    self.tombstones += 1;
                    return true;
                }
                m &= m - 1;
            }
            if group_match_byte(group, CTRL_EMPTY) != 0 {
                return false;
            }
            step += GROUP_WIDTH;
            group_pos = (group_pos + step) & mask;
        }
    }

    /// Rehash to clear tombstones, grow up to `max_slots`, or evict 25% of
    /// live entries when pinned at `max_slots` (bounded hot-cache mode).
    fn rehash_or_evict(&mut self) -> usize {
        let cap = self.entries.len();
        if self.live < cap / 2 {
            // Plenty of space once tombstones are cleared: rehash at same capacity.
            self.rehash_to(cap);
            return 0;
        }
        let next_cap = cap.saturating_mul(2);
        if next_cap <= self.max_slots && next_cap.is_power_of_two() {
            self.rehash_to(next_cap);
            return 0;
        }
        // At budget ceiling: first reclaim tombstones if that leaves meaningful headroom.
        if self.tombstones > 0 && self.live < (cap * 5) / 8 {
            self.rehash_to(cap);
            return 0;
        }
        // Bounded-cache eviction: drop ~25% of live slots starting from rolling cursor,
        // then rehash cleanly at `cap` so probe chains stay short.
        let target_evict = (self.live / 4).max(1);
        let mut evicted = 0usize;
        let mask = cap - 1;
        let mut idx = self.evict_cursor & mask;
        let mut scanned = 0usize;
        while evicted < target_evict && scanned < cap {
            if (self.ctrl[idx] & 0x80) == 0 {
                self.set_ctrl(idx, CTRL_DELETED);
                self.live -= 1;
                self.tombstones += 1;
                evicted += 1;
            }
            // Stride by an odd coprime step so we sample across hash buckets uniformly.
            idx = (idx + 5) & mask;
            scanned += 1;
        }
        self.evict_cursor = idx;
        self.rehash_to(cap);
        evicted
    }

    fn rehash_to(&mut self, new_cap: usize) {
        let old_cap = self.entries.len();
        let (mut new_ctrl, mut new_entries) = Self::allocate_empty(new_cap);
        let new_mask = new_cap - 1;

        for i in 0..old_cap {
            if (self.ctrl[i] & 0x80) != 0 {
                continue;
            }
            let slot_val = self.entries[i];
            let (h1, h2) = split_hash(hash_output_key(&slot_val.key));
            let mut group_pos = h1 & new_mask;
            let mut step = 0usize;
            loop {
                let group = &new_ctrl[group_pos..group_pos + GROUP_WIDTH];
                let free_mask = group_match_empty_or_deleted(group);
                if free_mask != 0 {
                    let target = (group_pos + free_mask.trailing_zeros() as usize) & new_mask;
                    new_entries[target] = slot_val;
                    new_ctrl[target] = h2;
                    if target < GROUP_WIDTH {
                        new_ctrl[new_cap + target] = h2;
                    }
                    break;
                }
                step += GROUP_WIDTH;
                group_pos = (group_pos + step) & new_mask;
            }
        }

        self.ctrl = new_ctrl;
        self.entries = new_entries;
        self.tombstones = 0;
    }

    /// Drop all entries and release backing Vec allocations back to the allocator.
    fn clear_and_release(&mut self) -> usize {
        let freed = self.mem_bytes();
        self.ctrl = Vec::new();
        self.entries = Vec::new();
        self.live = 0;
        self.tombstones = 0;
        self.evict_cursor = 0;
        freed
    }
}

/// Compute the largest power-of-two per-shard slot cap whose 64-shard footprint
/// fits inside `max_bytes`.
fn max_slots_per_shard_for_budget(max_bytes: usize) -> usize {
    let bytes_per_slot = std::mem::size_of::<RamSlot>() + 1; // 45 bytes
    let total_slots = max_bytes / bytes_per_slot;
    let raw_per_shard = total_slots / NUM_SHARDS;
    if raw_per_shard < MIN_SHARD_CAPACITY {
        return MIN_SHARD_CAPACITY;
    }
    // Highest power of two <= raw_per_shard.
    1usize << (usize::BITS - 1 - raw_per_shard.leading_zeros())
}

/// 64-shard open-addressed RAM UTXO index tracking the exact live UTXO set at `W_retired`.
pub struct RamUtxoHashIndex {
    shards: [RwLock<RamShard>; NUM_SHARDS],
    /// Exact consensus-validated block height applied to this index (`-1` = none yet).
    retired_height: AtomicI32,
    /// True iff this index holds 100% of live UTXOs `<= retired_height` (zero evictions,
    /// zero pressure sheds, seeded through `retired_height`). When true, misses after
    /// checking in-memory ages are authoritative NOT FOUND (skip `DiskIndex`).
    full_resident: AtomicBool,
    /// Configured initial mode (preserved for telemetry).
    mode: RamIndexMode,
    /// Run shadow verification against full LSM on every `batch_query`.
    shadow_verify: bool,
    /// Running live entry count across all shards.
    live_entries: AtomicUsize,
    /// Approximate backing byte footprint across all shards.
    mem_bytes: AtomicUsize,
    /// Telemetry counters.
    hits: AtomicU64,
    misses: AtomicU64,
    disk_skips: AtomicU64,
    evictions: AtomicU64,
    pressure_sheds: AtomicU64,
    /// Tracks whether critical-pressure half-shed has already released odd shards.
    critical_shed_done: AtomicBool,
    /// Monotonic epoch incremented on every pressure shed or reorg invalidation.
    /// Prevents `seed_live_iter` from promoting `full_resident = true` if a shed
    /// cleared shards concurrently during warm-up.
    shed_epoch: AtomicU64,
    /// Serializes `shed_epoch` / `full_resident` transitions between `seed_live_iter`
    /// and concurrent pressure sheds or reorg invalidations (never nested with shard locks).
    residency_lock: Mutex<()>,
}

impl RamUtxoHashIndex {
    /// Construct from [`RamIndexConfig`]. Returns `None` if `config.mode == Disabled`.
    pub fn from_config(config: RamIndexConfig) -> Option<Self> {
        match config.mode {
            RamIndexMode::Disabled => None,
            RamIndexMode::BoundedCache { max_bytes } => Some(Self::new_inner(
                config.mode,
                max_bytes,
                false,
                config.shadow_verify,
            )),
            RamIndexMode::FullResident { max_bytes } => Some(Self::new_inner(
                config.mode,
                max_bytes,
                true,
                config.shadow_verify,
            )),
        }
    }

    /// Construct a full-resident index with an explicit byte budget (for tests / callers).
    pub fn new_full_resident(max_bytes: usize, shadow_verify: bool) -> Self {
        Self::new_inner(
            RamIndexMode::FullResident { max_bytes },
            max_bytes,
            true,
            shadow_verify,
        )
    }

    /// Construct a bounded hot-cache index with an explicit byte budget (for tests / callers).
    pub fn new_bounded_cache(max_bytes: usize, shadow_verify: bool) -> Self {
        Self::new_inner(
            RamIndexMode::BoundedCache { max_bytes },
            max_bytes,
            false,
            shadow_verify,
        )
    }

    fn new_inner(
        mode: RamIndexMode,
        max_bytes: usize,
        start_full_resident: bool,
        shadow_verify: bool,
    ) -> Self {
        let max_slots = max_slots_per_shard_for_budget(max_bytes);
        let shards = std::array::from_fn(|_| RwLock::new(RamShard::new(max_slots)));
        Self {
            shards,
            retired_height: AtomicI32::new(-1),
            full_resident: AtomicBool::new(start_full_resident),
            mode,
            shadow_verify,
            live_entries: AtomicUsize::new(0),
            mem_bytes: AtomicUsize::new(0),
            hits: AtomicU64::new(0),
            misses: AtomicU64::new(0),
            disk_skips: AtomicU64::new(0),
            evictions: AtomicU64::new(0),
            pressure_sheds: AtomicU64::new(0),
            critical_shed_done: AtomicBool::new(false),
            shed_epoch: AtomicU64::new(0),
            residency_lock: Mutex::new(()),
        }
    }

    #[inline]
    pub fn mode(&self) -> RamIndexMode {
        self.mode
    }

    #[inline]
    pub fn shadow_verify(&self) -> bool {
        self.shadow_verify
    }

    #[inline]
    pub fn is_full_resident(&self) -> bool {
        self.full_resident.load(Ordering::Acquire)
    }

    #[inline]
    pub fn retired_height(&self) -> i32 {
        self.retired_height.load(Ordering::Acquire)
    }

    #[inline]
    pub fn mem_bytes(&self) -> usize {
        self.mem_bytes.load(Ordering::Relaxed)
    }

    #[inline]
    pub fn live_entries(&self) -> usize {
        self.live_entries.load(Ordering::Relaxed)
    }

    #[inline]
    pub fn note_disk_skip(&self) {
        self.disk_skips.fetch_add(1, Ordering::Relaxed);
    }

    /// Demote `full_resident` (e.g., on cold resume before disk warm-up finishes).
    pub fn mark_not_full_resident(&self) {
        self.full_resident.store(false, Ordering::Release);
    }

    /// Single-key lookup (primarily for unit tests and diagnostics).
    pub fn get(&self, key: &OutputKey) -> Option<OutputId> {
        let shard_idx = shard_for_key(key);
        let guard = self.shards[shard_idx].read();
        guard.get(key)
    }

    /// Probe `unresolved` keys against the 64-shard index.
    ///
    /// Because `keys` is sorted lexicographically by `OutputKey` and shard index is
    /// `key[0] >> 2`, keys for the same shard are contiguous — each touched shard's
    /// read lock is acquired **at most once** per block query.
    ///
    /// Found keys are written into `ids[idx]` and removed from `unresolved` in-place.
    pub fn batch_query_indexed(
        &self,
        keys: &[OutputKey],
        ids: &mut [OutputId],
        unresolved: &mut Vec<usize>,
    ) {
        if unresolved.is_empty() {
            return;
        }
        let mut write = 0usize;
        let mut local_hits = 0u64;
        let mut local_misses = 0u64;
        let len = unresolved.len();
        let mut i = 0usize;

        while i < len {
            let first_idx = unresolved[i];
            let shard_idx = shard_for_key(&keys[first_idx]);
            let guard = self.shards[shard_idx].read();
            while i < len {
                let idx = unresolved[i];
                let key = &keys[idx];
                if shard_for_key(key) != shard_idx {
                    break;
                }
                if let Some(id) = guard.get(key) {
                    ids[idx] = id;
                    local_hits += 1;
                } else {
                    unresolved[write] = idx;
                    write += 1;
                    local_misses += 1;
                }
                i += 1;
            }
        }

        unresolved.truncate(write);
        if local_hits > 0 {
            self.hits.fetch_add(local_hits, Ordering::Relaxed);
        }
        if local_misses > 0 {
            self.misses.fetch_add(local_misses, Ordering::Relaxed);
        }
    }

    /// Apply all `(OutputKey, OutputId)` ops for a single consensus-validated retiring block
    /// `height` (`OUTPUT_ID_DELETED` deletes; any other `OutputId` inserts/updates).
    ///
    /// Must be called in strict ascending height order (`W_retired + 1`).
    /// When `ops` is sorted by `OutputKey` (the normal `UtxoIndex` path), each touched
    /// shard's write lock is acquired **at most once**.
    pub fn apply_block(&self, height: i32, ops: &[(OutputKey, OutputId)]) {
        let mut i = 0usize;
        let len = ops.len();
        let mut any_evicted = false;
        let mut evicted_total = 0u64;

        while i < len {
            let shard_idx = shard_for_key(&ops[i].0);
            let mut guard = self.shards[shard_idx].write();
            let live_before = guard.live;
            let bytes_before = guard.mem_bytes();

            while i < len && shard_for_key(&ops[i].0) == shard_idx {
                let (key, id) = ops[i];
                if id == OUTPUT_ID_DELETED {
                    guard.remove(&key);
                } else {
                    let ev = guard.insert(key, id);
                    if ev > 0 {
                        any_evicted = true;
                        evicted_total += ev as u64;
                    }
                }
                i += 1;
            }

            let live_after = guard.live;
            let bytes_after = guard.mem_bytes();
            drop(guard);

            update_atomic_delta(&self.live_entries, live_before, live_after);
            update_atomic_delta(&self.mem_bytes, bytes_before, bytes_after);
        }

        if any_evicted {
            self.evictions.fetch_add(evicted_total, Ordering::Relaxed);
            if self.full_resident.swap(false, Ordering::AcqRel) {
                tracing::warn!(
                    "[IBD_RAM_INDEX] h={height} shard budget cap hit (evicted={evicted_total}, mem_mb={}) — demoting full_resident=false (LSM fallback active)",
                    self.mem_bytes() / (1024 * 1024)
                );
            }
        }

        self.retired_height.fetch_max(height, Ordering::Release);
    }

    /// Seed the index from a stream of live `(OutputKey, OutputId)` pairs at `through_height`
    /// (used after resuming from an existing commit slot or checkpoint).
    ///
    /// Restores `full_resident = true` iff `self.mode` is `FullResident`, zero evictions
    /// occurred during seeding, and no concurrent pressure shed or reorg invalidation
    /// fired while warming.
    pub fn seed_live_iter<I>(&self, through_height: i32, iter: I)
    where
        I: IntoIterator<Item = (OutputKey, OutputId)>,
    {
        // Clear any stale state first, then snapshot the shed epoch before scanning.
        self.clear_all_shards();
        self.critical_shed_done.store(false, Ordering::Release);
        let epoch0 = self.shed_epoch.load(Ordering::Acquire);

        let mut any_evicted = false;
        let mut evicted_total = 0u64;
        let mut aborted_by_shed = false;

        // Batch per shard in small chunks so lock acquisition stays amortized O(1).
        let mut shard_bufs: [Vec<(OutputKey, OutputId)>; NUM_SHARDS] =
            std::array::from_fn(|_| Vec::new());
        const FLUSH_BATCH: usize = 2_048;

        for (key, id) in iter {
            if id == OUTPUT_ID_DELETED {
                continue;
            }
            let s = shard_for_key(&key);
            shard_bufs[s].push((key, id));
            if shard_bufs[s].len() >= FLUSH_BATCH {
                if self.shed_epoch.load(Ordering::Acquire) != epoch0 {
                    aborted_by_shed = true;
                    break;
                }
                let ev = self.insert_batch_into_shard(s, &shard_bufs[s]);
                if ev > 0 {
                    any_evicted = true;
                    evicted_total += ev as u64;
                }
                shard_bufs[s].clear();
            }
        }
        if !aborted_by_shed {
            for (s, buf) in shard_bufs.iter().enumerate() {
                if !buf.is_empty() {
                    if self.shed_epoch.load(Ordering::Acquire) != epoch0 {
                        aborted_by_shed = true;
                        break;
                    }
                    let ev = self.insert_batch_into_shard(s, buf);
                    if ev > 0 {
                        any_evicted = true;
                        evicted_total += ev as u64;
                    }
                }
            }
        }
        drop(shard_bufs);

        if any_evicted {
            self.evictions.fetch_add(evicted_total, Ordering::Relaxed);
        }

        let shed_during_warm = {
            let _guard = self.residency_lock.lock();
            let shed = aborted_by_shed || self.shed_epoch.load(Ordering::Acquire) != epoch0;
            let want_full =
                matches!(self.mode, RamIndexMode::FullResident { .. }) && !any_evicted && !shed;
            self.retired_height.store(through_height, Ordering::Release);
            self.full_resident.store(want_full, Ordering::Release);
            shed
        };
        if shed_during_warm {
            // Release any partial shard allocations inserted before the concurrent shed was noticed.
            self.clear_all_shards();
        }
    }

    fn insert_batch_into_shard(&self, shard_idx: usize, batch: &[(OutputKey, OutputId)]) -> usize {
        let mut guard = self.shards[shard_idx].write();
        let live_before = guard.live;
        let bytes_before = guard.mem_bytes();
        let mut evicted = 0usize;
        for &(key, id) in batch {
            evicted += guard.insert(key, id);
        }
        let live_after = guard.live;
        let bytes_after = guard.mem_bytes();
        drop(guard);
        update_atomic_delta(&self.live_entries, live_before, live_after);
        update_atomic_delta(&self.mem_bytes, bytes_before, bytes_after);
        evicted
    }

    /// Graceful `Critical` pressure shed: demote `full_resident = false` and release
    /// half of the shards (odd shard indices) back to the allocator so RSS drops
    /// immediately while even shards keep serving hot hits and LSM covers misses.
    ///
    /// Returns bytes released.
    pub fn on_pressure_critical(&self) -> usize {
        {
            let _guard = self.residency_lock.lock();
            self.shed_epoch.fetch_add(1, Ordering::AcqRel);
            self.full_resident.store(false, Ordering::Release);
        }
        if self.critical_shed_done.swap(true, Ordering::AcqRel) {
            return 0;
        }
        let mut freed_total = 0usize;
        for shard_idx in (1..NUM_SHARDS).step_by(2) {
            let mut guard = self.shards[shard_idx].write();
            let live_before = guard.live;
            let bytes_before = guard.mem_bytes();
            let freed = guard.clear_and_release();
            drop(guard);
            update_atomic_delta(&self.live_entries, live_before, 0);
            update_atomic_delta(&self.mem_bytes, bytes_before, 0);
            freed_total += freed;
        }
        if freed_total > 0 {
            self.pressure_sheds.fetch_add(1, Ordering::Relaxed);
            tracing::warn!(
                "[IBD_RAM_INDEX] Critical pressure shed: demoted full_resident=false, freed {} MiB across 32 shards",
                freed_total / (1024 * 1024)
            );
        }
        freed_total
    }

    /// Hard `Emergency` pressure shed: demote `full_resident = false` and release
    /// 100% of shard memory back to the allocator immediately. Pure LSM fallback resumes.
    ///
    /// Returns bytes released.
    pub fn on_pressure_emergency(&self) -> usize {
        {
            let _guard = self.residency_lock.lock();
            self.shed_epoch.fetch_add(1, Ordering::AcqRel);
            self.full_resident.store(false, Ordering::Release);
        }
        self.critical_shed_done.store(true, Ordering::Release);
        let freed_total = self.clear_all_shards();
        if freed_total > 0 {
            self.pressure_sheds.fetch_add(1, Ordering::Relaxed);
            tracing::warn!(
                "[IBD_RAM_INDEX] Emergency pressure shed: demoted full_resident=false, freed {} MiB across all 64 shards",
                freed_total / (1024 * 1024)
            );
        }
        freed_total
    }

    /// Deep reorg invalidation when `erase_since(since)` rolls back at or below `W_retired`.
    pub fn invalidate_for_reorg(&self, since: i32) {
        {
            let _guard = self.residency_lock.lock();
            self.shed_epoch.fetch_add(1, Ordering::AcqRel);
            self.full_resident.store(false, Ordering::Release);
        }
        self.retired_height.store(since - 1, Ordering::Release);
        self.clear_all_shards();
    }

    fn clear_all_shards(&self) -> usize {
        let mut freed_total = 0usize;
        for shard in &self.shards {
            let mut guard = shard.write();
            let live_before = guard.live;
            let bytes_before = guard.mem_bytes();
            let freed = guard.clear_and_release();
            drop(guard);
            update_atomic_delta(&self.live_entries, live_before, 0);
            update_atomic_delta(&self.mem_bytes, bytes_before, 0);
            freed_total += freed;
        }
        freed_total
    }

    /// Snapshot runtime telemetry for `MEM_REPORT` / IBD diagnostics.
    pub fn stats(&self) -> RamIndexStats {
        let mut total_slots = 0usize;
        for shard in &self.shards {
            total_slots += shard.read().capacity();
        }
        RamIndexStats {
            live_entries: self.live_entries(),
            total_slots,
            mem_bytes: self.mem_bytes(),
            retired_height: self.retired_height(),
            full_resident: self.is_full_resident(),
            hits: self.hits.load(Ordering::Relaxed),
            misses: self.misses.load(Ordering::Relaxed),
            disk_skips: self.disk_skips.load(Ordering::Relaxed),
            evictions: self.evictions.load(Ordering::Relaxed),
            pressure_sheds: self.pressure_sheds.load(Ordering::Relaxed),
        }
    }
}

#[inline]
fn update_atomic_delta(counter: &AtomicUsize, before: usize, after: usize) {
    if after > before {
        counter.fetch_add(after - before, Ordering::Relaxed);
    } else if before > after {
        counter.fetch_sub(before - after, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn make_key(seed: u64, vout: u32) -> OutputKey {
        let mut k = [0u8; 36];
        let mut x = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15).wrapping_add(1);
        for chunk in k[0..32].chunks_exact_mut(8) {
            x ^= x >> 30;
            x = x.wrapping_mul(0xBF58_476D_1CE4_E5B9);
            x ^= x >> 27;
            chunk.copy_from_slice(&x.to_le_bytes());
        }
        k[32..36].copy_from_slice(&vout.to_be_bytes());
        k
    }

    #[test]
    fn slot_layout_is_exact_45_bytes() {
        assert_eq!(std::mem::size_of::<RamSlot>(), 44);
        assert_eq!(std::mem::align_of::<RamSlot>(), 1);
        assert_eq!(std::mem::size_of::<RamSlot>() + 1, 45);
    }

    #[test]
    fn config_tier_selection_matches_design() {
        // Unset / empty behaves as "auto": FullResident >= 32 GiB, BoundedCache 16–32 GiB, Disabled < 16 GiB.
        assert_eq!(
            RamIndexConfig::from_spec(None, 65_536, None, false).mode,
            RamIndexMode::FullResident {
                max_bytes: 16 * 1024 * 1024 * 1024,
            }
        );
        assert!(matches!(
            RamIndexConfig::from_spec(Some(""), 24_576, None, false).mode,
            RamIndexMode::BoundedCache { .. }
        ));
        assert_eq!(
            RamIndexConfig::from_spec(None, 12_000, None, false).mode,
            RamIndexMode::Disabled
        );
        // SHADOW with no RAM_INDEX selects the auto tier.
        assert!(matches!(
            RamIndexConfig::from_spec(None, 65_536, None, true).mode,
            RamIndexMode::FullResident { .. }
        ));
        // Explicit "0" / "false" / "off" stay Disabled (opt-out), even with SHADOW.
        assert_eq!(
            RamIndexConfig::from_spec(Some("0"), 65_536, None, true).mode,
            RamIndexMode::Disabled
        );
        assert_eq!(
            RamIndexConfig::from_spec(Some("0"), 65_536, None, false).mode,
            RamIndexMode::Disabled
        );
        assert_eq!(
            RamIndexConfig::from_spec(Some("false"), 65_536, None, false).mode,
            RamIndexMode::Disabled
        );
        assert_eq!(
            RamIndexConfig::from_spec(Some("off"), 65_536, None, false).mode,
            RamIndexMode::Disabled
        );

        // < 16 GiB: disabled even when auto/1.
        assert_eq!(
            RamIndexConfig::from_spec(Some("1"), 12_000, None, false).mode,
            RamIndexMode::Disabled
        );

        // 16–32 GiB: bounded hot cache (2–6 GiB).
        match RamIndexConfig::from_spec(Some("1"), 24_576, None, false).mode {
            RamIndexMode::BoundedCache { max_bytes } => {
                assert!(max_bytes >= 2 * 1024 * 1024 * 1024);
                assert!(max_bytes <= 6 * 1024 * 1024 * 1024);
            }
            other => panic!("expected BoundedCache for 24 GiB host, got {other:?}"),
        }

        // >= 32 GiB: full resident (8–16 GiB).
        match RamIndexConfig::from_spec(Some("auto"), 65_536, None, false).mode {
            RamIndexMode::FullResident { max_bytes } => {
                assert_eq!(max_bytes, 16 * 1024 * 1024 * 1024);
            }
            other => panic!("expected FullResident for 64 GiB host, got {other:?}"),
        }

        // Explicit overrides.
        assert_eq!(
            RamIndexConfig::from_spec(Some("full"), 8_192, Some(256), true),
            RamIndexConfig {
                mode: RamIndexMode::FullResident {
                    max_bytes: 256 * 1024 * 1024,
                },
                shadow_verify: true,
            }
        );
    }

    #[test]
    fn randomized_200k_ops_match_hashmap_exactly() {
        // 64 MiB budget easily fits 200k slots (~9 MiB) with zero evictions.
        let idx = RamUtxoHashIndex::new_full_resident(64 * 1024 * 1024, false);
        let mut model: HashMap<OutputKey, OutputId> = HashMap::new();
        let mut rng: u64 = 0xDEAD_BEEF_CAFE_BABE;
        let mut next_rng = || {
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            rng
        };

        let mut pool: Vec<OutputKey> = Vec::with_capacity(60_000);
        for height in 1..=200 {
            let mut ops: Vec<(OutputKey, OutputId)> = Vec::with_capacity(1_000);
            // Insert 600 fresh keys (including multiple vouts per txid).
            for j in 0..600u32 {
                let seed = (height as u64) * 1_000 + (j / 3) as u64;
                let key = make_key(seed, j % 3);
                let id = ((height as u64) << 20) | (j as u64 + 1);
                pool.push(key);
                ops.push((key, id));
            }
            // Spend ~400 existing keys (some already spent to test delete-miss idempotence).
            for _ in 0..400 {
                if !pool.is_empty() {
                    let pick = (next_rng() as usize) % pool.len();
                    let key = pool[pick];
                    ops.push((key, OUTPUT_ID_DELETED));
                }
            }
            // Deduplicate per-block keys keeping last op, then sort by OutputKey.
            let mut block_map: HashMap<OutputKey, OutputId> = HashMap::new();
            for (k, id) in ops {
                block_map.insert(k, id);
            }
            let mut sorted_ops: Vec<(OutputKey, OutputId)> = block_map.into_iter().collect();
            sorted_ops.sort_unstable_by_key(|(k, _)| *k);

            for &(k, id) in &sorted_ops {
                if id == OUTPUT_ID_DELETED {
                    model.remove(&k);
                } else {
                    model.insert(k, id);
                }
            }
            idx.apply_block(height, &sorted_ops);

            // Spot-check batch_query every 20 blocks.
            if height % 20 == 0 {
                let mut query_keys: Vec<OutputKey> = Vec::with_capacity(500);
                for _ in 0..400 {
                    let pick = (next_rng() as usize) % pool.len();
                    query_keys.push(pool[pick]);
                }
                for m in 0..100u32 {
                    query_keys.push(make_key(999_999_000 + m as u64, 0));
                }
                query_keys.sort_unstable();
                let mut ids = vec![OutputId::MAX; query_keys.len()];
                let mut unresolved: Vec<usize> = (0..query_keys.len()).collect();
                idx.batch_query_indexed(&query_keys, &mut ids, &mut unresolved);

                for (i, key) in query_keys.iter().enumerate() {
                    match model.get(key) {
                        Some(&expected) => {
                            assert_eq!(ids[i], expected, "mismatch at h={height} i={i}");
                            assert!(!unresolved.contains(&i));
                        }
                        None => {
                            assert_eq!(ids[i], OutputId::MAX, "false hit at h={height} i={i}");
                            assert!(unresolved.contains(&i));
                        }
                    }
                }
            }
        }

        assert!(idx.is_full_resident());
        assert_eq!(idx.retired_height(), 200);
        assert_eq!(idx.live_entries(), model.len());
        // Exhaustive verification of every live key in the reference map.
        for (key, &expected) in &model {
            assert_eq!(idx.get(key), Some(expected));
        }
    }

    #[test]
    fn bounded_cache_evicts_and_demotes_full_resident_without_corrupting_remaining() {
        // Tiny budget (~64 slots/shard × 64 shards = 4096 total slots -> ~184 KiB).
        let idx = RamUtxoHashIndex::new_full_resident(200 * 1024, false);
        assert!(idx.is_full_resident());

        let mut ops: Vec<(OutputKey, OutputId)> = (0..8_000u64)
            .map(|i| (make_key(i, 0), (i + 1) << 20))
            .collect();
        ops.sort_unstable_by_key(|(k, _)| *k);
        idx.apply_block(1, &ops);

        // Exceeded budget -> must demote full_resident=false so DiskIndex covers misses!
        assert!(!idx.is_full_resident());
        let stats = idx.stats();
        assert!(stats.evictions > 0);
        assert!(stats.live_entries > 0 && stats.live_entries < 8_000);

        // Every surviving entry MUST still return its exact OutputId (no corruption).
        let mut hits = 0usize;
        for &(key, expected_id) in &ops {
            if let Some(got) = idx.get(&key) {
                assert_eq!(got, expected_id);
                hits += 1;
            }
        }
        assert_eq!(hits, stats.live_entries);
    }

    #[test]
    fn pressure_critical_and_emergency_shed_ram_and_demote() {
        let idx = RamUtxoHashIndex::new_full_resident(16 * 1024 * 1024, false);
        let mut ops: Vec<(OutputKey, OutputId)> = (0..20_000u64)
            .map(|i| (make_key(i, 0), (i + 1) << 20))
            .collect();
        ops.sort_unstable_by_key(|(k, _)| *k);
        idx.apply_block(50, &ops);

        let bytes_full = idx.mem_bytes();
        assert!(bytes_full > 0);
        assert!(idx.is_full_resident());

        let freed_crit = idx.on_pressure_critical();
        assert!(freed_crit > 0);
        assert!(!idx.is_full_resident());
        assert!(idx.mem_bytes() < bytes_full);
        assert!(idx.live_entries() > 0);

        // Even shards remain intact and exact after critical half-shed.
        for &(key, expected_id) in &ops {
            if shard_for_key(&key) % 2 == 0 {
                assert_eq!(idx.get(&key), Some(expected_id));
            } else {
                assert_eq!(idx.get(&key), None);
            }
        }

        let freed_emerg = idx.on_pressure_emergency();
        assert!(freed_emerg > 0);
        assert_eq!(idx.mem_bytes(), 0);
        assert_eq!(idx.live_entries(), 0);
        assert!(!idx.is_full_resident());
    }

    #[test]
    fn seed_live_iter_restores_full_resident_state() {
        let idx = RamUtxoHashIndex::new_full_resident(16 * 1024 * 1024, false);
        idx.mark_not_full_resident();
        assert!(!idx.is_full_resident());

        let seed: Vec<(OutputKey, OutputId)> = (0..10_000u64)
            .map(|i| (make_key(i + 500, 1), (i + 10) << 20))
            .collect();
        idx.seed_live_iter(420_000, seed.iter().copied());

        assert!(idx.is_full_resident());
        assert_eq!(idx.retired_height(), 420_000);
        assert_eq!(idx.live_entries(), seed.len());
        for &(k, id) in &seed {
            assert_eq!(idx.get(&k), Some(id));
        }
    }

    #[test]
    fn seed_live_iter_stays_not_full_resident_when_emergency_shed_fires_mid_warm() {
        let idx = RamUtxoHashIndex::new_full_resident(16 * 1024 * 1024, false);
        idx.mark_not_full_resident();
        assert!(!idx.is_full_resident());

        // Simulate `ibd-engine-memguard` calling `on_pressure_emergency` mid-warm:
        // `seed_live_iter` must abort early, release partial shards, and NEVER promote
        // `full_resident = true` (which would skip DiskIndex for shed keys).
        let seed_iter = (0..100_000u64).map(|i| {
            if i == 50_000 {
                let _ = idx.on_pressure_emergency();
            }
            (make_key(i + 1_000, 2), (i + 1) << 20)
        });
        idx.seed_live_iter(300_287, seed_iter);

        assert!(
            !idx.is_full_resident(),
            "concurrent Emergency shed during warm must prevent full_resident=true promotion"
        );
        assert_eq!(idx.retired_height(), 300_287);
        assert_eq!(idx.live_entries(), 0);
        assert_eq!(idx.mem_bytes(), 0);
    }

    #[test]
    fn seed_live_iter_stays_not_full_resident_when_critical_shed_fires_mid_warm() {
        let idx = RamUtxoHashIndex::new_full_resident(16 * 1024 * 1024, false);
        idx.mark_not_full_resident();

        let seed_iter = (0..100_000u64).map(|i| {
            if i == 50_000 {
                let _ = idx.on_pressure_critical();
            }
            (make_key(i + 2_000, 3), (i + 1) << 20)
        });
        idx.seed_live_iter(300_287, seed_iter);

        assert!(
            !idx.is_full_resident(),
            "concurrent Critical shed during warm must prevent full_resident=true promotion"
        );
    }
}
