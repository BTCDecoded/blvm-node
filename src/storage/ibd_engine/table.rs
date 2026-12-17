//! `UtxoTable`: append-only flat file + in-memory tail for UTXO script data.
//!
//! Stores `{OutputHeader || raw_script_bytes}` in an append-only flat file plus in-memory tail.
//! per UTXO. The flat file grows monotonically; the in-memory tail holds recent blocks not yet
//! committed to disk.
//!
//! ## Fetch algorithm
//! 1. Decode all IDs to `(offset, length)`.
//! 2. Partition: tail-resident (offset ≥ committed_fence) resolved in-memory; rest go to disk.
//! 3. Disk reads via **io_uring** (Linux): all reads submitted in one batch, reaped together.
//!    Falls back to sequential `pread64` on non-Linux or if io_uring init fails.
//!
//! ## Tail flusher
//! Background flusher wakes on a **100 ms timer** and flushes any tail block older than
//! `(max_height_seen − mutable_window)`. The continuous background flusher
//! eliminates the periodic stalls caused by large tail accumulation.

use super::file_io;
use super::types::{
    IdCodec, OutputDetail, OutputHeader, OutputId, OutputKV, OutputKey, output_detail_from_parts,
};
use blvm_protocol::types::SharedByteString;
use std::cell::RefCell;
use std::fs::{File, OpenOptions};
use std::io::{Seek, SeekFrom, Write};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicI32, AtomicU64, Ordering};

// Alias for the tail snapshot type.  Readers get an `Arc` clone of the snapshot under a
// brief read-lock; no data is copied.  Writers replace the inner `Arc<Vec<…>>` atomically.
type TailSnap = Arc<Vec<Arc<BlockOutputs>>>;

/// Live Arc<BlockOutputs> count (each tail entry = one Arc). If this is much larger than
/// `mutable_window` (512), old tail snapshots are being retained.
pub static BLOCK_OUTPUTS_LIVE: AtomicU64 = AtomicU64::new(0);

// ─── Compact UTXO table record codec ──────────────────────────────────────────

const RECORD_HEIGHT_MASK: u32 = 0x0FFF_FFFF; // 28 bits (up to 268M blocks)
const RECORD_COINBASE_BIT: u32 = 1 << 28;
const RECORD_KIND_SHIFT: u32 = 29;
const MAX_COMPACT_AMOUNT: u64 = 1_000_000_000_000_000_000; // 10B BTC (safe for CompressAmount)

const KIND_RAW: u32 = 0;
const KIND_P2PKH: u32 = 1;
const KIND_P2SH: u32 = 2;
const KIND_P2WPKH: u32 = 3;
const KIND_P2WSH: u32 = 4;
const KIND_P2TR: u32 = 5;
const KIND_P2PK_COMP: u32 = 6;
const KIND_ESCAPE_RAW: u32 = 7;

/// Bitcoin Core `CompressAmount`: strips trailing base-10 zeros so round BTC amounts
/// encode in 1–2 varint bytes. Caller guarantees `n <= MAX_COMPACT_AMOUNT`.
#[inline]
fn compress_amount(mut n: u64) -> u64 {
    if n == 0 {
        return 0;
    }
    let mut e: u64 = 0;
    while n.is_multiple_of(10) && e < 9 {
        n /= 10;
        e += 1;
    }
    if e < 9 {
        let d = n % 10;
        n /= 10;
        1 + (n * 9 + d - 1) * 10 + e
    } else {
        1 + (n - 1) * 10 + 9
    }
}

#[inline]
fn decompress_amount(mut x: u64) -> u64 {
    if x == 0 {
        return 0;
    }
    x -= 1;
    let mut e = x % 10;
    x /= 10;
    let mut n = if e < 9 {
        let d = (x % 9) + 1;
        x /= 9;
        x * 10 + d
    } else {
        x + 1
    };
    while e > 0 {
        n *= 10;
        e -= 1;
    }
    n
}

#[inline]
fn push_varint(mut v: u64, out: &mut Vec<u8>) {
    while v >= 0x80 {
        out.push(((v as u8) & 0x7F) | 0x80);
        v >>= 7;
    }
    out.push(v as u8);
}

#[inline]
fn read_varint(data: &[u8]) -> Option<(u64, usize)> {
    let mut val = 0u64;
    let mut shift = 0u32;
    for (i, &b) in data.iter().enumerate() {
        val |= u64::from(b & 0x7F) << shift;
        if (b & 0x80) == 0 {
            return Some((val, i + 1));
        }
        shift += 7;
        if shift >= 64 {
            return None;
        }
    }
    None
}

/// Encode `(OutputHeader, script_pubkey)` into compact flat-table bytes (~30% smaller
/// than raw `{OutputHeader (16B) || script}` via 4B height+flags tag, `CompressAmount`
/// varint, and standard Bitcoin script compression).
#[inline]
fn encode_utxo_record(header: &OutputHeader, script: &[u8], out: &mut Vec<u8>) {
    if header.height < 0
        || (header.height as u32) > RECORD_HEIGHT_MASK
        || header.flags > 1
        || header.amount < 0
        || (header.amount as u64) > MAX_COMPACT_AMOUNT
    {
        let tag = KIND_ESCAPE_RAW << RECORD_KIND_SHIFT;
        out.extend_from_slice(&tag.to_le_bytes());
        let header_bytes = unsafe {
            std::slice::from_raw_parts(
                header as *const OutputHeader as *const u8,
                OutputHeader::SIZE,
            )
        };
        out.extend_from_slice(header_bytes);
        out.extend_from_slice(script);
        return;
    }

    let (kind, payload): (u32, &[u8]) = if script.len() == 25
        && script[0] == 0x76
        && script[1] == 0xa9
        && script[2] == 0x14
        && script[23] == 0x88
        && script[24] == 0xac
    {
        (KIND_P2PKH, &script[3..23])
    } else if script.len() == 23 && script[0] == 0xa9 && script[1] == 0x14 && script[22] == 0x87 {
        (KIND_P2SH, &script[2..22])
    } else if script.len() == 22 && script[0] == 0x00 && script[1] == 0x14 {
        (KIND_P2WPKH, &script[2..22])
    } else if script.len() == 34 && script[0] == 0x00 && script[1] == 0x20 {
        (KIND_P2WSH, &script[2..34])
    } else if script.len() == 34 && script[0] == 0x51 && script[1] == 0x20 {
        (KIND_P2TR, &script[2..34])
    } else if script.len() == 35
        && script[0] == 0x21
        && (script[1] == 0x02 || script[1] == 0x03)
        && script[34] == 0xac
    {
        (KIND_P2PK_COMP, &script[1..34])
    } else {
        (KIND_RAW, script)
    };

    let tag = (kind << RECORD_KIND_SHIFT)
        | if header.is_coinbase() {
            RECORD_COINBASE_BIT
        } else {
            0
        }
        | (header.height as u32 & RECORD_HEIGHT_MASK);
    out.extend_from_slice(&tag.to_le_bytes());
    push_varint(compress_amount(header.amount as u64), out);
    out.extend_from_slice(payload);
}

