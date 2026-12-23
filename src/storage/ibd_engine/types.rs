//! Core types for the IBD UTXO engine.
//!
//! Key design choices vs the existing disk_utxo layer:
//! - `OutputKey = [u8; 36]` (txid 32B + vout u32 BE 4B) vs legacy `OutPointKey = [u8; 40]`
//!   (txid 32B + vout u64 LE 8B). 36B fits tighter in cache and sorts lexicographically.
//! - `OutputHeader` is `repr(C)` fixed-layout — memcpy safe, no bincode round-trip.
//! - `OutputKV` is 52 bytes: fits ~78 per 4096-byte cache line group; height and table id
//!   are separate fields rather than bit-packed into the key.
//! - `IdCodec` packs `{offset: 44 bits, length: 20 bits}` into a single `u64` table id.

use blvm_protocol::types::SharedByteString;
use std::sync::atomic::AtomicU64;
#[cfg(feature = "alloc-counters")]
use std::sync::atomic::Ordering;

/// Cumulative count of `output_detail_from_parts` calls.
/// Only updated when the `alloc-counters` feature is enabled (off in release builds).
pub static OUTPUT_DETAIL_CREATED: AtomicU64 = AtomicU64::new(0);
/// Currently live `OutputDetail` instances (incremented at construction, decremented at Drop).
/// Only updated when the `alloc-counters` feature is enabled (off in release builds).
pub static OUTPUT_DETAIL_LIVE: AtomicU64 = AtomicU64::new(0);

/// 36-byte UTXO key: txid (32 bytes) || vout (u32 big-endian, 4 bytes).
///
/// Big-endian vout means the key is lexicographically sortable and maps to `OutPoint` ordering.
/// Converted from the existing `OutPointKey = [u8; 40]` (u64 LE vout) via `to_output_key`.
pub type OutputKey = [u8; 36];

/// Packed table offset + length: `offset << 20 | length`.
/// - Offset: upper 44 bits → max 16 TB flat file.
/// - Length: lower 20 bits → max 1 MB per UTXO (sufficient for any script).
pub type OutputId = u64;

/// Sentinel: UTXO found in the memory age hierarchy but already spent (Delete entry visible).
///
/// Distinguishes "spent in memory" from `OutputId::MAX` ("not found anywhere yet").
/// When set, disk-index lookup is skipped — the memory Delete has already resolved the key.
/// After all lookups, callers treat this identically to `OutputId::MAX` (UTXO unavailable).
pub const OUTPUT_ID_DELETED: OutputId = OutputId::MAX - 1;

/// Fixed-layout UTXO metadata in the flat table file.
///
/// Written as raw bytes (`memcpy`). No bincode overhead. 16 bytes, cache-aligned.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OutputHeader {
    /// Block height where this UTXO was created. i32 matches Bitcoin's block height range.
    pub height: i32,
    /// Packed flags. Bit 0: `is_coinbase`.
    pub flags: u32,
    /// Satoshi value.
    pub amount: i64,
}

impl OutputHeader {
    pub const SIZE: usize = std::mem::size_of::<Self>();

    pub fn is_coinbase(self) -> bool {
        self.flags & 1 != 0
    }
}

/// One entry in a `MemoryRun`. Sorted by `(key, height desc, op)`.
///
/// 48 bytes (`#[repr(C)]`, 8-byte aligned, zero padding).
/// `height_op` packs `(height << 1) | is_add` into a single `u32`:
/// - bits `1..=31`: block height (`0 ..= 1_073_741_823`)
/// - bit `0`: `1` = `Add`, `0` = `Delete`
///
/// `Add` entries carry a non-zero `id`; `Delete` entries carry `id = 0`.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OutputKV {
    /// 36-byte UTXO key.
    pub key: OutputKey,
    /// Packed `(height << 1) | is_add`. Descending `height_op` naturally orders
    /// newer heights first and `Add` before `Delete` at the same height in one comparison.
    pub height_op: u32,
    /// Table location for `Add` entries (`IdCodec::encode`). Zero for `Delete`.
    pub id: OutputId,
}

// key(36) + height_op(4) + id(8) = 48. `id` sits at offset 40 (8-aligned), zero padding.
const _: () = assert!(std::mem::size_of::<OutputKey>() == 36);
const _: () = assert!(std::mem::size_of::<OutputKV>() == 48);
const _: () = assert!(std::mem::align_of::<OutputKV>() == 8);

