//! Persistent BIP158 basic-filter index.
//!
//! Bodies live under `cf:` and headers under `cfh:` in the block metadata tree.
//! One writer at a time extends the header chain. The progress row names the
//! last block whose headers are complete back to genesis, and it is committed
//! in the same batch as the rows it covers.

use crate::storage::Storage;
use crate::storage::basic_filter::known_genesis_block;
use crate::storage::blockstore::BlockStore;
use crate::storage::database::Tree;
use anyhow::{Result, anyhow};
use blvm_protocol::bip158::CompactBlockFilter;
use blvm_protocol::block::calculate_tx_id;
use blvm_protocol::transaction::is_coinbase;
use blvm_protocol::{Block, Hash, OutPoint, Transaction};
use rustc_hash::{FxHashMap, FxHashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard};
use std::time::Duration;

const VERSION_KEY: &[u8] = b"cfi:version";
const TIP_KEY: &[u8] = b"cfi:tip";
const SCRATCH_KEY: &[u8] = b"cfi:scratch";
const SCRATCH_PREFIX: &[u8] = b"cfs:";
const BODY_PREFIX: &[u8] = b"cf:";
const HEADER_PREFIX: &[u8] = b"cfh:";
const SCRATCH_EMPTY: &[u8] = &[0];
/// Marks a scratch table queued for chunked deletion.
const SCRATCH_DROP: u8 = 1;
const INDEX_VERSION: u8 = 1;
const ZERO: Hash = [0u8; 32];

/// Blocks handled per catch-up commit, so a connect never waits long for the writer.
const CATCH_UP_BLOCKS: usize = 256;
const CATCH_UP_OPS: usize = 50_000;

/// Estimated disk bytes per unspent output in the temporary backfill table
/// (40-byte key + ~30-byte script + B-tree and CoW commit overhead).
const SCRATCH_BYTES_PER_UTXO: u64 = 256;
/// Safety floor enforced mid-backfill when the estimated scratch table is large.
const SCRATCH_EMERGENCY_MIN_NEEDED: u64 = 256 * 1024 * 1024;
const SCRATCH_EMERGENCY_FLOOR: u64 = 64 * 1024 * 1024;

static WRITER: Mutex<()> = Mutex::new(());

fn writer() -> MutexGuard<'static, ()> {
    WRITER.lock().unwrap_or_else(|e| e.into_inner())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct IndexTip {
    pub height: u64,
    pub hash: Hash,
}

impl IndexTip {
    fn encode(self) -> [u8; 40] {
        let mut out = [0u8; 40];
        out[..8].copy_from_slice(&self.height.to_be_bytes());
        out[8..].copy_from_slice(&self.hash);
        out
    }

    fn decode(bytes: &[u8]) -> Option<Self> {
        if bytes.len() != 40 {
            return None;
        }
        Some(Self {
            height: u64::from_be_bytes(bytes[..8].try_into().ok()?),
            hash: bytes[8..].try_into().ok()?,
        })
    }

    fn is_active(self, blocks: &BlockStore) -> Result<bool> {
        Ok(blocks.get_hash_by_height(self.height)? == Some(self.hash))
    }
}

/// One block's filter body, ready to be chained and stored.
pub(crate) struct PendingFilter {
    pub height: u64,
    pub hash: Hash,
    pub prev: Hash,
    pub filter: CompactBlockFilter,
}

fn key(prefix: &[u8], hash: &Hash) -> Vec<u8> {
    let mut out = Vec::with_capacity(prefix.len() + 32);
    out.extend_from_slice(prefix);
    out.extend_from_slice(hash);
    out
}

fn encode_body(filter: &CompactBlockFilter) -> Vec<u8> {
    let mut out = Vec::with_capacity(4 + filter.filter_data.len());
    out.extend_from_slice(&filter.num_elements.to_be_bytes());
    out.extend_from_slice(&filter.filter_data);
    out
}

fn chain_header(filter: &[u8], prev: &Hash) -> Hash {
    let filter_hash = blvm_protocol::bip157::hash256(filter);
    blvm_protocol::bip157::hash256_concat(&filter_hash, prev)
}

fn build<'a>(
    hash: &Hash,
    outputs: Vec<&'a [u8]>,
    spent: &[&'a [u8]],
) -> Result<CompactBlockFilter> {
    blvm_protocol::bip158::build_block_filter_output_scripts(hash, outputs, spent)
        .map_err(|e| anyhow!("Failed to build filter: {e}"))
}

fn output_scripts(block: &Block) -> Vec<&[u8]> {
    block
        .transactions
        .iter()
        .flat_map(|tx| tx.outputs.iter().map(|o| o.script_pubkey.as_slice()))
        .collect()
}

fn build_from_block(hash: &Hash, block: &Block, spent: &[Vec<u8>]) -> Result<CompactBlockFilter> {
    let spent: Vec<&[u8]> = spent.iter().map(Vec::as_slice).collect();
    build(hash, output_scripts(block), &spent)
}

fn stored_body(blocks: &BlockStore, hash: &Hash) -> Result<Option<CompactBlockFilter>> {
    Ok(blocks
        .get_filter(hash)?
        .map(|(num_elements, data)| CompactBlockFilter {
            filter_data: Arc::new(data),
            num_elements,
        }))
}

/// Stored body, or the network's genesis block when `hash` names one.
pub(crate) fn load_block(blocks: &BlockStore, hash: &Hash) -> Result<Option<Block>> {
    Ok(blocks
        .get_block(hash)?
        .or_else(|| known_genesis_block(hash)))
}

/// Inputs of `block` that spend outputs created before it. Outputs created and
/// spent inside the block are already covered by the block's own outputs.
fn external_spends(block: &Block, tx_ids: &[Hash]) -> Vec<OutPoint> {
    let mut created: FxHashSet<Hash> = FxHashSet::default();
    let mut spends = Vec::new();
    for (tx, txid) in block.transactions.iter().zip(tx_ids) {
        if !is_coinbase(tx) {
            for input in tx.inputs.iter() {
                if !created.contains(&input.prevout.hash) {
                    spends.push(input.prevout);
                }
            }
        }
        created.insert(*txid);
    }
    spends
}

fn tx_ids(block: &Block) -> Vec<Hash> {
    block.transactions.iter().map(calculate_tx_id).collect()
}