/// Decode a compact flat-table record back into `(OutputHeader, SharedByteString)` with
/// zero intermediate heap allocation for standard script types.
#[inline]
fn decode_utxo_record(data: &[u8]) -> Option<(OutputHeader, SharedByteString)> {
    if data.len() < 4 {
        return None;
    }
    let tag = u32::from_le_bytes(data[0..4].try_into().ok()?);
    let kind = tag >> RECORD_KIND_SHIFT;
    if kind == KIND_ESCAPE_RAW {
        if data.len() < 4 + OutputHeader::SIZE {
            return None;
        }
        let header = unsafe { std::ptr::read_unaligned(data[4..].as_ptr() as *const OutputHeader) };
        return Some((
            header,
            SharedByteString::from(&data[4 + OutputHeader::SIZE..]),
        ));
    }

    let height = (tag & RECORD_HEIGHT_MASK) as i32;
    let flags = u32::from((tag & RECORD_COINBASE_BIT) != 0);
    let (compressed_amt, vlen) = read_varint(&data[4..])?;
    let amount = decompress_amount(compressed_amt) as i64;
    let header = OutputHeader {
        height,
        flags,
        amount,
    };
    let payload = &data[4 + vlen..];
    let script = match kind {
        KIND_RAW => SharedByteString::from(payload),
        KIND_P2PKH if payload.len() == 20 => {
            let mut buf = [0u8; 25];
            buf[0] = 0x76;
            buf[1] = 0xa9;
            buf[2] = 0x14;
            buf[3..23].copy_from_slice(payload);
            buf[23] = 0x88;
            buf[24] = 0xac;
            SharedByteString::from(&buf[..])
        }
        KIND_P2SH if payload.len() == 20 => {
            let mut buf = [0u8; 23];
            buf[0] = 0xa9;
            buf[1] = 0x14;
            buf[2..22].copy_from_slice(payload);
            buf[22] = 0x87;
            SharedByteString::from(&buf[..])
        }
        KIND_P2WPKH if payload.len() == 20 => {
            let mut buf = [0u8; 22];
            buf[0] = 0x00;
            buf[1] = 0x14;
            buf[2..22].copy_from_slice(payload);
            SharedByteString::from(&buf[..])
        }
        KIND_P2WSH if payload.len() == 32 => {
            let mut buf = [0u8; 34];
            buf[0] = 0x00;
            buf[1] = 0x20;
            buf[2..34].copy_from_slice(payload);
            SharedByteString::from(&buf[..])
        }
        KIND_P2TR if payload.len() == 32 => {
            let mut buf = [0u8; 34];
            buf[0] = 0x51;
            buf[1] = 0x20;
            buf[2..34].copy_from_slice(payload);
            SharedByteString::from(&buf[..])
        }
        KIND_P2PK_COMP if payload.len() == 33 => {
            let mut buf = [0u8; 35];
            buf[0] = 0x21;
            buf[1..34].copy_from_slice(payload);
            buf[34] = 0xac;
            SharedByteString::from(&buf[..])
        }
        _ => return None,
    };
    Some((header, script))
}

// ─── BlockOutputs ─────────────────────────────────────────────────────────────

/// In-memory block output buffer: compact encoded UTXO records for one block.
#[derive(Debug, Clone)]
pub(super) struct BlockOutputs {
    pub begin_offset: u64,
    pub height: i32,
    pub data: Vec<u8>,
}

impl Drop for BlockOutputs {
    fn drop(&mut self) {
        BLOCK_OUTPUTS_LIVE.fetch_sub(1, Ordering::Relaxed);
    }
}

impl BlockOutputs {
    pub fn get(&self, offset: u64, length: usize) -> Option<(OutputHeader, SharedByteString)> {
        let rel = offset.checked_sub(self.begin_offset)? as usize;
        let end = rel.checked_add(length)?;
        if end > self.data.len() {
            return None;
        }
        decode_utxo_record(&self.data[rel..end])
    }
}

// ─── Disk-read batch entry ─────────────────────────────────────────────────────

/// One pending disk read: the `slot` is the index into `result_slots` for the final answer.
struct DiskRead {
    slot: usize,
    offset: u64,
    length: usize,
}

thread_local! {
    static FETCH_RESULT_SLOTS: RefCell<Vec<Option<OutputDetail>>> = const { RefCell::new(Vec::new()) };
    static FETCH_DISK_READS: RefCell<Vec<DiskRead>> = const { RefCell::new(Vec::new()) };
    static FETCH_STAGING: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
    static FETCH_STAGE_OFFS: RefCell<Vec<usize>> = const { RefCell::new(Vec::new()) };
}

// ─── UtxoTable ────────────────────────────────────────────────────────────────

enum FlushMsg {
    Shutdown,
}

pub struct UtxoTable {
    /// Read handle: lock-free `pread64` / io_uring reads.
    read_file: File,
    /// Write handle: only the flusher thread writes.
    write_file: Arc<parking_lot::Mutex<File>>,
    /// Next write offset (monotonically increasing).
    next_offset: AtomicU64,
    /// Bytes committed to disk. Entries with `offset < fence` are on disk.
    committed_fence: AtomicU64,
    /// In-memory tail: RCU snapshot — readers clone the outer `Arc` under a brief read-lock
    /// and iterate without holding any lock.  Writers replace the `Arc<Vec<…>>` atomically.
    /// Previously `Mutex<Vec<Arc<BlockOutputs>>>` whose `.clone()` in the fetch hot-path
    /// copied up to `mutable_window` (512) `Arc` pointers under the exclusive lock.  Now the
    /// hot-path clone costs exactly one atomic reference-count increment.
    tail: parking_lot::RwLock<TailSnap>,
    /// Keep this many recent heights in the tail before flushing older ones.
    mutable_window: i32,
    /// Highest height seen by `append_outputs`.
    max_height_seen: AtomicI32,
    flusher_tx: crossbeam_channel::Sender<FlushMsg>,
    /// Optional anonymous-RAM copy of the immutable on-disk prefix `0..len`.
    /// Immune to Linux clean file page-cache reclaim (`kswapd0`), budgeted by
    /// `warm_view_files()`, cleared on Emergency memory pressure or truncation.
    ram_prefix: parking_lot::RwLock<Option<Arc<Vec<u8>>>>,
    /// Bounded anonymous-RAM cache of recently flushed `BlockOutputs` past `ram_prefix`,
    /// budgeted from the remaining `BLVM_IBD_VIEW_RAM_MB` headroom so newly flushed
    /// hot UTXOs stay immune to `kswapd0` clean file page-cache reclaim.
    ram_tail: parking_lot::RwLock<TailSnap>,
    ram_tail_budget: std::sync::atomic::AtomicUsize,
    ram_tail_configured_budget: std::sync::atomic::AtomicUsize,
}

impl UtxoTable {
    /// Default in-memory tail window (blocks) for hosts with ≥16 GiB available RAM.
    pub(crate) const DEFAULT_MUTABLE_WINDOW: i32 = 512;

    /// Scale the un-evictable in-memory tail window to host available RAM.
    ///
    /// At height 800k+, 512 blocks of `BlockOutputs` hold ~200–350 MiB of anonymous RAM
    /// even when optional `ram_tail` / `view_ram` caches are disabled (`0`). Shrinking the
    /// window on ≤16 GiB hosts keeps the fixed floor small without changing ≥16 GiB behavior.
    #[inline]
    pub(crate) fn mutable_window_for_avail_mb(avail_mb: u64) -> i32 {
        if avail_mb == 0 {
            Self::DEFAULT_MUTABLE_WINDOW
        } else if avail_mb < 4 * 1024 {
            64
        } else if avail_mb < 8 * 1024 {
            128
        } else if avail_mb < 16 * 1024 {
            256
        } else {
            Self::DEFAULT_MUTABLE_WINDOW
        }
    }

    pub fn open(path: impl AsRef<Path>) -> anyhow::Result<Arc<Self>> {
        Self::open_with_mutable_window(path, Self::DEFAULT_MUTABLE_WINDOW)
    }

