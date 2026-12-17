//! Disk-backed UTXO set with bounded in-memory cache
//!
//! Solves the OOM problem during IBD by keeping only a bounded subset of UTXOs
//! in memory and storing the complete set on disk (redb).
//!
//! ## Architecture
//!
//! ```text
//! ┌───────────────────────┐
//! │  In-Memory Cache      │  ← Bounded (e.g., 5M entries ≈ 2.5GB)
//! │  HashMap<OutPoint, U> │
//! └──────────┬────────────┘
//!            │ cache miss → load from disk
//! ┌──────────▼────────────┐
//! │  Disk Store (redb)    │  ← ALL UTXOs, unbounded
//! │  Tree: "ibd_utxos"    │
//! └───────────────────────┘
//! ```
//!
//! ## Performance optimizations (unified path)
//!
//! - **Incremental flush from block 1**: Always sync block changes to pending_writes;
//!   flush to disk when threshold reached. No bulk flush. No mode switch.
//! - **Flush without cache drop**: Cache stays warm; only pending_writes drains to disk.
//! - **Unified path**: Prefetch → validate → sync → evict runs every block.
//!   Early blocks: prefetch/sync/evict are fast (cache hit, small pending, no eviction).
//! - **Pending flush log**: append + sort/dedupe at flush (last write wins per key)
//! - **Fixed-size keys**: `[u8; 40]` avoids heap allocation per outpoint
//! - **Batch eviction**: Only evict when 10% over limit, clear 15% headroom
//! - **Cache size**: Auto-tuned by MemoryGuard from system RAM.

use crate::storage::database::Tree;
use anyhow::Result;

/// Safety cap that splits a `flush_batch_to_disk` into multiple `WriteBatch::commit()`s when the retire
/// hot path emits a very large pending package. Each `commit()` has a fixed cost (atomic
/// sequence + memtable lock + WAL fsync if enabled) so larger chunks = fewer RocksDB write
/// barriers. Aligned with `MAX_FLUSH_OPS` (200k) so a 200k-op flush is one batch.
pub(crate) const MAX_BATCH_OPS: usize = 200_000;

use blvm_protocol::transaction::is_coinbase;
use blvm_protocol::types::{Block, Hash, OutPoint, UTXO};
use rustc_hash::{FxHashMap, FxHashSet};
use std::sync::Arc;
use tracing::debug;

/// Fixed-size outpoint key: 32 bytes txid + 8 bytes index (big-endian)
pub type OutPointKey = [u8; 40];

/// Pending/flushing value: UTXO kept in memory; serialized only when flushing to disk.
/// Some(arc)=insert (Arc avoids clone on get_pending), None=delete. Serialize deferred to flush.
type PendingValue = Option<Arc<UTXO>>;

/// Serialize an OutPoint to a fixed-size storage key.
/// Zero-allocation: returns a stack-allocated array instead of Vec.
#[inline]
pub fn outpoint_to_key(outpoint: &OutPoint) -> OutPointKey {
    let mut key = [0u8; 40];
    key[..32].copy_from_slice(&outpoint.hash);
    key[32..40].copy_from_slice(&(outpoint.index as u64).to_be_bytes());
    key
}

/// Convert storage key back to OutPoint for cache removal.
#[inline]
pub fn key_to_outpoint(key: &OutPointKey) -> OutPoint {
    let mut hash = [0u8; 32];
    hash.copy_from_slice(&key[..32]);
    let index = u64::from_be_bytes(key[32..40].try_into().unwrap()) as u32;
    OutPoint { hash, index }
}

