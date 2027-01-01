//! Block storage implementation
//!
//! Stores blocks by hash and maintains block index by height.

use crate::storage::database::{Database, Tree};
use anyhow::Result;
use blvm_protocol::segwit::Witness;
use blvm_protocol::{Block, BlockHeader, Hash};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};

#[cfg(feature = "block-compression")]
use zstd;

/// Block metadata stored separately from block data for fast RPC lookups
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BlockMetadata {
    pub n_tx: u32,
    // Could add more metadata here: size, weight, etc.
}

/// W5/N1: LMDB `blocks` value magic for original P2P `block` message payload.
/// Layout: `BLVW` ++ u32_le(len) ++ payload. Coexists with legacy bincode bodies.
pub const WIRE_BODY_MAGIC: &[u8; 4] = b"BLVW";

/// True when `data` is a W5 wire-bytes body blob (not bincode / not zstd).
#[inline]
pub fn is_wire_body_blob(data: &[u8]) -> bool {
    data.len() >= 8 && data[..4] == WIRE_BODY_MAGIC[..]
}

/// Rows a write is about to replace, as the witnessed bit they imply.
#[derive(Clone, Copy, Default)]
struct PendingWitnessRows {
    witness_at_height: Option<bool>,
    /// `Some(None)` is a bincode body; `Some(Some(bit))` is a W5 body.
    body_at_height: Option<Option<bool>>,
    witness_at_hash: Option<bool>,
    /// A bincode body under the hash key.
    body_at_hash: bool,
}

fn witness_rows_nonempty(witnesses: &[Vec<Witness>]) -> bool {
    witnesses
        .iter()
        .any(|tx| tx.iter().any(|stack| !stack.is_empty()))
}

/// Tag a P2P block payload for LMDB storage.
pub fn encode_wire_body_blob(payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(8 + payload.len());
    out.extend_from_slice(WIRE_BODY_MAGIC);
    out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    out.extend_from_slice(payload);
    out
}

/// Slice the P2P payload out of a W5 wire-bytes blob.
pub fn decode_wire_body_blob(data: &[u8]) -> Option<&[u8]> {
    if !is_wire_body_blob(data) {
        return None;
    }
    let len = u32::from_le_bytes(data[4..8].try_into().ok()?) as usize;
    if data.len() < 8 + len {
        return None;
    }
    Some(&data[8..8 + len])
}

fn output_scripts_of_block(block: &blvm_protocol::Block) -> Vec<Vec<u8>> {
    block
        .transactions
        .iter()
        .flat_map(|tx| tx.outputs.iter().map(|output| output.script_pubkey.clone()))
        .collect()
}

fn prev_hash_from_wire_header(payload: &[u8]) -> Result<[u8; 32]> {
    if payload.len() < 36 {
        return Err(anyhow::anyhow!("block header truncated"));
    }
    let mut prev = [0u8; 32];
    prev.copy_from_slice(&payload[4..36]);
    Ok(prev)
}

fn prev_hash_from_bincode_header(data: &[u8]) -> Result<[u8; 32]> {
    if data.len() < 40 {
        return Err(anyhow::anyhow!("bincode header truncated"));
    }
    let mut prev = [0u8; 32];
    prev.copy_from_slice(&data[8..40]);
    Ok(prev)
}

fn prev_hash_from_stored_body(data: &[u8]) -> Result<[u8; 32]> {
    if let Some(payload) = decode_wire_body_blob(data) {
        return prev_hash_from_wire_header(payload);
    }
    #[cfg(feature = "block-compression")]
    if BlockStore::is_compressed(data) {
        let decoded = crate::storage::zstd_limit::decode_bounded(data)
            .map_err(|e| anyhow::anyhow!("Block decompression failed: {}", e))?;
        return prev_hash_from_bincode_header(&decoded);
    }
    prev_hash_from_bincode_header(data)
}

/// Output scripts borrowed from `bytes`. The ranges index that buffer.
#[derive(Default)]
pub(crate) struct ScriptSpans {
    bytes: Vec<u8>,
    spans: Vec<(usize, usize)>,
}

impl ScriptSpans {
    pub(crate) fn slices(&self) -> Vec<&[u8]> {
        let mut out = Vec::with_capacity(self.spans.len());
        self.push_slices(&mut out);
        out
    }

    fn push_slices<'a>(&'a self, out: &mut Vec<&'a [u8]>) {
        out.extend(
            self.spans
                .iter()
                .map(|&(start, end)| &self.bytes[start..end]),
        );
    }
}

/// One pointer list for output scripts and spent scripts.
pub(crate) fn output_and_spent_slices<'a>(
    outputs: &'a ScriptSpans,
    spent: &'a ScriptSpans,
) -> Vec<&'a [u8]> {
    let mut scripts = Vec::with_capacity(outputs.spans.len() + spent.spans.len());
    outputs.push_slices(&mut scripts);
    spent.push_slices(&mut scripts);
    scripts
}

pub(crate) struct OutputScriptSpans {
    pub(crate) scripts: ScriptSpans,
    pub(crate) prev_hash: [u8; 32],
}

fn span_in(bytes: &[u8], script: &[u8]) -> Result<(usize, usize)> {
    let start = (script.as_ptr() as usize)
        .checked_sub(bytes.as_ptr() as usize)
        .ok_or_else(|| anyhow::anyhow!("script is outside the stored body"))?;
    let end = start
        .checked_add(script.len())
        .ok_or_else(|| anyhow::anyhow!("script span overflows"))?;
    if end > bytes.len() {
        return Err(anyhow::anyhow!("script is outside the stored body"));
    }
    Ok((start, end))
}

fn spans_in(bytes: &[u8], slices: &[&[u8]]) -> Result<Vec<(usize, usize)>> {
    slices.iter().map(|script| span_in(bytes, script)).collect()
}

fn wire_output_spans(bytes: Vec<u8>) -> Result<OutputScriptSpans> {
    let prev_hash = prev_hash_from_wire_header(&bytes)?;
    let spans = {
        let slices =
            blvm_protocol::serialization::output_script_pubkey_slices_from_wire_block(&bytes)
                .map_err(|e| anyhow::anyhow!("wire output scripts: {e}"))?;
        spans_in(&bytes, &slices)?
    };
    Ok(OutputScriptSpans {
        scripts: ScriptSpans { bytes, spans },
        prev_hash,
    })
}

fn output_spans(bytes: Vec<u8>) -> Result<OutputScriptSpans> {
    if decode_wire_body_blob(&bytes).is_some() {
        let prev_hash = prev_hash_from_stored_body(&bytes)?;
        let spans = {
            let payload = decode_wire_body_blob(&bytes).expect("wire body");
            let slices =
                blvm_protocol::serialization::output_script_pubkey_slices_from_wire_block(payload)
                    .map_err(|e| anyhow::anyhow!("wire output scripts: {e}"))?;
            spans_in(&bytes, &slices)?
        };
        return Ok(OutputScriptSpans {
            scripts: ScriptSpans { bytes, spans },
            prev_hash,
        });
    }
    #[cfg(feature = "block-compression")]
    if BlockStore::is_compressed(&bytes) {
        let decoded = crate::storage::zstd_limit::decode_bounded(bytes.as_slice())
            .map_err(|e| anyhow::anyhow!("Block decompression failed: {}", e))?;
        return output_spans(decoded);
    }
    let prev_hash = prev_hash_from_bincode_header(&bytes)?;
    let spans = {
        let slices = output_scripts_from_bincode_block(&bytes)?;
        spans_in(&bytes, &slices)?
    };
    Ok(OutputScriptSpans {
        scripts: ScriptSpans { bytes, spans },
        prev_hash,
    })
}

fn spent_spans(bytes: Vec<u8>) -> Result<ScriptSpans> {
    let spans = {
        let slices = spent_scripts_from_undo_bytes(&bytes)?;
        spans_in(&bytes, &slices)?
    };
    Ok(ScriptSpans { bytes, spans })
}

/// `bincode::serialize` of a `Block`: fixed little-endian lengths, struct field order.
fn output_scripts_from_bincode_block(data: &[u8]) -> Result<Vec<&[u8]>> {
    let mut cur = BinCursor { data, pos: 0 };
    // BlockHeader: version i64, two hashes, timestamp, bits, nonce.
    cur.skip(8 + 32 + 32 + 8 + 8 + 8)?;
    let tx_count = cur.seq_len()?;
    let mut scripts = Vec::new();
    for _ in 0..tx_count {
        cur.skip(8)?; // version
        let input_count = cur.seq_len()?;
        for _ in 0..input_count {
            cur.skip(32 + 4 + 8)?; // prevout hash, index, sequence
            let script_len = cur.u64()?;
            cur.skip(script_len)?;
        }
        let output_count = cur.seq_len()?;
        for _ in 0..output_count {
            cur.skip(8)?; // value
            let script_len = cur.u64()?;
            scripts.push(cur.take_slice(script_len)?);
        }
        cur.skip(8)?; // lock_time
    }
    Ok(scripts)
}

struct BinCursor<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> BinCursor<'a> {
    fn remaining(&self) -> usize {
        self.data.len().saturating_sub(self.pos)
    }

    fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        let end = self
            .pos
            .checked_add(n)
            .ok_or_else(|| anyhow::anyhow!("bincode block truncated"))?;
        if end > self.data.len() {
            return Err(anyhow::anyhow!("bincode block truncated"));
        }
        let slice = &self.data[self.pos..end];
        self.pos = end;
        Ok(slice)
    }

    fn u64(&mut self) -> Result<u64> {
        let bytes = self.take(8)?;
        Ok(u64::from_le_bytes(bytes.try_into().expect("8 bytes")))
    }

    /// `bincode::serialize` writes `Option` as one byte, 0 or 1.
    fn option_present(&mut self) -> Result<bool> {
        match self.take(1)?[0] {
            0 => Ok(false),
            1 => Ok(true),
            _ => Err(anyhow::anyhow!("bincode option tag")),
        }
    }

    fn skip(&mut self, n: u64) -> Result<()> {
        let n = usize::try_from(n).map_err(|_| anyhow::anyhow!("bincode length overflows"))?;
        self.take(n).map(|_| ())
    }

    fn seq_len(&mut self) -> Result<usize> {
        let n = usize::try_from(self.u64()?)
            .map_err(|_| anyhow::anyhow!("bincode length overflows"))?;
        if n > self.remaining() {
            return Err(anyhow::anyhow!("bincode sequence exceeds body"));
        }
        Ok(n)
    }

    fn take_slice(&mut self, n: u64) -> Result<&'a [u8]> {
        let n = usize::try_from(n).map_err(|_| anyhow::anyhow!("bincode length overflows"))?;
        self.take(n)
    }
}

/// Previous `scriptPubKey`s from a `bincode::serialize` of `BlockUndoLog`.
///
/// Each entry is outpoint, optional previous UTXO, optional new UTXO.
/// Only the previous script is borrowed.
fn spent_scripts_from_undo_bytes(data: &[u8]) -> Result<Vec<&[u8]>> {
    let mut cur = BinCursor { data, pos: 0 };
    let n = cur.seq_len()?;
    let mut scripts = Vec::new();
    for _ in 0..n {
        cur.skip(32 + 4)?;
        if cur.option_present()? {
            cur.skip(8)?;
            let script_len = cur.u64()?;
            scripts.push(cur.take_slice(script_len)?);
            cur.skip(8 + 1)?;
        }
        if cur.option_present()? {
            cur.skip(8)?;
            let script_len = cur.u64()?;
            cur.skip(script_len)?;
            cur.skip(8 + 1)?;
        }
    }
    Ok(scripts)
}

/// Row key length when block body / header / witness / metadata are stored with a known height.
/// Prefix is big-endian height so IBD batch writes are sorted for LSM backends.
pub const BLOCK_HEIGHT_ROW_KEY_LEN: usize = 40;

/// `height_be (8) || block_hash (32)` — lexicographic order follows chain height.
#[inline]
pub fn block_height_row_key(height: u64, block_hash: &Hash) -> [u8; BLOCK_HEIGHT_ROW_KEY_LEN] {
    let mut k = [0u8; BLOCK_HEIGHT_ROW_KEY_LEN];
    k[..8].copy_from_slice(&height.to_be_bytes());
    k[8..].copy_from_slice(block_hash.as_slice());
    k
}

/// Heights prefetched for one gap-inject chain. One LMDB read transaction per tree.
#[derive(Debug, Default)]
pub(crate) struct GapRows {
    pub hashes: std::collections::BTreeMap<u64, Hash>,
    pub bodies: std::collections::BTreeMap<u64, Vec<u8>>,
    pub witnesses: std::collections::BTreeMap<u64, Vec<u8>>,
}

/// Parent headers reused by IBD connect. One block reads the parent for the
/// previous-hash check and again for difficulty; each of those used to open
/// several LMDB read transactions. The entry lives until that height is written.
const HEIGHT_HEADER_CACHE_CAP: usize = 8192;

struct HeightHeaderCache {
    /// Bumped on every invalidation so a read that overlapped a write is not stored.
    generation: u64,
    order: VecDeque<u64>,
    map: HashMap<u64, (Hash, Option<BlockHeader>)>,
}

impl HeightHeaderCache {
    fn new() -> Self {
        Self {
            generation: 0,
            order: VecDeque::new(),
            map: HashMap::new(),
        }
    }

    fn invalidate_height(&mut self, height: u64) {
        self.generation = self.generation.wrapping_add(1);
        self.map.remove(&height);
    }

    fn invalidate_hash(&mut self, hash: &Hash) {
        self.generation = self.generation.wrapping_add(1);
        self.map.retain(|_, (cached, _)| cached != hash);
    }

    fn insert(&mut self, height: u64, hash: Hash, header: Option<BlockHeader>) {
        if let Some(entry) = self.map.get_mut(&height) {
            entry.0 = hash;
            if header.is_some() {
                entry.1 = header;
            }
            return;
        }
        while self.map.len() >= HEIGHT_HEADER_CACHE_CAP {
            let Some(old) = self.order.pop_front() else {
                break;
            };
            self.map.remove(&old);
        }
        self.order.push_back(height);
        self.map.insert(height, (hash, header));
    }
}

/// Lazy single-slot background worker for coalesced elevator-sorted
/// `MADV_WILLNEED` waves ahead of `read_gap_rows`.
///
/// Running `madvise(MADV_WILLNEED)` off the coordinator thread guarantees that
/// filling `/dev/sda`'s request queue (`nr_requests = 64`) never stalls
/// 16-block dispatch while allowing `512`-block sorted waves to keep the disk
/// elevator saturated.
#[cfg(feature = "heed3")]
struct GapWillneedInner {
    state: Mutex<(Option<(u64, u64, usize)>, bool)>,
    cv: std::sync::Condvar,
}

#[cfg(feature = "heed3")]
struct GapWillneedWorker {
    inner: Arc<GapWillneedInner>,
    blocks: Arc<dyn Tree>,
    witnesses: Arc<dyn Tree>,
    gap_willneed_through: Arc<std::sync::atomic::AtomicU64>,
    handle: Mutex<Option<std::thread::JoinHandle<()>>>,
}

#[cfg(feature = "heed3")]
impl GapWillneedWorker {
    fn new(
        blocks: Arc<dyn Tree>,
        witnesses: Arc<dyn Tree>,
        gap_willneed_through: Arc<std::sync::atomic::AtomicU64>,
    ) -> Self {
        Self {
            inner: Arc::new(GapWillneedInner {
                state: Mutex::new((None, false)),
                cv: std::sync::Condvar::new(),
            }),
            blocks,
            witnesses,
            gap_willneed_through,
            handle: Mutex::new(None),
        }
    }

    fn schedule(&self, wave_start: u64, wave_end: u64, max_bytes: usize) {
        if wave_start >= wave_end {
            return;
        }
        {
            let mut handle_guard = self
                .handle
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if handle_guard.is_none() {
                let inner = Arc::clone(&self.inner);
                let blocks = Arc::clone(&self.blocks);
                let witnesses = Arc::clone(&self.witnesses);
                let through = Arc::clone(&self.gap_willneed_through);
                if let Ok(jh) = std::thread::Builder::new()
                    .name("blvm-gap-ra".to_string())
                    .spawn(move || {
                        loop {
                            let range = {
                                let mut guard = inner
                                    .state
                                    .lock()
                                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                                loop {
                                    if let Some(r) = guard.0.take() {
                                        break Some(r);
                                    }
                                    if guard.1 {
                                        break None;
                                    }
                                    guard = inner
                                        .cv
                                        .wait(guard)
                                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                                }
                            };
                            let Some((ws, we, max_b)) = range else {
                                break;
                            };
                            if let Some(blocks_h) = blocks.as_heed3_tree() {
                                let ws_b = ws.to_be_bytes();
                                let we_b = we.to_be_bytes();
                                if let Ok((_, Some(last_h))) = blocks_h
                                    .willneed_key_ranges_sorted_bounded(
                                        witnesses.as_heed3_tree(),
                                        &ws_b,
                                        &we_b,
                                        max_b,
                                    )
                                {
                                    let actual_end = last_h.saturating_add(1);
                                    if actual_end < we {
                                        // Wave stopped early on `max_bytes`: rewind optimistic
                                        // watermark so the next call re-arms from `actual_end`.
                                        let _ = through.compare_exchange(
                                            we,
                                            actual_end,
                                            std::sync::atomic::Ordering::Relaxed,
                                            std::sync::atomic::Ordering::Relaxed,
                                        );
                                    }
                                }
                            }
                        }
                    })
                {
                    *handle_guard = Some(jh);
                }
            }
        }
        let mut guard = self
            .inner
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.0 = match guard.0 {
            Some((ps, pe, pb)) if wave_start <= pe => {
                Some((ps.min(wave_start), pe.max(wave_end), pb.max(max_bytes)))
            }
            _ => Some((wave_start, wave_end, max_bytes)),
        };
        self.inner.cv.notify_one();
    }
}

#[cfg(feature = "heed3")]
impl Drop for GapWillneedWorker {
    fn drop(&mut self) {
        {
            let mut guard = self
                .inner
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.1 = true;
            self.inner.cv.notify_all();
        }
        let handle = self
            .handle
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
        if let Some(jh) = handle {
            let _ = jh.join();
        }
    }
}

/// Block storage manager
pub struct BlockStore {
    #[allow(dead_code)]
    db: Arc<dyn Database>,
    blocks: Arc<dyn Tree>,
    headers: Arc<dyn Tree>,
    height_index: Arc<dyn Tree>,   // height → hash
    hash_to_height: Arc<dyn Tree>, // hash → height (reverse index for O(1) lookup)
    witnesses: Arc<dyn Tree>,
    recent_headers: Arc<dyn Tree>, // For median time-past: stores last 11+ headers by height
    block_metadata: Arc<dyn Tree>, // hash → BlockMetadata (for fast TX count lookup)
    /// hash → one byte, 1 when the stored block has a non-empty witness stack.
    /// Written in the same commit as the rows it describes.
    block_witnessed: Arc<dyn Tree>,
    block_undo: Arc<dyn Tree>,
    height_headers: Arc<Mutex<HeightHeaderCache>>,
    /// High-water height (exclusive) already submitted for async elevator-sorted
    /// `MADV_WILLNEED` prefetching in `read_gap_rows`.
    gap_willneed_through: Arc<std::sync::atomic::AtomicU64>,
    /// Lazy single-slot background worker that submits coalesced elevator-sorted
    /// `MADV_WILLNEED` waves without ever stalling the coordinator on `madvise`.
    #[cfg(feature = "heed3")]
    gap_willneed_worker: Arc<GapWillneedWorker>,
    #[cfg(feature = "block-compression")]
    block_compression_enabled: bool,
    #[cfg(feature = "block-compression")]
    block_compression_level: u32,
    #[cfg(feature = "witness-compression")]
    witness_compression_enabled: bool,
    #[cfg(feature = "witness-compression")]
    witness_compression_level: u32,
    /// Optional block file reader for fallback reading
    #[cfg(feature = "rocksdb")]
    bitcoin_core_reader: Option<Arc<crate::storage::bitcoin_core_blocks::BitcoinCoreBlockReader>>,
    /// Optional append-only flat files (`blkNNNNN.dat` / `revNNNNN.dat`) for block bodies and undo logs.
    flat_files: Option<Arc<crate::storage::flat_block_files::FlatBlockFiles>>,
    /// Summary of any corrupt/truncated flat-file locators repaired on open.
    flat_repair_report: Arc<Mutex<FlatRepairReport>>,
    /// Test-only count of [`Self::get_witness`] calls.
    #[cfg(test)]
    witness_loads: Arc<std::sync::atomic::AtomicU64>,
}