    pub(crate) fn open_with_mutable_window(
        path: impl AsRef<Path>,
        mutable_window: i32,
    ) -> anyhow::Result<Arc<Self>> {
        let mutable_window = mutable_window.max(16);
        let mut write_file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path.as_ref())?;
        let read_file = OpenOptions::new().read(true).open(path.as_ref())?;
        let existing_len = write_file.metadata()?.len();
        // The next append is at `existing_len`. A handle left at offset 0
        // overwrites the front of a reopened table.
        write_file.seek(SeekFrom::Start(existing_len))?;
        let (tx, rx) = crossbeam_channel::bounded::<FlushMsg>(4);

        let table = Arc::new(Self {
            read_file,
            write_file: Arc::new(parking_lot::Mutex::new(write_file)),
            next_offset: AtomicU64::new(existing_len),
            committed_fence: AtomicU64::new(existing_len),
            tail: parking_lot::RwLock::new(Arc::new(Vec::new())),
            mutable_window,
            max_height_seen: AtomicI32::new(i32::MIN),
            flusher_tx: tx,
            ram_prefix: parking_lot::RwLock::new(None),
            ram_tail: parking_lot::RwLock::new(Arc::new(Vec::new())),
            ram_tail_budget: std::sync::atomic::AtomicUsize::new(0),
            ram_tail_configured_budget: std::sync::atomic::AtomicUsize::new(0),
        });

        // Continuous timer-based tail flusher (100 ms wake interval).
        // Wakes every 100 ms; flushes tail blocks older than (max_h − mutable_window).
        {
            let weak = Arc::downgrade(&table);
            let mw = table.mutable_window;
            std::thread::Builder::new()
                .name("utxo-table-flusher".to_string())
                .spawn(move || {
                    loop {
                        match rx.recv_timeout(std::time::Duration::from_millis(100)) {
                            Ok(FlushMsg::Shutdown)
                            | Err(crossbeam_channel::RecvTimeoutError::Disconnected) => break,
                            Err(crossbeam_channel::RecvTimeoutError::Timeout) => {}
                        }
                        let Some(t) = weak.upgrade() else { break };
                        let max_h = t.max_height_seen.load(Ordering::Relaxed);
                        if max_h > i32::MIN {
                            let _ = t.flush_before(max_h.saturating_sub(mw));
                        }
                    }
                })
                .expect("spawn table flusher");
        }