/// Load UTXOs for given keys from disk. Used by prefetch overlap (spawn_blocking).
///
/// Uses `Tree::get_many_no_cache`: on RocksDB this calls `multi_get_cf_opt` with
/// `fill_cache = false`. Prefetch reads each UTXO exactly once; not caching the SST data
/// blocks prevents cold blocks from evicting hot recently-written UTXO SST blocks in the
/// dedicated 128 MB UTXO block cache.
///
/// Fallback: sequential get. No par_iter (was causing 500+ concurrent get = lock contention).
///
/// Returns `(map, keys_sorted)` so callers can scan the same key set (e.g. in-flight UTXO
/// fallback) without cloning the request list.
pub(crate) fn load_keys_from_disk(
    disk: Arc<dyn Tree>,
    mut keys: Vec<OutPointKey>,
    codec: crate::storage::utxo_value_codec::ValueCodec,
) -> Result<(FxHashMap<OutPointKey, UTXO>, Vec<OutPointKey>)> {
    if keys.is_empty() {
        return Ok((FxHashMap::default(), Vec::new()));
    }
    keys.sort_unstable();
    let mut key_refs: Vec<&[u8]> = Vec::with_capacity(keys.len());
    for k in &keys {
        key_refs.push(k.as_slice());
    }

    // heed3 zero-copy fast path: read mmap'd LMDB pages directly — no Vec<u8> per value.
    // Guard: only valid when all rows were written with the rkyv codec.
    #[cfg(feature = "heed3")]
    if codec == crate::storage::utxo_value_codec::ValueCodec::Rkyv
        && let Some(heed3_tree) = disk.as_heed3_tree()
    {
        let rtxn = heed3_tree.read_txn()?;
        let slices = heed3_tree.get_many_heed3(&key_refs, &rtxn)?;
        let mut result = FxHashMap::with_capacity_and_hasher(keys.len(), Default::default());
        for (key, opt_bytes) in keys.iter().zip(slices) {
            if let Some(bytes) = opt_bytes {
                let archived = crate::storage::rkyv_codec::access_utxo(bytes)
                    .map_err(|err| anyhow::anyhow!("damaged UTXO row: {err}"))?;
                result.insert(
                    *key,
                    crate::storage::rkyv_codec::utxo_from_archived(archived),
                );
            }
        }
        return Ok((result, keys));
    }

    let values = disk.get_many_no_cache(&key_refs)?;
    let mut result = FxHashMap::with_capacity_and_hasher(keys.len(), Default::default());
    // Serial deserialize: par_iter here was harmful in the IBD hot path. With N validation
    // workers each calling supplement_utxo_map_with_buf concurrently, every worker dispatched
    // its disk-load deserialization onto the same global rayon pool. 8 par_iters competing
    // for 11 rayon threads thrashed the pool with split/join overhead while the validation
    // workers themselves blocked on the rayon barrier. Typical cache-miss batches are 10–500
    // UTXOs, deserializing in <500µs serially — well under par_iter's coordination overhead.
    // Keeping this serial frees the rayon pool for genuinely block-level parallel work and
    // lets validation workers achieve true N-way parallelism.
    for (key, value) in keys.iter().zip(values.into_iter()) {
        if let Some(data) = value {
            let utxo = crate::storage::utxo_value_codec::decode_utxo_with_codec(codec, &data)
                .map_err(|err| anyhow::anyhow!("damaged UTXO row: {err}"))?;
            result.insert(*key, utxo);
        }
    }
    Ok((result, keys))
}

/// Reuses buffer for block input keys. Avoids per-block alloc in IBD v2 validation hot path.
#[inline]
pub fn block_input_keys_into(block: &Block, keys_out: &mut Vec<OutPointKey>) {
    let est: usize = block
        .transactions
        .iter()
        .filter(|tx| !is_coinbase(tx))
        .map(|tx| tx.inputs.len())
        .sum();
    keys_out.clear();
    keys_out.reserve(est);
    for tx in block.transactions.iter() {
        if is_coinbase(tx) {
            continue;
        }
        for input in tx.inputs.iter() {
            keys_out.push(outpoint_to_key(&input.prevout));
        }
    }
}