/// Summary of flat-file tail verification and repair executed on `BlockStore` open.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct FlatRepairReport {
    pub repaired_body_heights: Vec<u64>,
    pub repaired_undo_heights: Vec<u64>,
    pub lowest_bad_undo_height: Option<u64>,
}

impl Clone for BlockStore {
    fn clone(&self) -> Self {
        Self {
            db: Arc::clone(&self.db),
            blocks: Arc::clone(&self.blocks),
            headers: Arc::clone(&self.headers),
            height_index: Arc::clone(&self.height_index),
            hash_to_height: Arc::clone(&self.hash_to_height),
            witnesses: Arc::clone(&self.witnesses),
            recent_headers: Arc::clone(&self.recent_headers),
            block_metadata: Arc::clone(&self.block_metadata),
            block_witnessed: Arc::clone(&self.block_witnessed),
            block_undo: Arc::clone(&self.block_undo),
            height_headers: Arc::clone(&self.height_headers),
            gap_willneed_through: Arc::clone(&self.gap_willneed_through),
            #[cfg(feature = "heed3")]
            gap_willneed_worker: Arc::clone(&self.gap_willneed_worker),
            #[cfg(feature = "block-compression")]
            block_compression_enabled: self.block_compression_enabled,
            #[cfg(feature = "block-compression")]
            block_compression_level: self.block_compression_level,
            #[cfg(feature = "witness-compression")]
            witness_compression_enabled: self.witness_compression_enabled,
            #[cfg(feature = "witness-compression")]
            witness_compression_level: self.witness_compression_level,
            #[cfg(feature = "rocksdb")]
            bitcoin_core_reader: self.bitcoin_core_reader.clone(),
            flat_files: self.flat_files.clone(),
            flat_repair_report: Arc::clone(&self.flat_repair_report),
            #[cfg(test)]
            witness_loads: Arc::clone(&self.witness_loads),
        }
    }
}

impl BlockStore {
    /// Network of the attached Bitcoin Core block-file reader, if any (rocksdb only).
    #[cfg(feature = "rocksdb")]
    pub fn bitcoin_core_reader_network(
        &self,
    ) -> Option<crate::storage::bitcoin_detection::CoreDataNetwork> {
        self.bitcoin_core_reader.as_ref().map(|r| r.network())
    }

    /// Create a new block store
    pub fn new(db: Arc<dyn Database>) -> Result<Self> {
        Self::new_with_compression(
            db,
            #[cfg(feature = "block-compression")]
            false, // Default: compression disabled unless explicitly enabled
            #[cfg(feature = "block-compression")]
            3, // Default compression level
            #[cfg(feature = "witness-compression")]
            false,
            #[cfg(feature = "witness-compression")]
            2,
        )
    }

    /// Create a new block store with optional Bitcoin Core block file reader (rocksdb only)
    #[cfg(feature = "rocksdb")]
    pub fn new_with_bitcoin_core_reader(
        db: Arc<dyn Database>,
        block_reader: Option<Arc<crate::storage::bitcoin_core_blocks::BitcoinCoreBlockReader>>,
    ) -> Result<Self> {
        Self::new_with_compression_and_reader(
            db,
            #[cfg(feature = "block-compression")]
            false,
            #[cfg(feature = "block-compression")]
            3,
            #[cfg(feature = "witness-compression")]
            false,
            #[cfg(feature = "witness-compression")]
            2,
            block_reader,
        )
    }

    /// Create a new block store with compression settings
    pub fn new_with_compression(
        db: Arc<dyn Database>,
        #[cfg(feature = "block-compression")] block_compression_enabled: bool,
        #[cfg(feature = "block-compression")] block_compression_level: u32,
        #[cfg(feature = "witness-compression")] witness_compression_enabled: bool,
        #[cfg(feature = "witness-compression")] witness_compression_level: u32,
    ) -> Result<Self> {
        Self::new_with_compression_and_reader(
            db,
            #[cfg(feature = "block-compression")]
            block_compression_enabled,
            #[cfg(feature = "block-compression")]
            block_compression_level,
            #[cfg(feature = "witness-compression")]
            witness_compression_enabled,
            #[cfg(feature = "witness-compression")]
            witness_compression_level,
            #[cfg(feature = "rocksdb")]
            None,
        )
    }

    /// Create a new block store with compression settings and optional block file reader
    #[cfg(feature = "rocksdb")]
    pub fn new_with_compression_and_bitcoin_core_reader(
        db: Arc<dyn Database>,
        #[cfg(feature = "block-compression")] block_compression_enabled: bool,
        #[cfg(feature = "block-compression")] block_compression_level: u32,
        #[cfg(feature = "witness-compression")] witness_compression_enabled: bool,
        #[cfg(feature = "witness-compression")] witness_compression_level: u32,
        block_reader: Option<Arc<crate::storage::bitcoin_core_blocks::BitcoinCoreBlockReader>>,
    ) -> Result<Self> {
        Self::new_with_compression_and_reader(
            db,
            #[cfg(feature = "block-compression")]
            block_compression_enabled,
            #[cfg(feature = "block-compression")]
            block_compression_level,
            #[cfg(feature = "witness-compression")]
            witness_compression_enabled,
            #[cfg(feature = "witness-compression")]
            witness_compression_level,
            block_reader,
        )
    }

    /// Create a new block store with compression settings and optional block file reader
    fn new_with_compression_and_reader(
        db: Arc<dyn Database>,
        #[cfg(feature = "block-compression")] block_compression_enabled: bool,
        #[cfg(feature = "block-compression")] block_compression_level: u32,
        #[cfg(feature = "witness-compression")] witness_compression_enabled: bool,
        #[cfg(feature = "witness-compression")] witness_compression_level: u32,
        #[cfg(feature = "rocksdb")] bitcoin_core_reader: Option<
            Arc<crate::storage::bitcoin_core_blocks::BitcoinCoreBlockReader>,
        >,
    ) -> Result<Self> {
        let blocks = Arc::from(db.open_tree("blocks")?);
        let headers = Arc::from(db.open_tree("headers")?);
        let height_index = Arc::from(db.open_tree("height_index")?);
        let hash_to_height = Arc::from(db.open_tree("hash_to_height")?);
        let witnesses = Arc::from(db.open_tree("witnesses")?);
        let recent_headers = Arc::from(db.open_tree("recent_headers")?);
        let block_metadata = Arc::from(db.open_tree("block_metadata")?);
        let block_witnessed = Arc::from(db.open_tree("block_witnessed")?);
        let block_undo = Arc::from(db.open_tree("block_undo")?);

        let gap_willneed_through = Arc::new(std::sync::atomic::AtomicU64::new(0));
        #[cfg(feature = "heed3")]
        let gap_willneed_worker = Arc::new(GapWillneedWorker::new(
            Arc::clone(&blocks),
            Arc::clone(&witnesses),
            Arc::clone(&gap_willneed_through),
        ));

        Ok(Self {
            db,
            blocks,
            headers,
            height_index,
            hash_to_height,
            witnesses,
            recent_headers,
            block_metadata,
            block_witnessed,
            block_undo,
            height_headers: Arc::new(Mutex::new(HeightHeaderCache::new())),
            gap_willneed_through,
            #[cfg(feature = "heed3")]
            gap_willneed_worker,
            #[cfg(feature = "block-compression")]
            block_compression_enabled,
            #[cfg(feature = "block-compression")]
            block_compression_level,
            #[cfg(feature = "witness-compression")]
            witness_compression_enabled,
            #[cfg(feature = "witness-compression")]
            witness_compression_level,
            #[cfg(feature = "rocksdb")]
            bitcoin_core_reader,
            flat_files: None,
            flat_repair_report: Arc::new(Mutex::new(FlatRepairReport::default())),
            #[cfg(test)]
            witness_loads: Arc::new(std::sync::atomic::AtomicU64::new(0)),
        })
    }

    /// Number of newest block body and undo locators verified against `blk`/`rev` files on open.
    pub(crate) const FLAT_OPEN_TAIL_VERIFY_COUNT: usize = 2_000;

    /// Attach append-only flat-file storage (`blkNNNNN.dat` / `revNNNNN.dat`) under `dir`.
    ///
    /// Newly written block bodies and undo logs stream into `dir` while LMDB stores only
    /// 24-byte locators. Pre-existing inline LMDB rows remain transparently readable.
    /// On open, verifies the newest 2,000 body and undo locators (removing corrupt/truncated
    /// rows so gap refetch or commit-slot demotion recovers them) and reclaims any older
    /// unreferenced segment files.
    pub fn with_flat_block_dir(self, dir: impl AsRef<std::path::Path>) -> Result<Self> {
        let flat = crate::storage::flat_block_files::FlatBlockFiles::open(dir)?;
        self.attach_opened_flat_files(flat)
    }

    #[cfg(test)]
    pub(crate) fn with_flat_block_dir_max_bytes(
        self,
        dir: impl AsRef<std::path::Path>,
        max_file_bytes: u64,
    ) -> Result<Self> {
        let flat = crate::storage::flat_block_files::FlatBlockFiles::open_with_max_file_bytes(
            dir,
            max_file_bytes,
        )?;
        self.attach_opened_flat_files(flat)
    }

    fn attach_opened_flat_files(
        mut self,
        flat: crate::storage::flat_block_files::FlatBlockFiles,
    ) -> Result<Self> {
        let has_inactive = flat.has_inactive_segments();
        self.flat_files = Some(Arc::new(flat));
        let report =
            self.verify_and_repair_recent_flat_locators(Self::FLAT_OPEN_TAIL_VERIFY_COUNT)?;
        if let Ok(mut guard) = self.flat_repair_report.lock() {
            *guard = report;
        }
        if has_inactive {
            let _ = self.reclaim_unreferenced_flat_segments()?;
        }
        Ok(self)
    }

    /// Report of flat-file locator repairs performed when this `BlockStore` opened.
    pub(crate) fn last_flat_repair(&self) -> FlatRepairReport {
        self.flat_repair_report
            .lock()
            .map(|g| g.clone())
            .unwrap_or_default()
    }

    /// `fdatasync` active `blkNNNNN.dat` and `revNNNNN.dat` segments.
    pub(crate) fn flush_flat_files(&self) -> Result<()> {
        if let Some(ref flat) = self.flat_files {
            flat.flush_all()?;
        }
        Ok(())
    }

    /// `fdatasync` the active `blkNNNNN.dat` segment (used before batch LMDB commits).
    pub(crate) fn sync_flat_blocks(&self) -> Result<()> {
        if let Some(ref flat) = self.flat_files {
            flat.sync_blocks()?;
        }
        Ok(())
    }

    /// Return an already-stored 24-byte `BLVF` flat locator for this height/hash if present,
    /// avoiding duplicate appends on re-download or crash replay.
    fn existing_flat_block_locator(
        &self,
        row_key: Option<&[u8]>,
        hash: &Hash,
    ) -> Result<Option<Vec<u8>>> {
        if let Some(k) = row_key
            && let Some(raw) = self.blocks.get(k)?
            && crate::storage::flat_block_files::is_flat_block_locator(&raw)
        {
            return Ok(Some(raw));
        }
        if let Some(raw) = self.blocks.get(hash.as_slice())?
            && crate::storage::flat_block_files::is_flat_block_locator(&raw)
        {
            return Ok(Some(raw));
        }
        Ok(None)
    }

    /// Offload a block blob into `blkNNNNN.dat` without syncing yet (caller MUST call
    /// [`Self::sync_flat_blocks`] once for the batch before committing locators to LMDB).
    /// Reuses an existing `BLVF` locator if this height/hash is already stored in a flat file.
    pub(crate) fn maybe_offload_block_blob_unsynced_if_absent(
        &self,
        row_key: Option<&[u8]>,
        hash: &Hash,
        blob: Vec<u8>,
    ) -> Result<Vec<u8>> {
        if let Some(ref flat) = self.flat_files {
            if let Some(existing) = self.existing_flat_block_locator(row_key, hash)? {
                return Ok(existing);
            }
            return flat.append_block_blob(&blob);
        }
        Ok(blob)
    }

    /// Offload a single block blob into `blkNNNNN.dat` and `fdatasync` it before LMDB commit.
    /// Skips appending if a `BLVF` locator already exists for `(row_key, hash)`.
    fn maybe_offload_block_blob_and_sync(
        &self,
        row_key: Option<&[u8]>,
        hash: &Hash,
        blob: Vec<u8>,
    ) -> Result<Vec<u8>> {
        if let Some(ref flat) = self.flat_files {
            if let Some(existing) = self.existing_flat_block_locator(row_key, hash)? {
                return Ok(existing);
            }
            let loc = flat.append_block_blob(&blob)?;
            flat.sync_blocks()?;
            return Ok(loc);
        }
        Ok(blob)
    }

    fn resolve_block_blob(&self, raw: Vec<u8>) -> Result<Vec<u8>> {
        if crate::storage::flat_block_files::is_flat_block_locator(&raw) {
            let flat = self.flat_files.as_ref().ok_or_else(|| {
                anyhow::anyhow!(
                    "block body is a flat-file locator (BLVF) but no flat block directory is attached"
                )
            })?;
            if let Some(payload) = flat.read_block_blob(&raw)? {
                return Ok(payload);
            }
        }
        Ok(raw)
    }

    #[cfg(feature = "production")]
    fn maybe_offload_undo_blob_and_sync(&self, blob: Vec<u8>) -> Result<Vec<u8>> {
        if let Some(ref flat) = self.flat_files {
            let loc = flat.append_undo_blob(&blob)?;
            flat.sync_undos()?;
            return Ok(loc);
        }
        Ok(blob)
    }

    #[cfg(feature = "production")]
    fn resolve_undo_blob(&self, raw: Vec<u8>) -> Result<Vec<u8>> {
        if crate::storage::flat_block_files::is_flat_undo_locator(&raw) {
            let flat = self.flat_files.as_ref().ok_or_else(|| {
                anyhow::anyhow!(
                    "undo record is a flat-file locator (BLVR) but no flat block directory is attached"
                )
            })?;
            if let Some(payload) = flat.read_undo_blob(&raw)? {
                return Ok(payload);
            }
        }
        Ok(raw)
    }

    /// Verify the newest `max_entries` block body locators and newest `max_entries` undo locators
    /// (by flat-file append position `(file_no, offset)`) against `blkNNNNN.dat` / `revNNNNN.dat`.
    /// Removes any locator whose bytes are missing or fail CRC32 and logs each repair once with
    /// its height.
    pub(crate) fn verify_and_repair_recent_flat_locators(
        &self,
        max_entries: usize,
    ) -> Result<FlatRepairReport> {
        use crate::storage::flat_block_files::{FLAT_BLK_MAGIC, FLAT_REV_MAGIC, FlatLocator};
        use std::cmp::Reverse;
        use std::collections::BinaryHeap;

        let mut report = FlatRepairReport::default();
        let Some(ref flat) = self.flat_files else {
            return Ok(report);
        };
        if max_entries == 0 {
            return Ok(report);
        }

        // Select the newest `max_entries` flat body locators by append position `(file_no, offset)`.
        // Using `(file_no, offset)` works even when `height_index` has headers far ahead of stored
        // bodies or when an earlier height was re-downloaded and appended after newer blocks.
        let mut newest_bodies: BinaryHeap<Reverse<((u32, u64), Vec<u8>, Vec<u8>)>> =
            BinaryHeap::with_capacity(max_entries + 1);
        for item in self.blocks.iter() {
            let (k, v) = item?;
            let Some(loc) = FlatLocator::decode(&v, FLAT_BLK_MAGIC) else {
                continue;
            };
            let pos = (loc.file_no, loc.offset);
            if newest_bodies.len() < max_entries {
                newest_bodies.push(Reverse((pos, k, v)));
            } else if let Some(Reverse((min_pos, _, _))) = newest_bodies.peek()
                && pos > *min_pos
            {
                newest_bodies.pop();
                newest_bodies.push(Reverse((pos, k, v)));
            }
        }
        let mut bad_body_keys: Vec<(Vec<u8>, u64)> = Vec::new();
        for Reverse((_, k, v)) in newest_bodies {
            if let Err(err) = flat.read_block_blob(&v) {
                let h = if k.len() == 40 {
                    u64::from_be_bytes(k[0..8].try_into().unwrap_or([0; 8]))
                } else if k.len() == 32 {
                    let mut hash = [0u8; 32];
                    hash.copy_from_slice(&k);
                    self.get_height_by_hash(&hash)?.unwrap_or(0)
                } else {
                    0
                };
                tracing::warn!(
                    "[FLAT_REPAIR] removing bad flat block body locator at height={h}: {err:#}"
                );
                bad_body_keys.push((k, h));
            }
        }
        for (k, h) in bad_body_keys {
            if k.len() >= 32 {
                self.block_witnessed.remove(&k[k.len() - 32..])?;
            }
            self.blocks.remove(&k)?;
            report.repaired_body_heights.push(h);
        }
        report.repaired_body_heights.sort_unstable();

        #[cfg(feature = "production")]
        {
            let mut newest_undos: BinaryHeap<Reverse<((u32, u64), Vec<u8>, Vec<u8>)>> =
                BinaryHeap::with_capacity(max_entries + 1);
            for item in self.block_undo.iter() {
                let (k, v) = item?;
                let Some(loc) = FlatLocator::decode(&v, FLAT_REV_MAGIC) else {
                    continue;
                };
                let pos = (loc.file_no, loc.offset);
                if newest_undos.len() < max_entries {
                    newest_undos.push(Reverse((pos, k, v)));
                } else if let Some(Reverse((min_pos, _, _))) = newest_undos.peek()
                    && pos > *min_pos
                {
                    newest_undos.pop();
                    newest_undos.push(Reverse((pos, k, v)));
                }
            }
            let mut bad_undo_keys: Vec<(Vec<u8>, u64)> = Vec::new();
            for Reverse((_, k, v)) in newest_undos {
                if let Err(err) = flat.read_undo_blob(&v) {
                    let h = if k.len() == 32 {
                        let mut hash = [0u8; 32];
                        hash.copy_from_slice(&k);
                        self.get_height_by_hash(&hash)?.unwrap_or(0)
                    } else {
                        0
                    };
                    tracing::warn!(
                        "[FLAT_REPAIR] removing bad flat undo locator at height={h}: {err:#}"
                    );
                    bad_undo_keys.push((k, h));
                }
            }
            for (k, h) in bad_undo_keys {
                self.block_undo.remove(&k)?;
                report.repaired_undo_heights.push(h);
                report.lowest_bad_undo_height =
                    Some(report.lowest_bad_undo_height.map_or(h, |prev| prev.min(h)));
            }
            report.repaired_undo_heights.sort_unstable();
        }

        Ok(report)
    }

    /// Scan `blocks` and `block_undo` LMDB trees for 24-byte flat locators and unlink any older
    /// (`file_no < active_file_no`) `blkNNNNN.dat` / `revNNNNN.dat` segments with zero references.
    /// Never unlinks the active segment.
    pub(crate) fn reclaim_unreferenced_flat_segments(
        &self,
    ) -> Result<crate::storage::flat_block_files::FlatReclaimStats> {
        let Some(ref flat) = self.flat_files else {
            return Ok(crate::storage::flat_block_files::FlatReclaimStats::default());
        };
        let stats = flat.reclaim_with_locator_scan(|| {
            let mut referenced_blk = std::collections::HashSet::new();
            for item in self.blocks.iter() {
                let (_, val) = item?;
                if let Some(loc) = crate::storage::flat_block_files::FlatLocator::decode(
                    &val,
                    crate::storage::flat_block_files::FLAT_BLK_MAGIC,
                ) {
                    referenced_blk.insert(loc.file_no);
                }
            }
            let mut referenced_rev = std::collections::HashSet::new();
            for item in self.block_undo.iter() {
                let (_, val) = item?;
                if let Some(loc) = crate::storage::flat_block_files::FlatLocator::decode(
                    &val,
                    crate::storage::flat_block_files::FLAT_REV_MAGIC,
                ) {
                    referenced_rev.insert(loc.file_no);
                }
            }
            Ok((referenced_blk, referenced_rev))
        })?;
        if stats.blk_files_removed > 0 || stats.rev_files_removed > 0 {
            tracing::info!(
                "[FLAT_RECLAIM] unlinked blk_files={} rev_files={} freed_bytes={}",
                stats.blk_files_removed,
                stats.rev_files_removed,
                stats.bytes_freed
            );
        }
        Ok(stats)
    }

    #[cfg(test)]
    pub(crate) fn flat_files_for_test(
        &self,
    ) -> Option<&Arc<crate::storage::flat_block_files::FlatBlockFiles>> {
        self.flat_files.as_ref()
    }