        Ok(table)
    }

    /// Approximate bytes held in the in-memory tail (script bytes for recent blocks).
    pub fn tail_bytes(&self) -> usize {
        let tail: usize = self.tail.read().iter().map(|b| b.data.capacity()).sum();
        tail.saturating_add(self.ram_prefix_bytes())
            .saturating_add(self.ram_tail_bytes())
    }

    pub fn ram_prefix_bytes(&self) -> usize {
        self.ram_prefix
            .read()
            .as_ref()
            .map(|b| b.len())
            .unwrap_or(0)
    }

    pub fn ram_tail_bytes(&self) -> usize {
        self.ram_tail.read().iter().map(|b| b.data.len()).sum()
    }

    /// Set the anonymous-RAM budget for recently flushed blocks past `ram_prefix`.
    pub fn set_ram_tail_budget(&self, max_bytes: usize) {
        self.ram_tail_configured_budget
            .store(max_bytes, std::sync::atomic::Ordering::Relaxed);
        self.ram_tail_budget
            .store(max_bytes, std::sync::atomic::Ordering::Relaxed);
    }

    /// Re-enable `ram_tail` caching after memory pressure clears back to `None`.
    pub fn restore_ram_tail_budget(&self) {
        let configured = self
            .ram_tail_configured_budget
            .load(std::sync::atomic::Ordering::Relaxed);
        if configured > 0
            && self
                .ram_tail_budget
                .load(std::sync::atomic::Ordering::Relaxed)
                == 0
        {
            self.ram_tail_budget
                .store(configured, std::sync::atomic::Ordering::Relaxed);
            tracing::info!(
                "UtxoTable: restored anonymous-RAM tail cache budget ({} MiB)",
                configured / (1024 * 1024)
            );
        }
    }

    /// Staged Emergency reclaim: drop `ram_tail` first so a transient spike does not
    /// permanently nuke `ram_prefix`; only if `ram_tail` is already empty do we drop
    /// `ram_prefix` as well.
    pub fn handle_emergency_pressure(&self) {
        self.ram_tail_budget
            .store(0, std::sync::atomic::Ordering::Relaxed);
        let cleared_tail = {
            let mut rt = self.ram_tail.write();
            let non_empty = !rt.is_empty();
            if non_empty {
                *rt = Arc::new(Vec::new());
            }
            non_empty
        };
        if cleared_tail {
            tracing::info!("UtxoTable: trimmed anonymous-RAM tail cache under Emergency pressure");
            return;
        }
        if self.ram_prefix.write().take().is_some() {
            tracing::info!(
                "UtxoTable: cleared anonymous-RAM prefix cache under sustained Emergency pressure"
            );
        }
    }

    /// Snapshot the committed on-disk prefix `0..committed_fence` into anonymous RAM
    /// when it fits within `max_bytes`. Returns bytes cached (0 if skipped/empty).
    pub fn cache_prefix_in_ram(&self, max_bytes: usize) -> anyhow::Result<u64> {
        let fence = self
            .committed_fence
            .load(std::sync::atomic::Ordering::Acquire);
        let Ok(len) = usize::try_from(fence) else {
            return Ok(0);
        };
        if len == 0 || len > max_bytes {
            return Ok(0);
        }
        if let Some(existing) = self.ram_prefix.read().as_ref()
            && existing.len() >= len
        {
            return Ok(existing.len() as u64);
        }
        let mut buf = vec![0u8; len];
        const CHUNK: usize = 4 * 1024 * 1024;
        let mut off = 0usize;
        while off < len {
            let end = off.saturating_add(CHUNK).min(len);
            file_io::read_at(&self.read_file, &mut buf[off..end], off as u64)?;
            off = end;
        }
        *self.ram_prefix.write() = Some(Arc::new(buf));
        Ok(len as u64)
    }

    /// Release the anonymous-RAM table prefix (Emergency memory pressure).
    pub fn clear_ram_prefix(&self) {
        let had_prefix = self.ram_prefix.write().take().is_some();
        self.ram_tail_budget
            .store(0, std::sync::atomic::Ordering::Relaxed);
        let had_tail = {
            let mut rt = self.ram_tail.write();
            let non_empty = !rt.is_empty();
            if non_empty {
                *rt = Arc::new(Vec::new());
            }
            non_empty
        };
        if had_prefix || had_tail {
            tracing::info!("UtxoTable: cleared anonymous-RAM view cache");
        }
    }

    /// Drop script bytes the background flusher will not write. Seed entries share
    /// one height, so a refused import otherwise keeps about 12 GiB resident.
    pub fn discard_tail(&self) {
        *self.tail.write() = Arc::new(Vec::new());
    }

    /// Total bytes written to the on-disk flat file (not in RAM — pread64 path).
    pub fn file_size_bytes(&self) -> u64 {
        self.committed_fence
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Next append offset, including bytes still only in the tail.
    pub fn append_offset(&self) -> u64 {
        self.next_offset.load(std::sync::atomic::Ordering::Acquire)
    }

    /// Flush every tail block below `limit`, then `fsync` the file.
    pub fn sync_through(&self, limit: i32) -> anyhow::Result<u64> {
        self.flush_before(limit)?;
        self.write_file.lock().sync_all()?;
        Ok(self
            .committed_fence
            .load(std::sync::atomic::Ordering::Acquire))
    }

    /// Drop bytes past `len`. A commit that does not name them must not serve them.
    pub fn truncate_to(&self, len: u64) -> anyhow::Result<()> {
        use std::sync::atomic::Ordering;
        let mut f = self.write_file.lock();
        f.set_len(len)?;
        f.seek(SeekFrom::Start(len))?;
        f.sync_all()?;
        self.next_offset.store(len, Ordering::Release);
        self.committed_fence.store(len, Ordering::Release);
        {
            let mut prefix = self.ram_prefix.write();
            if prefix.as_ref().is_some_and(|b| (b.len() as u64) > len) {
                *prefix = None;
            }
        }
        {
            let mut rt = self.ram_tail.write();
            if rt
                .iter()
                .any(|b| b.begin_offset + b.data.len() as u64 > len)
            {
                let kept: Vec<Arc<BlockOutputs>> = rt
                    .iter()
                    .filter(|b| b.begin_offset + b.data.len() as u64 <= len)
                    .cloned()
                    .collect();
                *rt = Arc::new(kept);
            }
        }
        Ok(())
    }

    /// Append a block's outputs to the tail.
    /// Encode a block's spendable outputs into a flat byte buffer and push `Add` index entries
    /// with relative offsets (`0`-based inside the returned buffer).
    ///
    /// Pure function of `(block, tx_ids, height)` — safe to run in parallel on `ibd-engine-prep`
    /// threads before serial commit on `ibd-engine-append`.
    pub fn encode_outputs_prepared(
        block: &blvm_protocol::Block,
        tx_ids: &[[u8; 32]],
        height: i32,
        entries: &mut Vec<OutputKV>,
    ) -> Vec<u8> {
        debug_assert_eq!(block.transactions.len(), tx_ids.len());

        let mut local_buf: Vec<u8> = Vec::with_capacity(block.transactions.len() * 64);

        for (tx_idx, (tx, txid)) in block.transactions.iter().zip(tx_ids.iter()).enumerate() {
            for (vout, output) in tx.outputs.iter().enumerate() {
                let script: &[u8] = output.script_pubkey.as_ref();
                if super::types::is_provably_unspendable(script) {
                    continue;
                }
                let rel_offset = local_buf.len() as u64;
                let header = OutputHeader {
                    height,
                    flags: if tx_idx == 0 { 1 } else { 0 },
                    amount: output.value,
                };
                encode_utxo_record(&header, script, &mut local_buf);
                let entry_len = local_buf.len() - rel_offset as usize;

                let mut key: OutputKey = [0u8; 36];
                key[..32].copy_from_slice(txid);
                key[32..36].copy_from_slice(&(vout as u32).to_be_bytes());
                entries.push(OutputKV::new_add(
                    key,
                    height,
                    IdCodec::encode(rel_offset, entry_len),
                ));
            }
        }

        local_buf
    }

    /// Zero-copy `FlatBlock` variant of [`Self::encode_outputs_prepared`] (`P7` Phase A).
    ///
    /// Reads output scripts and values directly from the wire-backed `Arc<[u8]>` without
    /// traversing owned `Transaction` / `Vec<u8>` allocations. Produces bit-for-bit identical
    /// `local_buf` bytes and `OutputKV` `Add` entries.
    pub fn encode_outputs_prepared_flat(
        flat: &blvm_primitives::FlatBlock,
        tx_ids: &[[u8; 32]],
        height: i32,
        entries: &mut Vec<OutputKV>,
    ) -> Vec<u8> {
        debug_assert_eq!(flat.tx_count(), tx_ids.len());

        let mut local_buf: Vec<u8> = Vec::with_capacity(flat.tx_count() * 64);

        for (tx_idx, (tx, txid)) in flat.txs().zip(tx_ids.iter()).enumerate() {
            for (vout, output) in tx.outputs().enumerate() {
                let script: &[u8] = output.script_pubkey();
                if super::types::is_provably_unspendable(script) {
                    continue;
                }
                let rel_offset = local_buf.len() as u64;
                let header = OutputHeader {
                    height,
                    flags: if tx_idx == 0 { 1 } else { 0 },
                    amount: output.value(),
                };
                encode_utxo_record(&header, script, &mut local_buf);
                let entry_len = local_buf.len() - rel_offset as usize;

                let mut key: OutputKey = [0u8; 36];
                key[..32].copy_from_slice(txid);
                key[32..36].copy_from_slice(&(vout as u32).to_be_bytes());
                entries.push(OutputKV::new_add(
                    key,
                    height,
                    IdCodec::encode(rel_offset, entry_len),
                ));
            }
        }

        local_buf
    }

    /// Commit a pre-encoded block output buffer onto the in-memory tail, assigning its global
    /// byte offset (`block_base`). Serial/in-order step paired with [`Self::encode_outputs_prepared`].
    pub fn commit_encoded_outputs(&self, local_buf: Vec<u8>, height: i32) -> u64 {
        let total = local_buf.len() as u64;
        let block_base = self.next_offset.fetch_add(total, Ordering::Relaxed);
        {
            BLOCK_OUTPUTS_LIVE.fetch_add(1, Ordering::Relaxed);
            let new_block = Arc::new(BlockOutputs {
                begin_offset: block_base,
                height,
                data: local_buf,
            });
            let mut w = self.tail.write();
            Arc::make_mut(&mut *w).push(new_block);
        }
        self.max_height_seen.fetch_max(height, Ordering::Relaxed);
        block_base
    }

    pub fn append_outputs(
        &self,
        block: &blvm_protocol::Block,
        tx_ids: &[[u8; 32]],
        height: i32,
        entries: &mut Vec<OutputKV>,
    ) -> anyhow::Result<usize> {
        let first_entry_idx = entries.len();
        let local_buf = Self::encode_outputs_prepared(block, tx_ids, height, entries);
        let block_base = self.commit_encoded_outputs(local_buf, height);

        // Fix up entry offsets now that block_base is known.
        for kv in &mut entries[first_entry_idx..] {
            let (rel_offset, entry_len) = IdCodec::decode(kv.id);
            kv.id = IdCodec::encode(block_base + rel_offset, entry_len);
        }

        Ok(entries.len())
    }

    /// Bulk-import outputs for checkpoint seeding (SIGKILL resume). Same layout as `append_outputs`.
    pub fn import_outputs_batch(
        &self,
        items: &[(OutputKey, OutputHeader, Vec<u8>)],
        tag_height: i32,
        entries: &mut Vec<OutputKV>,
    ) -> anyhow::Result<()> {
        if items.is_empty() {
            return Ok(());
        }

        let mut local_buf: Vec<u8> = Vec::with_capacity(items.len() * 40);
        let first_entry_idx = entries.len();

        for (key, header, script) in items {
            let rel_offset = local_buf.len() as u64;
            encode_utxo_record(header, script.as_slice(), &mut local_buf);
            let entry_len = local_buf.len() - rel_offset as usize;
            entries.push(OutputKV::new_add(
                *key,
                tag_height,
                IdCodec::encode(rel_offset, entry_len),
            ));
        }

        let total = local_buf.len() as u64;
        let block_base = self.next_offset.fetch_add(total, Ordering::Relaxed);

        for kv in &mut entries[first_entry_idx..] {
            let (rel_offset, entry_len) = IdCodec::decode(kv.id);
            kv.id = IdCodec::encode(block_base + rel_offset, entry_len);
        }

        {
            BLOCK_OUTPUTS_LIVE.fetch_add(1, Ordering::Relaxed);
            let new_block = Arc::new(BlockOutputs {
                begin_offset: block_base,
                height: tag_height,
                data: local_buf,
            });
            let mut w = self.tail.write();
            Arc::make_mut(&mut *w).push(new_block);
        }
        self.max_height_seen
            .fetch_max(tag_height, Ordering::Relaxed);
        Ok(())
    }

    /// Fetch `OutputDetail` for each ID in `ids`.
    ///
    /// Tail-resident entries are resolved from the in-memory snapshot.
    /// Disk-resident entries are read via **io_uring** batch (or sequential `pread64` fallback).
    pub fn fetch(
        &self,
        ids: &[OutputId],
        details: &mut Vec<OutputDetail>,
    ) -> anyhow::Result<usize> {
        if ids.is_empty() {
            return Ok(0);
        }

        let fence = self.committed_fence.load(Ordering::Acquire);
        let tail_snap: TailSnap = Arc::clone(&*self.tail.read());
        let ram_prefix: Option<Arc<Vec<u8>>> = self.ram_prefix.read().as_ref().map(Arc::clone);
        let ram_tail_snap: TailSnap = Arc::clone(&*self.ram_tail.read());
        let n = ids.len();

        FETCH_RESULT_SLOTS.with(|slots_cell| {
            FETCH_DISK_READS.with(|disk_cell| {
                FETCH_STAGING.with(|staging_cell| {
                    FETCH_STAGE_OFFS.with(|offs_cell| {
                        let mut result_slots = slots_cell.borrow_mut();
                        let mut disk = disk_cell.borrow_mut();
                        let mut staging = staging_cell.borrow_mut();
                        let mut stage_offs = offs_cell.borrow_mut();

                        result_slots.clear();
                        result_slots.resize(n, None);
                        disk.clear();

                        for (slot, &id) in ids.iter().enumerate() {
                            let (offset, length) = IdCodec::decode(id);
                            if offset >= fence && !tail_snap.is_empty() {
                                let pos = tail_snap.partition_point(|b| b.begin_offset <= offset);
                                if pos > 0
                                    && let Some((hdr, script)) =
                                        tail_snap[pos - 1].get(offset, length)
                                {
                                    result_slots[slot] =
                                        Some(output_detail_from_parts(hdr, script));
                                    continue;
                                }
                            }
                            if let Some(ref prefix) = ram_prefix
                                && let Ok(start) = usize::try_from(offset)
                                && let Some(end) = start.checked_add(length)
                                && end <= prefix.len()
                                && let Some((hdr, script)) = decode_utxo_record(&prefix[start..end])
                            {
                                result_slots[slot] = Some(output_detail_from_parts(hdr, script));
                                continue;
                            }
                            if !ram_tail_snap.is_empty() {
                                let pos =
                                    ram_tail_snap.partition_point(|b| b.begin_offset <= offset);
                                if pos > 0
                                    && let Some((hdr, script)) =
                                        ram_tail_snap[pos - 1].get(offset, length)
                                {
                                    result_slots[slot] =
                                        Some(output_detail_from_parts(hdr, script));
                                    continue;
                                }
                            }
                            disk.push(DiskRead {
                                slot,
                                offset,
                                length,
                            });
                        }

                        if !disk.is_empty() {
                            disk.sort_unstable_by_key(|e| e.offset);
                            let total_bytes: usize = disk.iter().map(|e| e.length).sum();
                            staging.clear();
                            staging.resize(total_bytes, 0);
                            stage_offs.clear();
                            stage_offs.reserve(disk.len());
                            let mut cursor = 0usize;
                            for e in &*disk {
                                stage_offs.push(cursor);
                                cursor += e.length;
                            }
                            read_disk_batch(&self.read_file, &disk, &stage_offs, &mut staging)?;
                            for (e, &soff) in disk.iter().zip(stage_offs.iter()) {
                                let data = &staging[soff..soff + e.length];
                                if let Some((hdr, script)) = decode_utxo_record(data) {
                                    result_slots[e.slot] =
                                        Some(output_detail_from_parts(hdr, script));
                                }
                            }
                        }

                        let mut resolved = 0usize;
                        for d in result_slots.drain(..).flatten() {
                            details.push(d);
                            resolved += 1;
                        }
                        Ok(resolved)
                    })
                })
            })
        })
    }

    /// Flush tail blocks with `height < limit` to disk.
    /// Flush all tail entries to disk immediately, regardless of height.
    ///
    /// Called once after checkpoint seeding: all 250M+ seed entries share the same
    /// `tag_height` so the normal timer-based flusher (`flush_before(max_h - 512)`)
    /// never fires for them, leaving ~12 GB of script data in anonymous memory.
    /// This brings RSS down to the bloom-filter + RocksDB baseline (~1–2 GB) before
    /// validation resumes.
    pub fn flush_all(&self) -> anyhow::Result<()> {
        self.flush_before(i32::MAX)
    }

    fn flush_before(&self, limit: i32) -> anyhow::Result<()> {
        let to_flush: Vec<Arc<BlockOutputs>> = {
            let snap = self.tail.read();
            snap.iter().filter(|b| b.height < limit).cloned().collect()
        };
        if to_flush.is_empty() {
            return Ok(());
        }

        let mut ordered = to_flush.clone();
        ordered.sort_by_key(|b| b.begin_offset);

        {
            let mut file = self.write_file.lock();
            for b in &ordered {
                // Open leaves the handle at byte 0. Ids are allocated at next_offset.
                file.seek(SeekFrom::Start(b.begin_offset))?;
                file.write_all(&b.data)?;
            }
            file.flush()?;
        }

        // Advance committed_fence.
        let max_end = ordered
            .iter()
            .map(|b| b.begin_offset + b.data.len() as u64)
            .max()
            .unwrap_or(0);
        let mut cur = self.committed_fence.load(Ordering::Acquire);
        loop {
            if max_end <= cur {
                break;
            }
            match self.committed_fence.compare_exchange_weak(
                cur,
                max_end,
                Ordering::Release,
                Ordering::Relaxed,
            ) {
                Ok(_) => break,
                Err(v) => cur = v,
            }
        }

        // Retain recently flushed blocks in bounded anonymous RAM (FIFO) so
        // hot newly-created UTXOs stay immune to kswapd0 page-cache reclaim.
        let ram_tail_budget = self
            .ram_tail_budget
            .load(std::sync::atomic::Ordering::Relaxed);
        if ram_tail_budget > 0 {
            let prefix_len = self.ram_prefix_bytes() as u64;
            let mut rt = self.ram_tail.write();
            let mut next: Vec<Arc<BlockOutputs>> = rt.iter().cloned().collect();
            for b in &ordered {
                if b.begin_offset + b.data.len() as u64 <= prefix_len {
                    continue;
                }
                if next
                    .last()
                    .is_some_and(|last| last.begin_offset == b.begin_offset)
                {
                    continue;
                }
                next.push(Arc::clone(b));
            }
            if next
                .windows(2)
                .any(|w| w[0].begin_offset > w[1].begin_offset)
            {
                next.sort_by_key(|b| b.begin_offset);
                next.dedup_by_key(|b| b.begin_offset);
            }
            let mut total: usize = next.iter().map(|b| b.data.len()).sum();
            let mut drop_n = 0usize;
            while total > ram_tail_budget && drop_n < next.len() {
                total = total.saturating_sub(next[drop_n].data.len());
                drop_n += 1;
            }
            if drop_n > 0 {
                next.drain(0..drop_n);
            }
            *rt = Arc::new(next);
        }

        // Remove flushed entries from the RCU tail snapshot.
        let flushed: std::collections::HashSet<u64> =
            ordered.iter().map(|b| b.begin_offset).collect();
        {
            let mut w = self.tail.write();
            let new_vec: Vec<Arc<BlockOutputs>> = w
                .iter()
                .filter(|b| !flushed.contains(&b.begin_offset))
                .cloned()
                .collect();
            *w = Arc::new(new_vec);
        }
        Ok(())
    }

    /// Synchronous flush: used at shutdown or for watermark export.
    pub fn commit_before(&self, limit: i32) -> anyhow::Result<()> {
        self.flush_before(limit)
    }

    /// Flush blocks `< since_height`, discard unflushed tail blocks `>= since_height`,
    /// and truncate the table file back to `offset`. Used by `UtxoDatabase::erase_since`
    /// in commit mode so rejected heights do not leave orphaned tail/table bytes ahead of
    /// the next accepted block at `since_height`.
    pub fn rollback_since(&self, offset: u64, since_height: i32) -> anyhow::Result<()> {
        use std::sync::atomic::Ordering;
        self.flush_before(since_height)?;
        {
            let mut w = self.tail.write();
            let kept: Vec<Arc<BlockOutputs>> = w
                .iter()
                .filter(|b| b.height < since_height && b.begin_offset < offset)
                .cloned()
                .collect();
            *w = Arc::new(kept);
        }
        self.truncate_to(offset)?;
        self.max_height_seen
            .fetch_min(since_height.saturating_sub(1), Ordering::Relaxed);
        Ok(())
    }
}