impl OutputKV {
    pub const SIZE: usize = std::mem::size_of::<Self>();
    pub const MAX_HEIGHT: i32 = (u32::MAX >> 1) as i32; // 2^31 - 1 >> 1 = 1_073_741_823

    #[inline]
    fn pack_height_op(height: i32, is_add: bool) -> u32 {
        debug_assert!(
            (0..=Self::MAX_HEIGHT).contains(&height),
            "OutputKV height out of packed range: {height}"
        );
        let h = height.clamp(0, Self::MAX_HEIGHT) as u32;
        (h << 1) | u32::from(is_add)
    }

    #[inline]
    pub fn new_add(key: OutputKey, height: i32, id: OutputId) -> Self {
        Self {
            key,
            height_op: Self::pack_height_op(height, true),
            id,
        }
    }

    #[inline]
    pub fn new_delete(key: OutputKey, height: i32) -> Self {
        Self {
            key,
            height_op: Self::pack_height_op(height, false),
            id: 0,
        }
    }

    #[inline]
    pub fn height(self) -> i32 {
        (self.height_op >> 1) as i32
    }

    #[inline]
    pub fn op_i8(self) -> i8 {
        if self.is_add() { 0 } else { -1 }
    }

    #[inline]
    pub fn is_add(self) -> bool {
        (self.height_op & 1) != 0
    }

    #[inline]
    pub fn is_delete(self) -> bool {
        (self.height_op & 1) == 0
    }
}

/// True for provably unspendable outputs matching Bitcoin Core's `CScript::IsUnspendable()`:
/// leading `OP_RETURN` (`0x6a`) or script length exceeding `MAX_SCRIPT_SIZE` (10,000 bytes).
///
/// Such outputs can never be spent, are excluded from Bitcoin Core's UTXO set and AssumeUTXO
/// MuHash, and must not be retained permanently in `ibd_engine`.
#[inline]
pub(crate) fn is_provably_unspendable(script: &[u8]) -> bool {
    script.first() == Some(&0x6a) || script.len() > 10_000
}

/// Ordering: key asc → height desc (newest first) → Add before Delete for same (key, height).
///
/// Because `height_op = (height << 1) | is_add`, `other.height_op.cmp(&self.height_op)`
/// orders higher heights first and `Add` (bit 0 = 1) before `Delete` (bit 0 = 0) at equal
/// height in a single `u32` comparison.
impl Ord for OutputKV {
    #[inline]
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.key
            .cmp(&other.key)
            .then_with(|| other.height_op.cmp(&self.height_op))
    }
}

impl PartialOrd for OutputKV {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

/// Decoded UTXO detail from the flat table. Consumed directly by `SpendSessionLookup` and
/// checkpoint export with zero per-input `Arc<UTXO>` heap allocation; `session_fill_utxo_set`
/// wraps `utxo` in an `Arc` only on the opt-out fill path.
///
/// Script bytes live only on `utxo.script_pubkey`. Export and import read that field.
#[derive(Debug, Clone)]
pub struct OutputDetail {
    pub header: OutputHeader,
    /// Inline consensus `UTXO` (no per-input `Arc` heap allocation on the lookup/export paths).
    pub utxo: blvm_protocol::UTXO,
}

impl Drop for OutputDetail {
    #[inline]
    fn drop(&mut self) {
        #[cfg(feature = "alloc-counters")]
        OUTPUT_DETAIL_LIVE.fetch_sub(1, Ordering::Relaxed);
    }
}

/// Build `OutputDetail`, moving `script` directly into the inline consensus `UTXO`.
#[inline]
pub fn output_detail_from_parts(header: OutputHeader, script: SharedByteString) -> OutputDetail {
    use blvm_protocol::UTXO;
    #[cfg(feature = "alloc-counters")]
    {
        OUTPUT_DETAIL_CREATED.fetch_add(1, Ordering::Relaxed);
        OUTPUT_DETAIL_LIVE.fetch_add(1, Ordering::Relaxed);
    }
    let utxo = UTXO {
        value: header.amount,
        script_pubkey: script,
        height: header.height as u64,
        is_coinbase: header.is_coinbase(),
    };
    OutputDetail { header, utxo }
}

/// Encodes/decodes `{offset, length}` pairs into a single `OutputId` (`u64`).
pub struct IdCodec;

impl IdCodec {
    pub const LEN_BITS: u32 = 20;
    const LEN_MASK: u64 = (1 << Self::LEN_BITS) - 1;