fn has_spends(block: &Block) -> bool {
    block
        .transactions
        .iter()
        .any(|tx| !tx.inputs.is_empty() && !is_coinbase(tx))
}

#[cfg(feature = "production")]
fn spent_from_undo(
    blocks: &BlockStore,
    hash: &Hash,
    spends: &[OutPoint],
) -> Result<Option<Vec<Vec<u8>>>> {
    let Some(undo) = blocks.get_undo_log(hash)? else {
        return Ok(None);
    };
    let mut by_outpoint: FxHashMap<OutPoint, &[u8]> = FxHashMap::default();
    for entry in &undo.entries {
        if let Some(utxo) = entry.previous_utxo.as_ref() {
            by_outpoint.insert(entry.outpoint, &utxo.script_pubkey[..]);
        }
    }
    Ok(spends
        .iter()
        .map(|op| by_outpoint.get(op).map(|s| s.to_vec()))
        .collect())
}

#[cfg(not(feature = "production"))]
fn spent_from_undo(
    _blocks: &BlockStore,
    _hash: &Hash,
    _spends: &[OutPoint],
) -> Result<Option<Vec<Vec<u8>>>> {
    Ok(None)
}

fn spent_from_txindex(storage: &Storage, spends: &[OutPoint]) -> Result<Option<Vec<Vec<u8>>>> {
    let index = storage.transactions();
    let mut seen: FxHashMap<Hash, Transaction> = FxHashMap::default();
    let mut scripts = Vec::with_capacity(spends.len());
    for op in spends {
        let creating = match seen.entry(op.hash) {
            std::collections::hash_map::Entry::Occupied(e) => e.into_mut(),
            std::collections::hash_map::Entry::Vacant(e) => {
                let Some(tx) = index.get_transaction(&op.hash)? else {
                    return Ok(None);
                };
                e.insert(tx)
            }
        };
        let Some(output) = creating.outputs.get(op.index as usize) else {
            return Ok(None);
        };
        scripts.push(output.script_pubkey.to_vec());
    }
    Ok(Some(scripts))
}

/// Build a filter from undo data or the transaction index. Never walks ancestors.
fn build_local(
    storage: &Storage,
    hash: &Hash,
    block: &Block,
) -> Result<Option<CompactBlockFilter>> {
    if !has_spends(block) {
        return build_from_block(hash, block, &[]).map(Some);
    }
    let spends = external_spends(block, &tx_ids(block));
    if spends.is_empty() {
        return build_from_block(hash, block, &[]).map(Some);
    }
    let spent = match spent_from_undo(&storage.blocks(), hash, &spends)? {
        Some(spent) => spent,
        None => match spent_from_txindex(storage, &spends)? {
            Some(spent) => spent,
            None => return Ok(None),
        },
    };
    build_from_block(hash, block, &spent).map(Some)
}

/// Delete at most `limit` rows whose key starts with `prefix`. Returns whether
/// more rows may remain.
fn delete_prefix_chunk(tree: &dyn Tree, prefix: &[u8], limit: usize) -> Result<bool> {
    let mut end = prefix.to_vec();
    end.extend_from_slice(&[0xff; 40]);
    let keys = tree.range_keys_limit(prefix, &end, limit)?;
    if keys.is_empty() {
        return Ok(false);
    }
    let mut batch = tree.batch()?;
    for key in &keys {
        batch.delete(key);
    }
    batch.commit()?;
    Ok(keys.len() >= limit)
}

/// Delete every row under `prefix` in bounded commits.
fn delete_prefix(tree: &dyn Tree, prefix: &[u8]) -> Result<()> {
    while delete_prefix_chunk(tree, prefix, CATCH_UP_OPS)? {}
    Ok(())
}

fn is_versioned(tree: &dyn Tree) -> Result<bool> {
    Ok(tree.get(VERSION_KEY)?.as_deref() == Some(&[INDEX_VERSION][..]))
}

/// Mark the store as owned by this index. Headers written before the marker
/// may come from filters without spent scripts, so they are dropped once.
fn ensure_versioned(tree: &dyn Tree) -> Result<()> {
    if is_versioned(tree)? {
        return Ok(());
    }
    delete_prefix(tree, HEADER_PREFIX)?;
    let mut batch = tree.batch()?;
    batch.delete(TIP_KEY);
    batch.put(VERSION_KEY, &[INDEX_VERSION]);
    batch.commit()
}

fn read_tip(tree: &dyn Tree, row: &[u8]) -> Result<Option<IndexTip>> {
    Ok(tree.get(row)?.as_deref().and_then(IndexTip::decode))
}

/// The last block with a complete header chain.
pub(crate) fn indexed_tip(storage: &Storage) -> Result<Option<IndexTip>> {
    let tree = storage.blocks().metadata_tree()?;
    if !is_versioned(tree.as_ref())? {
        return Ok(None);
    }
    read_tip(tree.as_ref(), TIP_KEY)
}

pub(crate) fn headers_trusted(storage: &Storage) -> Result<bool> {
    is_versioned(storage.blocks().metadata_tree()?.as_ref())
}

/// Whether the index has caught up to the active chain tip and can answer
/// BIP157 requests. Allows one block of lag because a connect moves the tip
/// just before it writes that block's filter.
pub(crate) fn ready_to_serve(storage: &Storage) -> Result<bool> {
    let Some(indexed) = indexed_tip(storage)? else {
        return Ok(false);
    };
    let blocks = storage.blocks();
    if !indexed.is_active(&blocks)? {
        return Ok(false);
    }
    let tip_height = storage.chain().get_height()?.unwrap_or(0);
    Ok(indexed.height.saturating_add(1) >= tip_height)
}

/// Whether peers may be served filters up to `stop`.
pub(crate) fn servable(storage: &Storage, stop: &Hash) -> Result<bool> {
    if !ready_to_serve(storage)? {
        return Ok(false);
    }
    let Some(indexed) = indexed_tip(storage)? else {
        return Ok(false);
    };
    Ok(storage
        .blocks()
        .get_height_by_hash(stop)?
        .is_some_and(|height| height <= indexed.height))
}

type Ops = Vec<(Vec<u8>, Option<Vec<u8>>)>;