impl Drop for UtxoTable {
    fn drop(&mut self) {
        let _ = self.flusher_tx.try_send(FlushMsg::Shutdown);
    }
}

// ─── Batch disk read ──────────────────────────────────────────────────────────

/// E3: max gap (bytes) between sorted flat-file reads to coalesce into one `pread`.
/// `0` / unset = legacy per-entry io_uring (default). Set e.g. `16384` for export soaks.
fn fetch_coalesce_gap_bytes() -> u64 {
    #[cfg(not(test))]
    {
        static CACHED: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
        *CACHED.get_or_init(|| {
            std::env::var("BLVM_IBD_UTXO_FETCH_COALESCE_GAP")
                .ok()
                .and_then(|s| s.parse::<u64>().ok())
                .unwrap_or(0)
        })
    }
    #[cfg(test)]
    {
        std::env::var("BLVM_IBD_UTXO_FETCH_COALESCE_GAP")
            .ok()
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(0)
    }
}

/// E3b: io_uring submission queue depth for flat-table fetch.
/// Default `1024`. Clamp to `[64, 16384]`. Process-lifetime (ring created once).
fn fetch_uring_depth() -> u32 {
    std::env::var("BLVM_IBD_UTXO_FETCH_URING_DEPTH")
        .ok()
        .and_then(|s| s.parse::<u32>().ok())
        .unwrap_or(1024)
        .clamp(64, 16384)
}