/// Collect and deduplicate outpoint keys from multiple blocks (for batched lookahead prefetch).
/// Loads UTXOs for several blocks in one disk read batch.
pub(crate) fn block_input_keys_batch(blocks: &[&Block]) -> Vec<OutPointKey> {
    let est: usize = blocks
        .iter()
        .map(|b| {
            b.transactions
                .iter()
                .filter(|tx| !is_coinbase(tx))
                .map(|tx| tx.inputs.len())
                .sum::<usize>()
        })
        .sum();
    let mut seen = FxHashSet::with_capacity_and_hasher(est, Default::default());
    let mut keys = Vec::with_capacity(est);
    for block in blocks {
        for tx in block.transactions.iter() {
            if is_coinbase(tx) {
                continue;
            }
            for input in tx.inputs.iter() {
                let key = outpoint_to_key(&input.prevout);
                if seen.insert(key) {
                    keys.push(key);
                }
            }
        }
    }
    keys
}

/// Same as `block_input_keys_batch` but reuses buffers. Avoids per-block allocations in hot path.
/// Caller provides cleared buffers; this clears and refills keys_out, reuses seen for dedup.
pub(crate) fn block_input_keys_batch_into(
    blocks: &[&Block],
    keys_out: &mut Vec<OutPointKey>,
    seen: &mut FxHashSet<OutPointKey>,
) {
    let est: usize = blocks
        .iter()
        .map(|b| {
            b.transactions
                .iter()
                .filter(|tx| !is_coinbase(tx))
                .map(|tx| tx.inputs.len())
                .sum::<usize>()
        })
        .sum();
    keys_out.clear();
    keys_out.reserve(est);
    seen.clear();
    for block in blocks {
        for tx in block.transactions.iter() {
            if is_coinbase(tx) {
                continue;
            }
            for input in tx.inputs.iter() {
                let key = outpoint_to_key(&input.prevout);
                if seen.insert(key) {
                    keys_out.push(key);
                }
            }
        }
    }
}

/// Same as `block_input_keys_batch_into` but takes `Arc<Block>`. Avoids holding refs into
/// ready_buffer (fixes borrow conflicts with insert/remove_entry in validation loop).
pub(crate) fn block_input_keys_batch_into_arc(
    blocks: &[Arc<Block>],
    keys_out: &mut Vec<OutPointKey>,
    seen: &mut FxHashSet<OutPointKey>,
) {
    let est: usize = blocks
        .iter()
        .map(|b| {
            b.transactions
                .iter()
                .filter(|tx| !is_coinbase(tx))
                .map(|tx| tx.inputs.len())
                .sum::<usize>()
        })
        .sum();
    keys_out.clear();
    keys_out.reserve(est);
    seen.clear();
    for block in blocks {
        for tx in block.transactions.iter() {
            if is_coinbase(tx) {
                continue;
            }
            for input in tx.inputs.iter() {
                let key = outpoint_to_key(&input.prevout);
                if seen.insert(key) {
                    keys_out.push(key);
                }
            }
        }
    }
}