fn commit(tree: &dyn Tree, ops: Ops) -> Result<()> {
    if ops.is_empty() {
        return Ok(());
    }
    let mut batch = tree.batch()?;
    for (k, v) in &ops {
        match v {
            Some(v) => batch.put(k, v),
            None => batch.delete(k),
        }
    }
    batch.commit()
}

fn put(ops: &mut Ops, k: Vec<u8>, v: Vec<u8>) {
    ops.push((k, Some(v)));
}

/// Find the indexed tip that `entry` extends, moving back after a reorg or
/// seeding genesis for the first block.
fn anchor_for(
    storage: &Storage,
    current: Option<IndexTip>,
    entry: &PendingFilter,
    ops: &mut Ops,
) -> Result<Option<(IndexTip, Hash)>> {
    let blocks = storage.blocks();
    if entry.height == 0 {
        return Ok(None);
    }
    let parent = IndexTip {
        height: entry.height - 1,
        hash: entry.prev,
    };
    if let Some(tip) = current {
        if tip == parent {
            return Ok(blocks.get_filter_header(&tip.hash)?.map(|h| (tip, h)));
        }
        if tip.is_active(&blocks)? {
            return Ok(None);
        }
    }
    if !parent.is_active(&blocks)? {
        return Ok(None);
    }
    if let Some(header) = blocks.get_filter_header(&parent.hash)? {
        return Ok(Some((parent, header)));
    }
    if parent.height != 0 {
        return Ok(None);
    }
    let body = match stored_body(&blocks, &parent.hash)? {
        Some(body) => body,
        None => {
            let Some(genesis) = load_block(&blocks, &parent.hash)? else {
                return Ok(None);
            };
            let Some(body) = build_local(storage, &parent.hash, &genesis)? else {
                return Ok(None);
            };
            put(ops, key(BODY_PREFIX, &parent.hash), encode_body(&body));
            body
        }
    };
    let header = chain_header(&body.filter_data, &ZERO);
    put(ops, key(HEADER_PREFIX, &parent.hash), header.to_vec());
    put(ops, TIP_KEY.to_vec(), parent.encode().to_vec());
    Ok(Some((parent, header)))
}

/// Store filter bodies in height order. Headers are chained only while each
/// entry extends the indexed tip; otherwise the body waits for catch-up.
/// Returns whether every entry was chained.
pub(crate) fn append(storage: &Storage, entries: &[PendingFilter]) -> Result<bool> {
    let Some(first) = entries.first() else {
        return Ok(true);
    };
    let blocks = storage.blocks();
    let tree = blocks.metadata_tree()?;
    let _guard = writer();
    ensure_versioned(tree.as_ref())?;

    let mut ops = Ops::new();
    let current = read_tip(tree.as_ref(), TIP_KEY)?;
    let scratch_busy = tree.contains_key(SCRATCH_KEY)?;
    let mut anchor = if scratch_busy {
        None
    } else {
        anchor_for(storage, current, first, &mut ops)?
    };
    let mut complete = true;
    let mut advanced = None;
    for entry in entries {
        put(
            &mut ops,
            key(BODY_PREFIX, &entry.hash),
            encode_body(&entry.filter),
        );
        // A replayed range can cross the indexed tip inside one batch.
        if anchor.is_none()
            && advanced.is_none()
            && !scratch_busy
            && let Some(tip) = current
            && tip.hash == entry.prev
            && tip.height + 1 == entry.height
        {
            anchor = blocks.get_filter_header(&tip.hash)?.map(|h| (tip, h));
        }
        let prev_header = match anchor {
            Some((tip, header)) if tip.hash == entry.prev && tip.height + 1 == entry.height => {
                Some(header)
            }
            None if entry.height == 0
                && current.is_none()
                && !scratch_busy
                && blocks.get_hash_by_height(0)? == Some(entry.hash) =>
            {
                Some(ZERO)
            }
            _ => None,
        };
        let Some(prev_header) = prev_header else {
            anchor = None;
            // A replayed block below the indexed tip already has its header.
            if blocks.get_filter_header(&entry.hash)?.is_none() {
                complete = false;
            }
            continue;
        };
        let header = chain_header(&entry.filter.filter_data, &prev_header);
        let tip = IndexTip {
            height: entry.height,
            hash: entry.hash,
        };
        put(&mut ops, key(HEADER_PREFIX, &entry.hash), header.to_vec());
        anchor = Some((tip, header));
        advanced = Some(tip);
    }
    if let Some(tip) = advanced {
        put(&mut ops, TIP_KEY.to_vec(), tip.encode().to_vec());
    }
    commit(tree.as_ref(), ops)?;
    Ok(complete)
}

/// Index one block connected outside initial download.
pub(crate) fn index_connected(storage: &Storage, hash: &Hash, height: u64) -> Result<()> {
    let blocks = storage.blocks();
    let block =
        load_block(&blocks, hash)?.ok_or_else(|| anyhow!("block body missing for filter"))?;
    let filter = match stored_body(&blocks, hash)? {
        Some(filter) => filter,
        None => build_local(storage, hash, &block)?.ok_or_else(|| {
            kick(storage, false);
            anyhow!("spent scripts unavailable for basic filter")
        })?,
    };
    let entry = PendingFilter {
        height,
        hash: *hash,
        prev: block.header.prev_block_hash,
        filter,
    };
    if !append(storage, std::slice::from_ref(&entry))? {
        kick(storage, false);
    }
    Ok(())
}