#[cfg(target_os = "linux")]
fn fadvise_willneed(file: &File, offset: u64, len: u64) {
    use std::os::unix::io::AsRawFd;
    if len == 0 {
        return;
    }
    // SAFETY: posix_fadvise on a valid fd; failure is non-fatal.
    let _ = unsafe {
        libc::posix_fadvise(
            file.as_raw_fd(),
            offset as libc::off_t,
            len.min(i64::MAX as u64) as libc::off_t,
            libc::POSIX_FADV_WILLNEED,
        )
    };
}

/// Read all `entries` into `staging` using io_uring (Linux) or sequential `pread64`.
///
/// When `BLVM_IBD_UTXO_FETCH_COALESCE_GAP>0` and entries are already offset-sorted,
/// nearby reads are merged into fewer large `pread`s (E3). Sparse batches fall back
/// to the legacy io_uring path automatically.
fn read_disk_batch(
    file: &File,
    entries: &[DiskRead],
    stage_offs: &[usize],
    staging: &mut Vec<u8>,
) -> anyhow::Result<()> {
    let gap = fetch_coalesce_gap_bytes();
    if gap > 0
        && entries.len() >= 2
        && read_disk_batch_coalesced(file, entries, stage_offs, staging, gap)?
    {
        return Ok(());
    }

    #[cfg(target_os = "linux")]
    {
        if uring::read_batch(file, entries, stage_offs, staging).is_ok() {
            return Ok(());
        }
    }

    // Sequential pread64 fallback.
    let mut buf = Vec::new();
    for (e, &soff) in entries.iter().zip(stage_offs.iter()) {
        buf.resize(e.length, 0u8);
        file_io::read_at(file, &mut buf, e.offset)?;
        staging[soff..soff + e.length].copy_from_slice(&buf);
    }
    Ok(())
}

/// Coalesce sorted `DiskRead`s within `gap` into large `pread`s.
///
/// Returns `Ok(false)` when the batch is too sparse (prefer io_uring).
#[allow(clippy::ptr_arg)] // resize/clear the buffer; a slice cannot grow
fn read_disk_batch_coalesced(
    file: &File,
    entries: &[DiskRead],
    stage_offs: &[usize],
    staging: &mut Vec<u8>,
    gap: u64,
) -> anyhow::Result<bool> {
    // Estimate span count: if >50% would be singleton spans, keep io_uring.
    let mut spans = 0usize;
    let mut i = 0usize;
    while i < entries.len() {
        let mut end = entries[i].offset + entries[i].length as u64;
        let mut j = i + 1;
        while j < entries.len() {
            let e = &entries[j];
            let e_end = e.offset + e.length as u64;
            if e.offset <= end.saturating_add(gap) {
                end = end.max(e_end);
                j += 1;
            } else {
                break;
            }
        }
        spans += 1;
        i = j;
    }
    if spans * 2 > entries.len() {
        return Ok(false);
    }

    #[cfg(target_os = "linux")]
    {
        if let (Some(first), Some(last)) = (entries.first(), entries.last()) {
            let start = first.offset;
            let end = last.offset + last.length as u64;
            fadvise_willneed(file, start, end.saturating_sub(start));
        }
    }

    let mut span_buf = Vec::new();
    i = 0;
    while i < entries.len() {
        let start_off = entries[i].offset;
        let mut end_off = start_off + entries[i].length as u64;
        let mut j = i + 1;
        while j < entries.len() {
            let e = &entries[j];
            let e_end = e.offset + e.length as u64;
            if e.offset <= end_off.saturating_add(gap) {
                end_off = end_off.max(e_end);
                j += 1;
            } else {
                break;
            }
        }
        let span_len = (end_off - start_off) as usize;
        span_buf.resize(span_len, 0u8);
        file_io::read_at(file, &mut span_buf, start_off)?;
        for k in i..j {
            let e = &entries[k];
            let rel = (e.offset - start_off) as usize;
            let soff = stage_offs[k];
            staging[soff..soff + e.length].copy_from_slice(&span_buf[rel..rel + e.length]);
        }
        i = j;
    }
    Ok(true)
}

// ─── io_uring (Linux only) ───────────────────────────────────────────────────

#[cfg(target_os = "linux")]
mod uring {
    use io_uring::{IoUring, opcode, types};
    use std::cell::RefCell;
    use std::os::unix::io::AsRawFd;

    /// Merge consecutive offset-sorted flat-file reads within one 4 KiB NVMe page
    /// (up to 64 KiB per merged SQE) without dropping io_uring parallelism or issuing
    /// wide `fadvise(WILLNEED)` across sparse offsets.
    const URING_COALESCE_GAP_BYTES: u64 = 4096;
    const URING_COALESCE_MAX_SPAN_BYTES: usize = 64 * 1024;
    const MAX_RETAINED_COALESCE_BUF_BYTES: usize = 4 * 1024 * 1024;

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(super) struct UringSpan {
        pub first_entry: usize,
        pub entry_count: usize,
        pub file_offset: u64,
        pub byte_len: usize,
    }