/// Like `block_input_keys_into` but filters out intra-block spends.
///
/// Only skips prefetch when the input spends an output of a **non-coinbase** transaction that
/// appears **earlier in this block** (`tx_ids[j] == prevout.hash` for some `j` with `1 <= j < idx`).
/// Those UTXOs are not on disk yet; `connect_block_ibd`'s overlay supplies them after earlier txs.
///
/// Prevouts matching **coinbase** (`j == 0`) are never treated as prefetch-elidable here: BIP30
/// chain UTXOs can share a txid with this block's coinbase and must still load from disk.
///
/// Returns the number of keys filtered out (informational; log at tracing::debug level if needed).
/// Filter input keys using precomputed `tx_ids` (same length as `block.transactions`).
pub fn block_input_keys_into_filtered_with_tx_ids(
    block: &Block,
    tx_ids: &[Hash],
    keys_out: &mut Vec<OutPointKey>,
) -> usize {
    let est: usize = block
        .transactions
        .iter()
        .filter(|tx| !is_coinbase(tx))
        .map(|tx| tx.inputs.len())
        .sum();
    keys_out.clear();
    keys_out.reserve(est);

    // Build a rolling set of non-coinbase txids seen so far to detect intra-block spends.
    // Previously used `(1..spending_idx).any(|j| tx_ids[j] == h)` — O(txs) per input,
    // O(txs² × inputs) total. With 2000-txn blocks at h=470k that is ~4M comparisons per
    // block just for filtering. A FxHashSet reduces this to O(txs + inputs) overall.
    let mut prior_non_cb_txids: rustc_hash::FxHashSet<Hash> =
        rustc_hash::FxHashSet::with_capacity_and_hasher(
            block.transactions.len(),
            Default::default(),
        );

    let mut filtered = 0usize;
    for (spending_idx, tx) in block.transactions.iter().enumerate() {
        if is_coinbase(tx) {
            continue;
        }
        for input in tx.inputs.iter() {
            let h = input.prevout.hash;
            if prior_non_cb_txids.contains(&h) {
                filtered += 1;
            } else {
                keys_out.push(outpoint_to_key(&input.prevout));
            }
        }
        // Add this tx's id AFTER processing its inputs so it can't filter itself.
        // tx_ids is 1-indexed non-coinbase (index 0 = coinbase); map via spending_idx.
        if spending_idx < tx_ids.len() {
            prior_non_cb_txids.insert(tx_ids[spending_idx]);
        }
    }
    filtered
}

/// One `compute_block_tx_ids` + filtered keys (reuses `tx_ids_buf`).
pub fn block_input_keys_and_tx_ids_filtered(
    block: &Block,
    tx_ids_buf: &mut Vec<Hash>,
    keys_out: &mut Vec<OutPointKey>,
) -> usize {
    use blvm_protocol::block::compute_block_tx_ids_into;
    compute_block_tx_ids_into(block, tx_ids_buf);
    block_input_keys_into_filtered_with_tx_ids(block, tx_ids_buf, keys_out)
}

/// Zero-copy `FlatBlock` variant of [`block_input_keys_and_tx_ids_filtered`].
pub fn flat_block_input_keys_and_tx_ids_filtered(
    flat: &blvm_primitives::FlatBlock,
    tx_ids_buf: &mut Vec<Hash>,
    keys_out: &mut Vec<OutPointKey>,
) -> usize {
    tx_ids_buf.clear();
    tx_ids_buf.extend(flat.compute_tx_ids());
    keys_out.clear();
    let tx_count = flat.tx_count();
    if tx_count <= 1 {
        return 0;
    }
    let mut prior_non_cb_txids: rustc_hash::FxHashSet<Hash> =
        rustc_hash::FxHashSet::with_capacity_and_hasher(tx_count, Default::default());
    let mut filtered = 0usize;
    for (idx, tx) in flat.txs().enumerate().skip(1) {
        for input in tx.inputs() {
            let prev = input.prevout();
            if prior_non_cb_txids.contains(&prev.hash) {
                filtered += 1;
            } else {
                keys_out.push(outpoint_to_key(&prev));
            }
        }
        if idx < tx_ids_buf.len() {
            prior_non_cb_txids.insert(tx_ids_buf[idx]);
        }
    }
    filtered
}

/// Engine-mode variant: only compute tx_ids (keys are not needed when the age-tiered engine
/// owns UTXO resolution). Avoids iterating all inputs a second time for key extraction.
pub fn compute_tx_ids_only(block: &Block, tx_ids_buf: &mut Vec<Hash>) {
    use blvm_protocol::block::compute_block_tx_ids_into;
    compute_block_tx_ids_into(block, tx_ids_buf);
}