/// Filter body and header for `getblockfilter`. `None` means the block is unknown.
pub(crate) fn lookup_or_build(storage: &Storage, hash: &Hash) -> Result<Option<(Vec<u8>, Hash)>> {
    let blocks = storage.blocks();
    let tree = blocks.metadata_tree()?;
    let stored = stored_body(&blocks, hash)?;
    if let Some(body) = stored.as_ref()
        && is_versioned(tree.as_ref())?
        && let Some(header) = blocks.get_filter_header(hash)?
    {
        return Ok(Some((body.filter_data.as_ref().clone(), header)));
    }

    let block = match blocks.get_block(hash).ok().flatten() {
        Some(block) => Some(block),
        None => known_genesis_block(hash)
            .filter(|_| blocks.get_hash_by_height(0).ok().flatten() == Some(*hash)),
    };
    let prev = match block.as_ref() {
        Some(block) => block.header.prev_block_hash,
        None if stored.is_some() => match blocks.get_header(hash)? {
            Some(header) => header.prev_block_hash,
            None => return Ok(None),
        },
        None => return Ok(None),
    };

    let unavailable = || anyhow!("Block filter index is not available for this block");
    let prev_header = if prev == ZERO {
        ZERO
    } else if is_versioned(tree.as_ref())? {
        blocks.get_filter_header(&prev)?.ok_or_else(unavailable)?
    } else {
        return Err(unavailable());
    };
    let (body, fresh) = match (stored, block.as_ref()) {
        (Some(body), _) => (body, false),
        (None, Some(block)) => (
            build_local(storage, hash, block)?.ok_or_else(unavailable)?,
            true,
        ),
        (None, None) => return Ok(None),
    };
    let header = chain_header(&body.filter_data, &prev_header);

    let _guard = writer();
    ensure_versioned(tree.as_ref())?;
    let mut ops = Ops::new();
    if fresh {
        put(&mut ops, key(BODY_PREFIX, hash), encode_body(&body));
    }
    put(&mut ops, key(HEADER_PREFIX, hash), header.to_vec());
    commit(tree.as_ref(), ops)?;
    Ok(Some((body.filter_data.as_ref().clone(), header)))
}

// ── Catch-up ────────────────────────────────────────────────────────────────

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum CatchUp {
    Done,
    /// The body at this height, or the data needed to rebuild its filter, is not stored.
    MissingBody(u64),
    Stopped,
}

#[derive(Debug)]
enum Step {
    More,
    End(CatchUp),
}

/// Per-run state for one catch-up pass.
#[derive(Default)]
struct Pass {
    /// Height of a body the scratch table needed and did not find.
    no_scratch: Option<u64>,
    /// Use only stored filters, undo data, and the transaction index.
    local_only: bool,
    /// Do not start a scratch backfill for blocks above this height.
    backfill_ceiling: Option<u64>,
    #[cfg(test)]
    available_disk_bytes: Option<u64>,
}

/// Scratch rows staged for one commit.
struct Scratch<'t> {
    tree: &'t dyn Tree,
    staged: FxHashMap<Vec<u8>, Option<Vec<u8>>>,
}

fn scratch_key(op: &OutPoint) -> Vec<u8> {
    let mut out = Vec::with_capacity(40);
    out.extend_from_slice(SCRATCH_PREFIX);
    out.extend_from_slice(&op.hash);
    out.extend_from_slice(&op.index.to_be_bytes());
    out
}

impl Scratch<'_> {
    /// Apply `block` and return the scripts of the outputs it spends.
    fn apply(&mut self, block: &Block, height: u64) -> Result<Vec<Vec<u8>>> {
        let ids = tx_ids(block);
        let keys: Vec<Vec<u8>> = external_spends(block, &ids)
            .iter()
            .map(scratch_key)
            .collect();
        let missing: Vec<&[u8]> = keys
            .iter()
            .filter(|k| !self.staged.contains_key(*k))
            .map(Vec::as_slice)
            .collect();
        let mut fetched = self.tree.get_many(&missing)?.into_iter();
        let mut spent = Vec::with_capacity(keys.len());
        for k in keys {
            let row = match self.staged.get(&k) {
                Some(row) => row.clone(),
                None => fetched.next().flatten(),
            };
            let row = row
                .filter(|row| !row.is_empty())
                .ok_or_else(|| anyhow!("spent output missing while backfilling height {height}"))?;
            spent.push(row[1..].to_vec());
            self.staged.insert(k, None);
        }
        for (tx, txid) in block.transactions.iter().zip(&ids) {
            for (index, output) in tx.outputs.iter().enumerate() {
                let script = output.script_pubkey.as_slice();
                if script.first() == Some(&0x6a) || script.len() > 10_000 {
                    continue;
                }
                let mut row = Vec::with_capacity(script.len() + 1);
                row.push(1);
                row.extend_from_slice(script);
                let op = OutPoint {
                    hash: *txid,
                    index: index as u32,
                };
                self.staged.insert(scratch_key(&op), Some(row));
            }
        }
        Ok(spent)
    }
}

/// Available bytes on the filesystem containing `path`, or `None` if unknown.
fn available_disk_bytes(path: Option<&std::path::Path>) -> Option<u64> {
    #[cfg(all(unix, feature = "libc"))]
    {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;
        let path = path?;
        let mut candidate = path.to_path_buf();
        while !candidate.as_os_str().is_empty() && !candidate.exists() {
            if !candidate.pop() {
                break;
            }
        }
        let candidate = candidate.canonicalize().unwrap_or(candidate);
        let c_path = CString::new(candidate.as_os_str().as_bytes()).ok()?;
        let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
        // SAFETY: `c_path` is NUL-terminated and `stat` is a valid out-pointer.
        if unsafe { libc::statvfs(c_path.as_ptr(), &mut stat) } != 0 {
            return None;
        }
        #[allow(clippy::unnecessary_cast)]
        Some((stat.f_bavail as u64).saturating_mul(stat.f_frsize as u64))
    }
    #[cfg(not(all(unix, feature = "libc")))]
    {
        let _ = path;
        None
    }
}

fn estimated_scratch_bytes(storage: &Storage) -> Result<u64> {
    let utxos = match storage.chain().get_engine_export_utxo_count()? {
        Some(n) if n > 0 => n,
        _ => storage.utxos().utxo_count()? as u64,
    };
    Ok(utxos.saturating_mul(SCRATCH_BYTES_PER_UTXO))
}

fn check_scratch_disk_space(storage: &Storage, pass: &Pass, in_progress: bool) -> Result<()> {
    let needed = estimated_scratch_bytes(storage)?;
    if needed == 0 {
        return Ok(());
    }
    let data_dir = storage.data_dir();
    #[cfg(test)]
    let free = pass
        .available_disk_bytes
        .or_else(|| available_disk_bytes(data_dir.as_deref()));
    #[cfg(not(test))]
    let free = {
        let _ = pass;
        available_disk_bytes(data_dir.as_deref())
    };
    let Some(free) = free else {
        return Ok(());
    };
    let required = if in_progress {
        if needed < SCRATCH_EMERGENCY_MIN_NEEDED {
            return Ok(());
        }
        SCRATCH_EMERGENCY_FLOOR
    } else {
        needed
    };
    if free < required {
        return Err(anyhow!(
            "insufficient disk space for compact filter backfill: need ~{} MiB, have {} MiB free",
            required.div_ceil(1024 * 1024),
            free / (1024 * 1024)
        ));
    }
    Ok(())
}