    pub(super) fn coalesce_spans(
        entries: &[super::DiskRead],
        gap: u64,
        max_span_bytes: usize,
    ) -> Vec<UringSpan> {
        let mut spans = Vec::with_capacity(entries.len());
        let mut i = 0usize;
        while i < entries.len() {
            let start_off = entries[i].offset;
            let mut end_off = start_off + entries[i].length as u64;
            let mut j = i + 1;
            while j < entries.len() {
                let e = &entries[j];
                // Only merge monotonic offset-sorted entries; unsorted input stays singleton.
                if e.offset < start_off || e.offset > end_off.saturating_add(gap) {
                    break;
                }
                let next_end = end_off.max(e.offset + e.length as u64);
                if (next_end - start_off) as usize > max_span_bytes {
                    break;
                }
                end_off = next_end;
                j += 1;
            }
            spans.push(UringSpan {
                first_entry: i,
                entry_count: j - i,
                file_offset: start_off,
                byte_len: (end_off - start_off) as usize,
            });
            i = j;
        }
        spans
    }

    thread_local! {
        // (actual SQ depth, ring) — env read once at first create (process-lifetime).
        static RING: RefCell<Option<(u32, IoUring)>> = const { RefCell::new(None) };
        static COALESCE_BUF: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
    }

    /// Submit all `entries` as a single io_uring read batch, coalescing adjacent reads
    /// within one 4 KiB page while keeping singleton reads zero-copy into `staging`.
    ///
    /// Processes in chunks of `BLVM_IBD_UTXO_FETCH_URING_DEPTH` (default 1024).
    pub fn read_batch(
        file: &std::fs::File,
        entries: &[super::DiskRead],
        stage_offs: &[usize],
        staging: &mut Vec<u8>,
    ) -> anyhow::Result<()> {
        if entries.is_empty() {
            return Ok(());
        }
        let spans = coalesce_spans(
            entries,
            URING_COALESCE_GAP_BYTES,
            URING_COALESCE_MAX_SPAN_BYTES,
        );
        let fd = file.as_raw_fd();
        // We capture the raw pointer BEFORE handing staging to io_uring.
        // staging is exclusively owned and not moved until after submit_and_wait.
        let staging_ptr = staging.as_mut_ptr();

        RING.with(|cell| -> anyhow::Result<()> {
            let mut opt = cell.borrow_mut();
            if opt.is_none() {
                let want = super::fetch_uring_depth();
                let (actual, ring) = match IoUring::new(want) {
                    Ok(r) => (want, r),
                    Err(e) if want > 1024 => {
                        tracing::warn!(
                            "io_uring depth={} init failed ({e}); falling back to 1024",
                            want
                        );
                        (1024u32, IoUring::new(1024)?)
                    }
                    Err(e) => return Err(e.into()),
                };
                *opt = Some((actual, ring));
            }
            let (actual_depth, ring) = opt.as_mut().unwrap();
            let chunk = *actual_depth as usize;

            COALESCE_BUF.with(|cbuf_cell| -> anyhow::Result<()> {
                let mut cbuf = cbuf_cell.borrow_mut();
                let mut i = 0;
                while i < spans.len() {
                    let end = (i + chunk).min(spans.len());

                    // Lay out multi-entry spans in the reusable coalesce buffer; singletons
                    // read directly into `staging` (zero extra copy).
                    let mut cbuf_needed = 0usize;
                    let mut cbuf_offs = Vec::with_capacity(end - i);
                    for span in &spans[i..end] {
                        if span.entry_count > 1 {
                            cbuf_offs.push(Some(cbuf_needed));
                            cbuf_needed = cbuf_needed.saturating_add(span.byte_len);
                        } else {
                            cbuf_offs.push(None);
                        }
                    }
                    if cbuf_needed > 0 {
                        cbuf.clear();
                        cbuf.resize(cbuf_needed, 0u8);
                    }
                    let cbuf_ptr = cbuf.as_mut_ptr();

                    // Push SQEs.
                    {
                        let mut sq = ring.submission();
                        for (rel_idx, span) in spans[i..end].iter().enumerate() {
                            let ptr = if let Some(off) = cbuf_offs[rel_idx] {
                                // SAFETY: disjoint regions within `cbuf[0..cbuf_needed]`.
                                unsafe { cbuf_ptr.add(off) }
                            } else {
                                // SAFETY: disjoint regions within `staging`.
                                unsafe { staging_ptr.add(stage_offs[span.first_entry]) }
                            };
                            let sqe = opcode::Read::new(types::Fd(fd), ptr, span.byte_len as u32)
                                .offset(span.file_offset)
                                .build()
                                .user_data((i + rel_idx) as u64);
                            unsafe {
                                sq.push(&sqe)
                                    .map_err(|_| anyhow::anyhow!("io_uring sq full"))?;
                            }
                        }
                    } // drop sq borrow before submit

                    ring.submit_and_wait(end - i)?;

                    let mut ok_mask = vec![true; end - i];
                    for cqe in ring.completion() {
                        let idx = cqe.user_data() as usize;
                        if cqe.result() < 0 {
                            tracing::warn!("io_uring read err={} idx={}", cqe.result(), idx);
                            if idx >= i && idx < end {
                                ok_mask[idx - i] = false;
                            }
                        } else if idx >= i && idx < end {
                            let span = spans[idx];
                            if (cqe.result() as usize) < span.byte_len {
                                ok_mask[idx - i] = false;
                            }
                        }
                    }

                    // Scatter coalesced multi-entry spans into `staging`.
                    for (rel_idx, span) in spans[i..end].iter().enumerate() {
                        let Some(buf_off) = cbuf_offs[rel_idx] else {
                            continue;
                        };
                        if !ok_mask[rel_idx] {
                            continue;
                        }
                        for k in span.first_entry..span.first_entry + span.entry_count {
                            let e = &entries[k];
                            let rel = (e.offset - span.file_offset) as usize;
                            let soff = stage_offs[k];
                            staging[soff..soff + e.length]
                                .copy_from_slice(&cbuf[buf_off + rel..buf_off + rel + e.length]);
                        }
                    }

                    i = end;
                }

                if cbuf.capacity() > MAX_RETAINED_COALESCE_BUF_BYTES {
                    cbuf.clear();
                    cbuf.shrink_to(MAX_RETAINED_COALESCE_BUF_BYTES);
                }
                Ok(())
            })
        })
    }
}