    /// Test helper (Item 7 power-loss harness): attach flat block files with a custom
    /// segment size cap to exercise frequent rollovers in integration tests.
    #[doc(hidden)]
    pub fn with_flat_block_dir_capped(
        self,
        dir: impl AsRef<std::path::Path>,
        max_file_bytes: u64,
    ) -> Result<Self> {
        let flat = crate::storage::flat_block_files::FlatBlockFiles::open_with_max_file_bytes(
            dir,
            max_file_bytes,
        )?;
        self.attach_opened_flat_files(flat)
    }

    /// Test helper (Item 7 power-loss harness): simulate OS crash / power loss on flat
    /// `blkNNNNN.dat` and `revNNNNN.dat` files by truncating every segment to its last
    /// `fdatasync`ed length (reusing Item 1's hook).
    #[doc(hidden)]
    pub fn simulate_flat_files_power_loss(&self) -> Result<usize> {
        if let Some(ref flat) = self.flat_files {
            flat.simulate_os_crash_truncate_unsynced()
        } else {
            Ok(0)
        }
    }

    /// Test helper (Item 7 power-loss harness): toggle flat-file `fdatasync` omission
    /// for negative/fault-injection crash tests.
    #[doc(hidden)]
    pub fn set_flat_skip_sync_for_power_loss_test(&self, skip: bool) {
        if let Some(ref flat) = self.flat_files {
            flat.set_skip_sync_for_test(skip);
        }
    }

    /// Test helper (Item 7 power-loss harness): append raw body bytes to the active
    /// `blkNNNNN.dat` segment *without* syncing or committing an LMDB locator.
    #[doc(hidden)]
    pub fn append_unsynced_flat_block_for_power_loss_test(&self, payload: &[u8]) -> Result<()> {
        if let Some(ref flat) = self.flat_files {
            let _ = flat.append_block_blob(payload)?;
        }
        Ok(())
    }

    /// Test helper (Item 7 power-loss harness): returns `(bodies_removed, undos_removed, min_bad_undo_height)`
    /// from the open-time flat-file locator verification pass.
    #[doc(hidden)]
    pub fn last_flat_repair_summary(&self) -> (usize, usize, Option<u64>) {
        let r = self.last_flat_repair();
        (
            r.repaired_body_heights.len(),
            r.repaired_undo_heights.len(),
            r.lowest_bad_undo_height,
        )
    }

    /// Store a block
    pub fn store_block(&self, block: &Block) -> Result<()> {
        let block_hash = self.block_hash(block);
        let block_data = bincode::serialize(block)?;

        // Compress block data if compression is enabled
        #[cfg(feature = "block-compression")]
        let data_to_store = if self.block_compression_enabled {
            zstd::encode_all(&block_data[..], self.block_compression_level as i32)
                .map_err(|e| anyhow::anyhow!("Block compression failed: {}", e))?
        } else {
            block_data
        };

        #[cfg(not(feature = "block-compression"))]
        let data_to_store = block_data;
        let data_to_store =
            self.maybe_offload_block_blob_and_sync(None, &block_hash, data_to_store)?;

        let header_data = bincode::serialize(&block.header)?;
        let metadata = BlockMetadata {
            n_tx: block.transactions.len() as u32,
        };
        let metadata_data = bincode::serialize(&metadata)?;
        let bit = [u8::from(self.witnessed_after(
            &block_hash,
            self.get_height_by_hash(&block_hash)?,
            PendingWitnessRows {
                body_at_hash: true,
                ..Default::default()
            },
        )?)];
        crate::storage::database::commit_keyed(&[
            (
                self.blocks.as_ref(),
                block_hash.as_slice(),
                Some(data_to_store.as_slice()),
            ),
            (
                self.headers.as_ref(),
                block_hash.as_slice(),
                Some(header_data.as_slice()),
            ),
            (
                self.block_metadata.as_ref(),
                block_hash.as_slice(),
                Some(metadata_data.as_slice()),
            ),
            (
                self.block_witnessed.as_ref(),
                block_hash.as_slice(),
                Some(bit.as_slice()),
            ),
        ])?;

        // Store header for median time-past calculation
        // We'll need height passed separately, so this will be called after store_height
        // For now, just store the header - height will be set via store_recent_header

        Ok(())
    }

    /// W5/N1: store original P2P `block` payload (includes witnesses) under height row key.
    ///
    /// Does **not** write a separate witness tree row — inject loads witnesses from the blob.
    /// Header/metadata indexes stay bincode for cheap lookups.
    pub fn store_block_wire_bytes(
        &self,
        block: &Block,
        height: u64,
        wire_payload: &[u8],
    ) -> Result<()> {
        let block_hash = self.block_hash(block);
        let row_key = block_height_row_key(height, &block_hash);
        let data_to_store = self.maybe_offload_block_blob_and_sync(
            Some(row_key.as_slice()),
            &block_hash,
            encode_wire_body_blob(wire_payload),
        )?;
        let header_data = bincode::serialize(&block.header)?;
        let metadata = BlockMetadata {
            n_tx: block.transactions.len() as u32,
        };
        let metadata_data = bincode::serialize(&metadata)?;
        let bit = [u8::from(self.witnessed_after_wire(
            &block_hash,
            height,
            wire_payload,
        )?)];
        let height_bytes = height.to_be_bytes();
        let mut ops = vec![
            (
                self.blocks.as_ref(),
                row_key.as_slice(),
                Some(data_to_store.as_slice()),
            ),
            (
                self.headers.as_ref(),
                row_key.as_slice(),
                Some(header_data.as_slice()),
            ),
            (
                self.block_metadata.as_ref(),
                row_key.as_slice(),
                Some(metadata_data.as_slice()),
            ),
            (
                self.hash_to_height.as_ref(),
                block_hash.as_slice(),
                Some(height_bytes.as_slice()),
            ),
            (
                self.height_index.as_ref(),
                height_bytes.as_slice(),
                Some(block_hash.as_slice()),
            ),
            (
                self.recent_headers.as_ref(),
                height_bytes.as_slice(),
                Some(header_data.as_slice()),
            ),
            (
                self.block_witnessed.as_ref(),
                block_hash.as_slice(),
                Some(bit.as_slice()),
            ),
        ];
        let remove_bytes = height.saturating_sub(12).to_be_bytes();
        if height > 11 {
            ops.push((self.recent_headers.as_ref(), remove_bytes.as_slice(), None));
        }
        crate::storage::database::commit_keyed(&ops)?;
        Ok(())
    }

    /// Store a block with witness data and height
    pub fn store_block_with_witness(
        &self,
        block: &Block,
        witnesses: &[Vec<Witness>], // CRITICAL FIX: Changed from &[Witness] to &[Vec<Witness>]
        height: u64,
    ) -> Result<()> {
        let block_hash = self.block_hash(block);
        let row_key = block_height_row_key(height, &block_hash);

        let block_data = bincode::serialize(block)?;

        #[cfg(feature = "block-compression")]
        let data_to_store = if self.block_compression_enabled {
            zstd::encode_all(&block_data[..], self.block_compression_level as i32)
                .map_err(|e| anyhow::anyhow!("Block compression failed: {}", e))?
        } else {
            block_data
        };

        #[cfg(not(feature = "block-compression"))]
        let data_to_store = block_data;

        let header_data = bincode::serialize(&block.header)?;
        let metadata = BlockMetadata {
            n_tx: block.transactions.len() as u32,
        };
        let metadata_data = bincode::serialize(&metadata)?;
        let witness_blob = if !witnesses.is_empty() {
            let witness_data = bincode::serialize(witnesses)?;

            #[cfg(feature = "witness-compression")]
            let blob = if self.witness_compression_enabled {
                zstd::encode_all(&witness_data[..], self.witness_compression_level as i32)
                    .map_err(|e| anyhow::anyhow!("Witness compression failed: {}", e))?
            } else {
                witness_data
            };

            #[cfg(not(feature = "witness-compression"))]
            let blob = witness_data;

            Some(blob)
        } else {
            None
        };

        let bit = self.witnessed_after_bincode(&block_hash, height, witnesses)?;

        // S0: one LMDB txn (blocks+headers+meta+witness+recent) instead of 5
        // Tree::insert commits. Select-loop GAP_PERSIST was ~200ms/block on cold home LVM.
        #[cfg(feature = "heed3")]
        {
            let _ = "IBD_S0_PERSIST_ONE_TXN";
            if self.try_ibd_flush_heed3_unified(
                &[0],
                &[height],
                &[block_hash],
                std::slice::from_ref(&data_to_store),
                &[Arc::new(header_data.clone())],
                std::slice::from_ref(&witness_blob),
                std::slice::from_ref(&metadata_data),
                &[bit],
                &[(height, header_data.clone())],
            )? {
                return Ok(());
            }
        }

        let stored_block_data = self.maybe_offload_block_blob_and_sync(
            Some(row_key.as_slice()),
            &block_hash,
            data_to_store,
        )?;
        self.blocks.insert(row_key.as_slice(), &stored_block_data)?;
        self.headers.insert(row_key.as_slice(), &header_data)?;
        self.block_metadata
            .insert(row_key.as_slice(), &metadata_data)?;
        if let Some(ref witness_blob) = witness_blob {
            self.witnesses.insert(row_key.as_slice(), witness_blob)?;
        }
        self.store_recent_header(height, &block.header)?;
        self.block_witnessed.insert(&block_hash, &[u8::from(bit)])?;

        Ok(())
    }

    /// R-348: store many IBD bodies in **one** LMDB write txn (blocks + headers + meta +
    /// witness + recent). Same encoding as [`Self::store_block_with_witness`]; falls back to
    /// per-block stores when the backend is not heed3. R-347 measured the per-block inline
    /// persist at 4–8 ms/block from 300k with the writer lock over 100 % busy
    /// (`persist_share` 1.07 / 1.26); batching cuts commits ~N×.
    pub fn store_blocks_with_witness_batch(
        &self,
        items: &[(&Block, &[Vec<Witness>], u64)],
    ) -> Result<()> {
        if items.is_empty() {
            return Ok(());
        }
        #[cfg(feature = "heed3")]
        {
            let n = items.len();
            let mut flush_order = Vec::with_capacity(n);
            let mut heights = Vec::with_capacity(n);
            let mut hashes = Vec::with_capacity(n);
            let mut bodies = Vec::with_capacity(n);
            let mut headers = Vec::with_capacity(n);
            let mut witness_blobs = Vec::with_capacity(n);
            let mut metas = Vec::with_capacity(n);
            let mut bits = Vec::with_capacity(n);
            let mut recent = Vec::with_capacity(n);
            for (i, (block, witnesses, height)) in items.iter().enumerate() {
                let block_hash = self.block_hash(block);
                let block_data = bincode::serialize(block)?;
                #[cfg(feature = "block-compression")]
                let block_data = if self.block_compression_enabled {
                    zstd::encode_all(&block_data[..], self.block_compression_level as i32)
                        .map_err(|e| anyhow::anyhow!("Block compression failed: {}", e))?
                } else {
                    block_data
                };
                let header_data = bincode::serialize(&block.header)?;
                let metadata_data = bincode::serialize(&BlockMetadata {
                    n_tx: block.transactions.len() as u32,
                })?;
                let witness_blob = if !witnesses.is_empty() {
                    let witness_data = bincode::serialize(witnesses)?;
                    #[cfg(feature = "witness-compression")]
                    let witness_data = if self.witness_compression_enabled {
                        zstd::encode_all(&witness_data[..], self.witness_compression_level as i32)
                            .map_err(|e| anyhow::anyhow!("Witness compression failed: {}", e))?
                    } else {
                        witness_data
                    };
                    Some(witness_data)
                } else {
                    None
                };
                flush_order.push(i);
                heights.push(*height);
                hashes.push(block_hash);
                bodies.push(block_data);
                headers.push(Arc::new(header_data.clone()));
                witness_blobs.push(witness_blob);
                metas.push(metadata_data);
                bits.push(self.witnessed_after_bincode(&block_hash, *height, witnesses)?);
                recent.push((*height, header_data));
            }
            if self.try_ibd_flush_heed3_unified(
                &flush_order,
                &heights,
                &hashes,
                &bodies,
                &headers,
                &witness_blobs,
                &metas,
                &bits,
                &recent,
            )? {
                return Ok(());
            }
        }
        for (block, witnesses, height) in items {
            self.store_block_with_witness(block, witnesses, *height)?;
        }
        Ok(())
    }

    /// Store a wire-backed [`blvm_primitives::FlatBlock`] directly into blockstore / flat files
    /// without constructing an owned `Block` or running bincode serialization on the body.
    pub fn store_flat_block(&self, flat: &blvm_primitives::FlatBlock, height: u64) -> Result<()> {
        let block_hash = self.get_header_hash(flat.header());
        let row_key = block_height_row_key(height, &block_hash);
        let data_to_store = self.maybe_offload_block_blob_and_sync(
            Some(row_key.as_slice()),
            &block_hash,
            encode_wire_body_blob(flat.raw_bytes()),
        )?;
        let header_data = bincode::serialize(flat.header())?;
        let metadata = BlockMetadata {
            n_tx: flat.tx_count() as u32,
        };
        let metadata_data = bincode::serialize(&metadata)?;
        let bit = [u8::from(flat.total_witness_items() > 0)];
        let height_bytes = height.to_be_bytes();
        let mut ops = vec![
            (
                self.blocks.as_ref(),
                row_key.as_slice(),
                Some(data_to_store.as_slice()),
            ),
            (
                self.headers.as_ref(),
                row_key.as_slice(),
                Some(header_data.as_slice()),
            ),
            (
                self.block_metadata.as_ref(),
                row_key.as_slice(),
                Some(metadata_data.as_slice()),
            ),
            (
                self.hash_to_height.as_ref(),
                block_hash.as_slice(),
                Some(height_bytes.as_slice()),
            ),
            (
                self.height_index.as_ref(),
                height_bytes.as_slice(),
                Some(block_hash.as_slice()),
            ),
            (
                self.recent_headers.as_ref(),
                height_bytes.as_slice(),
                Some(header_data.as_slice()),
            ),
            (
                self.block_witnessed.as_ref(),
                block_hash.as_slice(),
                Some(bit.as_slice()),
            ),
        ];
        let remove_bytes = height.saturating_sub(12).to_be_bytes();
        if height > 11 {
            ops.push((self.recent_headers.as_ref(), remove_bytes.as_slice(), None));
        }
        crate::storage::database::commit_keyed(&ops)?;
        Ok(())
    }

    /// Batched wire-bytes store for [`blvm_primitives::FlatBlock`] (`P7` Phase B).
    ///
    /// Writes `BLVW` raw wire blobs plus header/height/metadata/recent indexes in a single heed3
    /// write transaction with zero owned `Block` construction or body bincode serialization.
    pub fn store_flat_blocks_batch(
        &self,
        items: &[(&blvm_primitives::FlatBlock, u64)],
    ) -> Result<()> {
        if items.is_empty() {
            return Ok(());
        }
        #[cfg(feature = "heed3")]
        {
            let n = items.len();
            let mut flush_order = Vec::with_capacity(n);
            let mut heights = Vec::with_capacity(n);
            let mut hashes = Vec::with_capacity(n);
            let mut bodies = Vec::with_capacity(n);
            let mut headers = Vec::with_capacity(n);
            let mut witness_blobs: Vec<Option<Vec<u8>>> = Vec::with_capacity(n);
            let mut metas = Vec::with_capacity(n);
            let mut bits = Vec::with_capacity(n);
            let mut recent = Vec::with_capacity(n);
            for (i, (flat, height)) in items.iter().enumerate() {
                let block_hash = self.get_header_hash(flat.header());
                let block_data = encode_wire_body_blob(flat.raw_bytes());
                let header_data = bincode::serialize(flat.header())?;
                let metadata_data = bincode::serialize(&BlockMetadata {
                    n_tx: flat.tx_count() as u32,
                })?;
                flush_order.push(i);
                heights.push(*height);
                hashes.push(block_hash);
                bodies.push(block_data);
                headers.push(Arc::new(header_data.clone()));
                witness_blobs.push(None);
                metas.push(metadata_data);
                bits.push(flat.total_witness_items() > 0);
                recent.push((*height, header_data));
            }
            if self.try_ibd_flush_heed3_unified(
                &flush_order,
                &heights,
                &hashes,
                &bodies,
                &headers,
                &witness_blobs,
                &metas,
                &bits,
                &recent,
            )? {
                return Ok(());
            }
        }
        for (flat, height) in items {
            self.store_flat_block(flat, *height)?;
        }
        Ok(())
    }

    /// Parse a stored block row directly into `Arc<FlatBlock>` without owned `Block` construction
    /// when the row holds a `BLVW` wire payload. Legacy bincode rows fall back to re-encoding once.
    pub(crate) fn flat_from_stored_rows(
        body: &[u8],
        witness_row: Option<&[u8]>,
    ) -> Result<Arc<blvm_primitives::FlatBlock>> {
        if let Some(payload) = decode_wire_body_blob(body) {
            let flat = blvm_primitives::FlatBlock::parse(Arc::from(payload))
                .map_err(|e| anyhow::anyhow!("wire body FlatBlock::parse: {e}"))?;
            return Ok(Arc::new(flat));
        }
        let block = Self::decode_block_blob(body)?;
        let witnesses = match witness_row {
            Some(row) => Self::decode_witness_blob(row)?,
            None => Vec::new(),
        };
        let has_wit = witnesses
            .iter()
            .any(|txw| txw.iter().any(|stack| !stack.is_empty()));
        let wire = blvm_protocol::serialization::block::serialize_block_with_witnesses(
            &block, &witnesses, has_wit,
        );
        let flat = blvm_primitives::FlatBlock::parse(Arc::from(wire))
            .map_err(|e| anyhow::anyhow!("legacy block FlatBlock::parse: {e}"))?;
        Ok(Arc::new(flat))
    }

    /// Load a stored block at `(height, block_hash)` directly as `Arc<FlatBlock>`.
    pub fn get_flat_block_at_height(
        &self,
        height: u64,
        block_hash: &Hash,
    ) -> Result<Option<Arc<blvm_primitives::FlatBlock>>> {
        let row_key = block_height_row_key(height, block_hash);
        let raw_body = match self.blocks.get(&row_key)? {
            Some(b) => Some(b),
            None => self.blocks.get(block_hash.as_slice())?,
        };
        let Some(raw_body) = raw_body else {
            return Ok(None);
        };
        let body = self.resolve_block_blob(raw_body)?;
        if decode_wire_body_blob(&body).is_some() {
            return Ok(Some(Self::flat_from_stored_rows(&body, None)?));
        }
        let wit_row = match self.witnesses.get(&row_key)? {
            Some(w) => Some(w),
            None => self.witnesses.get(block_hash.as_slice())?,
        };
        Ok(Some(Self::flat_from_stored_rows(
            &body,
            wit_row.as_deref(),
        )?))
    }

    /// Batched wire-bytes store for `BLVM_IBD_WIRE_BYTES_STORE=1` (`ibd-persist-lane`).
    ///
    /// Writes `BLVW` raw wire blobs (which embed witnesses) plus header/height/metadata/recent
    /// indexes in a single heed3 write transaction — skipping `bincode::serialize` for both the
    /// block body and witness tree.
    pub fn store_blocks_wire_bytes_batch(&self, items: &[(&Block, u64, &[u8])]) -> Result<()> {
        if items.is_empty() {
            return Ok(());
        }
        #[cfg(feature = "heed3")]
        {
            let n = items.len();
            let mut flush_order = Vec::with_capacity(n);
            let mut heights = Vec::with_capacity(n);
            let mut hashes = Vec::with_capacity(n);
            let mut bodies = Vec::with_capacity(n);
            let mut headers = Vec::with_capacity(n);
            let mut witness_blobs: Vec<Option<Vec<u8>>> = Vec::with_capacity(n);
            let mut metas = Vec::with_capacity(n);
            let mut bits = Vec::with_capacity(n);
            let mut recent = Vec::with_capacity(n);
            for (i, (block, height, wire_payload)) in items.iter().enumerate() {
                let block_hash = self.block_hash(block);
                let block_data = encode_wire_body_blob(wire_payload);
                let header_data = bincode::serialize(&block.header)?;
                let metadata_data = bincode::serialize(&BlockMetadata {
                    n_tx: block.transactions.len() as u32,
                })?;
                flush_order.push(i);
                heights.push(*height);
                hashes.push(block_hash);
                bodies.push(block_data);
                headers.push(Arc::new(header_data.clone()));
                witness_blobs.push(None);
                metas.push(metadata_data);
                bits.push(self.witnessed_after_wire(&block_hash, *height, wire_payload)?);
                recent.push((*height, header_data));
            }
            if self.try_ibd_flush_heed3_unified(
                &flush_order,
                &heights,
                &hashes,
                &bodies,
                &headers,
                &witness_blobs,
                &metas,
                &bits,
                &recent,
            )? {
                return Ok(());
            }
        }
        for (block, height, wire_payload) in items {
            self.store_block_wire_bytes(block, *height, wire_payload)?;
        }
        Ok(())
    }