/// Highest height durably validated when IBD checkpoints or watermarks exist.
/// Blocks above this height are waiting for download to re-validate them, so
/// catch-up must not start a full-chain scratch backfill for them.
fn durable_backfill_ceiling(storage: &Storage) -> Result<Option<u64>> {
    #[cfg(not(feature = "production"))]
    {
        let _ = storage;
        Ok(None)
    }
    #[cfg(feature = "production")]
    {
        if crate::config::ibd_serve_only() {
            return Ok(None);
        }
        let Some(chain_tip) = storage.chain().get_height()? else {
            return Ok(None);
        };
        let watermark = storage.chain().get_utxo_watermark()?;
        let export = storage.chain().get_engine_export_height()?;
        let commit_h = storage.data_dir().and_then(|dir| {
            let engine_path = crate::config::ibd::ibd_engine_path(Some(dir.as_path()));
            match crate::storage::ibd_engine::commit::load(&engine_path) {
                Ok(crate::storage::ibd_engine::commit::LoadCommit::Record(rec)) => Some(rec.height),
                _ => None,
            }
        });
        if watermark.is_none() && export.is_none() && commit_h.is_none() {
            return Ok(None);
        }
        let durable_wm = match export {
            Some(eh) if eh > 0 => eh,
            _ => watermark.unwrap_or(0),
        };
        let effective = match commit_h {
            Some(h)
                if !crate::node::post_ibd_snapshot_ahead_of_commit(
                    chain_tip,
                    durable_wm,
                    Some(h),
                ) =>
            {
                u64::try_from(h).unwrap_or(0)
            }
            _ => durable_wm,
        };
        Ok((effective < chain_tip).then_some(effective))
    }
}

/// Replace the cursor so the scratch table is deleted over the next steps and
/// an interrupted cleanup is never resumed.
fn drop_scratch(tree: &dyn Tree) -> Result<Step> {
    tree.insert(SCRATCH_KEY, &[SCRATCH_DROP])?;
    Ok(Step::More)
}

/// Delete at most `CATCH_UP_OPS` rows of the scratch table.
fn drop_scratch_step(tree: &dyn Tree) -> Result<()> {
    if !delete_prefix_chunk(tree, SCRATCH_PREFIX, CATCH_UP_OPS)? {
        tree.remove(SCRATCH_KEY)?;
    }
    Ok(())
}

/// Step the indexed tip back onto the active chain.
fn active_tip(blocks: &BlockStore, tree: &dyn Tree, limit: u64) -> Result<Option<IndexTip>> {
    let Some(tip) = read_tip(tree, TIP_KEY)? else {
        return Ok(None);
    };
    if tip.is_active(blocks)? && blocks.get_filter_header(&tip.hash)?.is_some() {
        return Ok(Some(tip));
    }
    // Follow the abandoned branch back to the fork point.
    let mut cursor = tip;
    while cursor.height > 0 {
        let Some(header) = blocks.get_header(&cursor.hash)? else {
            break;
        };
        cursor = IndexTip {
            height: cursor.height - 1,
            hash: header.prev_block_hash,
        };
        if cursor.is_active(blocks)? && blocks.get_filter_header(&cursor.hash)?.is_some() {
            tree.insert(TIP_KEY, &cursor.encode())?;
            return Ok(Some(cursor));
        }
    }
    // The branch headers are gone. Any trusted header on the active chain is a valid base.
    for height in (0..=tip.height.min(limit)).rev() {
        if let Some(hash) = blocks.get_hash_by_height(height)?
            && blocks.get_filter_header(&hash)?.is_some()
        {
            let base = IndexTip { height, hash };
            tree.insert(TIP_KEY, &base.encode())?;
            return Ok(Some(base));
        }
    }
    tree.remove(TIP_KEY)?;
    Ok(None)
}