// ─── Tests ───────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use blvm_protocol::{
        Block, BlockHeader, OutPoint, Transaction, TransactionInput, TransactionOutput,
    };
    use tempfile::NamedTempFile;

    fn make_output(value: i64, tag: u8) -> TransactionOutput {
        TransactionOutput {
            value,
            script_pubkey: vec![0x76, 0xa9, 0x14, tag],
        }
    }
    fn make_coinbase_input() -> TransactionInput {
        TransactionInput {
            prevout: OutPoint {
                hash: [0u8; 32],
                index: 0xFFFFFFFF,
            },
            sequence: 0xFFFFFFFF,
            script_sig: vec![],
        }
    }
    fn dummy_block(n_tx: usize, n_out_each: usize, start_value: i64) -> Block {
        let txs: Box<[Transaction]> = (0..n_tx)
            .map(|_| {
                let outputs = (0..n_out_each)
                    .map(|i| make_output(start_value + i as i64, i as u8))
                    .collect::<Vec<_>>();
                Transaction {
                    version: 1,
                    inputs: vec![make_coinbase_input()].into(),
                    outputs: outputs.into(),
                    lock_time: 0,
                }
            })
            .collect::<Vec<_>>()
            .into_boxed_slice();
        Block {
            header: BlockHeader {
                version: 1,
                prev_block_hash: [0u8; 32],
                merkle_root: [0u8; 32],
                timestamp: 0,
                bits: 0,
                nonce: 0,
            },
            transactions: txs,
        }
    }

    #[test]
    fn test_append_and_fetch() {
        let tmp = NamedTempFile::new().unwrap();
        let table = UtxoTable::open(tmp.path()).unwrap();

        let block = dummy_block(2, 3, 1000);
        let tx_ids: Vec<[u8; 32]> = block
            .transactions
            .iter()
            .enumerate()
            .map(|(i, _)| {
                let mut id = [0u8; 32];
                id[0] = i as u8;
                id
            })
            .collect();
        let mut entries = Vec::new();
        table
            .append_outputs(&block, &tx_ids, 100, &mut entries)
            .unwrap();
        assert_eq!(entries.len(), 6);

        let ids: Vec<OutputId> = entries.iter().map(|e| e.id).collect();
        let mut details = Vec::new();
        let resolved = table.fetch(&ids, &mut details).unwrap();
        assert_eq!(resolved, 6);
        for d in &details {
            assert_eq!(d.header.height, 100);
        }
    }

    #[test]
    fn a_reopened_table_does_not_write_at_byte_zero() {
        let tmp = NamedTempFile::new().unwrap();
        let path = tmp.path().to_path_buf();
        let first_ids = {
            let table = UtxoTable::open(&path).unwrap();
            let block = dummy_block(1, 1, 1000);
            let mut tx_id = [0u8; 32];
            tx_id[0] = 1;
            let mut entries = Vec::new();
            table
                .append_outputs(&block, &[tx_id], 100, &mut entries)
                .unwrap();
            table.commit_before(i32::MAX).unwrap();
            entries
                .into_iter()
                .map(|entry| entry.id)
                .collect::<Vec<_>>()
        };

        let table = UtxoTable::open(&path).unwrap();
        let block = dummy_block(1, 1, 2000);
        let mut tx_id = [0u8; 32];
        tx_id[0] = 2;
        let mut entries = Vec::new();
        table
            .append_outputs(&block, &[tx_id], 200, &mut entries)
            .unwrap();
        table.commit_before(i32::MAX).unwrap();

        let mut details = Vec::new();
        let resolved = table.fetch(&first_ids, &mut details).unwrap();
        assert_eq!(resolved, first_ids.len());
        for d in &details {
            assert_eq!(
                d.header.height, 100,
                "reopen wrote the second block at byte 0"
            );
        }
    }

    #[test]
    fn mutable_window_scales_down_on_low_ram_hosts() {
        assert_eq!(UtxoTable::mutable_window_for_avail_mb(2_048), 64);
        assert_eq!(UtxoTable::mutable_window_for_avail_mb(3_900), 64);
        assert_eq!(UtxoTable::mutable_window_for_avail_mb(6_144), 128);
        assert_eq!(UtxoTable::mutable_window_for_avail_mb(12_288), 256);
        assert_eq!(UtxoTable::mutable_window_for_avail_mb(16_384), 512);
        assert_eq!(UtxoTable::mutable_window_for_avail_mb(65_536), 512);
        assert_eq!(UtxoTable::mutable_window_for_avail_mb(0), 512);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn uring_coalesce_spans_merges_same_page_reads_and_respects_gap_and_cap() {
        let reads = vec![
            DiskRead {
                slot: 0,
                offset: 100,
                length: 40,
            },
            DiskRead {
                slot: 1,
                offset: 300, // 160B gap <= 4096 -> merges with 0
                length: 50,
            },
            DiskRead {
                slot: 2,
                offset: 10_000, // 9650B gap > 4096 -> new span
                length: 60,
            },
        ];
        let spans = uring::coalesce_spans(&reads, 4096, 65536);
        assert_eq!(spans.len(), 2);
        assert_eq!(spans[0].first_entry, 0);
        assert_eq!(spans[0].entry_count, 2);
        assert_eq!(spans[0].file_offset, 100);
        assert_eq!(spans[0].byte_len, 250);
        assert_eq!(spans[1].first_entry, 2);
        assert_eq!(spans[1].entry_count, 1);
        assert_eq!(spans[1].file_offset, 10_000);
        assert_eq!(spans[1].byte_len, 60);
    }

    #[test]
    fn compact_utxo_record_codec_roundtrips_all_script_kinds_and_amounts() {
        let mut p2pkh = vec![0x76, 0xa9, 0x14];
        p2pkh.extend_from_slice(&[0x11; 20]);
        p2pkh.extend_from_slice(&[0x88, 0xac]);

        let mut p2sh = vec![0xa9, 0x14];
        p2sh.extend_from_slice(&[0x22; 20]);
        p2sh.push(0x87);

        let mut p2wpkh = vec![0x00, 0x14];
        p2wpkh.extend_from_slice(&[0x33; 20]);

        let mut p2wsh = vec![0x00, 0x20];
        p2wsh.extend_from_slice(&[0x44; 32]);

        let mut p2tr = vec![0x51, 0x20];
        p2tr.extend_from_slice(&[0x55; 32]);

        let mut p2pk = vec![0x21, 0x02];
        p2pk.extend_from_slice(&[0x66; 32]);
        p2pk.push(0xac);

        let raw = vec![0x51, 0x21, 0x03, 0x99, 0xae];

        let scripts = [&p2pkh, &p2sh, &p2wpkh, &p2wsh, &p2tr, &p2pk, &raw];
        let amounts = [
            0i64,
            1,
            10,
            546,
            123_456,
            100_000_000,
            5_000_000_000,
            2_100_000_000_000_000,
            i64::MAX,
            -1,
        ];
        let heights = [0i32, 1, 488_000, 979_000, -1, i32::MAX];

        let mut buf = Vec::new();
        for &script in &scripts {
            for &amount in &amounts {
                for &height in &heights {
                    for flags in [0u32, 1u32, 2u32] {
                        buf.clear();
                        let hdr = OutputHeader {
                            height,
                            flags,
                            amount,
                        };
                        encode_utxo_record(&hdr, script, &mut buf);
                        let (got_hdr, got_script) =
                            decode_utxo_record(&buf).expect("decode_utxo_record");
                        assert_eq!(got_hdr, hdr);
                        assert_eq!(got_script.as_ref(), script.as_slice());
                    }
                }
            }
        }

        // Verify real compression savings on standard P2PKH / P2WPKH / P2TR outputs.
        let hdr = OutputHeader {
            height: 850_000,
            flags: 0,
            amount: 100_000_000,
        };
        buf.clear();
        encode_utxo_record(&hdr, &p2pkh, &mut buf);
        assert_eq!(buf.len(), 25, "P2PKH + 1 BTC compresses from 41B -> 25B");
        buf.clear();
        encode_utxo_record(&hdr, &p2wpkh, &mut buf);
        assert_eq!(buf.len(), 25, "P2WPKH + 1 BTC compresses from 38B -> 25B");
        buf.clear();
        encode_utxo_record(&hdr, &p2tr, &mut buf);
        assert_eq!(buf.len(), 37, "P2TR + 1 BTC compresses from 50B -> 37B");
    }
}