    /// True when a witness blob exists at the height row key or legacy hash-only key.
    pub fn has_witness_blob(&self, block_hash: &Hash) -> Result<bool> {
        if let Some(h) = self.get_height_by_hash(block_hash)? {
            let k = block_height_row_key(h, block_hash);
            if self.witnesses.contains_key(&k)? {
                return Ok(true);
            }
        }
        self.witnesses.contains_key(block_hash.as_slice())
    }

    /// Store witness at the IBD row key (`height || hash`). Prefer this when height is known.
    pub fn store_witness_at_height(
        &self,
        block_hash: &Hash,
        height: u64,
        witness: &[Vec<Witness>],
    ) -> Result<()> {
        let row_key = block_height_row_key(height, block_hash);
        let witness_data = bincode::serialize(witness)?;

        #[cfg(feature = "witness-compression")]
        let data_to_store = if self.witness_compression_enabled {
            zstd::encode_all(&witness_data[..], self.witness_compression_level as i32)
                .map_err(|e| anyhow::anyhow!("Witness compression failed: {}", e))?
        } else {
            witness_data
        };

        #[cfg(not(feature = "witness-compression"))]
        let data_to_store = witness_data;

        self.commit_witness_row(
            &row_key,
            &data_to_store,
            block_hash,
            witness_rows_nonempty(witness),
        )
    }

    /// Store witness data for a block
    pub fn store_witness(&self, block_hash: &Hash, witness: &[Vec<Witness>]) -> Result<()> {
        // CRITICAL FIX: Changed from &[Witness] to &[Vec<Witness>]
        // witnesses is now Vec<Vec<Witness>> where each Vec<Witness> is for one transaction
        // and each Witness is for one input
        let witness_data = bincode::serialize(witness)?;

        // Compress witness data if compression is enabled
        #[cfg(feature = "witness-compression")]
        let data_to_store = if self.witness_compression_enabled {
            zstd::encode_all(&witness_data[..], self.witness_compression_level as i32)
                .map_err(|e| anyhow::anyhow!("Witness compression failed: {}", e))?
        } else {
            witness_data
        };

        #[cfg(not(feature = "witness-compression"))]
        let data_to_store = witness_data;

        let bit = self.witnessed_after(
            block_hash,
            self.get_height_by_hash(block_hash)?,
            PendingWitnessRows {
                witness_at_hash: Some(witness_rows_nonempty(witness)),
                ..Default::default()
            },
        )?;
        self.commit_witness_row(block_hash, &data_to_store, block_hash, bit)
    }