    pub fn encode(offset: u64, length: usize) -> OutputId {
        debug_assert!(
            length < (1 << Self::LEN_BITS),
            "script too long for IdCodec"
        );
        (offset << Self::LEN_BITS) | (length as u64 & Self::LEN_MASK)
    }

    pub fn decode(id: OutputId) -> (u64, usize) {
        let offset = id >> Self::LEN_BITS;
        let length = (id & Self::LEN_MASK) as usize;
        (offset, length)
    }
}

// ─── Key conversion helpers ─────────────────────────────────────────────────

/// Convert from the legacy `OutPointKey = [u8; 40]` (txid 32B + vout u64 BE 8B)
/// to `OutputKey = [u8; 36]` (txid 32B + vout u32 BE 4B).
///
/// Called once per input key per block during `SpendSession::resolve`.
#[inline]
pub fn to_output_key(k: &[u8; 40]) -> OutputKey {
    let mut out = [0u8; 36];
    out[..32].copy_from_slice(&k[..32]);
    let vout = u64::from_be_bytes(k[32..40].try_into().unwrap()) as u32;
    out[32..36].copy_from_slice(&vout.to_be_bytes());
    out
}

/// Convert from `OutputKey = [u8; 36]` back to `blvm_protocol::types::OutPoint`.
#[inline]
pub fn output_key_to_outpoint(k: &OutputKey) -> blvm_protocol::types::OutPoint {
    let mut hash = [0u8; 32];
    hash.copy_from_slice(&k[..32]);
    let vout = u32::from_be_bytes(k[32..36].try_into().unwrap());
    blvm_protocol::types::OutPoint { hash, index: vout }
}

/// Convert from `blvm_protocol::types::OutPoint` to `OutputKey`.
#[inline]
pub fn outpoint_to_output_key(op: &blvm_protocol::types::OutPoint) -> OutputKey {
    let mut out = [0u8; 36];
    out[..32].copy_from_slice(&op.hash);
    out[32..36].copy_from_slice(&op.index.to_be_bytes());
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_id_codec_roundtrip() {
        let offset = 0x123456789u64;
        let length = 0x5678usize;
        let id = IdCodec::encode(offset, length);
        let (o2, l2) = IdCodec::decode(id);
        assert_eq!(o2, offset);
        assert_eq!(l2, length);
    }

    #[test]
    fn test_outpoint_key_roundtrip() {
        let mut k40 = [0u8; 40];
        k40[0..32].fill(0xab);
        let vout: u64 = 256;
        k40[32..40].copy_from_slice(&vout.to_be_bytes());
        let k36 = to_output_key(&k40);
        let op = output_key_to_outpoint(&k36);
        assert_eq!(&op.hash, &k40[..32]);
        assert_eq!(op.index, 256u32);
    }

    #[test]
    fn test_output_kv_ordering() {
        let key_a = [0u8; 36];
        let mut key_b = [0u8; 36];
        key_b[35] = 1;
        let a_h10 = OutputKV::new_add(key_a, 10, 1);
        let a_h5 = OutputKV::new_add(key_a, 5, 2);
        let d_h5 = OutputKV::new_delete(key_a, 5); // same height as a_h5
        let d_h3 = OutputKV::new_delete(key_a, 3);
        let b_h1 = OutputKV::new_add(key_b, 1, 3);
        // Same key: height desc (h=10 before h=5 before h=3)
        assert!(a_h10 < a_h5, "newer Add should sort first");
        assert!(a_h5 < d_h3, "h=5 before h=3");
        // Same key, same height: Add before Delete (for cancellation)
        assert!(a_h5 < d_h5, "Add should sort before Delete at same height");
        // Different key: key_a < key_b
        assert!(d_h3 < b_h1);
    }

    #[test]
    fn test_output_kv_packed_48_bytes() {
        assert_eq!(OutputKV::SIZE, 48);
        assert_eq!(std::mem::align_of::<OutputKV>(), 8);
        let key = [0x42u8; 36];
        for h in [0, 1, 488_000, 979_000, OutputKV::MAX_HEIGHT] {
            let add = OutputKV::new_add(key, h, 0xDEAD_BEEF);
            assert!(add.is_add());
            assert!(!add.is_delete());
            assert_eq!(add.height(), h);
            assert_eq!(add.op_i8(), 0);
            assert_eq!(add.id, 0xDEAD_BEEF);

            let del = OutputKV::new_delete(key, h);
            assert!(del.is_delete());
            assert!(!del.is_add());
            assert_eq!(del.height(), h);
            assert_eq!(del.op_i8(), -1);
            assert_eq!(del.id, 0);
            assert!(add < del, "Add must sort before Delete at height {h}");
        }
    }

    #[test]
    fn test_output_header_flags() {
        let h = OutputHeader {
            height: 100,
            flags: 1,
            amount: 5000,
        };
        assert!(h.is_coinbase());
        let h2 = OutputHeader {
            height: 100,
            flags: 0,
            amount: 5000,
        };
        assert!(!h2.is_coinbase());
    }

    #[test]
    fn output_detail_inline_and_alloc_counters_feature_gate() {
        use std::sync::atomic::Ordering;

        let created_before = OUTPUT_DETAIL_CREATED.load(Ordering::Relaxed);
        let live_before = OUTPUT_DETAIL_LIVE.load(Ordering::Relaxed);
        let hdr = OutputHeader {
            height: 850_000,
            flags: 1,
            amount: 50_000,
        };
        let detail = output_detail_from_parts(hdr, SharedByteString::from([0x51u8; 22].as_slice()));
        assert_eq!(detail.utxo.value, 50_000);
        assert_eq!(detail.utxo.height, 850_000);
        assert!(detail.utxo.is_coinbase);
        assert_eq!(detail.utxo.script_pubkey.as_ref(), &[0x51u8; 22]);

        #[cfg(feature = "alloc-counters")]
        {
            assert_eq!(
                OUTPUT_DETAIL_CREATED.load(Ordering::Relaxed),
                created_before + 1
            );
            assert_eq!(OUTPUT_DETAIL_LIVE.load(Ordering::Relaxed), live_before + 1);
        }
        #[cfg(not(feature = "alloc-counters"))]
        {
            assert_eq!(
                OUTPUT_DETAIL_CREATED.load(Ordering::Relaxed),
                created_before
            );
            assert_eq!(OUTPUT_DETAIL_LIVE.load(Ordering::Relaxed), live_before);
        }
        drop(detail);
        assert_eq!(OUTPUT_DETAIL_LIVE.load(Ordering::Relaxed), live_before);
    }

    /// P4 release microbenchmark: 16 worker threads building and dropping `OutputDetail`
    /// batches (11,500 inputs/block × 200 blocks/thread = 3,200 blocks / 36.8M OutputDetails,
    /// mirroring M1 >800k `Δod_total/blk = 11,574`).
    ///
    /// Run with:
    /// `cargo test --release --lib --features production p4_bench_output_detail_alloc_and_counters -- --ignored --nocapture`
    #[ignore]
    #[test]
    fn p4_bench_output_detail_alloc_and_counters() {
        use std::hint::black_box;
        use std::sync::atomic::Ordering;
        use std::time::Instant;

        const THREADS: usize = 16;
        const PER_BLOCK: usize = 11_500;
        const BLOCKS_PER_THREAD: usize = 200;

        let script = [0x00u8; 22]; // P2WPKH (inline in both baseline and P4 primitives)
        let t0 = Instant::now();
        std::thread::scope(|s| {
            for tid in 0..THREADS {
                s.spawn(move || {
                    let mut sum: i64 = 0;
                    let mut buf: Vec<OutputDetail> = Vec::with_capacity(PER_BLOCK);
                    for b in 0..BLOCKS_PER_THREAD {
                        buf.clear();
                        let h = OutputHeader {
                            height: 850_000 + b as i32,
                            flags: 0,
                            amount: 100_000 + tid as i64,
                        };
                        for _ in 0..PER_BLOCK {
                            buf.push(output_detail_from_parts(
                                h,
                                SharedByteString::from(script.as_slice()),
                            ));
                        }
                        sum = sum.wrapping_add(buf[b % PER_BLOCK].utxo.value);
                    }
                    black_box(sum);
                });
            }
        });
        let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
        let total_blocks = (THREADS * BLOCKS_PER_THREAD) as f64;
        eprintln!(
            "[P4_OD_BENCH] output_detail_16t {:>6.3} ms/blk_wall  (total {:>7.1} ms over {} blks, od_total={})",
            elapsed_ms / total_blocks,
            elapsed_ms,
            THREADS * BLOCKS_PER_THREAD,
            OUTPUT_DETAIL_CREATED.load(Ordering::Relaxed)
        );
    }
}