fn catch_up_step(storage: &Storage, limit: Option<u64>, pass: &mut Pass) -> Result<Step> {
    let blocks = storage.blocks();
    let tree = blocks.metadata_tree()?;
    let tree = tree.as_ref();
    let _guard = writer();
    ensure_versioned(tree)?;

    let target = match limit {
        Some(limit) => limit,
        None => match storage.chain().get_height()? {
            Some(height) => height,
            None => return Ok(Step::End(CatchUp::Done)),
        },
    };
    let durable = if limit.is_none() {
        durable_backfill_ceiling(storage)?
    } else {
        None
    };
    let ceiling = match (durable, pass.backfill_ceiling) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    };
    let mut tip = active_tip(&blocks, tree, target)?;
    let next = |tip: Option<IndexTip>| tip.map_or(0, |t| t.height + 1);

    let mut scratch_on = false;
    let mut scratch_exists = false;
    if let Some(row) = tree.get(SCRATCH_KEY)? {
        if row.first() == Some(&SCRATCH_DROP) {
            drop_scratch_step(tree)?;
            return Ok(Step::More);
        }
        let cursor = IndexTip::decode(&row);
        let usable = match cursor {
            Some(c) => c.is_active(&blocks)? && next(Some(c)) <= next(tip),
            None => row == SCRATCH_EMPTY,
        };
        let above_ceiling = ceiling.is_some_and(|c| next(tip) > c);
        if !usable
            || next(tip) > target
            || above_ceiling
            || pass.no_scratch.is_some()
            || pass.local_only
        {
            return drop_scratch(tree);
        }
        scratch_exists = true;
        // If download or connect already supplied the filter body at the gap,
        // chain stored bodies first instead of replaying from genesis.
        let gap_stored = blocks
            .get_hash_by_height(next(tip))?
            .is_some_and(|hash| stored_body(&blocks, &hash).ok().flatten().is_some());
        if !gap_stored {
            if let Err(err) = check_scratch_disk_space(storage, pass, true) {
                let _ = drop_scratch(tree);
                return Err(err);
            }
            // Bring the scratch table up to the indexed tip.
            if next(cursor) < next(tip) {
                let mut scratch = Scratch {
                    tree,
                    staged: FxHashMap::default(),
                };
                let mut at = cursor;
                for _ in 0..CATCH_UP_BLOCKS {
                    let height = next(at);
                    if height >= next(tip) || scratch.staged.len() >= CATCH_UP_OPS {
                        break;
                    }
                    let hash = blocks
                        .get_hash_by_height(height)?
                        .ok_or_else(|| anyhow!("active chain missing height {height}"))?;
                    let Some(block) = load_block(&blocks, &hash)? else {
                        pass.no_scratch = Some(height);
                        return drop_scratch(tree);
                    };
                    scratch.apply(&block, height)?;
                    at = Some(IndexTip { height, hash });
                }
                let mut ops: Ops = scratch.staged.into_iter().collect();
                if let Some(at) = at {
                    put(&mut ops, SCRATCH_KEY.to_vec(), at.encode().to_vec());
                }
                commit(tree, ops)?;
                return Ok(Step::More);
            }
            scratch_on = true;
        }
    }
    if next(tip) > target {
        return Ok(Step::End(CatchUp::Done));
    }

    let mut prev_header = match tip {
        Some(t) => blocks
            .get_filter_header(&t.hash)?
            .ok_or_else(|| anyhow!("indexed filter header missing at height {}", t.height))?,
        None => ZERO,
    };
    let mut scratch = Scratch {
        tree,
        staged: FxHashMap::default(),
    };
    let mut ops = Ops::new();
    let mut outcome = Step::More;
    let mut need_scratch = false;
    let mut disk_error: Option<anyhow::Error> = None;
    for _ in 0..CATCH_UP_BLOCKS {
        let height = next(tip);
        if height > target {
            outcome = Step::End(CatchUp::Done);
            break;
        }
        if scratch_on && ceiling.is_some_and(|c| height > c) {
            outcome = Step::End(CatchUp::Done);
            break;
        }
        if scratch.staged.len() >= CATCH_UP_OPS {
            break;
        }
        let hash = blocks
            .get_hash_by_height(height)?
            .ok_or_else(|| anyhow!("active chain missing height {height}"))?;
        let stored = stored_body(&blocks, &hash)?;
        let fresh = stored.is_none();
        let body = if scratch_on {
            let Some(block) = load_block(&blocks, &hash)? else {
                // Later blocks may still have stored filters or undo data.
                pass.no_scratch = Some(height);
                break;
            };
            let spent = scratch.apply(&block, height)?;
            match stored {
                Some(body) => body,
                None => build_from_block(&hash, &block, &spent)?,
            }
        } else if let Some(body) = stored {
            body
        } else {
            let Some(block) = load_block(&blocks, &hash)? else {
                outcome = if ceiling.is_some_and(|c| height > c) {
                    Step::End(CatchUp::Done)
                } else {
                    Step::End(CatchUp::MissingBody(height))
                };
                break;
            };
            match build_local(storage, &hash, &block)? {
                Some(body) => body,
                None => {
                    if ceiling.is_some_and(|c| height > c) {
                        outcome = Step::End(CatchUp::Done);
                        break;
                    }
                    if pass.local_only {
                        outcome = Step::End(CatchUp::MissingBody(height));
                        break;
                    }
                    if let Some(missing) = pass.no_scratch {
                        outcome = Step::End(CatchUp::MissingBody(missing));
                        break;
                    }
                    if !scratch_exists {
                        if let Err(err) = check_scratch_disk_space(storage, pass, false) {
                            disk_error = Some(err);
                            break;
                        }
                        need_scratch = true;
                    }
                    break;
                }
            }
        };
        if fresh {
            put(&mut ops, key(BODY_PREFIX, &hash), encode_body(&body));
        }
        prev_header = chain_header(&body.filter_data, &prev_header);
        put(&mut ops, key(HEADER_PREFIX, &hash), prev_header.to_vec());
        tip = Some(IndexTip { height, hash });
    }
    if let Some(t) = tip {
        put(&mut ops, TIP_KEY.to_vec(), t.encode().to_vec());
        if scratch_on {
            put(&mut ops, SCRATCH_KEY.to_vec(), t.encode().to_vec());
        }
    }
    if need_scratch {
        put(&mut ops, SCRATCH_KEY.to_vec(), SCRATCH_EMPTY.to_vec());
    }
    ops.extend(scratch.staged);
    commit(tree, ops)?;
    if let Some(err) = disk_error {
        return Err(err);
    }
    if (scratch_on || scratch_exists) && matches!(outcome, Step::End(_)) {
        return drop_scratch(tree);
    }
    Ok(outcome)
}

/// Extend the index forward to `limit`, or to the chain tip when `limit` is `None`.
pub(crate) fn catch_up(storage: &Storage, limit: Option<u64>) -> Result<CatchUp> {
    let mut pass = Pass::default();
    loop {
        if let Step::End(outcome) = catch_up_step(storage, limit, &mut pass)? {
            return Ok(outcome);
        }
    }
}

// ── Background catch-up ─────────────────────────────────────────────────────

#[derive(Default)]
struct Job {
    running: bool,
    rerun: bool,
    blocked: bool,
    local_only: bool,
    resume_ceiling: Option<u64>,
    stop: Arc<AtomicBool>,
    storage: std::sync::Weak<Storage>,
    handle: Option<std::thread::JoinHandle<()>>,
}

static JOBS: LazyLock<Mutex<FxHashMap<usize, Job>>> = LazyLock::new(Default::default);

fn jobs() -> MutexGuard<'static, FxHashMap<usize, Job>> {
    JOBS.lock().unwrap_or_else(|e| e.into_inner())
}

fn job_id(storage: &Storage) -> usize {
    std::ptr::from_ref(storage) as usize
}

/// Keep this store's index caught up in the background. `backfill` allows the
/// forward pass over the whole chain for blocks without undo data; without it
/// only stored filters, undo data, and the transaction index are used.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn start_background(storage: &Arc<Storage>, backfill: bool) {
    start_background_with_ceiling(storage, backfill, None);
}