    /// Get witness data for a block
    // CRITICAL FIX: Changed return type from Option<Vec<Witness>> to Option<Vec<Vec<Witness>>>
    ///
    /// W5: when no witness tree row exists but the body is a wire blob, return witnesses
    /// parsed from that payload (single wire deser).
    pub fn get_witness(&self, block_hash: &Hash) -> Result<Option<Vec<Vec<Witness>>>> {
        #[cfg(test)]
        {
            self.witness_loads
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        if let Some(h) = self.get_height_by_hash(block_hash)? {
            let k = block_height_row_key(h, block_hash);
            if let Some(data) = self.witnesses.get(&k)? {
                return Ok(Some(Self::decode_witness_blob(&data)?));
            }
            // W5 wire body embeds witnesses — no separate tree row.
            if let Some(body) = self.blocks.get(&k)? {
                let body = self.resolve_block_blob(body)?;
                if let Some(payload) = decode_wire_body_blob(&body) {
                    let (_, witnesses) =
                        blvm_protocol::serialization::deserialize_block_with_witnesses(payload)
                            .map_err(|e| anyhow::anyhow!("wire witness deserialize: {e}"))?;
                    return Ok(Some(witnesses));
                }
            }
        }
        if let Some(data) = self.witnesses.get(block_hash.as_slice())? {
            Ok(Some(Self::decode_witness_blob(&data)?))
        } else {
            Ok(None)
        }
    }

    #[cfg(test)]
    pub(crate) fn witness_load_count(&self) -> u64 {
        self.witness_loads
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    fn decode_witness_blob(data: &[u8]) -> Result<Vec<Vec<Witness>>> {
        #[cfg(feature = "witness-compression")]
        {
            let bytes = if Self::is_compressed(data) {
                crate::storage::zstd_limit::decode_bounded(data)
                    .map_err(|e| anyhow::anyhow!("Witness decompression failed: {}", e))?
            } else {
                data.to_vec()
            };
            return Ok(bincode::deserialize(&bytes)?);
        }
        #[cfg(not(feature = "witness-compression"))]
        {
            Ok(bincode::deserialize(data)?)
        }
    }

    /// Body plus witness bytes already read. Wire bodies carry their own witnesses.
    pub(crate) fn pair_from_stored_rows(
        body: &[u8],
        witness_row: Option<&[u8]>,
    ) -> Result<(Block, Vec<Vec<Witness>>)> {
        if let Some(payload) = decode_wire_body_blob(body) {
            let (block, witnesses) =
                blvm_protocol::serialization::deserialize_block_with_witnesses(payload)
                    .map_err(|e| anyhow::anyhow!("wire body deserialize: {e}"))?;
            return Ok((block, witnesses));
        }
        let block = Self::decode_block_blob(body)?;
        let witnesses = match witness_row {
            Some(row) => Self::decode_witness_blob(row)?,
            None => Vec::new(),
        };
        Ok((block, witnesses))
    }

    /// One read transaction per tree for `start..end` (end exclusive).
    ///
    /// `None` when the trees are not heed3. Callers then use per-key gets.
    pub(crate) fn read_gap_rows(&self, start: u64, end: u64) -> Result<Option<GapRows>> {
        if start >= end {
            return Ok(Some(GapRows::default()));
        }
        #[cfg(feature = "heed3")]
        {
            let (Some(heights), Some(blocks), Some(witnesses)) = (
                self.height_index.as_heed3_tree(),
                self.blocks.as_heed3_tree(),
                self.witnesses.as_heed3_tree(),
            ) else {
                return Ok(None);
            };
            let start_b = start.to_be_bytes();
            let end_b = end.to_be_bytes();
            // Double-buffered, elevator-sorted async `MADV_WILLNEED` ahead of the
            // 16-block copy window: submits up to 256-block waves capped at 96 MiB
            // (re-armed every 128 blocks) on a dedicated background thread (`blvm-gap-ra`)
            // so Linux `mq-deadline` sweeps rotational storage in ascending passes
            // without starving `start..end` behind far-ahead reads.
            const DEFAULT_GAP_WILLNEED_WINDOW: u64 = 256;
            const DEFAULT_GAP_WILLNEED_MAX_MB: usize = 96;
            let willneed_window: u64 = DEFAULT_GAP_WILLNEED_WINDOW;
            let willneed_max_bytes: usize = DEFAULT_GAP_WILLNEED_MAX_MB * 1024 * 1024;
            if willneed_window > 0 {
                let rearm = (willneed_window / 2).max(16);
                let prev_through = self
                    .gap_willneed_through
                    .load(std::sync::atomic::Ordering::Relaxed);
                if start > prev_through || end.saturating_add(rearm) > prev_through {
                    let wave_start = if start > prev_through {
                        start
                    } else {
                        prev_through.max(start)
                    };
                    let wave_end = end.saturating_add(willneed_window);
                    if wave_start < wave_end {
                        self.gap_willneed_through
                            .store(wave_end, std::sync::atomic::Ordering::Relaxed);
                        self.gap_willneed_worker
                            .schedule(wave_start, wave_end, willneed_max_bytes);
                    }
                }
            }
            let generation = self.header_cache_gen();
            let height_rows = heights.copy_key_range(&start_b, &end_b)?;
            let raw_body_rows = blocks.copy_key_range(&start_b, &end_b)?;
            let mut body_rows = Vec::with_capacity(raw_body_rows.len());
            for (k, v) in raw_body_rows {
                body_rows.push((k, self.resolve_block_blob(v)?));
            }
            // Wire bodies (`BLVW`) embed witnesses directly; skip the `witnesses` B-tree
            // range transaction when every fetched body in the batch is a wire blob.
            let all_wire_bodies = !body_rows.is_empty()
                && body_rows
                    .iter()
                    .all(|(_, v)| decode_wire_body_blob(v).is_some());
            let witness_rows = if all_wire_bodies {
                Vec::new()
            } else {
                witnesses.copy_key_range(&start_b, &end_b)?
            };

            let mut hashes = std::collections::BTreeMap::new();
            for (k, v) in height_rows {
                if k.len() != 8 || v.len() != 32 {
                    continue;
                }
                let mut height_b = [0u8; 8];
                height_b.copy_from_slice(&k);
                let mut hash = [0u8; 32];
                hash.copy_from_slice(&v);
                hashes.insert(u64::from_be_bytes(height_b), hash);
            }
            if !hashes.is_empty() {
                let mut cache = self
                    .height_headers
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                if cache.generation == generation {
                    for (&h, &hash) in &hashes {
                        cache.insert(h, hash, None);
                    }
                }
            }
            let mut bodies = std::collections::BTreeMap::new();
            for (k, v) in body_rows {
                if k.len() != BLOCK_HEIGHT_ROW_KEY_LEN {
                    continue;
                }
                let mut height_b = [0u8; 8];
                height_b.copy_from_slice(&k[..8]);
                let h = u64::from_be_bytes(height_b);
                let Some(expected) = hashes.get(&h) else {
                    continue;
                };
                if &k[8..] == expected.as_slice() {
                    bodies.insert(h, v);
                }
            }
            let mut witness_map = std::collections::BTreeMap::new();
            for (k, v) in witness_rows {
                if k.len() != BLOCK_HEIGHT_ROW_KEY_LEN {
                    continue;
                }
                let mut height_b = [0u8; 8];
                height_b.copy_from_slice(&k[..8]);
                let h = u64::from_be_bytes(height_b);
                let Some(expected) = hashes.get(&h) else {
                    continue;
                };
                if &k[8..] == expected.as_slice() {
                    witness_map.insert(h, v);
                }
            }
            Ok(Some(GapRows {
                hashes,
                bodies,
                witnesses: witness_map,
            }))
        }
        #[cfg(not(feature = "heed3"))]
        {
            let _ = (start, end);
            Ok(None)
        }
    }

    /// Store recent headers for median time-past calculation
    /// Maintains a sliding window of the last 11+ headers by height
    pub fn store_recent_header(&self, height: u64, header: &BlockHeader) -> Result<()> {
        let height_bytes = height.to_be_bytes();
        let header_data = bincode::serialize(header)?;
        let mut batch = self.recent_headers.batch()?;
        batch.put(&height_bytes, &header_data);
        if height > 11 {
            batch.delete(&(height - 12).to_be_bytes());
        }
        batch.commit()?;
        Ok(())
    }

    /// Batch-update recent headers for MTP (one `commit_no_wal` / one txn vs per-height inserts).
    /// Preserves the same put/delete semantics as repeated [`store_recent_header`](Self::store_recent_header).
    pub fn store_recent_headers_ibd_batch(&self, entries: &[(u64, &BlockHeader)]) -> Result<()> {
        if entries.is_empty() {
            return Ok(());
        }
        let mut batch = self.recent_headers.batch()?;
        for &(height, header) in entries {
            let height_bytes = height.to_be_bytes();
            let header_data = bincode::serialize(header)?;
            batch.put(&height_bytes, &header_data);
            if height > 11 {
                let remove_bytes = (height - 12).to_be_bytes();
                batch.delete(&remove_bytes);
            }
        }
        batch.commit_no_wal()?;
        Ok(())
    }

    #[cfg(any(feature = "rocksdb", feature = "redb", feature = "heed3"))]
    fn offload_ibd_block_batch_and_sync(
        &self,
        flush_order: &[usize],
        heights: &[u64],
        block_hashes: &[Hash],
        block_data: &[Vec<u8>],
    ) -> Result<Option<Vec<Vec<u8>>>> {
        let Some(ref flat) = self.flat_files else {
            return Ok(None);
        };
        let mut by_idx = vec![Vec::new(); block_data.len()];
        let mut to_append_idx: Vec<usize> = Vec::with_capacity(flush_order.len());
        let mut to_append_refs: Vec<&[u8]> = Vec::with_capacity(flush_order.len());
        for &i in flush_order {
            let row_key = block_height_row_key(heights[i], &block_hashes[i]);
            if let Some(existing) =
                self.existing_flat_block_locator(Some(row_key.as_slice()), &block_hashes[i])?
            {
                by_idx[i] = existing;
            } else {
                to_append_idx.push(i);
                to_append_refs.push(block_data[i].as_slice());
            }
        }
        if !to_append_refs.is_empty() {
            let locs = flat.append_block_blobs_batch(&to_append_refs)?;
            // Durability ordering: fdatasync flat-file bytes once for the whole batch
            // before the DB transaction makes their locators visible.
            flat.sync_blocks()?;
            for (i, loc) in to_append_idx.into_iter().zip(locs.into_iter()) {
                by_idx[i] = loc;
            }
        }
        Ok(Some(by_idx))
    }

    /// RocksDB-only: one cross-CF `WriteBatch` for IBD flush. Returns `Ok(true)` if this DB is RocksDB
    /// and the write succeeded; `Ok(false)` to fall back to per-tree batches (other backends).
    #[cfg(feature = "rocksdb")]
    pub(crate) fn try_ibd_flush_rocksdb_unified(
        &self,
        flush_order: &[usize],
        heights: &[u64],
        block_hashes: &[Hash],
        block_data: &[Vec<u8>],
        header_data: &[Arc<Vec<u8>>],
        witness_blobs: &[Option<Vec<u8>>],
        metadata_blobs: &[Vec<u8>],
        witnessed: &[bool],
        recent_entries: &[(u64, Vec<u8>)],
    ) -> Result<bool> {
        use crate::storage::database::rocksdb_impl::RocksDBDatabase;

        let Some(rocks) = self.db.as_ref().as_any().downcast_ref::<RocksDBDatabase>() else {
            return Ok(false);
        };
        let offloaded_bodies =
            self.offload_ibd_block_batch_and_sync(flush_order, heights, block_hashes, block_data)?;
        let bodies_to_store = offloaded_bodies.as_deref().unwrap_or(block_data);
        rocks.write_ibd_blockstore_flush_no_wal(
            flush_order,
            heights,
            block_hashes,
            bodies_to_store,
            header_data,
            witness_blobs,
            metadata_blobs,
            witnessed,
            recent_entries,
        )?;
        Ok(true)
    }

    /// Redb-only: one write transaction for all blockstore tables + recent headers (same semantics as
    /// the per-tree path in `parallel_ibd`). Returns `Ok(true)` when `db` is Redb and the write
    /// succeeded; `Ok(false)` to use the legacy multi-batch path.
    #[cfg(feature = "redb")]
    pub(crate) fn try_ibd_flush_redb_unified(
        &self,
        flush_order: &[usize],
        heights: &[u64],
        block_hashes: &[Hash],
        block_data: &[Vec<u8>],
        header_data: &[Arc<Vec<u8>>],
        witness_blobs: &[Option<Vec<u8>>],
        metadata_blobs: &[Vec<u8>],
        witnessed: &[bool],
        recent_entries: &[(u64, Vec<u8>)],
    ) -> Result<bool> {
        use crate::storage::database::redb_impl::RedbDatabase;

        let Some(redb) = self.db.as_ref().as_any().downcast_ref::<RedbDatabase>() else {
            return Ok(false);
        };
        let offloaded_bodies =
            self.offload_ibd_block_batch_and_sync(flush_order, heights, block_hashes, block_data)?;
        let bodies_to_store = offloaded_bodies.as_deref().unwrap_or(block_data);
        redb.write_ibd_blockstore_flush_no_wal(
            flush_order,
            heights,
            block_hashes,
            bodies_to_store,
            header_data,
            witness_blobs,
            metadata_blobs,
            witnessed,
            recent_entries,
        )?;
        Ok(true)
    }

    /// heed3 / LMDB: one write transaction for all blockstore sub-DBs + recent headers.
    #[cfg(feature = "heed3")]
    pub(crate) fn try_ibd_flush_heed3_unified(
        &self,
        flush_order: &[usize],
        heights: &[u64],
        block_hashes: &[Hash],
        block_data: &[Vec<u8>],
        header_data: &[Arc<Vec<u8>>],
        witness_blobs: &[Option<Vec<u8>>],
        metadata_blobs: &[Vec<u8>],
        witnessed: &[bool],
        recent_entries: &[(u64, Vec<u8>)],
    ) -> Result<bool> {
        use crate::storage::database::Heed3Database;

        let Some(heed) = self.db.as_ref().as_any().downcast_ref::<Heed3Database>() else {
            return Ok(false);
        };
        let offloaded_bodies =
            self.offload_ibd_block_batch_and_sync(flush_order, heights, block_hashes, block_data)?;
        let bodies_to_store = offloaded_bodies.as_deref().unwrap_or(block_data);
        heed.write_ibd_blockstore_flush_no_wal(
            flush_order,
            heights,
            block_hashes,
            bodies_to_store,
            header_data,
            witness_blobs,
            metadata_blobs,
            witnessed,
            recent_entries,
        )?;
        Ok(true)
    }

    /// Get recent headers for median time-past calculation (BIP113)
    /// Returns up to `count` most recent headers, ordered from oldest to newest
    pub fn get_recent_headers(&self, count: usize) -> Result<Vec<BlockHeader>> {
        if count == 0 {
            return Ok(Vec::new());
        }
        let Some(mut height) = self.highest_stored_height()? else {
            return Ok(Vec::new());
        };
        let mut headers = Vec::with_capacity(count.min(height as usize + 1));
        for _ in 0..count {
            let height_bytes = height.to_be_bytes();
            if let Some(data) = self.recent_headers.get(&height_bytes)? {
                let header = bincode::deserialize::<BlockHeader>(&data).map_err(|err| {
                    anyhow::anyhow!("damaged recent header at height {height}: {err}")
                })?;
                headers.push(header);
            }
            if height == 0 {
                break;
            }
            height -= 1;
        }
        headers.reverse();
        Ok(headers)
    }

    /// Get a stored header by block height.
    ///
    /// Resolves via the durable height index → headers tree. Do **not** use the
    /// `recent_headers` sliding window here: that only retains ~12 tip heights, so
    /// gap-resume MTP seeding (e.g. start at 880001 with tip at 957k) would miss
    /// parents and fall back to tip timestamps → H05 "Invalid block header"
    /// (live 2026-07-13: Seeded 4 recent headers before 880001, then fail).
    pub fn get_header_at_height(&self, height: u64) -> Result<Option<BlockHeader>> {
        if let Some(header) = self.cached_header(height) {
            return Ok(Some(header));
        }
        let generation = self.header_cache_gen();
        let Some((hash, header)) = self.load_header_at_height(height)? else {
            return Ok(None);
        };
        self.remember_height(generation, height, hash, Some(header.clone()));
        Ok(Some(header))
    }

    /// Populate the height→header cache when `header` has already been verified to
    /// hash to `expected_hash` and `height_index[height] == expected_hash`.
    ///
    /// Eliminates cold `headers` tree lookups on `get_header_at_height(height - 1)`
    /// during sequential IBD validation without weakening H08: any mismatch against
    /// `height_index` or concurrent write invalidation (`generation`) is ignored.
    pub(crate) fn cache_canonical_header_at_height(
        &self,
        height: u64,
        expected_hash: Hash,
        header: &BlockHeader,
    ) {
        if self.cached_header(height).is_some() {
            return;
        }
        let generation = self.header_cache_gen();
        let hash_matches = match self.cached_hash(height) {
            Some(cached) => cached == expected_hash,
            None => self.hash_at_height_uncached(height).ok().flatten() == Some(expected_hash),
        };
        if hash_matches {
            self.remember_height(generation, height, expected_hash, Some(header.clone()));
        }
    }

    fn cached_header(&self, height: u64) -> Option<BlockHeader> {
        let cache = self
            .height_headers
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        cache
            .map
            .get(&height)
            .and_then(|(_, header)| header.clone())
    }

    fn cached_hash(&self, height: u64) -> Option<Hash> {
        let cache = self
            .height_headers
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        cache.map.get(&height).map(|(hash, _)| *hash)
    }

    fn header_cache_gen(&self) -> u64 {
        self.height_headers
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .generation
    }

    fn remember_height(
        &self,
        generation: u64,
        height: u64,
        hash: Hash,
        header: Option<BlockHeader>,
    ) {
        let mut cache = self
            .height_headers
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if cache.generation != generation {
            return;
        }
        cache.insert(height, hash, header);
    }

    fn invalidate_cached_height(&self, height: u64) {
        self.height_headers
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .invalidate_height(height);
    }

    fn invalidate_cached_hash(&self, hash: &Hash) {
        self.height_headers
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .invalidate_hash(hash);
    }

    /// One LMDB transaction when the trees are heed3. A miss falls through to the
    /// separate height and header reads so a key-layout miss cannot hide a stored header.
    fn load_header_at_height(&self, height: u64) -> Result<Option<(Hash, BlockHeader)>> {
        #[cfg(feature = "heed3")]
        if let (Some(heights), Some(headers)) = (
            self.height_index.as_heed3_tree(),
            self.headers.as_heed3_tree(),
        ) && heights.same_env(headers)
            && let Some((hash, bytes)) = heights.read_header_at_height(headers, height)?
        {
            let header = bincode::deserialize(&bytes)?;
            return Ok(Some((hash, header)));
        }
        let Some(hash) = self.hash_at_height_uncached(height)? else {
            return Ok(None);
        };
        let Some(header) = self.get_header(&hash)? else {
            return Ok(None);
        };
        Ok(Some((hash, header)))
    }

    fn hash_at_height_uncached(&self, height: u64) -> Result<Option<Hash>> {
        let height_bytes = height.to_be_bytes();
        if let Some(data) = self.height_index.get(&height_bytes)? {
            if data.len() != 32 {
                return Err(anyhow::anyhow!(
                    "height index row for {height} is {} bytes",
                    data.len()
                ));
            }
            let mut hash = [0u8; 32];
            hash.copy_from_slice(&data);
            return Ok(Some(hash));
        }
        Ok(None)
    }

    /// Median time of the block at `height` (up to 11 headers ending at that block).
    ///
    /// Missing any header in the window returns `None` so a time-based relative
    /// lock is rejected instead of measured from the wrong block.
    pub fn median_time_at_height(&self, height: u64) -> Result<Option<u64>> {
        let start = height.saturating_sub(10);
        let mut headers = Vec::with_capacity(11);
        for h in start..=height {
            match self.get_header_at_height(h)? {
                Some(header) => headers.push(header),
                None => return Ok(None),
            }
        }
        Ok(Some(blvm_protocol::bip113::get_median_time_past(&headers)))
    }

    /// Lookup used by block connection for time-based relative locks.
    pub fn sequence_prev_mtp_lookup(
        &self,
    ) -> std::sync::Arc<dyn Fn(u64) -> Option<u64> + Send + Sync> {
        let store = self.clone();
        std::sync::Arc::new(move |height| {
            store.median_time_at_height(height).unwrap_or_else(|e| {
                tracing::warn!("Failed to read median time at height {height}: {e:#}");
                None
            })
        })
    }

    /// Compact bits and timestamp of the header at `height`, for required-work checks.
    pub fn difficulty_ancestor_lookup(&self) -> blvm_consensus::block::DifficultyAncestor {
        let store = self.clone();
        std::sync::Arc::new(move |height| {
            store
                .get_header_at_height(height)
                .unwrap_or_else(|e| {
                    tracing::warn!("Failed to read header at height {height}: {e:#}");
                    None
                })
                .map(|header| (header.bits, header.timestamp))
        })
    }

    /// Oldest-to-newest headers ending at `end_height`, at most `count` blocks.
    ///
    /// Stops at the first missing header so the slice stays a contiguous suffix
    /// of the chain. Callers that compute required work index it by height.
    pub fn headers_back_from(&self, end_height: u64, count: usize) -> Result<Vec<BlockHeader>> {
        if count == 0 {
            return Ok(Vec::new());
        }
        let start = end_height.saturating_sub(count as u64 - 1);
        let mut rev = Vec::with_capacity(count.min((end_height - start) as usize + 1));
        for height in (start..=end_height).rev() {
            match self.get_header_at_height(height)? {
                Some(header) => rev.push(header),
                None => break,
            }
        }
        rev.reverse();
        Ok(rev)
    }

    /// Headers for BIP113 MTP immediately before `before_height` (oldest→newest, ≤11).
    ///
    /// Prefer this over [`get_recent_headers`] when validating at a height far below tip.
    pub fn headers_before_height_for_mtp(&self, before_height: u64) -> Result<Vec<BlockHeader>> {
        if before_height == 0 {
            return Ok(Vec::new());
        }
        let lo = before_height.saturating_sub(11);
        let mut headers = Vec::with_capacity(11);
        for h in lo..before_height {
            if let Some(header) = self.get_header_at_height(h)? {
                headers.push(header);
            }
        }
        Ok(headers)
    }

    /// Decode a `blocks` tree value: W5 wire blob, optional zstd, or legacy bincode.
    pub(crate) fn decode_block_blob(data: &[u8]) -> Result<Block> {
        if let Some(payload) = decode_wire_body_blob(data) {
            let (block, _) =
                blvm_protocol::serialization::deserialize_block_with_witnesses(payload)
                    .map_err(|e| anyhow::anyhow!("wire body deserialize: {e}"))?;
            return Ok(block);
        }
        #[cfg(feature = "block-compression")]
        let block_data = if Self::is_compressed(data) {
            crate::storage::zstd_limit::decode_bounded(data)
                .map_err(|e| anyhow::anyhow!("Block decompression failed: {}", e))?
        } else {
            data.to_vec()
        };
        #[cfg(not(feature = "block-compression"))]
        let block_data = data;
        // `block-compression` yields `Vec<u8>`; otherwise `&[u8]`.
        #[cfg(feature = "block-compression")]
        let block: Block = bincode::deserialize(block_data.as_ref())?;
        #[cfg(not(feature = "block-compression"))]
        let block: Block = bincode::deserialize(block_data)?;
        Ok(block)
    }

    /// Fetch raw `blocks` tree bytes for `hash` (height row preferred).
    /// `pub(crate)` for getdata W5 zero-copy framing (Mode T tip serve).
    pub(crate) fn load_block_blob(&self, hash: &Hash) -> Result<Option<Vec<u8>>> {
        if let Some(h) = self.get_height_by_hash(hash)? {
            let k = block_height_row_key(h, hash);
            if let Some(data) = self.blocks.get(&k)? {
                return Ok(Some(self.resolve_block_blob(data)?));
            }
        }
        match self.blocks.get(hash.as_slice())? {
            Some(data) => Ok(Some(self.resolve_block_blob(data)?)),
            None => Ok(None),
        }
    }

    /// W5: one wire deser when body is a wire blob; else bincode body + witness tree.
    pub fn get_block_and_witnesses(
        &self,
        hash: &Hash,
    ) -> Result<Option<(Block, Vec<Vec<Witness>>)>> {
        let Some(data) = self.load_block_blob(hash)? else {
            #[cfg(feature = "rocksdb")]
            {
                if let Some(reader) = &self.bitcoin_core_reader
                    && let Some(block) = reader.read_block(hash)?
                {
                    let w = self.get_witness(hash)?.unwrap_or_default();
                    return Ok(Some((block, w)));
                }
            }
            return Ok(None);
        };
        if let Some(payload) = decode_wire_body_blob(&data) {
            let (block, witnesses) =
                blvm_protocol::serialization::deserialize_block_with_witnesses(payload)
                    .map_err(|e| anyhow::anyhow!("wire body deserialize: {e}"))?;
            return Ok(Some((block, witnesses)));
        }
        let block = Self::decode_block_blob(&data)?;
        let witnesses = self.get_witness(hash)?.unwrap_or_default();
        Ok(Some((block, witnesses)))
    }

    /// Get a block by hash
    ///
    /// First tries to get the block from the database.
    /// If not found and block files are available, falls back to reading from files.
    pub fn get_block(&self, hash: &Hash) -> Result<Option<Block>> {
        if let Some(data) = self.load_block_blob(hash)? {
            return Ok(Some(Self::decode_block_blob(&data)?));
        }
        // Block not in database, try block files if available
        #[cfg(feature = "rocksdb")]
        {
            if let Some(reader) = &self.bitcoin_core_reader {
                return reader.read_block(hash);
            }
        }
        Ok(None)
    }

    /// Output scripts and the parent block hash, from one read of the stored body.
    ///
    /// The scripts are slices of that body.
    pub(crate) fn output_scripts_and_prev_hash(
        &self,
        hash: &Hash,
    ) -> Result<Option<OutputScriptSpans>> {
        if let Some(data) = self.load_block_blob(hash)? {
            return Ok(Some(output_spans(data)?));
        }
        #[cfg(feature = "rocksdb")]
        {
            if let Some(reader) = &self.bitcoin_core_reader
                && let Some(bytes) = reader.read_block_payload(hash)?
            {
                return Ok(Some(wire_output_spans(bytes)?));
            }
        }
        Ok(None)
    }

    /// Check if data is compressed (zstd magic bytes: 0x28, 0xB5, 0x2F, 0xFD)
    #[cfg(feature = "block-compression")]
    fn is_compressed(data: &[u8]) -> bool {
        data.len() >= 4 && data[0] == 0x28 && data[1] == 0xB5 && data[2] == 0x2F && data[3] == 0xFD
    }

    /// Store a block header
    pub fn store_header(&self, hash: &Hash, header: &BlockHeader) -> Result<()> {
        let header_data = bincode::serialize(header)?;
        self.headers.insert(hash.as_slice(), &header_data)?;
        self.invalidate_cached_hash(hash);
        Ok(())
    }

    /// Get a block header by hash
    pub fn get_header(&self, hash: &Hash) -> Result<Option<BlockHeader>> {
        if let Some(h) = self.get_height_by_hash(hash)? {
            let k = block_height_row_key(h, hash);
            if let Some(data) = self.headers.get(&k)? {
                let header: BlockHeader = bincode::deserialize(&data)?;
                return Ok(Some(header));
            }
        }
        if let Some(data) = self.headers.get(hash.as_slice())? {
            let header: BlockHeader = bincode::deserialize(&data)?;
            Ok(Some(header))
        } else {
            Ok(None)
        }
    }

    /// Store block height index
    /// Maintains both height→hash and hash→height indices for O(1) lookups
    pub fn store_height(&self, height: u64, hash: &Hash) -> Result<()> {
        let height_bytes = height.to_be_bytes();
        crate::storage::database::commit_keyed(&[
            (
                self.height_index.as_ref(),
                height_bytes.as_slice(),
                Some(hash.as_slice()),
            ),
            (
                self.hash_to_height.as_ref(),
                hash.as_slice(),
                Some(height_bytes.as_slice()),
            ),
        ])?;
        self.invalidate_cached_height(height);
        Ok(())
    }

    /// Record which height a block occupies without replacing the active chain's height entry.
    pub fn store_hash_height(&self, height: u64, hash: &Hash) -> Result<()> {
        let height_bytes = height.to_be_bytes();
        self.hash_to_height.insert(hash.as_slice(), &height_bytes)?;
        Ok(())
    }

    /// Store multiple headers and heights in a single batch operation
    /// This is MUCH faster than individual inserts for IBD - uses atomic batch writes
    pub fn store_headers_batch(&self, entries: &[(Hash, BlockHeader, u64)]) -> Result<()> {
        if entries.is_empty() {
            return Ok(());
        }

        // One LMDB transaction when the three trees share an environment.
        // A failure there leaves every tree as it was.
        let mut header_ops = Vec::new();
        let mut height_ops = Vec::new();
        let mut hash_ops = Vec::new();

        // A height already claimed keeps that hash. The other header is stored
        // and indexed by hash, and it does not become the active hash at that height.
        let mut claimed: HashMap<u64, Hash> = HashMap::new();
        for (hash, header, height) in entries {
            let header_data = bincode::serialize(header)?;
            let height_bytes = height.to_be_bytes();

            header_ops.push((hash.to_vec(), header_data));
            hash_ops.push((hash.to_vec(), height_bytes.to_vec()));
            let active = match claimed.get(height) {
                Some(hash) => Some(*hash),
                None => self.get_hash_by_height(*height)?,
            };
            if active.is_none() || active.as_ref() == Some(hash) {
                height_ops.push((height_bytes.to_vec(), hash.to_vec()));
                claimed.insert(*height, *hash);
            }
        }

        #[cfg(feature = "heed3")]
        if let (Some(headers), Some(heights), Some(hashes)) = (
            self.headers.as_heed3_tree(),
            self.height_index.as_heed3_tree(),
            self.hash_to_height.as_heed3_tree(),
        ) {
            headers.commit_three_puts(&header_ops, heights, &height_ops, hashes, &hash_ops)?;
            for (_, _, height) in entries {
                self.invalidate_cached_height(*height);
            }
            return Ok(());
        }

        let mut headers_batch = self.headers.batch()?;
        let mut heights_batch = self.height_index.batch()?;
        let mut hash_to_height_batch = self.hash_to_height.batch()?;
        for (key, value) in &header_ops {
            headers_batch.put(key, value);
        }
        for (key, value) in &height_ops {
            heights_batch.put(key, value);
        }
        for (key, value) in &hash_ops {
            hash_to_height_batch.put(key, value);
        }
        headers_batch.commit()?;
        heights_batch.commit()?;
        hash_to_height_batch.commit()?;

        for (_, _, height) in entries {
            self.invalidate_cached_height(*height);
        }
        Ok(())
    }

    /// Get block hash by height
    pub fn get_hash_by_height(&self, height: u64) -> Result<Option<Hash>> {
        if let Some(hash) = self.cached_hash(height) {
            return Ok(Some(hash));
        }
        let generation = self.header_cache_gen();
        let hash = self.hash_at_height_uncached(height)?;
        if let Some(hash) = hash {
            self.remember_height(generation, height, hash, None);
            return Ok(Some(hash));
        }
        Ok(None)
    }

    #[cfg(test)]
    pub(crate) fn insert_short_height_row(&self, height: u64) -> Result<()> {
        self.height_index.insert(&height.to_be_bytes(), &[0x01])?;
        Ok(())
    }

    /// Highest block height present in the height index (contiguous from genesis assumed for IBD).
    ///
    /// Used to recover `chain_info` when the `chain_info` table is missing or corrupted but
    /// block data remains. Complexity: O(log N) `get_hash_by_height` probes.
    pub fn highest_stored_height(&self) -> Result<Option<u64>> {
        if self.get_hash_by_height(0)?.is_none() {
            return Ok(None);
        }
        let mut lo = 0u64;
        let mut hi = 1u64;
        while self.get_hash_by_height(hi)?.is_some() {
            lo = hi;
            hi = hi.saturating_mul(2);
            if hi > 2_000_000_000 {
                break;
            }
        }
        if self.get_hash_by_height(hi)?.is_some() {
            return Ok(Some(hi));
        }
        while lo + 1 < hi {
            let mid = lo + (hi - lo) / 2;
            if self.get_hash_by_height(mid)?.is_some() {
                lo = mid;
            } else {
                hi = mid;
            }
        }
        Ok(Some(lo))
    }

    /// First missing height when a later height is stored.
    ///
    /// [`highest_stored_height`] stays the contiguous prefix so IBD resume does not move.
    pub fn stored_height_gap(&self) -> Result<Option<u64>> {
        let contiguous = match self.highest_stored_height()? {
            Some(height) => height,
            None => {
                let mut probe = 1u64;
                let mut step = 1u64;
                while probe < 2_000_000_000 {
                    if self.get_hash_by_height(probe)?.is_some() {
                        return Ok(Some(0));
                    }
                    probe = probe.saturating_add(step);
                    step = step.saturating_mul(2);
                }
                return Ok(None);
            }
        };
        let mut probe = contiguous.saturating_add(1);
        let mut step = 1u64;
        while probe < 2_000_000_000 {
            if self.get_hash_by_height(probe)?.is_some() {
                return Ok(Some(contiguous.saturating_add(1)));
            }
            probe = probe.saturating_add(step);
            step = step.saturating_mul(2);
        }
        Ok(None)
    }

    /// Get block height by hash (reverse lookup)
    /// Optimized: O(1) lookup using hash_to_height index instead of O(n) iteration
    pub fn get_height_by_hash(&self, hash: &Hash) -> Result<Option<u64>> {
        // Use reverse index for O(1) lookup instead of O(n) iteration
        if let Some(data) = self.hash_to_height.get(hash.as_slice())? {
            if data.len() != 8 {
                return Err(anyhow::anyhow!(
                    "hash-to-height row is {} bytes",
                    data.len()
                ));
            }
            let mut height_bytes_array = [0u8; 8];
            height_bytes_array.copy_from_slice(&data);
            return Ok(Some(u64::from_be_bytes(height_bytes_array)));
        }
        Ok(None)
    }

    /// Build a `headers` message payload for an incoming `getheaders` (BIP130-style chain walk).
    ///
    /// Finds the first locator hash that sits on this node's contiguous height index (main chain),
    /// then returns up to `max_headers` headers starting at the **next** height. An empty locator
    /// returns the header at `hash_stop` when that hash is indexed, and nothing when it is missing
    /// or zero. Empty vec for a matched locator means the peer is already at our tip (or we share
    /// no indexed ancestor).
    pub fn build_headers_response(
        &self,
        locator: &[Hash],
        hash_stop: &Hash,
        max_headers: usize,
    ) -> Result<Vec<BlockHeader>> {
        let Some(tip_h) = self.highest_stored_height()? else {
            return Ok(Vec::new());
        };

        // An empty locator is Core's null locator: the reply is the header at
        // hash_stop when that hash is indexed, and empty when it is missing or zero.
        if locator.is_empty() {
            if hash_stop.iter().all(|&b| b == 0) {
                return Ok(Vec::new());
            }
            let Some(height) = self.get_height_by_hash(hash_stop)? else {
                return Ok(Vec::new());
            };
            if self.get_hash_by_height(height)? != Some(*hash_stop) {
                return Ok(Vec::new());
            }
            return Ok(self.get_header(hash_stop)?.into_iter().collect());
        }

        let mut fork_h = None;
        for hash in locator {
            if let Some(h) = self.get_height_by_hash(hash)?
                && self.get_hash_by_height(h)? == Some(*hash)
            {
                fork_h = Some(h);
                break;
            }
        }

        let Some(fork) = fork_h else {
            return Ok(Vec::new());
        };

        // A matched locator starts at the next header.
        let start = fork.saturating_add(1);
        if start > tip_h {
            return Ok(Vec::new());
        }

        let mut out = Vec::new();
        let stop_all_zero = hash_stop.iter().all(|&b| b == 0);
        let cap = max_headers.max(1);
        // The next header has to extend the one before it. A height-index row
        // whose prev is a different block (the live 157911 case) must not be
        // sent: Bitcoin Core treats a non-continuous headers message as
        // misbehavior and disconnects.
        let mut expect = if start == 0 {
            None
        } else {
            self.get_hash_by_height(start - 1)?
        };

        for height in start..=tip_h {
            if out.len() >= cap {
                break;
            }
            let Some(hash) = self.get_hash_by_height(height)? else {
                break;
            };
            let Some(hdr) = self.get_header(&hash)? else {
                break;
            };
            if let Some(prev) = expect
                && hdr.prev_block_hash != prev
            {
                break;
            }
            out.push(hdr);
            expect = Some(hash);
            if !stop_all_zero && hash == *hash_stop {
                break;
            }
        }

        Ok(out)
    }

    /// Get block metadata (TX count, etc.) without loading full block
    pub fn get_block_metadata(&self, hash: &Hash) -> Result<Option<BlockMetadata>> {
        if let Some(h) = self.get_height_by_hash(hash)? {
            let k = block_height_row_key(h, hash);
            if let Some(data) = self.block_metadata.get(&k)? {
                let metadata: BlockMetadata = bincode::deserialize(&data)?;
                return Ok(Some(metadata));
            }
        }
        if let Some(data) = self.block_metadata.get(hash.as_slice())? {
            let metadata: BlockMetadata = bincode::deserialize(&data)?;
            Ok(Some(metadata))
        } else {
            Ok(None)
        }
    }

    fn read_witnessed_bit(&self, hash: &Hash) -> Result<Option<bool>> {
        Ok(self
            .block_witnessed
            .get(hash.as_slice())?
            .and_then(|data| data.first().copied())
            .map(|b| b != 0))
    }

    fn commit_witness_row(&self, key: &[u8], row: &[u8], hash: &Hash, bit: bool) -> Result<()> {
        let bit = [u8::from(bit)];
        crate::storage::database::commit_keyed(&[
            (self.witnesses.as_ref(), key, Some(row)),
            (
                self.block_witnessed.as_ref(),
                hash.as_slice(),
                Some(bit.as_slice()),
            ),
        ])
    }

    /// One commit for an IBD chunk on backends without a unified flush.
    pub(crate) fn record_witnessed_batch(&self, hashes: &[Hash], bits: &[bool]) -> Result<()> {
        let mut batch = self.block_witnessed.batch()?;
        for (hash, bit) in hashes.iter().zip(bits) {
            batch.put(hash.as_slice(), &[u8::from(*bit)]);
        }
        batch.commit_no_wal()
    }

    /// The bit for `hash` once `pending` is written. Follows the order of
    /// [`Self::get_witness`], then a W5 body under the hash key.
    fn witnessed_after(
        &self,
        hash: &Hash,
        height: Option<u64>,
        pending: PendingWitnessRows,
    ) -> Result<bool> {
        if let Some(bit) = pending.witness_at_height {
            return Ok(bit);
        }
        if let Some(h) = height {
            let k = block_height_row_key(h, hash);
            if let Some(data) = self.witnesses.get(&k)? {
                return Ok(witness_rows_nonempty(&Self::decode_witness_blob(&data)?));
            }
            let wire = match pending.body_at_height {
                Some(wire) => wire,
                None => self.stored_wire_witnessed(&k)?,
            };
            if let Some(bit) = wire {
                return Ok(bit);
            }
        }
        if let Some(bit) = pending.witness_at_hash {
            return Ok(bit);
        }
        if let Some(data) = self.witnesses.get(hash.as_slice())? {
            return Ok(witness_rows_nonempty(&Self::decode_witness_blob(&data)?));
        }
        if pending.body_at_hash {
            return Ok(false);
        }
        Ok(self
            .stored_wire_witnessed(hash.as_slice())?
            .unwrap_or(false))
    }

    fn stored_wire_witnessed(&self, key: &[u8]) -> Result<Option<bool>> {
        let Some(body) = self.blocks.get(key)? else {
            return Ok(None);
        };
        let body = self.resolve_block_blob(body)?;
        Ok(decode_wire_body_blob(&body).map(Self::wire_payload_has_witness))
    }

    fn witnessed_after_wire(&self, hash: &Hash, height: u64, payload: &[u8]) -> Result<bool> {
        self.witnessed_after(
            hash,
            Some(height),
            PendingWitnessRows {
                body_at_height: Some(Some(Self::wire_payload_has_witness(payload))),
                ..Default::default()
            },
        )
    }

    /// Callers may store the body before `store_height`, so `height` comes
    /// from the caller and not from the hash-to-height row.
    fn witnessed_after_bincode(
        &self,
        hash: &Hash,
        height: u64,
        witnesses: &[Vec<Witness>],
    ) -> Result<bool> {
        self.witnessed_after(
            hash,
            Some(height),
            PendingWitnessRows {
                witness_at_height: (!witnesses.is_empty())
                    .then(|| witness_rows_nonempty(witnesses)),
                body_at_height: Some(None),
                ..Default::default()
            },
        )
    }

    /// A W5 payload that is not a parseable block has no serveable witness.
    /// Store of that blob must still succeed (`wire_body_is_indexed_by_hash`).
    fn wire_payload_has_witness(payload: &[u8]) -> bool {
        blvm_primitives::FlatBlock::parse(Arc::from(payload))
            .map(|flat| flat.total_witness_items() > 0)
            .unwrap_or(false)
    }

    /// True when the stored block has at least one non-empty witness stack.
    /// Reads the persist-time bit; old rows fall back to the witness tree or a W5 parse.
    pub fn has_nonempty_witness(&self, hash: &Hash) -> Result<bool> {
        let mut missing = Vec::new();
        let witnessed = self.nonempty_witness_deferred(hash, &mut missing)?;
        self.write_back_witnessed(&missing);
        Ok(witnessed)
    }

    /// [`Self::has_nonempty_witness`] that queues a computed bit in `missing`,
    /// so a walk over many blocks writes them back in one commit.
    pub(crate) fn nonempty_witness_deferred(
        &self,
        hash: &Hash,
        missing: &mut Vec<(Hash, bool)>,
    ) -> Result<bool> {
        if let Some(bit) = self.read_witnessed_bit(hash)? {
            return Ok(bit);
        }
        let height = self.get_height_by_hash(hash)?;
        let witnessed = self.witnessed_after(hash, height, PendingWitnessRows::default())?;
        missing.push((*hash, witnessed));
        Ok(witnessed)
    }

    /// Best effort. A failed write only repeats the fallback on the next read.
    pub(crate) fn write_back_witnessed(&self, missing: &[(Hash, bool)]) {
        if missing.is_empty() {
            return;
        }
        let Ok(mut batch) = self.block_witnessed.batch() else {
            return;
        };
        for (hash, bit) in missing {
            batch.put(hash.as_slice(), &[u8::from(*bit)]);
        }
        let _ = batch.commit();
    }

    /// Get all blocks in a height range
    pub fn get_blocks_by_height_range(&self, start: u64, end: u64) -> Result<Vec<Block>> {
        let mut blocks = Vec::new();

        for height in start..=end {
            if let Some(hash) = self.get_hash_by_height(height)?
                && let Some(block) = self.get_block(&hash)?
            {
                blocks.push(block);
            }
        }

        Ok(blocks)
    }

    /// Check if a block exists (body present in `blocks` tree)
    pub fn has_block(&self, hash: &Hash) -> Result<bool> {
        self.has_block_body(hash)
    }

    /// Get total number of blocks stored
    pub fn block_count(&self) -> Result<usize> {
        self.blocks.len()
    }

    /// Calculate block hash using proper Bitcoin double SHA256
    /// Get the hash of a block
    pub fn get_block_hash(&self, block: &Block) -> Hash {
        self.block_hash(block)
    }

    /// Calculate block hash directly from a [`BlockHeader`] without requiring an owned [`Block`].
    #[inline]
    pub fn get_header_hash(&self, header: &BlockHeader) -> Hash {
        crate::storage::hashing::header_double_sha256(header)
    }

    #[inline]
    fn block_hash(&self, block: &Block) -> Hash {
        crate::storage::hashing::header_double_sha256(&block.header)
    }

    /// Remove the block body. The header and the undo row stay.
    ///
    /// Height-range strips use this. A connected chain can lose its body and
    /// still need the undo for `invalidateblock`.
    pub fn remove_block_body(&self, hash: &Hash) -> Result<()> {
        let row_key = self
            .get_height_by_hash(hash)?
            .map(|h| block_height_row_key(h, hash));
        // Pruning revisits every pruned height on each pass. Drop the bit
        // only when it exists, in the same commit as the rows.
        if self.block_witnessed.contains_key(hash.as_slice())? {
            let tree = self.blocks.as_ref();
            let mut ops: Vec<(&dyn Tree, &[u8], Option<&[u8]>)> =
                vec![(self.block_witnessed.as_ref(), hash.as_slice(), None)];
            if let Some(k) = row_key.as_ref() {
                ops.push((tree, k.as_slice(), None));
            }
            ops.push((tree, hash.as_slice(), None));
            return crate::storage::database::commit_keyed(&ops);
        }
        if let Some(k) = row_key {
            self.blocks.remove(&k)?;
        }
        self.blocks.remove(hash.as_slice())?;
        Ok(())
    }

    /// Remove the block body and its undo. The header stays.
    ///
    /// Prune and the IBD gap gc use this. Below the keep line a reorg cannot
    /// load the body, so the undo row goes with it.
    pub fn remove_block(&self, hash: &Hash) -> Result<()> {
        self.remove_block_body(hash)?;
        self.block_undo.remove(hash.as_slice())?;
        Ok(())
    }

    /// Remove witness data for a block
    pub fn remove_witness(&self, hash: &Hash) -> Result<()> {
        let row_key = self
            .get_height_by_hash(hash)?
            .map(|h| block_height_row_key(h, hash));
        // Pruning revisits every pruned height on each pass. Drop the bit
        // only when it exists, in the same commit as the rows.
        if self.block_witnessed.contains_key(hash.as_slice())? {
            let tree = self.witnesses.as_ref();
            let mut ops: Vec<(&dyn Tree, &[u8], Option<&[u8]>)> =
                vec![(self.block_witnessed.as_ref(), hash.as_slice(), None)];
            if let Some(k) = row_key.as_ref() {
                ops.push((tree, k.as_slice(), None));
            }
            ops.push((tree, hash.as_slice(), None));
            return crate::storage::database::commit_keyed(&ops);
        }
        if let Some(k) = row_key {
            self.witnesses.remove(&k)?;
        }
        self.witnesses.remove(hash.as_slice())?;
        Ok(())
    }

    /// Drop the active hash at `height`. The header body stays. The height is no longer the header tip.
    pub fn clear_height_index(&self, height: u64) -> Result<()> {
        self.height_index.remove(&height.to_be_bytes())?;
        self.invalidate_cached_height(height);
        Ok(())
    }

    /// Drop the reverse height row for `hash`. The header body stays.
    pub fn clear_hash_to_height(&self, hash: &Hash) -> Result<()> {
        self.hash_to_height.remove(hash.as_slice())?;
        Ok(())
    }

    /// Remove the body at `height`. The header and the undo row stay.
    pub fn remove_block_by_height(&self, height: u64) -> Result<()> {
        if let Some(hash) = self.get_hash_by_height(height)? {
            self.remove_block_body(&hash)?;
        }
        Ok(())
    }

    /// Remove bodies in a height range. Headers and undo rows stay.
    pub fn remove_blocks_by_height_range(&self, start: u64, end: u64) -> Result<u64> {
        let mut removed = 0;
        for height in start..=end {
            if self.remove_block_by_height(height).is_ok() {
                removed += 1;
            }
        }
        Ok(removed)
    }

    /// Check if a block body exists (not just header)
    pub fn has_block_body(&self, hash: &Hash) -> Result<bool> {
        if let Some(h) = self.get_height_by_hash(hash)? {
            let k = block_height_row_key(h, hash);
            if self.blocks.contains_key(&k)? {
                return Ok(true);
            }
        }
        self.blocks.contains_key(hash.as_slice())
    }

    /// True when the body read for `hash` came from the hash-keyed row
    /// [`Self::store_block`] writes. A later height-keyed write reuses that
    /// row's flat-file locator, so a shared row counts too.
    #[cfg(feature = "production")]
    pub(crate) fn has_hash_keyed_origin(&self, hash: &Hash) -> Result<bool> {
        let Some(legacy) = self.blocks.get(hash.as_slice())? else {
            return Ok(false);
        };
        let Some(h) = self.get_height_by_hash(hash)? else {
            return Ok(true);
        };
        Ok(match self.blocks.get(&block_height_row_key(h, hash))? {
            Some(row) => row == legacy,
            None => true,
        })
    }

    /// True when the stored block body is a `BLVW` raw wire blob (which embeds witnesses).
    pub fn has_wire_block_body(&self, hash: &Hash) -> Result<bool> {
        Ok(self
            .load_block_blob(hash)?
            .is_some_and(|b| is_wire_body_blob(&b)))
    }

    // ============================================================
    // Tree accessors for batch operations
    // ============================================================

    /// Get reference to blocks tree for batch operations
    pub fn blocks_tree(&self) -> Result<Arc<dyn Tree>> {
        Ok(Arc::clone(&self.blocks))
    }

    /// Get reference to witnesses tree for batch operations
    pub fn witnesses_tree(&self) -> Result<Arc<dyn Tree>> {
        Ok(Arc::clone(&self.witnesses))
    }

    /// Get reference to height index tree for batch operations
    pub fn height_tree(&self) -> Result<Arc<dyn Tree>> {
        Ok(Arc::clone(&self.height_index))
    }

    /// Get reference to hash-to-height tree for batch operations
    pub fn hash_to_height_tree(&self) -> Result<Arc<dyn Tree>> {
        Ok(Arc::clone(&self.hash_to_height))
    }

    /// Get reference to headers tree for batch operations
    pub fn headers_tree(&self) -> Result<Arc<dyn Tree>> {
        Ok(Arc::clone(&self.headers))
    }

    /// Get reference to block metadata tree for batch operations
    pub fn metadata_tree(&self) -> Result<Arc<dyn Tree>> {
        Ok(Arc::clone(&self.block_metadata))
    }

    /// Persist connect undo when this hash has none.
    ///
    /// The validation skip path leaves the body on disk and drops the undo log.
    /// A later reorg then cannot disconnect that block. An existing row is left
    /// as it was: a second connect must not replace a real undo with an empty one.
    #[cfg(feature = "production")]
    pub fn store_undo_log_if_absent(
        &self,
        hash: &Hash,
        undo: &blvm_consensus::reorganization::BlockUndoLog,
    ) -> Result<bool> {
        if self.has_undo_log(hash)? {
            return Ok(false);
        }
        self.store_undo_log(hash, undo)?;
        Ok(true)
    }

    /// True when an undo row exists. Does not read the flat-file body or deserialize it.
    #[cfg(feature = "production")]
    pub fn has_undo_log(&self, hash: &Hash) -> Result<bool> {
        self.block_undo.contains_key(hash.as_slice())
    }

    /// Persist undo rows that are not already stored.
    ///
    /// Heed3 checks and writes in one transaction. A per-key `contains_key`
    /// opened a read transaction for every row and the orchestrator waited on
    /// that whole loop. An existing row is left as it was, matching
    /// [`Self::store_undo_log_if_absent`].
    #[cfg(feature = "production")]
    pub fn store_undo_logs_batch_if_absent(
        &self,
        entries: &[(&Hash, &blvm_consensus::reorganization::BlockUndoLog)],
    ) -> Result<usize> {
        if entries.is_empty() {
            return Ok(0);
        }
        if let Some(ref flat) = self.flat_files {
            // Avoid appending duplicate bytes to revNNNNN.dat for hashes already present.
            let mut missing_hashes = Vec::with_capacity(entries.len());
            let mut missing_serialized = Vec::with_capacity(entries.len());
            for (hash, undo) in entries {
                if !self.has_undo_log(hash)? {
                    missing_hashes.push(*hash);
                    missing_serialized.push(bincode::serialize(undo)?);
                }
            }
            if missing_hashes.is_empty() {
                return Ok(0);
            }
            let refs: Vec<&[u8]> = missing_serialized.iter().map(Vec::as_slice).collect();
            let locators = flat.append_undo_blobs_batch(&refs)?;
            // Durability ordering: fdatasync revNNNNN.dat once for the batch before LMDB commit.
            flat.sync_undos()?;
            #[cfg(feature = "heed3")]
            if let Some(tree) = self.block_undo.as_heed3_tree() {
                return tree.put_if_absent(
                    missing_hashes
                        .iter()
                        .zip(locators.iter())
                        .map(|(h, loc)| (h.as_slice(), loc.as_slice())),
                );
            }
            let mut batch = self.block_undo.batch()?;
            for (hash, loc) in missing_hashes.iter().zip(locators.iter()) {
                batch.put(hash.as_slice(), loc.as_slice());
            }
            batch.commit_no_wal()?;
            return Ok(missing_hashes.len());
        }
        #[cfg(feature = "heed3")]
        if let Some(tree) = self.block_undo.as_heed3_tree() {
            let mut encoded = Vec::with_capacity(entries.len());
            for (hash, undo) in entries {
                encoded.push((hash.as_slice().to_vec(), bincode::serialize(undo)?));
            }
            return tree.put_if_absent(
                encoded
                    .iter()
                    .map(|(key, value)| (key.as_slice(), value.as_slice())),
            );
        }
        let mut missing = Vec::with_capacity(entries.len());
        for entry in entries {
            if !self.has_undo_log(entry.0)? {
                missing.push(*entry);
            }
        }
        if missing.is_empty() {
            return Ok(0);
        }
        let n = missing.len();
        self.store_undo_logs_batch(&missing)?;
        Ok(n)
    }

    /// Persist connect undo for a block hash (required for disconnect on reorg).
    #[cfg(feature = "production")]
    pub fn store_undo_log(
        &self,
        hash: &Hash,
        undo: &blvm_consensus::reorganization::BlockUndoLog,
    ) -> Result<()> {
        let data = self.maybe_offload_undo_blob_and_sync(bincode::serialize(undo)?)?;
        self.block_undo.insert(hash.as_slice(), &data)?;
        Ok(())
    }

    /// Write all undo logs for a chunk in a single batched write transaction.
    ///
    /// Each `Tree::insert` opens its own write transaction and calls `fdatasync` on commit.
    /// Calling `store_undo_log` in a per-block loop produces N fdatasyncs per chunk (N = chunk
    /// size, typically 50). On single-writer backends (LMDB/Heed3) this serialises with every
    /// other IBD writer and dominates block-flush latency: 50 fsyncs × 8 chunks × 2 threads
    /// ≈ 800 fsyncs per flush cycle at ~50–200 ms each = 40–160 s stall.
    ///
    /// Batching all chunk entries into one `commit_no_wal` reduces that to 1 fsync per chunk.
    #[cfg(feature = "production")]
    pub fn store_undo_logs_batch(
        &self,
        entries: &[(&Hash, &blvm_consensus::reorganization::BlockUndoLog)],
    ) -> Result<()> {
        if entries.is_empty() {
            return Ok(());
        }
        if let Some(ref flat) = self.flat_files {
            let mut serialized = Vec::with_capacity(entries.len());
            for (_, undo) in entries {
                serialized.push(bincode::serialize(undo)?);
            }
            let refs: Vec<&[u8]> = serialized.iter().map(Vec::as_slice).collect();
            let locators = flat.append_undo_blobs_batch(&refs)?;
            // Durability ordering: fdatasync revNNNNN.dat once for the batch before LMDB commit.
            flat.sync_undos()?;
            let mut batch = self.block_undo.batch()?;
            for ((hash, _), loc) in entries.iter().zip(locators.iter()) {
                batch.put(hash.as_slice(), loc.as_slice());
            }
            batch.commit_no_wal()?;
            return Ok(());
        }
        let mut batch = self.block_undo.batch()?;
        for (hash, undo) in entries {
            let data = bincode::serialize(undo)?;
            batch.put(hash.as_slice(), &data);
        }
        batch.commit_no_wal()?;
        Ok(())
    }

    /// Store the basic-filter header for `hash`.
    pub fn store_filter_header(&self, hash: &Hash, header: &[u8; 32]) -> Result<()> {
        let mut key = Vec::with_capacity(36);
        key.extend_from_slice(b"cfh:");
        key.extend_from_slice(hash);
        self.block_metadata.insert(&key, header)?;
        Ok(())
    }

    /// Store the basic-filter body for `hash`.
    pub fn store_filter(&self, hash: &Hash, num_elements: u32, filter: &[u8]) -> Result<()> {
        let mut key = Vec::with_capacity(35);
        key.extend_from_slice(b"cf:");
        key.extend_from_slice(hash);
        let mut value = Vec::with_capacity(4 + filter.len());
        value.extend_from_slice(&num_elements.to_be_bytes());
        value.extend_from_slice(filter);
        self.block_metadata.insert(&key, &value)?;
        Ok(())
    }

    /// Load the basic-filter body for `hash`.
    pub fn get_filter(&self, hash: &Hash) -> Result<Option<(u32, Vec<u8>)>> {
        let mut key = Vec::with_capacity(35);
        key.extend_from_slice(b"cf:");
        key.extend_from_slice(hash);
        match self.block_metadata.get(&key)? {
            Some(data) if data.len() >= 4 => {
                let mut n = [0u8; 4];
                n.copy_from_slice(&data[..4]);
                Ok(Some((u32::from_be_bytes(n), data[4..].to_vec())))
            }
            _ => Ok(None),
        }
    }

    /// Load the basic-filter header for `hash`.
    pub fn get_filter_header(&self, hash: &Hash) -> Result<Option<[u8; 32]>> {
        let mut key = Vec::with_capacity(36);
        key.extend_from_slice(b"cfh:");
        key.extend_from_slice(hash);
        match self.block_metadata.get(&key)? {
            Some(data) if data.len() == 32 => {
                let mut out = [0u8; 32];
                out.copy_from_slice(&data);
                Ok(Some(out))
            }
            _ => Ok(None),
        }
    }

    /// Previous output scripts from the stored undo record.
    ///
    /// The scripts are slices of that record.
    #[cfg(feature = "production")]
    pub(crate) fn spent_script_spans(&self, hash: &Hash) -> Result<ScriptSpans> {
        match self.block_undo.get(hash.as_slice())? {
            Some(data) => spent_spans(self.resolve_undo_blob(data)?),
            None => Ok(ScriptSpans::default()),
        }
    }

    /// Load connect undo for a block hash.
    #[cfg(feature = "production")]
    pub fn get_undo_log(
        &self,
        hash: &Hash,
    ) -> Result<Option<blvm_consensus::reorganization::BlockUndoLog>> {
        match self.block_undo.get(hash.as_slice())? {
            Some(data) => {
                let data = self.resolve_undo_blob(data)?;
                Ok(Some(bincode::deserialize(&data)?))
            }
            None => Ok(None),
        }
    }
}

#[cfg(test)]
mod header_height_tests {
    use super::*;
    use crate::storage::database::{Database, create_database, default_backend};
    use std::sync::Arc;
    use tempfile::TempDir;

    #[test]
    fn bincode_output_scripts_match_the_decoded_block() {
        use blvm_protocol::{Transaction, TransactionInput, TransactionOutput};
        let block = Block {
            header: BlockHeader {
                version: 1,
                prev_block_hash: [1; 32],
                merkle_root: [2; 32],
                timestamp: 1_231_006_505,
                bits: 0x1d00_ffff,
                nonce: 4,
            },
            transactions: vec![Transaction {
                version: 1,
                inputs: blvm_protocol::tx_inputs![TransactionInput {
                    prevout: blvm_protocol::OutPoint {
                        hash: [3; 32],
                        index: 1,
                    },
                    sequence: 0xffff_fffe,
                    script_sig: vec![0xaa, 0xbb, 0xcc],
                }],
                outputs: blvm_protocol::tx_outputs![
                    TransactionOutput {
                        value: 50,
                        script_pubkey: vec![0x76, 0xa9],
                    },
                    TransactionOutput {
                        value: 1,
                        script_pubkey: vec![],
                    },
                ],
                lock_time: 9,
            }]
            .into_boxed_slice(),
        };
        let bytes = bincode::serialize(&block).unwrap();
        let scripts = output_scripts_from_bincode_block(&bytes).unwrap();
        let decoded: Block = bincode::deserialize(&bytes).unwrap();
        let owned = output_scripts_of_block(&decoded);
        assert_eq!(scripts, owned.iter().map(Vec::as_slice).collect::<Vec<_>>());
        assert_eq!(scripts, vec![&[0x76, 0xa9][..], &[][..]]);
        let held = output_spans(bytes.clone()).unwrap();
        assert_eq!(held.scripts.slices(), scripts);
        assert_eq!(held.prev_hash, block.header.prev_block_hash);
        assert_eq!(
            prev_hash_from_stored_body(&bytes).unwrap(),
            block.header.prev_block_hash
        );
        let wire = blvm_protocol::serialization::serialize_block(&block);
        let blob = encode_wire_body_blob(&wire);
        let wire_held = output_spans(blob).unwrap();
        assert_eq!(wire_held.scripts.slices(), scripts);
        assert_eq!(wire_held.prev_hash, block.header.prev_block_hash);
    }

    #[test]
    fn undo_spent_scripts_match_the_decoded_log() {
        use blvm_consensus::reorganization::{BlockUndoLog, UndoEntry};
        use blvm_protocol::{OutPoint, UTXO};
        use std::sync::Arc;

        let short = vec![0x51];
        let long = vec![0xab; 40];
        let created = vec![0x52];
        let mut undo = BlockUndoLog::new();
        undo.push(UndoEntry {
            outpoint: OutPoint {
                hash: [1; 32],
                index: 0,
            },
            previous_utxo: Some(Arc::new(UTXO {
                value: 10,
                script_pubkey: short.clone().into(),
                height: 3,
                is_coinbase: false,
            })),
            new_utxo: None,
        });
        undo.push(UndoEntry {
            outpoint: OutPoint {
                hash: [2; 32],
                index: 1,
            },
            previous_utxo: None,
            new_utxo: Some(Arc::new(UTXO {
                value: 11,
                script_pubkey: created.into(),
                height: 4,
                is_coinbase: true,
            })),
        });
        undo.push(UndoEntry {
            outpoint: OutPoint {
                hash: [3; 32],
                index: 2,
            },
            previous_utxo: Some(Arc::new(UTXO {
                value: 12,
                script_pubkey: long.clone().into(),
                height: 5,
                is_coinbase: false,
            })),
            new_utxo: Some(Arc::new(UTXO {
                value: 13,
                script_pubkey: Vec::<u8>::new().into(),
                height: 6,
                is_coinbase: false,
            })),
        });
        undo.push(UndoEntry {
            outpoint: OutPoint {
                hash: [4; 32],
                index: 3,
            },
            previous_utxo: Some(Arc::new(UTXO {
                value: 14,
                script_pubkey: Vec::<u8>::new().into(),
                height: 7,
                is_coinbase: true,
            })),
            new_utxo: None,
        });
        let bytes = bincode::serialize(&undo).unwrap();
        let scripts = spent_scripts_from_undo_bytes(&bytes).unwrap();
        let decoded: BlockUndoLog = bincode::deserialize(&bytes).unwrap();
        let from_decoded: Vec<Vec<u8>> = decoded
            .entries
            .iter()
            .filter_map(|entry| {
                entry
                    .previous_utxo
                    .as_ref()
                    .map(|prev| prev.script_pubkey.as_ref().to_vec())
            })
            .collect();
        assert_eq!(
            scripts,
            from_decoded.iter().map(Vec::as_slice).collect::<Vec<_>>()
        );
        assert_eq!(scripts, vec![short.as_slice(), long.as_slice(), &[][..]]);
        let held = spent_spans(bytes.clone()).unwrap();
        assert_eq!(held.slices(), scripts);
        let empty = ScriptSpans::default();
        let combined = output_and_spent_slices(&empty, &held);
        assert_eq!(combined, scripts);
    }

    #[test]
    fn later_hash_does_not_replace_the_height() {
        let dir = TempDir::new().unwrap();
        let db: Arc<dyn Database> =
            Arc::from(create_database(dir.path(), default_backend(), None).unwrap());
        let store = BlockStore::new(db).unwrap();
        let active = [1u8; 32];
        let other = [2u8; 32];
        store
            .store_headers_batch(&[(active, BlockHeader::default(), 100)])
            .unwrap();
        store
            .store_headers_batch(&[(other, BlockHeader::default(), 100)])
            .unwrap();
        assert_eq!(store.get_hash_by_height(100).unwrap(), Some(active));
        assert_eq!(store.get_height_by_hash(&other).unwrap(), Some(100));
        assert!(store.get_header(&other).unwrap().is_some());
    }

    #[test]
    fn headers_response_stops_before_an_unlinked_height() {
        let dir = TempDir::new().unwrap();
        let db: Arc<dyn Database> =
            Arc::from(create_database(dir.path(), default_backend(), None).unwrap());
        let store = BlockStore::new(db).unwrap();
        let g = [4u8; 32];
        let h1 = [1u8; 32];
        let h2 = [2u8; 32];
        let h3 = [9u8; 32];
        let mut genesis = BlockHeader::default();
        genesis.prev_block_hash = [0u8; 32];
        let mut parent = BlockHeader::default();
        parent.prev_block_hash = g;
        let mut child = BlockHeader::default();
        child.prev_block_hash = h1;
        let mut unlinked = BlockHeader::default();
        unlinked.prev_block_hash = [8u8; 32];
        store
            .store_headers_batch(&[
                (g, genesis, 0),
                (h1, parent, 1),
                (h2, child, 2),
                (h3, unlinked, 3),
            ])
            .unwrap();
        let got = store.build_headers_response(&[h1], &[0u8; 32], 10).unwrap();
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].prev_block_hash, h1);
        let none = store.build_headers_response(&[h2], &[0u8; 32], 10).unwrap();
        assert!(none.is_empty());
    }