pub fn block_input_keys_into_filtered(block: &Block, keys_out: &mut Vec<OutPointKey>) -> usize {
    use blvm_protocol::block::compute_block_tx_ids;
    let tx_ids = compute_block_tx_ids(block);
    block_input_keys_into_filtered_with_tx_ids(block, &tx_ids, keys_out)
}

/// Pre-computed sync batch for disk persistence. Applied by IbdUtxoStore::apply_sync_batch.
/// Inserts hold Arc<UTXO> to avoid clone in IBD v2 apply_sync_batch hot path.
pub struct SyncBatch {
    pub deletes: Vec<OutPointKey>,
    pub inserts: Vec<(OutPointKey, Arc<UTXO>)>,
    pub total_delta: isize,
}

/// Flush a batch of UTXO operations to disk. Splits into chunks of MAX_BATCH_OPS. Used by IbdUtxoStore.
pub fn flush_batch_to_disk(
    batch: &[(OutPointKey, PendingValue)],
    disk: &dyn Tree,
    codec: crate::storage::utxo_value_codec::ValueCodec,
) -> Result<usize> {
    if batch.is_empty() {
        return Ok(0);
    }
    let mut total_flushed = 0;
    for chunk in batch.chunks(MAX_BATCH_OPS) {
        let mut b = disk.batch()?;
        for (key, value_opt) in chunk {
            match value_opt {
                Some(arc) => {
                    let ser_buf = crate::storage::utxo_value_codec::encode_utxo_with_codec(
                        codec,
                        arc.as_ref(),
                    )?;
                    b.put(key.as_slice(), ser_buf.as_slice());
                }
                None => b.delete(key.as_slice()),
            }
        }
        b.commit()?;
        total_flushed += chunk.len();
    }
    debug!(
        "flush_batch_to_disk: flushed {} operations to disk",
        total_flushed
    );
    Ok(total_flushed)
}

#[cfg(all(test, feature = "heed3"))]
mod heed3_load_tests {
    use super::*;
    use crate::storage::database::{Database, DatabaseBackend, Tree, create_database};
    use crate::storage::rkyv_codec::{access_utxo, utxo_from_archived};
    use crate::storage::utxo_value_codec::{ValueCodec, encode_utxo_with_codec};
    use blvm_protocol::types::{OutPoint, UTXO};
    use std::sync::Arc;
    use tempfile::TempDir;

    #[test]
    fn load_keys_from_disk_heed3_zero_copy_matches_owned_path() {
        let temp_dir = TempDir::new().unwrap();
        let db: Arc<dyn Database> =
            Arc::from(create_database(temp_dir.path(), DatabaseBackend::Heed3, None).unwrap());
        let tree: Arc<dyn Tree> = Arc::from(db.open_tree("ibd_utxos").unwrap());

        let mut keys = Vec::new();
        for i in 0..64u64 {
            let op = OutPoint {
                hash: [i as u8; 32],
                index: 1,
            };
            let key = outpoint_to_key(&op);
            let utxo = UTXO {
                value: (i as i64) * 500,
                script_pubkey: vec![0x51, (i & 0xff) as u8].into(),
                height: i,
                is_coinbase: false,
            };
            tree.insert(
                &key,
                &encode_utxo_with_codec(ValueCodec::Rkyv, &utxo).unwrap(),
            )
            .unwrap();
            keys.push(key);
        }

        let (zc_map, _) =
            load_keys_from_disk(Arc::clone(&tree), keys.clone(), ValueCodec::Rkyv).unwrap();
        assert_eq!(zc_map.len(), 64);

        let owned = tree
            .get_many_no_cache(&keys.iter().map(|k| k.as_slice()).collect::<Vec<_>>())
            .unwrap();
        for (key, opt) in keys.iter().zip(owned) {
            let zc = zc_map.get(key).expect("zero-copy map missing key");
            let data = opt.expect("owned get missing key");
            let archived = access_utxo(&data).unwrap();
            let from_owned = utxo_from_archived(archived);
            assert_eq!(*zc, from_owned);
        }
    }
}