/// Like [`start_background`], but avoids starting a full-chain scratch backfill
/// for heights above `resume_ceiling` until download finishes.
pub(crate) fn start_background_with_ceiling(
    storage: &Arc<Storage>,
    backfill: bool,
    resume_ceiling: Option<u64>,
) {
    stop_background(storage);
    {
        let mut jobs = jobs();
        jobs.retain(|_, job| job.storage.strong_count() > 0);
        jobs.insert(
            job_id(storage),
            Job {
                local_only: !backfill,
                resume_ceiling,
                storage: Arc::downgrade(storage),
                ..Job::default()
            },
        );
    }
    kick(storage, true);
}

#[cfg(feature = "production")]
fn ibd_finished(storage: &Storage) {
    if let Some(job) = jobs().get_mut(&job_id(storage)) {
        job.resume_ceiling = None;
    }
    kick(storage, true);
}

#[cfg(test)]
pub(crate) fn job_state(storage: &Storage) -> Option<(bool, Option<u64>)> {
    jobs()
        .get(&job_id(storage))
        .map(|job| (job.local_only, job.resume_ceiling))
}

/// Stop catch-up and wait for the step in progress.
pub(crate) fn stop_background(storage: &Storage) {
    let job = jobs().remove(&job_id(storage));
    if let Some(job) = job {
        job.stop.store(true, Ordering::Release);
        if let Some(handle) = job.handle
            && handle.join().is_err()
        {
            tracing::warn!("Compact filter catch-up panicked");
        }
    }
}

/// Move the indexed tip back onto the active chain after blocks were disconnected.
#[cfg(feature = "production")]
pub(crate) fn chain_rewound(storage: &Storage) {
    kick(storage, false);
}

fn ibd_active() -> bool {
    #[cfg(feature = "production")]
    {
        crate::node::parallel_ibd::PARALLEL_IBD_SESSION_ACTIVE.load(Ordering::Acquire)
    }
    #[cfg(not(feature = "production"))]
    {
        false
    }
}

/// Start catch-up when this store has it enabled and none is running.
fn kick(storage: &Storage, retry_blocked: bool) {
    let id = job_id(storage);
    let mut jobs = jobs();
    let Some(job) = jobs.get_mut(&id) else {
        return;
    };
    if job.blocked && !retry_blocked {
        return;
    }
    job.blocked = false;
    if job.running {
        job.rerun = true;
        return;
    }
    job.running = true;
    job.rerun = false;
    let (weak, stop, local_only, mut backfill_ceiling) = (
        job.storage.clone(),
        Arc::clone(&job.stop),
        job.local_only,
        job.resume_ceiling,
    );
    // Spawned under the lock, so a stop always finds the handle.
    let spawned = std::thread::Builder::new()
        .name("filter-index".into())
        .spawn(move || {
            loop {
                let outcome = run_job(&weak, &stop, local_only, backfill_ceiling, ibd_active);
                let blocked = match outcome {
                    Ok(CatchUp::Done) => false,
                    Ok(CatchUp::Stopped) => return,
                    Ok(CatchUp::MissingBody(height)) => {
                        if local_only {
                            tracing::debug!(
                                "Compact filter index paused at height {height}: no stored data to rebuild it"
                            );
                        } else {
                            tracing::warn!(
                                "Compact filter index stopped: block body at height {height} is not stored"
                            );
                        }
                        true
                    }
                    Err(e) => {
                        tracing::warn!("Compact filter index catch-up failed: {e:#}");
                        true
                    }
                };
                let mut jobs = self::jobs();
                let Some(job) = jobs.get_mut(&id) else {
                    return;
                };
                if !Arc::ptr_eq(&job.stop, &stop) {
                    return;
                }
                if job.rerun && !blocked {
                    job.rerun = false;
                    backfill_ceiling = job.resume_ceiling;
                    continue;
                }
                job.running = false;
                job.blocked = blocked;
                return;
            }
        });
    match spawned {
        Ok(handle) => job.handle = Some(handle),
        Err(e) => {
            tracing::warn!("Could not start compact filter catch-up: {e}");
            job.running = false;
        }
    }
}

fn run_job(
    weak: &std::sync::Weak<Storage>,
    stop: &AtomicBool,
    local_only: bool,
    backfill_ceiling: Option<u64>,
    ibd_active: impl Fn() -> bool,
) -> Result<CatchUp> {
    let mut pass = Pass {
        local_only,
        backfill_ceiling,
        ..Pass::default()
    };
    loop {
        if stop.load(Ordering::Acquire) || weak.strong_count() == 0 {
            return Ok(CatchUp::Stopped);
        }
        // Download writes its own filters; fill any gap after it ends.
        if ibd_active() {
            std::thread::sleep(Duration::from_millis(200));
            continue;
        }
        let Some(storage) = weak.upgrade() else {
            return Ok(CatchUp::Stopped);
        };
        if let Step::End(outcome) = catch_up_step(&storage, None, &mut pass)? {
            return Ok(outcome);
        }
    }
}

// ── Initial download ────────────────────────────────────────────────────────

/// Build a filter from a validated block and the scripts of every output it
/// spends from earlier blocks.
#[cfg(feature = "production")]
pub(crate) fn build_from_flat<'a>(
    flat: &'a blvm_primitives::FlatBlock,
    hash: &Hash,
    spent: impl ExactSizeIterator<Item = &'a [u8]>,
) -> Option<CompactBlockFilter> {
    let mut scripts = Vec::with_capacity(flat.total_outputs() + spent.len());
    for tx in flat.txs() {
        scripts.extend(tx.outputs().map(|o| o.script_pubkey()));
    }
    scripts.extend(spent);
    build(hash, scripts, &[]).ok()
}

#[cfg(feature = "production")]
const IBD_QUEUE: usize = 2048;
#[cfg(feature = "production")]
const IBD_BATCH: usize = 512;

/// Progress shared between the download writer and whoever waits on it.
#[cfg(feature = "production")]
#[derive(Default)]
struct WriterProgress {
    /// Highest height queued, and highest height written.
    queued: std::sync::atomic::AtomicU64,
    state: Mutex<WriterState>,
    changed: std::sync::Condvar,
    wake: Mutex<Option<crossbeam_channel::Sender<()>>>,
}

#[cfg(feature = "production")]
#[derive(Default)]
struct WriterState {
    written: u64,
    wanted: u64,
    closed: bool,
}

#[cfg(feature = "production")]
impl WriterProgress {
    fn state(&self) -> MutexGuard<'_, WriterState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn update(&self, change: impl FnOnce(&mut WriterState)) {
        change(&mut self.state());
        self.changed.notify_all();
    }
}