    #[test]
    fn empty_locator_returns_only_the_hash_stop_header() {
        let dir = TempDir::new().unwrap();
        let db: Arc<dyn Database> =
            Arc::from(create_database(dir.path(), default_backend(), None).unwrap());
        let store = BlockStore::new(db).unwrap();
        let g = [4u8; 32];
        let h1 = [1u8; 32];
        let h2 = [2u8; 32];
        let mut genesis = BlockHeader::default();
        genesis.prev_block_hash = [0u8; 32];
        genesis.timestamp = 10;
        let mut parent = BlockHeader::default();
        parent.prev_block_hash = g;
        parent.timestamp = 20;
        let mut child = BlockHeader::default();
        child.prev_block_hash = h1;
        child.timestamp = 30;
        store
            .store_headers_batch(&[(g, genesis, 0), (h1, parent, 1), (h2, child, 2)])
            .unwrap();

        let none = store.build_headers_response(&[], &[0u8; 32], 10).unwrap();
        assert!(none.is_empty(), "zero hash_stop returns no headers");

        let missing = [9u8; 32];
        let absent = store.build_headers_response(&[], &missing, 10).unwrap();
        assert!(absent.is_empty(), "a missing hash_stop returns no headers");

        let one = store.build_headers_response(&[], &h2, 10).unwrap();
        assert_eq!(one.len(), 1);
        assert_eq!(one[0].timestamp, 30);

        let next = store.build_headers_response(&[h1], &[0u8; 32], 10).unwrap();
        assert_eq!(next.len(), 1);
        assert_eq!(next[0].timestamp, 30);
    }

    #[cfg(feature = "heed3")]
    #[test]
    fn a_failed_header_batch_leaves_all_three_trees() {
        let dir = TempDir::new().unwrap();
        let db: Arc<dyn Database> =
            Arc::from(create_database(dir.path(), default_backend(), None).unwrap());
        let store = BlockStore::new(db).unwrap();
        let kept = [1u8; 32];
        store
            .store_headers_batch(&[(kept, BlockHeader::default(), 7)])
            .unwrap();

        crate::storage::database::abort_next_three_put_commit(true);
        let added = [2u8; 32];
        let err = store
            .store_headers_batch(&[(added, BlockHeader::default(), 8)])
            .unwrap_err();
        assert!(err.to_string().contains("aborted before commit"), "{err}");
        assert_eq!(store.get_hash_by_height(7).unwrap(), Some(kept));
        assert!(store.get_header(&kept).unwrap().is_some());
        assert_eq!(store.get_height_by_hash(&kept).unwrap(), Some(7));
        assert!(store.get_header(&added).unwrap().is_none());
        assert!(store.get_height_by_hash(&added).unwrap().is_none());
        assert!(store.get_hash_by_height(8).unwrap().is_none());
    }

    #[test]
    fn tip_moved_down_is_not_the_header_tip() {
        let dir = TempDir::new().unwrap();
        let db: Arc<dyn Database> =
            Arc::from(create_database(dir.path(), default_backend(), None).unwrap());
        let store = BlockStore::new(db).unwrap();
        let h0 = [1u8; 32];
        let h1 = [2u8; 32];
        let h2 = [3u8; 32];
        store
            .store_headers_batch(&[
                (h0, BlockHeader::default(), 0),
                (h1, BlockHeader::default(), 1),
                (h2, BlockHeader::default(), 2),
            ])
            .unwrap();
        assert_eq!(store.highest_stored_height().unwrap(), Some(2));
        store.clear_height_index(2).unwrap();
        assert_eq!(store.highest_stored_height().unwrap(), Some(1));
        assert!(store.get_hash_by_height(2).unwrap().is_none());
        assert_eq!(store.get_height_by_hash(&h2).unwrap(), Some(2));
    }

    #[test]
    fn eleven_recent_headers_skip_the_height_index() {
        let dir = TempDir::new().unwrap();
        let db: Arc<dyn Database> =
            Arc::from(create_database(dir.path(), default_backend(), None).unwrap());
        let store = BlockStore::new(db).unwrap();
        for height in 0..=20u64 {
            let mut hash = [0u8; 32];
            hash[0] = height as u8;
            store.store_height(height, &hash).unwrap();
        }
        for height in 10..=20u64 {
            let mut header = BlockHeader::default();
            header.timestamp = 1_600_000_000 + height;
            store.store_recent_header(height, &header).unwrap();
        }
        let headers = store.get_recent_headers(11).unwrap();
        assert_eq!(headers.len(), 11);
        assert_eq!(headers[0].timestamp, 1_600_000_010);
        assert_eq!(headers[10].timestamp, 1_600_000_020);
    }

    #[test]
    fn short_hash_to_height_row_is_an_error() {
        let dir = TempDir::new().unwrap();
        let db: Arc<dyn Database> =
            Arc::from(create_database(dir.path(), default_backend(), None).unwrap());
        let store = BlockStore::new(db).unwrap();
        let hash = [3u8; 32];
        store
            .hash_to_height_tree()
            .unwrap()
            .insert(hash.as_slice(), &[1, 2, 3])
            .unwrap();
        let err = store.get_height_by_hash(&hash).unwrap_err();
        assert!(
            err.to_string().contains("hash-to-height"),
            "short row must not panic, got {err}"
        );
    }

    #[cfg(feature = "heed3")]
    #[test]
    fn parent_header_is_one_read_and_drops_when_the_height_is_rewritten() {
        use crate::storage::database::TEST_READ_TXNS;

        let dir = TempDir::new().unwrap();
        let db: Arc<dyn Database> =
            Arc::from(create_database(dir.path(), default_backend(), None).unwrap());
        let store = BlockStore::new(db).unwrap();
        let hash = [7u8; 32];
        let mut header = BlockHeader::default();
        header.bits = 0x1d00ffff;
        header.timestamp = 100;
        store
            .store_headers_batch(&[(hash, header.clone(), 40)])
            .unwrap();

        let direct = store
            .height_index
            .as_heed3_tree()
            .unwrap()
            .read_header_at_height(store.headers.as_heed3_tree().unwrap(), 40)
            .unwrap();
        assert!(
            direct.is_some(),
            "one transaction must see the height index and the header"
        );
        TEST_READ_TXNS.with(|count| count.set(0));
        let first = store.get_header_at_height(40).unwrap().unwrap();
        let after_first = TEST_READ_TXNS.with(|count| count.get());
        let second = store.get_header_at_height(40).unwrap().unwrap();
        let shared = store.clone().get_header_at_height(40).unwrap().unwrap();
        assert_eq!(store.get_hash_by_height(40).unwrap(), Some(hash));
        let after_reuse = TEST_READ_TXNS.with(|count| count.get());
        assert_eq!(first.bits, 0x1d00ffff);
        assert_eq!(second.timestamp, 100);
        assert_eq!(shared.timestamp, 100);
        assert_eq!(
            after_first, 1,
            "the parent header is one read transaction, got {after_first}"
        );
        assert_eq!(
            after_reuse, after_first,
            "the difficulty re-read and the pin hash must not open another transaction"
        );

        let replacement = [8u8; 32];
        let mut rewritten = header;
        rewritten.bits = 0x1a00eeee;
        rewritten.timestamp = 250;
        store.store_height(40, &replacement).unwrap();
        store.store_header(&replacement, &rewritten).unwrap();
        let after = store.get_header_at_height(40).unwrap().unwrap();
        assert_eq!(after.bits, 0x1a00eeee);
        assert_eq!(after.timestamp, 250);
        assert_eq!(
            store.get_hash_by_height(40).unwrap(),
            Some(replacement),
            "a rewritten height must not keep the cached hash"
        );
    }

    #[cfg(feature = "heed3")]
    #[test]
    fn cache_canonical_header_avoids_headers_read_and_rejects_side_hash() {
        use crate::storage::database::TEST_READ_TXNS;
        use crate::storage::database::{DatabaseBackend, create_database};
        use tempfile::TempDir;

        let temp_dir = TempDir::new().unwrap();
        let db = create_database(temp_dir.path(), DatabaseBackend::Heed3, None).unwrap();
        let store = BlockStore::new(Arc::from(db)).unwrap();

        let canonical_header = BlockHeader {
            version: 1,
            prev_block_hash: [0u8; 32],
            merkle_root: [3u8; 32],
            timestamp: 1234,
            bits: 0x1d00ffff,
            nonce: 42,
        };
        let canonical_hash = [9u8; 32];
        let side_hash = [10u8; 32];
        let side_header = BlockHeader {
            timestamp: 9999,
            ..canonical_header.clone()
        };

        store.store_height(50, &canonical_hash).unwrap();
        store
            .store_header(&canonical_hash, &canonical_header)
            .unwrap();

        // Prime cached hash via get_hash_by_height, then verify a mismatched side hash is NOT cached.
        assert_eq!(store.get_hash_by_height(50).unwrap(), Some(canonical_hash));
        store.cache_canonical_header_at_height(50, side_hash, &side_header);
        assert!(store.cached_header(50).is_none());

        // Matching canonical hash caches the header with zero LMDB read transactions.
        TEST_READ_TXNS.with(|count| count.set(0));
        store.cache_canonical_header_at_height(50, canonical_hash, &canonical_header);
        let got = store.get_header_at_height(50).unwrap().unwrap();
        let txns = TEST_READ_TXNS.with(|count| count.get());
        assert_eq!(got.timestamp, 1234);
        assert_eq!(
            txns, 0,
            "canonical header cached from verified block must avoid LMDB reads, got {txns}"
        );
    }

    #[cfg(feature = "heed3")]
    #[test]
    fn read_gap_rows_schedules_async_willneed_and_returns_exact_rows() {
        use crate::storage::database::{DatabaseBackend, create_database};
        use tempfile::TempDir;

        let temp_dir = TempDir::new().unwrap();
        let db = create_database(temp_dir.path(), DatabaseBackend::Heed3, None).unwrap();
        let store = BlockStore::new(Arc::from(db)).unwrap();

        for h in 10u64..26 {
            let mut hash = [0u8; 32];
            hash[0] = h as u8;
            store.store_height(h, &hash).unwrap();
            let row_key = block_height_row_key(h, &hash);
            store.blocks.insert(&row_key, &vec![h as u8; 8192]).unwrap();
            store
                .witnesses
                .insert(&row_key, &vec![(h + 1) as u8; 64])
                .unwrap();
        }

        let gap = store.read_gap_rows(10, 26).unwrap().unwrap();
        assert_eq!(gap.hashes.len(), 16);
        assert_eq!(gap.bodies.len(), 16);
        assert_eq!(gap.witnesses.len(), 16);
        assert_eq!(gap.bodies[&15].len(), 8192);
        assert!(gap.bodies[&15].iter().all(|&b| b == 15));
        assert!(
            store
                .gap_willneed_through
                .load(std::sync::atomic::Ordering::Relaxed)
                >= 26,
            "read_gap_rows should advance async willneed horizon"
        );
        // Dropping `store` must join the background `blvm-gap-ra` thread cleanly without hanging.
        drop(store);
    }