/// Writers by store, so a commit seal can wait for filters without holding one.
#[cfg(feature = "production")]
static WRITERS: LazyLock<Mutex<FxHashMap<usize, Arc<WriterProgress>>>> =
    LazyLock::new(Default::default);

/// Wait until every queued filter at or below `height` is stored. Call this
/// before recording a point that download would resume from.
#[cfg(feature = "production")]
pub(crate) fn wait_for_ibd_filters(storage: &Storage, height: u64) {
    let progress = WRITERS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&job_id(storage))
        .cloned();
    let Some(progress) = progress else {
        return;
    };
    let target = height.min(progress.queued.load(Ordering::Acquire));
    let mut state = progress.state();
    if state.closed || state.written >= target {
        return;
    }
    state.wanted = state.wanted.max(target);
    if let Some(wake) = progress
        .wake
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
    {
        let _ = wake.try_send(());
    }
    while !state.closed && state.written < target {
        state = progress
            .changed
            .wait(state)
            .unwrap_or_else(|e| e.into_inner());
    }
}

/// Releases waiters however the writer thread ends.
#[cfg(feature = "production")]
struct CloseOnDrop(Arc<WriterProgress>);

#[cfg(feature = "production")]
impl Drop for CloseOnDrop {
    fn drop(&mut self) {
        self.0.update(|state| state.closed = true);
    }
}

/// Single background writer for filters built during initial download.
#[cfg(feature = "production")]
pub(crate) struct IbdFilterWriter {
    id: usize,
    tx: Option<crossbeam_channel::Sender<PendingFilter>>,
    handle: Option<std::thread::JoinHandle<()>>,
    progress: Arc<WriterProgress>,
}

#[cfg(feature = "production")]
impl IbdFilterWriter {
    pub(crate) fn spawn(storage: Arc<Storage>) -> Self {
        let id = job_id(&storage);
        let (tx, rx) = crossbeam_channel::bounded::<PendingFilter>(IBD_QUEUE);
        let (wake_tx, wake_rx) = crossbeam_channel::bounded::<()>(1);
        let progress = Arc::new(WriterProgress::default());
        *progress.wake.lock().unwrap_or_else(|e| e.into_inner()) = Some(wake_tx);
        let guard = CloseOnDrop(Arc::clone(&progress));
        let spawned = std::thread::Builder::new()
            .name("ibd-filter-index".into())
            .spawn(move || {
                let guard = guard;
                let progress = &guard.0;
                let mut batch: Vec<PendingFilter> = Vec::with_capacity(IBD_BATCH);
                let mut open = true;
                while open {
                    let Ok(first) = rx.recv() else { break };
                    let mut last = first.height;
                    batch.push(first);
                    let deadline = std::time::Instant::now() + Duration::from_millis(500);
                    while batch.len() < IBD_BATCH {
                        let (wanted, written) = {
                            let state = progress.state();
                            (state.wanted, state.written)
                        };
                        if wanted > written && last >= wanted {
                            break;
                        }
                        crossbeam_channel::select! {
                            recv(rx) -> entry => match entry {
                                Ok(entry) => {
                                    last = entry.height;
                                    batch.push(entry);
                                }
                                Err(_) => {
                                    open = false;
                                    break;
                                }
                            },
                            recv(wake_rx) -> _ => {}
                            default(deadline.saturating_duration_since(std::time::Instant::now())) => break,
                        }
                    }
                    if let Err(e) = append(&storage, &batch) {
                        tracing::warn!("IBD basic-filter persist failed: {e:#}");
                    }
                    progress.update(|state| state.written = state.written.max(last));
                    batch.clear();
                }
                // Fill whatever download left behind.
                ibd_finished(&storage);
            });
        match spawned {
            Ok(handle) => {
                WRITERS
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(id, Arc::clone(&progress));
                Self {
                    id,
                    tx: Some(tx),
                    handle: Some(handle),
                    progress,
                }
            }
            Err(e) => {
                tracing::warn!("Could not start IBD filter writer: {e}");
                Self {
                    id,
                    tx: None,
                    handle: None,
                    progress,
                }
            }
        }
    }

    /// Queue one filter. Blocks while the queue is full.
    pub(crate) fn submit(&self, entry: PendingFilter) {
        if let Some(tx) = self.tx.as_ref() {
            let height = entry.height;
            if tx.send(entry).is_ok() {
                self.progress.queued.fetch_max(height, Ordering::AcqRel);
            }
        }
    }

    pub(crate) fn close_and_join(&mut self) {
        self.tx = None;
        if let Some(handle) = self.handle.take() {
            if handle.join().is_err() {
                tracing::warn!("IBD filter writer panicked");
            }
            let mut writers = WRITERS.lock().unwrap_or_else(|e| e.into_inner());
            if writers
                .get(&self.id)
                .is_some_and(|p| Arc::ptr_eq(p, &self.progress))
            {
                writers.remove(&self.id);
            }
        }
    }
}

#[cfg(feature = "production")]
impl Drop for IbdFilterWriter {
    fn drop(&mut self) {
        self.close_and_join();
    }
}

/// Stands in for a writer that has queued filters through `height` and not stored them.
#[cfg(all(test, feature = "production"))]
pub(crate) struct HeldIbdFilters {
    id: usize,
    progress: Arc<WriterProgress>,
}

#[cfg(all(test, feature = "production"))]
impl HeldIbdFilters {
    pub(crate) fn new(storage: &Storage, height: u64) -> Self {
        let id = job_id(storage);
        let progress = Arc::new(WriterProgress::default());
        progress.queued.store(height, Ordering::Release);
        WRITERS.lock().unwrap().insert(id, Arc::clone(&progress));
        Self { id, progress }
    }

    /// Highest height someone has waited for.
    pub(crate) fn awaited(&self) -> u64 {
        self.progress.state().wanted
    }
}

#[cfg(all(test, feature = "production"))]
impl Drop for HeldIbdFilters {
    fn drop(&mut self) {
        WRITERS.lock().unwrap().remove(&self.id);
        self.progress.update(|state| state.closed = true);
    }
}

#[cfg(all(test, feature = "production"))]
#[path = "basic_filter_index_tests.rs"]
mod tests;