    #[cfg(all(feature = "heed3", feature = "production"))]
    #[test]
    fn flat_block_files_store_24b_locators_and_preserve_legacy_mixed_reads() {
        use crate::storage::database::{DatabaseBackend, create_database};
        use crate::storage::flat_block_files::{
            FLAT_LOCATOR_LEN, is_flat_block_locator, is_flat_undo_locator,
        };
        use blvm_consensus::reorganization::{BlockUndoLog, UndoEntry};
        use blvm_protocol::{
            BlockHeader, OutPoint, Transaction, TransactionInput, TransactionOutput, UTXO,
        };
        use tempfile::TempDir;

        let temp_dir = TempDir::new().unwrap();
        let db: Arc<dyn Database> =
            Arc::from(create_database(temp_dir.path(), DatabaseBackend::Heed3, None).unwrap());

        let make_block = |nonce: u64, script_byte: u8| Block {
            header: BlockHeader {
                version: 1,
                prev_block_hash: [0u8; 32],
                merkle_root: [script_byte; 32],
                timestamp: 1_700_000_000 + nonce,
                bits: 0x1d00_ffff,
                nonce,
            },
            transactions: vec![Transaction {
                version: 1,
                inputs: blvm_protocol::tx_inputs![TransactionInput {
                    prevout: OutPoint {
                        hash: [0u8; 32],
                        index: u32::MAX,
                    },
                    script_sig: vec![0x01, script_byte],
                    sequence: 0xFFFF_FFFF,
                }],
                outputs: blvm_protocol::tx_outputs![TransactionOutput {
                    value: 5_000_000_000,
                    script_pubkey: vec![0x51, script_byte, 0xAC],
                }],
                lock_time: 0,
            }]
            .into_boxed_slice(),
        };

        let make_undo = |script_byte: u8| BlockUndoLog {
            entries: vec![UndoEntry {
                outpoint: OutPoint {
                    hash: [script_byte; 32],
                    index: 0,
                },
                previous_utxo: Some(Arc::new(UTXO {
                    value: 1_000_000,
                    script_pubkey: vec![0x76, 0xA9, script_byte].into(),
                    height: 1,
                    is_coinbase: false,
                })),
                new_utxo: None,
            }],
        };

        // 1. Write legacy inline block + undo BEFORE flat files are attached.
        let legacy_store = BlockStore::new(Arc::clone(&db)).unwrap();
        let legacy_blk = make_block(1, 0xAA);
        let legacy_hash = legacy_store.get_block_hash(&legacy_blk);
        let legacy_wire = blvm_protocol::serialization::block::serialize_block_with_witnesses(
            &legacy_blk,
            &[vec![]],
            false,
        );
        legacy_store
            .store_block_wire_bytes(&legacy_blk, 1, &legacy_wire)
            .unwrap();
        let legacy_undo = make_undo(0xAA);
        legacy_store
            .store_undo_log(&legacy_hash, &legacy_undo)
            .unwrap();
        drop(legacy_store);

        // 2. Attach flat files and write wire batch + undo batch.
        let flat_dir = temp_dir.path().join("blocks");
        let store = BlockStore::new(Arc::clone(&db))
            .unwrap()
            .with_flat_block_dir(&flat_dir)
            .unwrap();

        let blk2 = make_block(2, 0xBB);
        let blk3 = make_block(3, 0xCC);
        let h2 = store.get_block_hash(&blk2);
        let h3 = store.get_block_hash(&blk3);
        let w2 = blvm_protocol::serialization::block::serialize_block_with_witnesses(
            &blk2,
            &[vec![]],
            false,
        );
        let w3 = blvm_protocol::serialization::block::serialize_block_with_witnesses(
            &blk3,
            &[vec![]],
            false,
        );
        store
            .store_blocks_wire_bytes_batch(&[(&blk2, 2, &w2), (&blk3, 3, &w3)])
            .unwrap();

        let u2 = make_undo(0xBB);
        let u3 = make_undo(0xCC);
        assert_eq!(
            store
                .store_undo_logs_batch_if_absent(&[(&h2, &u2), (&h3, &u3)])
                .unwrap(),
            2
        );
        // Second call is a no-op (existing rows untouched).
        assert_eq!(
            store
                .store_undo_logs_batch_if_absent(&[(&h2, &u2), (&h3, &u3)])
                .unwrap(),
            0
        );

        // 3. Verify LMDB holds 24-byte BLVF/BLVR locators for blocks 2 & 3.
        let raw_b2 = store
            .blocks
            .get(&block_height_row_key(2, &h2))
            .unwrap()
            .unwrap();
        assert_eq!(raw_b2.len(), FLAT_LOCATOR_LEN);
        assert!(is_flat_block_locator(&raw_b2));
        let raw_u2 = store.block_undo.get(h2.as_slice()).unwrap().unwrap();
        assert_eq!(raw_u2.len(), FLAT_LOCATOR_LEN);
        assert!(is_flat_undo_locator(&raw_u2));

        // 4. Verify transparent reads across BOTH legacy inline (h=1) and flat-file (h=2,3).
        assert_eq!(store.get_block(&legacy_hash).unwrap().unwrap(), legacy_blk);
        assert_eq!(store.get_block(&h2).unwrap().unwrap(), blk2);
        assert_eq!(store.get_block(&h3).unwrap().unwrap(), blk3);
        assert!(store.has_wire_block_body(&h2).unwrap());
        assert_eq!(store.get_block_and_witnesses(&h3).unwrap().unwrap().0, blk3);
        assert_eq!(
            store
                .get_undo_log(&legacy_hash)
                .unwrap()
                .unwrap()
                .entries
                .len(),
            1
        );
        assert_eq!(store.get_undo_log(&h2).unwrap().unwrap().entries.len(), 1);
        assert_eq!(store.spent_script_spans(&h3).unwrap().slices().len(), 1);

        // 5. Verify read_gap_rows resolves mixed inline + flat-file rows cleanly.
        let gap = store.read_gap_rows(1, 4).unwrap().unwrap();
        assert_eq!(gap.bodies.len(), 3);
        assert!(is_wire_body_blob(&gap.bodies[&1]));
        assert!(is_wire_body_blob(&gap.bodies[&2]));
        assert!(is_wire_body_blob(&gap.bodies[&3]));
        assert!(flat_dir.join("blk00000.dat").exists());
        assert!(flat_dir.join("rev00000.dat").exists());
    }

    #[cfg(all(feature = "heed3", feature = "production"))]
    fn make_test_block_and_wire(height: u64, nonce_byte: u8) -> (Block, Vec<u8>) {
        use blvm_protocol::{
            BlockHeader, OutPoint, Transaction, TransactionInput, TransactionOutput,
        };
        let mut prev = [0u8; 32];
        prev[0] = nonce_byte;
        let blk = Block {
            header: BlockHeader {
                version: 1,
                prev_block_hash: prev,
                merkle_root: [nonce_byte; 32],
                timestamp: 1_231_006_505 + height,
                bits: 0x1d00_ffff,
                nonce: height,
            },
            transactions: vec![Transaction {
                version: 1,
                inputs: blvm_protocol::tx_inputs![TransactionInput {
                    prevout: OutPoint {
                        hash: [0u8; 32],
                        index: 0xffff_ffff,
                    },
                    script_sig: vec![0x01, nonce_byte, (height & 0xff) as u8],
                    sequence: 0xffff_ffff,
                }],
                outputs: blvm_protocol::tx_outputs![TransactionOutput {
                    value: 5_000_000_000,
                    script_pubkey: vec![0x51, nonce_byte],
                }],
                lock_time: 0,
            }]
            .into_boxed_slice(),
        };
        let wire = blvm_protocol::serialization::block::serialize_block_with_witnesses(
            &blk,
            &[vec![]],
            false,
        );
        (blk, wire)
    }

    #[cfg(all(feature = "heed3", feature = "production"))]
    fn make_test_undo(byte: u8) -> blvm_consensus::reorganization::BlockUndoLog {
        use blvm_consensus::reorganization::{BlockUndoLog, UndoEntry};
        use blvm_protocol::{OutPoint, UTXO};
        BlockUndoLog {
            entries: vec![UndoEntry {
                outpoint: OutPoint {
                    hash: [byte; 32],
                    index: 0,
                },
                previous_utxo: Some(Arc::new(UTXO {
                    value: 1_000,
                    script_pubkey: vec![0x51, byte].into(),
                    height: 1,
                    is_coinbase: false,
                })),
                new_utxo: None,
            }],
        }
    }

    #[cfg(all(feature = "heed3", feature = "production"))]
    #[test]
    fn flat_os_crash_between_append_and_db_commit() {
        let dir = TempDir::new().unwrap();
        let db_dir = dir.path().join("db");
        let flat_dir = dir.path().join("flat");
        let db: Arc<dyn crate::storage::database::Database> = Arc::from(
            create_database(&db_dir, crate::storage::DatabaseBackend::Heed3, None).unwrap(),
        );
        let store = BlockStore::new(Arc::clone(&db))
            .unwrap()
            .with_flat_block_dir(&flat_dir)
            .unwrap();

        let (blk1, w1) = make_test_block_and_wire(1, 0x11);
        store
            .store_blocks_wire_bytes_batch(&[(&blk1, 1, &w1)])
            .unwrap();
        let synced_len = store
            .flat_files_for_test()
            .unwrap()
            .active_block_segment_len();
        assert!(synced_len > 0);

        // Append a second block directly to flat files without syncing or committing to LMDB,
        // then simulate an OS crash losing page-cache bytes.
        let flat = store.flat_files_for_test().unwrap();
        let _unsynced_loc = flat.append_block_blob(&encode_wire_body_blob(&w1)).unwrap();
        assert!(flat.active_block_segment_len() > synced_len);
        flat.simulate_os_crash_truncate_unsynced().unwrap();
        assert_eq!(flat.active_block_segment_len(), synced_len);

        // Reopen: block 1 survives intact, and a new block 2 appends cleanly after recovery.
        drop(store);
        let reopened = BlockStore::new(Arc::clone(&db))
            .unwrap()
            .with_flat_block_dir(&flat_dir)
            .unwrap();
        assert!(reopened.last_flat_repair().repaired_body_heights.is_empty());
        assert_eq!(
            reopened
                .get_block(&reopened.get_block_hash(&blk1))
                .unwrap()
                .unwrap(),
            blk1
        );
        let (blk2, w2) = make_test_block_and_wire(2, 0x22);
        reopened
            .store_blocks_wire_bytes_batch(&[(&blk2, 2, &w2)])
            .unwrap();
        assert_eq!(
            reopened
                .get_block(&reopened.get_block_hash(&blk2))
                .unwrap()
                .unwrap(),
            blk2
        );
    }

    #[cfg(all(feature = "heed3", feature = "production"))]
    #[test]
    fn flat_os_crash_with_sync_omitted_fails_read_and_open_repairs() {
        let dir = TempDir::new().unwrap();
        let db_dir = dir.path().join("db");
        let flat_dir = dir.path().join("flat");
        let db: Arc<dyn crate::storage::database::Database> = Arc::from(
            create_database(&db_dir, crate::storage::DatabaseBackend::Heed3, None).unwrap(),
        );
        let store = BlockStore::new(Arc::clone(&db))
            .unwrap()
            .with_flat_block_dir(&flat_dir)
            .unwrap();

        // Block 1 + undo 1 written WITH sync (durable baseline).
        let (blk1, w1) = make_test_block_and_wire(1, 0x11);
        let h1 = store.get_block_hash(&blk1);
        let u1 = make_test_undo(0x11);
        store
            .store_blocks_wire_bytes_batch(&[(&blk1, 1, &w1)])
            .unwrap();
        store
            .store_undo_logs_batch_if_absent(&[(&h1, &u1)])
            .unwrap();

        // Simulate 0.3.30 behavior: omit flat-file fdatasync before LMDB commit.
        let flat = store.flat_files_for_test().unwrap();
        flat.set_skip_sync_for_test(true);

        let (blk2, w2) = make_test_block_and_wire(2, 0x22);
        let h2 = store.get_block_hash(&blk2);
        let u2 = make_test_undo(0x22);
        store
            .store_blocks_wire_bytes_batch(&[(&blk2, 2, &w2)])
            .unwrap();
        store
            .store_undo_logs_batch_if_absent(&[(&h2, &u2)])
            .unwrap();

        // Simulate OS power loss: page-cache bytes after last fdatasync vanish,
        // while LMDB locators for height 2 remain committed.
        flat.simulate_os_crash_truncate_unsynced().unwrap();

        // Direct reads for block 2 and undo 2 now fail (reproducing the 0.3.30 bug).
        assert!(store.get_block(&h2).is_err());
        assert!(store.get_undo_log(&h2).is_err());

        // Reopen: open-time tail repair strips the damaged body & undo rows and reports height 2.
        drop(store);
        let reopened = BlockStore::new(Arc::clone(&db))
            .unwrap()
            .with_flat_block_dir(&flat_dir)
            .unwrap();
        let repair = reopened.last_flat_repair();
        assert_eq!(repair.repaired_body_heights, vec![2]);
        assert_eq!(repair.repaired_undo_heights, vec![2]);
        assert_eq!(repair.lowest_bad_undo_height, Some(2));

        // Block 1 + undo 1 survived; block 2 + undo 2 rows were removed so gap logic refetches them.
        assert_eq!(reopened.get_block(&h1).unwrap().unwrap(), blk1);
        assert_eq!(
            reopened.get_undo_log(&h1).unwrap().unwrap().entries.len(),
            1
        );
        assert!(reopened.get_block(&h2).unwrap().is_none());
        assert!(reopened.get_undo_log(&h2).unwrap().is_none());
    }

    #[cfg(all(feature = "heed3", feature = "production"))]
    #[test]
    fn flat_os_crash_at_segment_rollover_survives_when_synced() {
        let dir = TempDir::new().unwrap();
        let db_dir = dir.path().join("db");
        let flat_dir = dir.path().join("flat");
        let db: Arc<dyn crate::storage::database::Database> = Arc::from(
            create_database(&db_dir, crate::storage::DatabaseBackend::Heed3, None).unwrap(),
        );
        // Tiny segment cap (~1 record per segment) forces rollovers on every block/undo.
        let store = BlockStore::new(Arc::clone(&db))
            .unwrap()
            .with_flat_block_dir_max_bytes(&flat_dir, 140)
            .unwrap();

        let mut blocks = Vec::new();
        for h in 1u64..=4 {
            let (blk, wire) = make_test_block_and_wire(h, (h * 0x11) as u8);
            let hash = store.get_block_hash(&blk);
            let undo = make_test_undo((h * 0x11) as u8);
            store
                .store_blocks_wire_bytes_batch(&[(&blk, h, &wire)])
                .unwrap();
            store
                .store_undo_logs_batch_if_absent(&[(&hash, &undo)])
                .unwrap();
            blocks.push((h, hash, blk));
        }

        // Confirm rollover actually happened (multiple segments created).
        assert!(flat_dir.join("blk00000.dat").exists());
        assert!(flat_dir.join("blk00001.dat").exists());
        assert!(flat_dir.join("blk00002.dat").exists());

        // Simulate OS crash right after rollover: every committed record must have been synced.
        store
            .flat_files_for_test()
            .unwrap()
            .simulate_os_crash_truncate_unsynced()
            .unwrap();
        drop(store);

        let reopened = BlockStore::new(Arc::clone(&db))
            .unwrap()
            .with_flat_block_dir_max_bytes(&flat_dir, 140)
            .unwrap();
        assert!(reopened.last_flat_repair().repaired_body_heights.is_empty());
        assert!(reopened.last_flat_repair().repaired_undo_heights.is_empty());
        for (_, hash, blk) in &blocks {
            assert_eq!(reopened.get_block(hash).unwrap().unwrap(), *blk);
            assert_eq!(
                reopened.get_undo_log(hash).unwrap().unwrap().entries.len(),
                1
            );
        }
    }

    #[cfg(all(feature = "heed3", feature = "production"))]
    #[test]
    fn flat_prune_reclaims_unreferenced_old_segments_and_keeps_active_and_inline() {
        let dir = TempDir::new().unwrap();
        let db_dir = dir.path().join("db");
        let flat_dir = dir.path().join("flat");
        let db: Arc<dyn crate::storage::database::Database> = Arc::from(
            create_database(&db_dir, crate::storage::DatabaseBackend::Heed3, None).unwrap(),
        );

        // 1. Write a legacy inline block before attaching flat files.
        let (legacy_blk, legacy_wire) = make_test_block_and_wire(1, 0x01);
        let legacy_store = BlockStore::new(Arc::clone(&db)).unwrap();
        let legacy_hash = legacy_store.get_block_hash(&legacy_blk);
        legacy_store
            .store_blocks_wire_bytes_batch(&[(&legacy_blk, 1, &legacy_wire)])
            .unwrap();
        drop(legacy_store);

        // 2. Attach flat files with a tiny cap (260 B: one ~190 B block fits cleanly, the
        //    next rolls over) so 3 blocks span 3 segments (0, 1, 2) and blk00002 stays active
        //    even across reopen.
        let store = BlockStore::new(Arc::clone(&db))
            .unwrap()
            .with_flat_block_dir_max_bytes(&flat_dir, 260)
            .unwrap();

        let (blk2, w2) = make_test_block_and_wire(2, 0x02);
        let (blk3, w3) = make_test_block_and_wire(3, 0x03);
        let (blk4, w4) = make_test_block_and_wire(4, 0x04);
        let h2 = store.get_block_hash(&blk2);
        let h3 = store.get_block_hash(&blk3);
        let h4 = store.get_block_hash(&blk4);
        let mut u2 = make_test_undo(0x02);
        let mut u3 = make_test_undo(0x03);
        let mut u4 = make_test_undo(0x04);
        for (u, tag) in [(&mut u2, 0x02u8), (&mut u3, 0x03), (&mut u4, 0x04)] {
            u.entries[0].previous_utxo = Some(Arc::new(blvm_protocol::UTXO {
                value: 1_000,
                script_pubkey: vec![tag; 128].into(),
                height: 1,
                is_coinbase: false,
            }));
        }
        store
            .store_blocks_wire_bytes_batch(&[(&blk2, 2, &w2), (&blk3, 3, &w3), (&blk4, 4, &w4)])
            .unwrap();
        store
            .store_undo_logs_batch_if_absent(&[(&h2, &u2), (&h3, &u3), (&h4, &u4)])
            .unwrap();

        assert!(flat_dir.join("blk00000.dat").exists());
        assert!(flat_dir.join("blk00001.dat").exists());
        assert!(flat_dir.join("blk00002.dat").exists());
        assert!(flat_dir.join("rev00000.dat").exists());
        assert!(flat_dir.join("rev00001.dat").exists());
        assert!(flat_dir.join("rev00002.dat").exists());

        // 3. Prune the block & undo in segment 0 (height 2).
        store.remove_block_body(&h2).unwrap();
        store.block_undo.remove(h2.as_slice()).unwrap();
        let stats = store.reclaim_unreferenced_flat_segments().unwrap();
        assert_eq!(stats.blk_files_removed, 1);
        assert_eq!(stats.rev_files_removed, 1);
        assert!(stats.bytes_freed > 0);
        assert!(!flat_dir.join("blk00000.dat").exists());
        assert!(!flat_dir.join("rev00000.dat").exists());
        assert!(flat_dir.join("blk00001.dat").exists());
        assert!(flat_dir.join("blk00002.dat").exists());
        assert!(flat_dir.join("rev00001.dat").exists());
        assert!(flat_dir.join("rev00002.dat").exists());

        // 4. Surviving segments and legacy inline row still read cleanly.
        assert_eq!(store.get_block(&legacy_hash).unwrap().unwrap(), legacy_blk);
        assert!(store.get_block(&h2).unwrap().is_none());
        assert_eq!(store.get_block(&h3).unwrap().unwrap(), blk3);
        assert_eq!(store.get_block(&h4).unwrap().unwrap(), blk4);
        assert_eq!(store.get_undo_log(&h3).unwrap().unwrap().entries.len(), 1);
        assert_eq!(store.get_undo_log(&h4).unwrap().unwrap().entries.len(), 1);

        // 5. Removing the block in the active segment (blk00002) never unlinks the active segment,
        //    while removing segment 1's block lets open-time reclaim unlink blk00001.
        store.remove_block_body(&h3).unwrap();
        store.remove_block_body(&h4).unwrap();
        drop(store);
        let reopened = BlockStore::new(Arc::clone(&db))
            .unwrap()
            .with_flat_block_dir_max_bytes(&flat_dir, 260)
            .unwrap();
        assert!(!flat_dir.join("blk00001.dat").exists());
        assert!(
            flat_dir.join("blk00002.dat").exists(),
            "active segment must never be unlinked"
        );
        assert_eq!(
            reopened.get_block(&legacy_hash).unwrap().unwrap(),
            legacy_blk
        );
    }

    #[cfg(all(feature = "heed3", feature = "production"))]
    #[test]
    fn flat_duplicate_block_append_is_skipped() {
        let dir = TempDir::new().unwrap();
        let db_dir = dir.path().join("db");
        let flat_dir = dir.path().join("flat");
        let db: Arc<dyn crate::storage::database::Database> = Arc::from(
            create_database(&db_dir, crate::storage::DatabaseBackend::Heed3, None).unwrap(),
        );
        let store = BlockStore::new(Arc::clone(&db))
            .unwrap()
            .with_flat_block_dir(&flat_dir)
            .unwrap();

        let (blk1, w1) = make_test_block_and_wire(1, 0x77);
        let h1 = store.get_block_hash(&blk1);
        store
            .store_blocks_wire_bytes_batch(&[(&blk1, 1, &w1)])
            .unwrap();
        let len_after_first = store
            .flat_files_for_test()
            .unwrap()
            .active_block_segment_len();

        // Re-storing the same block via batch and single-record paths must not append duplicate bytes.
        store
            .store_blocks_wire_bytes_batch(&[(&blk1, 1, &w1)])
            .unwrap();
        store.store_block_wire_bytes(&blk1, 1, &w1).unwrap();
        let len_after_dups = store
            .flat_files_for_test()
            .unwrap()
            .active_block_segment_len();
        assert_eq!(len_after_first, len_after_dups);
        assert_eq!(store.get_block(&h1).unwrap().unwrap(), blk1);
    }
}
