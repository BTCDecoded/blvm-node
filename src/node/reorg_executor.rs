//! Chain reorganization: disconnect/connect via `blvm-consensus` and persist results.

use crate::node::chain_selector::should_activate_over_active_tip;
use crate::node::event_publisher::EventPublisher;
use crate::storage::Storage;
use crate::storage::blockstore::BlockStore;
use crate::storage::database::Tree;
use crate::storage::disk_utxo::outpoint_to_key;
use crate::storage::utxo_value_codec::{
    ValueCodec, decode_utxo_with_codec, encode_utxo_with_codec,
};
use crate::utils::current_timestamp;
use anyhow::{Context, Result};
use blvm_consensus::reorganization::{BlockUndoLog, reorganize_chain_with_witnesses};
use blvm_consensus::types::{BlockHeader, Network};
use blvm_protocol::segwit::Witness;
use blvm_protocol::{BitcoinProtocolEngine, Block, Hash, UtxoSet};
use std::collections::HashMap;
use std::sync::Arc;
use tracing::{info, warn};

fn protocol_network(protocol: &BitcoinProtocolEngine) -> Network {
    protocol.get_protocol_version().consensus_network()
}

fn load_reorg_block(blockstore: &BlockStore, hash: &Hash) -> Result<Block> {
    blockstore
        .get_block(hash)?
        .or_else(|| crate::storage::basic_filter::known_genesis_block(hash))
        .with_context(|| format!("missing block {hash:?} for reorg"))
}

/// Point-read the inputs a connect will spend. Coins the disconnect undo restores
/// are not in the snapshot; the reorg inserts those from the undo log.
pub(crate) fn read_snapshot_inputs(
    tree: &dyn Tree,
    codec: ValueCodec,
    blocks: &[Block],
    utxo_set: &mut UtxoSet,
) -> Result<usize> {
    let mut loaded = 0usize;
    for block in blocks {
        for tx in block.transactions.iter() {
            if blvm_consensus::transaction::is_coinbase(tx) {
                continue;
            }
            for input in tx.inputs.iter() {
                if utxo_set.contains_key(&input.prevout) {
                    continue;
                }
                let key = outpoint_to_key(&input.prevout);
                let Some(bytes) = tree.get(&key)? else {
                    continue;
                };
                let utxo = decode_utxo_with_codec(codec, &bytes)?;
                utxo_set.insert(input.prevout, Arc::new(utxo));
                loaded += 1;
            }
        }
    }
    Ok(loaded)
}

/// Load at most eight disconnect bodies, apply their undo to `tree`, and drop the bodies.
pub(crate) fn apply_disconnect_window(
    blockstore: &BlockStore,
    tree: &dyn Tree,
    codec: ValueCodec,
    hashes_tip_first: &[Hash],
    muhash: Option<&mut blvm_muhash::MuHash3072>,
) -> Result<Vec<BlockUndoLog>> {
    if hashes_tip_first.is_empty() {
        return Ok(Vec::new());
    }
    if hashes_tip_first.len() > DISCONNECT_BODY_WINDOW {
        anyhow::bail!("disconnect window holds at most {DISCONNECT_BODY_WINDOW} bodies");
    }
    let mut undos = Vec::with_capacity(hashes_tip_first.len());
    for hash in hashes_tip_first {
        let _body = load_reorg_block(blockstore, hash)?;
        let undo = blockstore
            .get_undo_log(hash)?
            .with_context(|| format!("missing undo for disconnected {}", hex::encode(hash)))?;
        undos.push(undo);
    }
    let refs: Vec<&BlockUndoLog> = undos.iter().collect();
    commit_utxo_snapshot_delta(tree, codec, &refs, &[], None, muhash)?;
    Ok(undos)
}

/// Write back coins a failed reorg already disconnected. `tip_first` is the order they were applied.
pub(crate) fn restore_disconnected_coins(
    tree: &dyn Tree,
    codec: ValueCodec,
    tip_first: &[BlockUndoLog],
    muhash: Option<&mut blvm_muhash::MuHash3072>,
) -> Result<()> {
    if tip_first.is_empty() {
        return Ok(());
    }
    let low_to_high: Vec<&BlockUndoLog> = tip_first.iter().rev().collect();
    commit_utxo_snapshot_delta(tree, codec, &[], &low_to_high, None, muhash)?;
    Ok(())
}

fn abort_disconnected_reorg(
    storage: &Storage,
    tree: &dyn Tree,
    codec: ValueCodec,
    disconnected_undos: &[BlockUndoLog],
    mut live_muhash: Option<&mut blvm_muhash::MuHash3072>,
    chain_view_held: bool,
) -> Result<()> {
    restore_disconnected_coins(tree, codec, disconnected_undos, live_muhash.as_deref_mut())?;
    storage.note_chain_coins_changed();
    if chain_view_held {
        crate::node::chain_view::clear();
    }
    let restored: Vec<&BlockUndoLog> = disconnected_undos.iter().rev().collect();
    record_snapshot_coin_delta(storage, snapshot_batch_coin_delta(&[], &restored), None)?;
    storage.chain().clear_export_count_before_reorg()?;
    if let Some(mh) = live_muhash {
        storage
            .chain()
            .persist_ibd_utxo_muhash_running_only(&mh.serialize_running_state())?;
    }
    clear_reorg_markers(tree);
    Ok(())
}

/// Drop the in-flight reorg markers after coins and the running MuHash are restored.
fn clear_reorg_markers(tree: &dyn Tree) {
    let _ = tree.remove(SNAPSHOT_REORG_JOURNAL_KEY);
    let _ = tree.remove(SNAPSHOT_MUHASH_KEY);
    let _ = tree.remove(SNAPSHOT_REORG_ROLLBACK_KEY);
}

struct ConnectedReorgRollback {
    connect_committed: bool,
    connect_delta_recorded: bool,
    muhash_persisted: bool,
    memory_utxo_stored: bool,
    original_tip_height: u64,
}

/// Undo a reorg that connected the candidate chain and then failed before the tip moved.
fn abort_connected_reorg(
    storage: &Storage,
    live_tree: Option<&Arc<dyn Tree>>,
    codec: ValueCodec,
    disconnected_undos: &[BlockUndoLog],
    connect_low_to_high: &[&BlockUndoLog],
    rollback: ConnectedReorgRollback,
    live_muhash: Option<&mut blvm_muhash::MuHash3072>,
    chain_view_held: bool,
    utxo_set: &mut UtxoSet,
    utxo_backup: UtxoSet,
) -> Result<()> {
    *utxo_set = utxo_backup;
    if rollback.memory_utxo_stored {
        storage.utxos().store_utxo_set(utxo_set)?;
    }
    if let Some(tree) = live_tree {
        let mut muhash = live_muhash;
        if rollback.connect_committed && !connect_low_to_high.is_empty() {
            let tip_first: Vec<&BlockUndoLog> = connect_low_to_high.iter().rev().copied().collect();
            commit_utxo_snapshot_delta(
                tree.as_ref(),
                codec,
                &tip_first,
                &[],
                None,
                muhash.as_deref_mut(),
            )?;
            storage.note_chain_coins_changed();
            if rollback.connect_delta_recorded {
                record_snapshot_coin_delta(
                    storage,
                    snapshot_batch_coin_delta(&tip_first, &[]),
                    Some(rollback.original_tip_height),
                )?;
            }
        }
        abort_disconnected_reorg(
            storage,
            tree.as_ref(),
            codec,
            disconnected_undos,
            muhash.as_deref_mut(),
            chain_view_held,
        )?;
        if rollback.muhash_persisted
            && let Some(mh) = muhash.as_deref()
        {
            storage
                .chain()
                .persist_ibd_utxo_muhash_running_only(&mh.serialize_running_state())?;
        }
        let _ = tree.remove(SNAPSHOT_REORG_JOURNAL_KEY);
        let _ = tree.remove(SNAPSHOT_MUHASH_KEY);
        let _ = tree.remove(SNAPSHOT_REORG_ROLLBACK_KEY);
    } else if chain_view_held {
        crate::node::chain_view::clear();
    }
    Ok(())
}

/// Where a reorg or connect reads coins when the in-memory set is empty.
///
/// An IBD export height means the coins live in the snapshot. The chainstate
/// table was never that set. Loading it and writing the reorg's fragment back
/// replaces the database with the coins this fork happened to touch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DiskUtxoSource {
    Snapshot,
    ChainTable,
    MissingSnapshot,
}

pub(crate) fn disk_utxo_source(snapshot_open: bool, export_height_set: bool) -> DiskUtxoSource {
    if snapshot_open {
        DiskUtxoSource::Snapshot
    } else if export_height_set {
        DiskUtxoSource::MissingSnapshot
    } else {
        DiskUtxoSource::ChainTable
    }
}

/// Disconnect bodies held at once while undo is applied to the open store.
pub(crate) const DISCONNECT_BODY_WINDOW: usize = 8;

/// Tip-first hashes, split so each slice is at most [`DISCONNECT_BODY_WINDOW`] bodies.
pub(crate) fn disconnect_body_windows<T>(tip_first: &[T]) -> Vec<&[T]> {
    tip_first.chunks(DISCONNECT_BODY_WINDOW).collect()
}

/// Not an outpoint. Scanners that require a 40-byte key skip it.
pub(crate) const SNAPSHOT_REORG_JOURNAL_KEY: &[u8] = b"blvm-reorg-journal";
/// Pre-images of coins a disconnect batch removed. Startup restores them when the connect batch never committed.
pub(crate) const SNAPSHOT_REORG_ROLLBACK_KEY: &[u8] = b"blvm-reorg-rollback";
/// Running MuHash after this batch. Startup copies it into chainstate.
pub(crate) const SNAPSHOT_MUHASH_KEY: &[u8] = b"blvm-muhash-running";

pub(crate) fn encode_reorg_journal(height: u64, tip: &Hash) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(40);
    bytes.extend_from_slice(&height.to_be_bytes());
    bytes.extend_from_slice(tip);
    bytes
}

fn encode_rollback(
    prior_muhash: Option<&[u8]>,
    coins: &HashMap<[u8; 40], Option<Vec<u8>>>,
) -> Vec<u8> {
    let mut out = Vec::new();
    match prior_muhash {
        Some(bytes) => {
            out.push(1);
            out.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
            out.extend_from_slice(bytes);
        }
        None => out.push(0),
    }
    out.extend_from_slice(&(coins.len() as u32).to_le_bytes());
    for (key, value) in coins {
        out.extend_from_slice(key);
        match value {
            None => out.push(0),
            Some(bytes) => {
                out.push(1);
                out.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
                out.extend_from_slice(bytes);
            }
        }
    }
    out
}

fn decode_rollback(bytes: &[u8]) -> Option<(Option<Vec<u8>>, HashMap<[u8; 40], Option<Vec<u8>>>)> {
    let mut index = 0usize;
    let flag = *bytes.get(index)?;
    index += 1;
    let prior = if flag == 1 {
        let len = u32::from_le_bytes(bytes.get(index..index + 4)?.try_into().ok()?) as usize;
        index += 4;
        let slice = bytes.get(index..index + len)?.to_vec();
        index += len;
        Some(slice)
    } else if flag == 0 {
        None
    } else {
        return None;
    };
    let count = u32::from_le_bytes(bytes.get(index..index + 4)?.try_into().ok()?) as usize;
    index += 4;
    let mut coins = HashMap::with_capacity(count);
    for _ in 0..count {
        let mut key = [0u8; 40];
        key.copy_from_slice(bytes.get(index..index + 40)?);
        index += 40;
        let present = *bytes.get(index)?;
        index += 1;
        let value = if present == 1 {
            let len = u32::from_le_bytes(bytes.get(index..index + 4)?.try_into().ok()?) as usize;
            index += 4;
            let slice = bytes.get(index..index + len)?.to_vec();
            index += len;
            Some(slice)
        } else if present == 0 {
            None
        } else {
            return None;
        };
        coins.insert(key, value);
    }
    Some((prior, coins))
}

pub(crate) fn parse_reorg_journal(bytes: &[u8]) -> Option<(u64, Hash)> {
    if bytes.len() != 40 {
        return None;
    }
    let mut height = [0u8; 8];
    height.copy_from_slice(&bytes[..8]);
    let mut tip = [0u8; 32];
    tip.copy_from_slice(&bytes[8..]);
    Some((u64::from_be_bytes(height), tip))
}

/// Last write wins. Disconnect is tip-first; connect is ancestor-to-tip.
/// `None` deletes the row. `Some` inserts it. One batch, so a crash does not
/// leave a half-applied fork. The journal and the MuHash bytes are in that
/// same batch. Startup finishes the tip move if the process dies before it.
pub(crate) fn commit_utxo_snapshot_delta(
    tree: &dyn Tree,
    codec: ValueCodec,
    disconnect_tip_first: &[&BlockUndoLog],
    connect_low_to_high: &[&BlockUndoLog],
    journal_tip: Option<(u64, Hash)>,
    muhash: Option<&mut blvm_muhash::MuHash3072>,
) -> Result<usize> {
    commit_snapshot_delta_with(
        tree,
        codec,
        disconnect_tip_first,
        connect_low_to_high,
        journal_tip,
        muhash,
        None,
    )
}

/// [`commit_utxo_snapshot_delta`] with one more record in the same batch.
fn commit_snapshot_delta_with(
    tree: &dyn Tree,
    codec: ValueCodec,
    disconnect_tip_first: &[&BlockUndoLog],
    connect_low_to_high: &[&BlockUndoLog],
    journal_tip: Option<(u64, Hash)>,
    mut muhash: Option<&mut blvm_muhash::MuHash3072>,
    extra: Option<(&[u8], &[u8])>,
) -> Result<usize> {
    use crate::storage::ibd_engine::types::is_provably_unspendable;

    let mut net: HashMap<[u8; 40], Option<Vec<u8>>> = HashMap::new();
    for undo in disconnect_tip_first {
        for entry in &undo.entries {
            let key = outpoint_to_key(&entry.outpoint);
            if entry
                .new_utxo
                .as_ref()
                .is_some_and(|u| !is_provably_unspendable(&u.script_pubkey))
            {
                net.insert(key, None);
            }
            if let Some(previous) = &entry.previous_utxo
                && !is_provably_unspendable(&previous.script_pubkey)
            {
                net.insert(key, Some(encode_utxo_with_codec(codec, previous)?));
            }
        }
    }
    for undo in connect_low_to_high {
        for entry in undo.entries.iter().rev() {
            let key = outpoint_to_key(&entry.outpoint);
            if entry
                .previous_utxo
                .as_ref()
                .is_some_and(|u| !is_provably_unspendable(&u.script_pubkey))
            {
                net.insert(key, None);
            }
            if let Some(created) = &entry.new_utxo
                && !is_provably_unspendable(&created.script_pubkey)
            {
                net.insert(key, Some(encode_utxo_with_codec(codec, created)?));
            }
        }
    }
    let count = net.len();
    let prior_muhash = muhash.as_ref().map(|mh| mh.serialize_running_state());
    if let Some(mh) = muhash.as_mut() {
        for (key, value) in &net {
            let outpoint = crate::storage::disk_utxo::key_to_outpoint(key);
            if let Some(old) = tree.get(key)? {
                let utxo = decode_utxo_with_codec(codec, &old)?;
                crate::storage::ibd_utxo_muhash::apply_snapshot_coin(mh, &outpoint, &utxo, false);
            }
            if let Some(bytes) = value {
                let utxo = decode_utxo_with_codec(codec, bytes)?;
                crate::storage::ibd_utxo_muhash::apply_snapshot_coin(mh, &outpoint, &utxo, true);
            }
        }
    }
    let mut batch = tree.batch()?;
    if let Some((key, value)) = extra {
        batch.put(key, value);
    }
    for (key, value) in &net {
        match value {
            None => batch.delete(key),
            Some(bytes) => batch.put(key, bytes),
        }
    }
    if let Some((height, tip)) = journal_tip {
        batch.put(
            SNAPSHOT_REORG_JOURNAL_KEY,
            &encode_reorg_journal(height, &tip),
        );
    }
    let pure_disconnect =
        !disconnect_tip_first.is_empty() && connect_low_to_high.is_empty() && journal_tip.is_none();
    if pure_disconnect {
        let mut coins = HashMap::new();
        let mut kept_muhash = None;
        if let Some(existing) = tree.get(SNAPSHOT_REORG_ROLLBACK_KEY)?
            && let Some((prior, saved)) = decode_rollback(&existing)
        {
            coins = saved;
            kept_muhash = prior;
        }
        if kept_muhash.is_none() {
            kept_muhash = prior_muhash.map(|bytes| bytes.to_vec());
        }
        for key in net.keys() {
            if !coins.contains_key(key) {
                coins.insert(*key, tree.get(key)?);
            }
        }
        batch.put(
            SNAPSHOT_REORG_ROLLBACK_KEY,
            &encode_rollback(kept_muhash.as_deref(), &coins),
        );
    } else if !connect_low_to_high.is_empty() || journal_tip.is_some() {
        batch.delete(SNAPSHOT_REORG_ROLLBACK_KEY);
    }
    let muhash_bytes = muhash.map(|mh| mh.serialize_running_state());
    if let Some(bytes) = muhash_bytes.as_ref() {
        batch.put(SNAPSHOT_MUHASH_KEY, bytes);
    }
    batch.commit()?;
    Ok(count)
}

pub(crate) fn note_snapshot_height(storage: &Storage, height: u64) -> Result<()> {
    storage.chain().set_utxo_watermark(height)?;
    storage.chain().persist_engine_export_height(height)?;
    align_snapshot_slot_height(storage, height)?;
    Ok(())
}

/// Record the snapshot height exactly, including a lower one.
///
/// [`note_snapshot_height`] only advances. Invalidate and a shorter reorg move
/// the tip down, and the next resume treats a higher watermark as a checkpoint
/// from blocks the store does not have.
pub(crate) fn rewind_snapshot_height(storage: &Storage, height: u64) -> Result<()> {
    storage.chain().force_set_ibd_utxo_watermark(height)?;
    storage.chain().force_set_engine_export_height(height)?;
    align_snapshot_slot_height(storage, height)?;
    Ok(())
}

/// Net coins a connect applies: new outputs minus spent ones, after replacements collapse.
///
/// Same last-write rule as [`commit_utxo_snapshot_delta`]. Disconnecting a block is the
/// negation of connecting its undo.
pub(crate) fn snapshot_connect_coin_delta(logs_low_to_high: &[&BlockUndoLog]) -> i64 {
    use crate::storage::ibd_engine::types::is_provably_unspendable;

    let mut net: HashMap<[u8; 40], (bool, bool)> = HashMap::new();
    for undo in logs_low_to_high {
        for entry in undo.entries.iter().rev() {
            let new_spendable = entry
                .new_utxo
                .as_ref()
                .is_some_and(|u| !is_provably_unspendable(&u.script_pubkey));
            let prev_spendable = entry
                .previous_utxo
                .as_ref()
                .is_some_and(|u| !is_provably_unspendable(&u.script_pubkey));
            let present = if new_spendable {
                true
            } else if prev_spendable {
                false
            } else {
                continue;
            };
            let key = outpoint_to_key(&entry.outpoint);
            net.entry(key)
                .and_modify(|(_, ends_present)| *ends_present = present)
                .or_insert((prev_spendable, present));
        }
    }
    net.values()
        .map(|(existed, present)| match (existed, present) {
            (false, true) => 1,
            (true, false) => -1,
            _ => 0,
        })
        .sum()
}

pub(crate) fn snapshot_batch_coin_delta(
    disconnect_tip_first: &[&BlockUndoLog],
    connect_low_to_high: &[&BlockUndoLog],
) -> i64 {
    let mut delta = 0i64;
    for undo in disconnect_tip_first {
        delta -= snapshot_connect_coin_delta(&[undo]);
    }
    delta += snapshot_connect_coin_delta(connect_low_to_high);
    delta
}

pub(crate) fn record_snapshot_coin_delta(
    storage: &Storage,
    delta: i64,
    through_height: Option<u64>,
) -> Result<()> {
    storage
        .chain()
        .add_engine_export_utxo_count(delta, through_height)
}

/// Heights whose connects rewrote the snapshot after the export count was stored.
///
/// The baseline is the count's covered height when that field exists, and the
/// slot height for a checkpoint written before it did. A gap wider than 64
/// blocks is not the one-block label move this repairs.
pub(crate) fn unrecorded_snapshot_heights(
    slot_height: u64,
    export_height: u64,
) -> Option<std::ops::RangeInclusive<u64>> {
    if slot_height == 0 || export_height <= slot_height {
        return None;
    }
    let gap = export_height - slot_height;
    if gap > 64 {
        return None;
    }
    Some((slot_height + 1)..=export_height)
}

fn export_count_baseline(storage: &Storage) -> u64 {
    let covered = storage
        .chain()
        .get_engine_export_count_height()
        .unwrap_or(0);
    if covered > 0 {
        return covered;
    }
    let slot = storage.chain().get_engine_ckpt_slot().unwrap_or(0);
    storage
        .chain()
        .get_engine_ckpt_slot_height(slot)
        .unwrap_or(0)
}

/// `None` when the gap is absent or an undo is missing. `Some(0)` is a real
/// block that created as many coins as it spent.
pub(crate) fn unrecorded_connect_net(storage: &Storage, export_height: u64) -> Result<Option<i64>> {
    #[cfg(not(feature = "production"))]
    {
        let _ = (storage, export_height);
        return Ok(None);
    }
    #[cfg(feature = "production")]
    {
        let Some(heights) =
            unrecorded_snapshot_heights(export_count_baseline(storage), export_height)
        else {
            return Ok(None);
        };
        let mut net = 0i64;
        for height in heights {
            let Some(hash) = crate::node::reliability_decisions::connect_gap_read(
                storage.blocks().get_hash_by_height(height),
            )?
            else {
                return Ok(None);
            };
            let Some(undo) = crate::node::reliability_decisions::connect_gap_read(
                storage.blocks().get_undo_log(&hash),
            )?
            else {
                return Ok(None);
            };
            net += snapshot_connect_coin_delta(&[&undo]);
        }
        Ok(Some(net))
    }
}

pub(crate) fn export_count_including_unrecorded_connects(
    storage: &Storage,
    export_height: u64,
    stored_count: u64,
) -> Result<u64> {
    Ok(match unrecorded_connect_net(storage, export_height)? {
        Some(net) => (stored_count as i64).saturating_add(net).max(0) as u64,
        None => stored_count,
    })
}

fn include_unrecorded_connects(storage: &Storage, height: u64) -> Result<()> {
    let Some(net) = unrecorded_connect_net(storage, height)? else {
        return Ok(());
    };
    record_snapshot_coin_delta(storage, net, Some(height))
}

fn align_snapshot_slot_height(storage: &Storage, height: u64) -> Result<()> {
    let slot = storage.chain().get_engine_ckpt_slot().unwrap_or(0);
    let covered = storage
        .chain()
        .get_engine_export_count_height()
        .unwrap_or(0);
    // A journal finish must not move the slot past blocks the count does not
    // include. That would hide the gap from the next seed.
    let slot_height = if covered > 0 && height > covered {
        covered
    } else {
        height
    };
    storage
        .chain()
        .set_engine_ckpt_slot_height(slot, slot_height)
}

/// Invalidation committed with a coin batch. Startup finishes it.
const INVALIDATION_JOURNAL_KEY: &[u8] = b"blvm-invalidate-journal";

struct InvalidationJournal {
    new_height: u64,
    new_tip: Hash,
    snapshot: bool,
    count: Option<u64>,
    /// Disconnected blocks, tip first.
    disconnected: Vec<Hash>,
}

impl InvalidationJournal {
    fn encode(&self) -> Vec<u8> {
        let mut out = encode_reorg_journal(self.new_height, &self.new_tip);
        out.push(u8::from(self.snapshot));
        out.push(u8::from(self.count.is_some()));
        out.extend_from_slice(&self.count.unwrap_or(0).to_be_bytes());
        for hash in &self.disconnected {
            out.extend_from_slice(hash);
        }
        out
    }

    fn decode(bytes: &[u8]) -> Option<Self> {
        let (new_height, new_tip) = parse_reorg_journal(bytes.get(..40)?)?;
        let snapshot = *bytes.get(40)? != 0;
        let has_count = *bytes.get(41)? != 0;
        let count = u64::from_be_bytes(bytes.get(42..50)?.try_into().ok()?);
        let rest = &bytes[50..];
        if !rest.len().is_multiple_of(32) {
            return None;
        }
        let disconnected = rest
            .chunks_exact(32)
            .map(|chunk| {
                let mut hash = [0u8; 32];
                hash.copy_from_slice(chunk);
                hash
            })
            .collect();
        Some(Self {
            new_height,
            new_tip,
            snapshot,
            count: has_count.then_some(count),
            disconnected,
        })
    }
}

/// Undo `disconnected` (tip first) and move the tip to `new_tip`.
///
/// The coin changes, the MuHash, and a journal naming every disconnected block
/// commit in one batch. A crash after that batch is finished by
/// [`recover_snapshot_commit`], so the coins and the tip cannot disagree.
pub(crate) fn commit_invalidation(
    storage: &Storage,
    disconnected: &[Hash],
    new_height: u64,
    new_tip: Hash,
) -> Result<()> {
    let blockstore = storage.blocks();
    let (tree, journal) = commit_invalidation_coins(storage, disconnected, new_height, new_tip)?;
    recover_if_snapshot_step_failed(
        finish_invalidation(storage, &blockstore, tree.as_ref(), &journal),
        || recover_snapshot_commit(storage, &blockstore),
    )?;
    crate::storage::basic_filter_index::chain_rewound(storage);
    Ok(())
}

fn commit_invalidation_coins(
    storage: &Storage,
    disconnected: &[Hash],
    new_height: u64,
    new_tip: Hash,
) -> Result<(std::sync::Arc<dyn Tree>, InvalidationJournal)> {
    let blockstore = storage.blocks();
    let undos = disconnected
        .iter()
        .map(|hash| {
            blockstore
                .get_undo_log(hash)?
                .context("missing undo log for invalidated block")
        })
        .collect::<Result<Vec<_>>>()?;
    let refs: Vec<&BlockUndoLog> = undos.iter().collect();
    let old_height = new_height + disconnected.len() as u64;

    let snapshot = storage.open_engine_resume_snapshot()?;
    let mut journal = InvalidationJournal {
        new_height,
        new_tip,
        snapshot: snapshot.is_some(),
        count: None,
        disconnected: disconnected.to_vec(),
    };
    let tree = if let Some((_, tree)) = snapshot {
        if let Some(stored) = storage.chain().get_engine_export_utxo_count()?
            && stored > 0
        {
            let current = export_count_including_unrecorded_connects(storage, old_height, stored)?;
            let delta = snapshot_batch_coin_delta(&refs, &[]);
            journal.count = Some((current as i64).saturating_add(delta).max(0) as u64);
        }
        let mut muhash = running_hash_from_read(storage.chain().get_ibd_utxo_muhash_running())?
            .map(|bytes| blvm_muhash::MuHash3072::deserialize_running_state(&bytes));
        commit_snapshot_delta_with(
            tree.as_ref(),
            storage.utxo_value_codec(),
            &refs,
            &[],
            Some((new_height, new_tip)),
            muhash.as_mut(),
            Some((INVALIDATION_JOURNAL_KEY, &journal.encode())),
        )?;
        tree
    } else {
        let mut ops = Vec::new();
        for undo in &undos {
            for entry in &undo.entries {
                if entry.new_utxo.is_some() {
                    ops.push((&entry.outpoint, None));
                }
                if let Some(prev) = &entry.previous_utxo
                    && !crate::storage::ibd_engine::types::is_provably_unspendable(
                        &prev.script_pubkey,
                    )
                {
                    ops.push((&entry.outpoint, Some(prev.as_ref())));
                }
            }
        }
        storage.utxos().commit_outpoint_batch_with(
            &ops,
            Some((INVALIDATION_JOURNAL_KEY, &journal.encode())),
        )?;
        storage.utxos().utxo_tree()
    };
    Ok((tree, journal))
}

/// Every step here can run again after an interruption.
fn finish_invalidation(
    storage: &Storage,
    blockstore: &BlockStore,
    tree: &dyn Tree,
    journal: &InvalidationJournal,
) -> Result<()> {
    let chain = storage.chain();
    if let Some(count) = journal.count {
        chain.force_set_engine_export_utxo_count_through(count, journal.new_height)?;
    }
    if chain.get_tip_hash()? != Some(journal.new_tip) {
        let header = blockstore
            .get_header(&journal.new_tip)?
            .context("missing parent header for invalidated block")?;
        chain.update_tip(&journal.new_tip, &header, journal.new_height)?;
    }
    for (offset, hash) in journal.disconnected.iter().rev().enumerate() {
        let height = journal.new_height + 1 + offset as u64;
        if blockstore.get_hash_by_height(height)?.as_ref() == Some(hash) {
            blockstore.clear_height_index(height)?;
        }
        chain.mark_invalid(hash)?;
    }
    unindex_disconnected_blocks(storage, blockstore, &journal.disconnected)?;
    if journal.snapshot {
        rewind_snapshot_height(storage, journal.new_height)?;
        // Rewinding to genesis drops the running MuHash.
        if journal.new_height > 0
            && let Some(bytes) = tree.get(SNAPSHOT_MUHASH_KEY)?
            && let Ok(running) =
                <[u8; blvm_muhash::MUHASH_RUNNING_STATE_BYTES]>::try_from(bytes.as_slice())
        {
            chain.persist_ibd_utxo_muhash_running_only(&running)?;
        }
    }
    let mut batch = tree.batch()?;
    batch.delete(INVALIDATION_JOURNAL_KEY);
    batch.delete(SNAPSHOT_REORG_JOURNAL_KEY);
    batch.delete(SNAPSHOT_MUHASH_KEY);
    batch.commit()
}

/// Finish a snapshot commit whose tip update did not reach disk.
///
/// The journal is written in the same batch as the coin delta. A crash after
/// that batch and before `update_tip` leaves the new coins under the old tip.
/// Replaying the reorg would then look up coins that are already spent.
pub(crate) fn recover_snapshot_commit(storage: &Storage, blockstore: &BlockStore) -> Result<()> {
    let tree = if let Some((_, tree)) = storage.open_engine_resume_snapshot()? {
        tree
    } else {
        storage.utxos().utxo_tree()
    };
    if let Some(raw) = tree.get(INVALIDATION_JOURNAL_KEY)? {
        let journal =
            InvalidationJournal::decode(&raw).context("unreadable invalidation journal")?;
        finish_invalidation(storage, blockstore, tree.as_ref(), &journal)?;
        info!(
            "[REORG] finished committed invalidation at height {}",
            journal.new_height
        );
        return Ok(());
    }
    if let Some(raw) = tree.get(SNAPSHOT_REORG_ROLLBACK_KEY)? {
        let connect_finished = tree.get(SNAPSHOT_REORG_JOURNAL_KEY)?.is_some();
        if !connect_finished {
            if let Some((prior_muhash, coins)) = decode_rollback(&raw) {
                let mut batch = tree.batch()?;
                for (key, value) in &coins {
                    match value {
                        None => batch.delete(key),
                        Some(bytes) => batch.put(key, bytes),
                    }
                }
                batch.delete(SNAPSHOT_REORG_ROLLBACK_KEY);
                batch.delete(SNAPSHOT_MUHASH_KEY);
                batch.commit()?;
                if let Some(count) = storage.chain().take_export_count_before_reorg()? {
                    storage.chain().force_set_engine_export_utxo_count(count)?;
                }
                if let Some(bytes) = prior_muhash
                    && bytes.len() == blvm_muhash::MUHASH_RUNNING_STATE_BYTES
                {
                    let mut running = [0u8; blvm_muhash::MUHASH_RUNNING_STATE_BYTES];
                    running.copy_from_slice(&bytes);
                    storage
                        .chain()
                        .persist_ibd_utxo_muhash_running_only(&running)?;
                }
            } else {
                tree.remove(SNAPSHOT_REORG_ROLLBACK_KEY)?;
            }
        } else {
            tree.remove(SNAPSHOT_REORG_ROLLBACK_KEY)?;
        }
    }
    if let Some(bytes) = tree.get(SNAPSHOT_MUHASH_KEY)? {
        if bytes.len() == blvm_muhash::MUHASH_RUNNING_STATE_BYTES {
            let mut running = [0u8; blvm_muhash::MUHASH_RUNNING_STATE_BYTES];
            running.copy_from_slice(&bytes);
            storage
                .chain()
                .persist_ibd_utxo_muhash_running_only(&running)?;
        }
        tree.remove(SNAPSHOT_MUHASH_KEY)?;
    }
    let Some(raw) = tree.get(SNAPSHOT_REORG_JOURNAL_KEY)? else {
        return Ok(());
    };
    let Some((height, hash)) = parse_reorg_journal(&raw) else {
        tree.remove(SNAPSHOT_REORG_JOURNAL_KEY)?;
        return Ok(());
    };
    let tip_hash = storage
        .chain()
        .get_tip_hash_and_height()
        .ok()
        .map(|(hash, _)| hash);
    if tip_hash != Some(hash) {
        let header = blockstore
            .get_header(&hash)?
            .with_context(|| format!("reorg journal tip {} has no header", hex::encode(hash)))?;
        storage.chain().update_tip(&hash, &header, height)?;
        info!("[REORG] finished committed snapshot journal at height {height}");
    }
    // The journal stores only the new tip. Always rewrite height_index from
    // that tip, including a crash after update_tip and before the index write.
    refresh_active_height_index(storage, blockstore, &hash, None)?;
    let mut stale = height.saturating_add(1);
    while blockstore.get_hash_by_height(stale)?.is_some() {
        blockstore.clear_height_index(stale)?;
        stale = stale.saturating_add(1);
        if stale == 0 {
            break;
        }
    }
    include_unrecorded_connects(storage, height)?;
    let _ = storage.chain().clear_export_count_before_reorg();
    rewind_snapshot_height(storage, height)?;
    tree.remove(SNAPSHOT_REORG_JOURNAL_KEY)?;
    Ok(())
}

fn headers_on_chain(
    storage: &Storage,
    blockstore: &BlockStore,
    chain: &[Block],
) -> HashMap<u64, BlockHeader> {
    let index = storage.chain().block_index();
    let mut headers = HashMap::new();
    for block in chain {
        let hash = blockstore.get_block_hash(block);
        if let Ok(Some(entry)) = index.get(&hash) {
            headers.insert(entry.height, block.header.clone());
        }
    }
    headers
}

fn header_at(
    store: &BlockStore,
    overlay: &HashMap<u64, BlockHeader>,
    height: u64,
) -> Option<BlockHeader> {
    if let Some(header) = overlay.get(&height) {
        return Some(header.clone());
    }
    store.get_header_at_height(height).unwrap_or_else(|e| {
        tracing::warn!("Failed to read header at height {height} during reorg: {e:#}");
        None
    })
}

fn median_with_overlay(
    store: &BlockStore,
    overlay: &HashMap<u64, BlockHeader>,
    height: u64,
) -> Option<u64> {
    let start = height.saturating_sub(10);
    let mut headers = Vec::with_capacity(11);
    for h in start..=height {
        headers.push(header_at(store, overlay, h)?);
    }
    Some(blvm_protocol::bip113::get_median_time_past(&headers))
}

/// Height and parent for a reorg walk.
///
/// Side bodies stored before the chain index recorded them still have a header
/// and a height. The walk follows that header and writes the index row so the
/// next lookup does not miss it again.
fn fork_link(storage: &Storage, blockstore: &BlockStore, hash: &Hash) -> Result<(u64, Hash)> {
    if let Some(entry) = storage.chain().block_index().get(hash)? {
        return Ok((entry.height, entry.prev_hash));
    }
    let header = blockstore
        .get_header(hash)?
        .with_context(|| format!("missing index entry {hash:?}"))?;
    let height = blockstore
        .get_height_by_hash(hash)?
        .with_context(|| format!("missing index entry {hash:?}"))?;
    storage
        .chain()
        .record_connected_block(hash, height, &header.prev_block_hash)?;
    Ok((height, header.prev_block_hash))
}

/// Hashes from the common ancestor through each tip, oldest first. Bodies stay on disk.
pub(crate) fn fork_hash_chains(
    storage: &Storage,
    blockstore: &BlockStore,
    active_tip: &Hash,
    candidate_tip: &Hash,
) -> Result<(Vec<Hash>, Vec<Hash>)> {
    let (mut active_height, _) = fork_link(storage, blockstore, active_tip)
        .with_context(|| "active tip missing from block index")?;
    let (mut candidate_height, _) = fork_link(storage, blockstore, candidate_tip)
        .with_context(|| "candidate tip missing from block index")?;

    let mut active_hash = *active_tip;
    let mut candidate_hash = *candidate_tip;
    let mut active_above = Vec::new();
    let mut candidate_above = Vec::new();

    while active_height > candidate_height {
        active_above.push(active_hash);
        let (_, prev) = fork_link(storage, blockstore, &active_hash)?;
        active_hash = prev;
        active_height -= 1;
    }
    while candidate_height > active_height {
        candidate_above.push(candidate_hash);
        let (_, prev) = fork_link(storage, blockstore, &candidate_hash)?;
        candidate_hash = prev;
        candidate_height -= 1;
    }

    let mut active_fork = Vec::new();
    let mut candidate_fork = Vec::new();
    loop {
        if active_hash == candidate_hash {
            active_fork.push(active_hash);
            candidate_fork.push(active_hash);
            break;
        }
        active_fork.push(active_hash);
        candidate_fork.push(candidate_hash);
        if active_height == 0 {
            anyhow::bail!("chains do not share a common ancestor");
        }
        let (_, active_prev) = fork_link(storage, blockstore, &active_hash)?;
        let (_, candidate_prev) = fork_link(storage, blockstore, &candidate_hash)?;
        active_hash = active_prev;
        candidate_hash = candidate_prev;
        active_height -= 1;
        candidate_height -= 1;
    }

    active_fork.reverse();
    candidate_fork.reverse();
    active_above.reverse();
    candidate_above.reverse();
    active_fork.extend(active_above);
    candidate_fork.extend(candidate_above);
    Ok((active_fork, candidate_fork))
}

/// Blocks from the common ancestor through each tip, oldest first.
///
/// The two slices start on the same block. Walking a fixed number of parents
/// from each tip separately shifts the windows when the tips differ in height,
/// and the ancestor search then reports that the chains do not meet.
pub fn collect_fork_chains(
    storage: &Storage,
    blockstore: &BlockStore,
    active_tip: &Hash,
    candidate_tip: &Hash,
) -> Result<(Vec<Block>, Vec<Block>)> {
    let (mut active_height, _) = fork_link(storage, blockstore, active_tip)
        .with_context(|| "active tip missing from block index")?;
    let (mut candidate_height, _) = fork_link(storage, blockstore, candidate_tip)
        .with_context(|| "candidate tip missing from block index")?;

    let mut active_hash = *active_tip;
    let mut candidate_hash = *candidate_tip;
    let mut active_above = Vec::new();
    let mut candidate_above = Vec::new();

    while active_height > candidate_height {
        active_above.push(load_reorg_block(blockstore, &active_hash)?);
        let (_, prev) = fork_link(storage, blockstore, &active_hash)?;
        active_hash = prev;
        active_height -= 1;
    }
    while candidate_height > active_height {
        candidate_above.push(load_reorg_block(blockstore, &candidate_hash)?);
        let (_, prev) = fork_link(storage, blockstore, &candidate_hash)?;
        candidate_hash = prev;
        candidate_height -= 1;
    }

    let mut active_fork = Vec::new();
    let mut candidate_fork = Vec::new();
    loop {
        if active_hash == candidate_hash {
            let ancestor = load_reorg_block(blockstore, &active_hash)?;
            active_fork.push(ancestor.clone());
            candidate_fork.push(ancestor);
            break;
        }
        active_fork.push(load_reorg_block(blockstore, &active_hash)?);
        candidate_fork.push(load_reorg_block(blockstore, &candidate_hash)?);
        if active_height == 0 {
            anyhow::bail!("chains do not share a common ancestor");
        }
        let (_, active_prev) = fork_link(storage, blockstore, &active_hash)?;
        let (_, candidate_prev) = fork_link(storage, blockstore, &candidate_hash)?;
        active_hash = active_prev;
        candidate_hash = candidate_prev;
        active_height -= 1;
        candidate_height -= 1;
    }

    active_fork.reverse();
    candidate_fork.reverse();
    active_above.reverse();
    candidate_above.reverse();
    active_fork.extend(active_above);
    candidate_fork.extend(candidate_above);
    Ok((active_fork, candidate_fork))
}

fn witnesses_for_chain(
    blockstore: &BlockStore,
    storage: &Storage,
    chain: &[Block],
    protocol: &BitcoinProtocolEngine,
) -> Result<Vec<Vec<Vec<Witness>>>> {
    let protocol_version = protocol.get_protocol_version();
    let mut out = Vec::with_capacity(chain.len());
    for block in chain {
        let hash = blockstore.get_block_hash(block);
        let height = storage
            .chain()
            .block_index()
            .get(&hash)?
            .map(|e| e.height)
            .unwrap_or(0);
        let witnesses = match crate::node::block_processor::load_witnesses_for_block(
            blockstore,
            block,
            height,
            protocol_version,
        ) {
            Ok(witnesses) => witnesses,
            // Genesis has no witness data, and its body is usually not stored.
            Err(_)
                if height == 0
                    && crate::storage::basic_filter::known_genesis_block(&hash).is_some() =>
            {
                block
                    .transactions
                    .iter()
                    .map(|tx| vec![Witness::default(); tx.inputs.len()])
                    .collect()
            }
            Err(error) => return Err(error),
        };
        out.push(witnesses);
    }
    Ok(out)
}

/// Load witnesses per disconnected block for mempool re-admission after a reorg.
/// A missing witness blob on one block degrades only that block instead of discarding
/// witness stacks for every other disconnected block in the chain.
fn witnesses_for_chain_best_effort(
    blockstore: &BlockStore,
    storage: &Storage,
    chain: &[Block],
    protocol: &BitcoinProtocolEngine,
) -> Vec<Vec<Vec<Witness>>> {
    let protocol_version = protocol.get_protocol_version();
    let mut out = Vec::with_capacity(chain.len());
    for block in chain {
        let hash = blockstore.get_block_hash(block);
        let height = storage
            .chain()
            .block_index()
            .get(&hash)
            .ok()
            .flatten()
            .map(|e| e.height)
            .unwrap_or(0);
        match crate::node::block_processor::load_witnesses_for_block(
            blockstore,
            block,
            height,
            protocol_version,
        ) {
            Ok(witnesses) => out.push(witnesses),
            Err(e) => {
                warn!(
                    "reorg mempool readd could not load witnesses for block {} (h={}): {e}",
                    hex::encode(hash),
                    height
                );
                out.push(vec![Vec::new(); block.transactions.len()]);
            }
        }
    }
    out
}

fn refresh_active_height_index(
    storage: &Storage,
    blockstore: &BlockStore,
    tip: &Hash,
    through_height: Option<u64>,
) -> Result<()> {
    let index = storage.chain().block_index();
    let mut current = *tip;
    let mut seen = std::collections::HashSet::new();
    loop {
        if !seen.insert(current) {
            break;
        }
        let Some(entry) = index.get(&current)? else {
            break;
        };
        let matches = blockstore.get_hash_by_height(entry.height)?.as_ref() == Some(&current);
        if !matches {
            blockstore.store_height(entry.height, &current)?;
            if let Ok(Some(header)) = blockstore.get_header(&current) {
                let _ = blockstore.store_recent_header(entry.height, &header);
            }
        }
        if entry.height == 0 {
            break;
        }
        let parent_matches =
            blockstore.get_hash_by_height(entry.height - 1)?.as_ref() == Some(&entry.prev_hash);
        let past_floor = through_height.is_none_or(|floor| entry.height <= floor);
        if matches && parent_matches && past_floor {
            break;
        }
        current = entry.prev_hash;
    }
    Ok(())
}

fn block_height_in_index(storage: &Storage, blockstore: &BlockStore, block: &Block) -> u64 {
    let hash = blockstore.get_block_hash(block);
    storage
        .chain()
        .block_index()
        .get(&hash)
        .ok()
        .flatten()
        .map(|e| e.height)
        .unwrap_or(0)
}

/// Remove the transaction index rows of blocks that left the active chain.
fn unindex_disconnected_blocks(
    storage: &Storage,
    blockstore: &BlockStore,
    disconnected: &[Hash],
) -> Result<usize> {
    let txindex = storage.transactions();
    let address_index = txindex.address_index_enabled();
    let mut group = Vec::new();
    for hash in disconnected {
        if txindex.has_block_rows(hash)? {
            group.push(*hash);
        }
    }
    if group.is_empty() {
        return Ok(0);
    }
    txindex.remove_disconnected_blocks_with(&group, |hash| {
        let witnesses = blockstore.get_witness(hash).unwrap_or_else(|error| {
            warn!(
                "no witnesses for disconnected block {}: {error}",
                hex::encode(hash)
            );
            None
        });
        let mut spent_scripts = HashMap::new();
        if address_index {
            match blockstore.get_undo_log(hash) {
                Ok(Some(undo)) => {
                    for entry in &undo.entries {
                        if let Some(prev) = &entry.previous_utxo {
                            spent_scripts
                                .entry(entry.outpoint)
                                .or_insert_with(|| prev.script_pubkey.to_vec());
                        }
                    }
                }
                Ok(None) => {}
                Err(error) => {
                    warn!(
                        "no undo log for disconnected block {}: {error}",
                        hex::encode(hash)
                    );
                }
            }
        }
        crate::storage::txindex::DisconnectedBlockIndex {
            block_hash: *hash,
            witnesses,
            spent_scripts,
        }
    })
}

/// Clear index rows that older versions left behind after `invalidateblock`.
///
/// A marked block can still be on the active chain: invalidating genesis keeps
/// the tip there, and early versions only set the mark.
pub(crate) fn unindex_invalid_blocks(storage: &Storage) -> Result<usize> {
    let blockstore = storage.blocks();
    let mut stale = Vec::new();
    for hash in storage.chain().get_invalid_blocks()? {
        if !storage.transactions().has_block_rows(&hash)? {
            continue;
        }
        let Some(height) = blockstore.get_height_by_hash(&hash)? else {
            continue;
        };
        if blockstore.get_hash_by_height(height)? == Some(hash)
            || crate::node::sync::mined_block_is_active(storage, &hash)?
        {
            continue;
        }
        stale.push(hash);
    }
    unindex_disconnected_blocks(storage, &blockstore, &stale)
}

/// Drop disconnected-chain txindex rows, then index the newly connected blocks.
fn reindex_transactions_after_reorg(
    storage: &Storage,
    blockstore: &BlockStore,
    disconnected: &[Block],
    connected: &[Block],
    ancestor_height: u64,
    protocol: &BitcoinProtocolEngine,
) {
    let txindex = storage.transactions();
    let gone: Vec<Hash> = disconnected
        .iter()
        .map(|block| blockstore.get_block_hash(block))
        .collect();
    if let Err(error) = unindex_disconnected_blocks(storage, blockstore, &gone) {
        warn!("Failed to unindex disconnected block transactions: {error}");
    }
    let connected_witnesses =
        witnesses_for_chain_best_effort(blockstore, storage, connected, protocol);
    for (offset, block) in connected.iter().enumerate() {
        let height = ancestor_height
            .saturating_add(1)
            .saturating_add(offset as u64);
        let block_hash = blockstore.get_block_hash(block);
        if let Err(error) = storage.index_block(block, &block_hash, height) {
            warn!("Failed to index reconnected block transactions: {error}");
        }
        if let Some(witnesses) = connected_witnesses.get(offset) {
            for (tx, wits) in block.transactions.iter().zip(witnesses.iter()) {
                let _ = txindex.index_wtxid(tx, Some(wits.as_slice()));
            }
        }
        #[cfg(feature = "production")]
        if txindex.address_index_enabled()
            && let Ok(Some(undo)) = blockstore.get_undo_log(&block_hash)
        {
            crate::node::block_processor::index_block_spends(&txindex, block, &undo);
        }
    }
}

/// Publish disconnect notifications (tip-first) and a single `ChainReorg` when a runtime is available.
pub fn publish_reorg_events(
    publisher: Option<&Arc<EventPublisher>>,
    storage: &Storage,
    blockstore: &BlockStore,
    old_tip: &Hash,
    new_tip: &Hash,
    disconnected_blocks: &[Block],
) {
    let Some(publisher) = publisher else {
        return;
    };

    let mut disconnects: Vec<(Hash, u64)> = Vec::with_capacity(disconnected_blocks.len());
    for block in disconnected_blocks.iter().rev() {
        let hash = blockstore.get_block_hash(block);
        let height = block_height_in_index(storage, blockstore, block);
        disconnects.push((hash, height));
    }
    let old_tip = *old_tip;
    let new_tip = *new_tip;
    let publisher = Arc::clone(publisher);

    let publish = async move {
        for (hash, height) in disconnects {
            publisher.publish_block_disconnected(&hash, height).await;
        }
        publisher.publish_chain_reorg(&old_tip, &new_tip).await;
    };

    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        handle.spawn(publish);
    } else if let Ok(rt) = tokio::runtime::Runtime::new() {
        rt.block_on(publish);
    } else {
        warn!("No tokio runtime; skipping reorg event publish");
    }
}

/// A running-hash read error is not a missing hash.
pub(crate) fn running_hash_from_read(
    read: Result<Option<[u8; blvm_muhash::MUHASH_RUNNING_STATE_BYTES]>>,
) -> Result<Option<[u8; blvm_muhash::MUHASH_RUNNING_STATE_BYTES]>> {
    read
}

/// Finish the steps after a committed snapshot coin batch.
///
/// `Ok(false)` means every step succeeded. `Ok(true)` means a step failed and
/// recovery finished the journal, so the caller continues the connect.
/// Recovery's own error is `snapshot journal unfinished`.
pub(crate) fn recover_if_snapshot_step_failed(
    step: Result<()>,
    recover: impl FnOnce() -> Result<()>,
) -> Result<bool> {
    match step {
        Ok(()) => Ok(false),
        Err(step_err) => {
            recover().map_err(|e| anyhow::anyhow!("snapshot journal unfinished: {e:#}"))?;
            warn!(
                "snapshot connect step failed after the coin batch; journal finished: {step_err:#}"
            );
            Ok(true)
        }
    }
}

/// Switch to `candidate_tip` when it carries more work than the active tip.
#[cfg(feature = "production")]
pub fn try_activate_heavier_fork(
    storage: &Storage,
    blockstore: &BlockStore,
    protocol: &BitcoinProtocolEngine,
    candidate_tip: &Hash,
    utxo_set: &mut UtxoSet,
    event_publisher: Option<&Arc<EventPublisher>>,
    mempool: Option<&crate::node::mempool::MempoolManager>,
) -> Result<bool> {
    if !should_activate_over_active_tip(storage, candidate_tip)? {
        return Ok(false);
    }

    // The run loop does not keep the chain set in memory. IBD left it in the
    // snapshot tree. Loading that tree would copy every coin, and writing the
    // reorg's small map back with `store_utxo_set` would replace the database.
    let snapshot = if utxo_set.is_empty() {
        storage.open_engine_resume_snapshot()?
    } else {
        None
    };
    if utxo_set.is_empty() {
        let export_height_set = storage
            .chain()
            .get_engine_export_height()
            .ok()
            .flatten()
            .unwrap_or(0)
            > 0;
        match disk_utxo_source(snapshot.is_some(), export_height_set) {
            DiskUtxoSource::MissingSnapshot => {
                anyhow::bail!("reorg refused: IBD UTXO snapshot is empty");
            }
            DiskUtxoSource::ChainTable | DiskUtxoSource::Snapshot => {}
        }
    }

    let (active_tip, tip_height) = storage.chain().get_tip_hash_and_height()?;
    let live_tree: Option<Arc<dyn crate::storage::database::Tree>> = if utxo_set.is_empty() {
        match disk_utxo_source(
            snapshot.is_some(),
            storage
                .chain()
                .get_engine_export_height()
                .ok()
                .flatten()
                .unwrap_or(0)
                > 0,
        ) {
            DiskUtxoSource::Snapshot => snapshot.as_ref().map(|(_, tree)| Arc::clone(tree)),
            DiskUtxoSource::ChainTable => Some(storage.utxos().utxo_tree()),
            DiskUtxoSource::MissingSnapshot => None,
        }
    } else {
        None
    };
    let mut live_muhash = if live_tree.is_some() {
        running_hash_from_read(storage.chain().get_ibd_utxo_muhash_running())?
            .map(|bytes| blvm_muhash::MuHash3072::deserialize_running_state(&bytes))
    } else {
        None
    };
    // Disk undo does not return the blocks it removed. Keep them so the
    // publisher and the mempool still see one entry per disconnected block.
    let mut disk_disconnected: Vec<Block> = Vec::new();
    let mut disconnected_undos: Vec<BlockUndoLog> = Vec::new();
    let mut chain_view_held = false;
    let (current_chain, mut new_chain, consensus_height) = if let Some(tree) = &live_tree {
        let (active, candidate) =
            fork_hash_chains(storage, blockstore, &active_tip, candidate_tip)?;
        disk_disconnected = active[1..]
            .iter()
            .map(|hash| load_reorg_block(blockstore, hash))
            .collect::<Result<Vec<_>>>()?;
        let ancestor = active
            .first()
            .copied()
            .context("reorg fork has no ancestor")?;
        let mut tip_first = active[1..].to_vec();
        tip_first.reverse();
        let codec = storage.utxo_value_codec();
        if !tip_first.is_empty() {
            crate::node::chain_view::enter();
            chain_view_held = true;
        }
        for window in disconnect_body_windows(&tip_first) {
            match apply_disconnect_window(
                blockstore,
                tree.as_ref(),
                codec,
                window,
                live_muhash.as_mut(),
            ) {
                Ok(undos) => {
                    storage.note_chain_coins_changed();
                    let window_start = disconnected_undos.len();
                    disconnected_undos.extend(undos);
                    if let Err(error) = storage.chain().remember_export_count_before_reorg() {
                        abort_disconnected_reorg(
                            storage,
                            tree.as_ref(),
                            codec,
                            &disconnected_undos,
                            live_muhash.as_mut(),
                            chain_view_held,
                        )?;
                        return Err(error);
                    }
                    let refs: Vec<&BlockUndoLog> =
                        disconnected_undos[window_start..].iter().collect();
                    if let Err(error) = record_snapshot_coin_delta(
                        storage,
                        snapshot_batch_coin_delta(&refs, &[]),
                        None,
                    ) {
                        abort_disconnected_reorg(
                            storage,
                            tree.as_ref(),
                            codec,
                            &disconnected_undos,
                            live_muhash.as_mut(),
                            chain_view_held,
                        )?;
                        return Err(error);
                    }
                }
                Err(error) => {
                    abort_disconnected_reorg(
                        storage,
                        tree.as_ref(),
                        codec,
                        &disconnected_undos,
                        live_muhash.as_mut(),
                        chain_view_held,
                    )?;
                    return Err(error);
                }
            }
        }
        if let Some(mh) = live_muhash.as_ref()
            && let Err(error) = storage
                .chain()
                .persist_ibd_utxo_muhash_running_only(&mh.serialize_running_state())
        {
            abort_disconnected_reorg(
                storage,
                tree.as_ref(),
                codec,
                &disconnected_undos,
                live_muhash.as_mut(),
                chain_view_held,
            )?;
            return Err(error);
        }
        let new_chain = match candidate
            .iter()
            .map(|hash| load_reorg_block(blockstore, hash))
            .collect::<Result<Vec<_>>>()
        {
            Ok(chain) => chain,
            Err(error) => {
                abort_disconnected_reorg(
                    storage,
                    tree.as_ref(),
                    codec,
                    &disconnected_undos,
                    live_muhash.as_mut(),
                    chain_view_held,
                )?;
                return Err(error);
            }
        };
        let ancestor_block = match new_chain.first().cloned() {
            Some(block) => block,
            None => {
                abort_disconnected_reorg(
                    storage,
                    tree.as_ref(),
                    codec,
                    &disconnected_undos,
                    live_muhash.as_mut(),
                    chain_view_held,
                )?;
                anyhow::bail!("reorg fork has no ancestor");
            }
        };
        let ancestor_height = match storage.chain().block_index().get(&ancestor) {
            Ok(Some(entry)) => entry.height,
            Ok(None) => {
                abort_disconnected_reorg(
                    storage,
                    tree.as_ref(),
                    codec,
                    &disconnected_undos,
                    live_muhash.as_mut(),
                    chain_view_held,
                )?;
                anyhow::bail!("ancestor missing from block index");
            }
            Err(error) => {
                abort_disconnected_reorg(
                    storage,
                    tree.as_ref(),
                    codec,
                    &disconnected_undos,
                    live_muhash.as_mut(),
                    chain_view_held,
                )?;
                return Err(error);
            }
        };
        let loaded = match read_snapshot_inputs(tree.as_ref(), codec, &new_chain[1..], utxo_set) {
            Ok(loaded) => loaded,
            Err(error) => {
                abort_disconnected_reorg(
                    storage,
                    tree.as_ref(),
                    codec,
                    &disconnected_undos,
                    live_muhash.as_mut(),
                    chain_view_held,
                )?;
                return Err(error);
            }
        };
        info!("[REORG] read {loaded} inputs from the live store after undo");
        (vec![ancestor_block], new_chain, ancestor_height)
    } else {
        let (current_chain, new_chain) =
            collect_fork_chains(storage, blockstore, &active_tip, candidate_tip)?;
        (current_chain, new_chain, tip_height)
    };
    if current_chain.is_empty() || new_chain.is_empty() {
        return Ok(false);
    }

    let mut new_witnesses = match witnesses_for_chain(blockstore, storage, &new_chain, protocol) {
        Ok(witnesses) => witnesses,
        Err(error) => {
            if let Some(tree) = &live_tree {
                abort_disconnected_reorg(
                    storage,
                    tree.as_ref(),
                    storage.utxo_value_codec(),
                    &disconnected_undos,
                    live_muhash.as_mut(),
                    chain_view_held,
                )?;
            }
            return Err(error);
        }
    };
    for (block, witnesses) in new_chain.iter_mut().zip(new_witnesses.iter_mut()) {
        let hash = blockstore.get_block_hash(block);
        let height = storage
            .chain()
            .block_index()
            .get(&hash)
            .ok()
            .flatten()
            .map(|e| e.height)
            .unwrap_or(0);
        let (restored, w) = crate::module::pipeline::try_rehydrate_block_for_consensus(
            height,
            hash,
            block.clone(),
            std::mem::take(witnesses),
        );
        *block = restored;
        *witnesses = w;
    }
    if let Some((name, tree)) = &snapshot {
        let loaded = match read_snapshot_inputs(
            tree.as_ref(),
            storage.utxo_value_codec(),
            &new_chain[1..],
            utxo_set,
        ) {
            Ok(loaded) => loaded,
            Err(error) => {
                abort_disconnected_reorg(
                    storage,
                    tree.as_ref(),
                    storage.utxo_value_codec(),
                    &disconnected_undos,
                    live_muhash.as_mut(),
                    chain_view_held,
                )?;
                return Err(error);
            }
        };
        info!("[REORG] read {loaded} inputs from UTXO snapshot {name}");
    }
    let network = protocol_network(protocol);
    // Disk reorg loads only the fork prevouts. `connect_block` then checks BIP30
    // against that sparse map, so an unrelated live coin is invisible. Snapshot
    // and ChainTable both keep the coins on `live_tree`; walk that store.
    if live_tree.is_some() {
        let mut fork_spent: std::collections::HashSet<([u8; 32], u32)> =
            std::collections::HashSet::new();
        let mut fork_created: std::collections::HashSet<([u8; 32], u32)> =
            std::collections::HashSet::new();
        for (offset, block) in new_chain.iter().enumerate().skip(1) {
            let height = consensus_height.saturating_add(offset as u64);
            let live = match crate::node::sync::bip30_created_txid_is_live_after_prefix(
                storage,
                protocol,
                block,
                height,
                &fork_spent,
                &fork_created,
            ) {
                Ok(live) => live,
                Err(error) => {
                    if let Some(tree) = &live_tree {
                        abort_disconnected_reorg(
                            storage,
                            tree.as_ref(),
                            storage.utxo_value_codec(),
                            &disconnected_undos,
                            live_muhash.as_mut(),
                            chain_view_held,
                        )?;
                    }
                    return Err(error);
                }
            };
            if live {
                if let Some(tree) = &live_tree {
                    abort_disconnected_reorg(
                        storage,
                        tree.as_ref(),
                        storage.utxo_value_codec(),
                        &disconnected_undos,
                        live_muhash.as_mut(),
                        chain_view_held,
                    )?;
                }
                anyhow::bail!("reorg refused: BIP30 duplicate txid at height {height}");
            }
            for tx in &block.transactions {
                let txid = blvm_protocol::block::calculate_tx_id(tx);
                for input in &tx.inputs {
                    if input.prevout.index != 0xffffffff {
                        let outpoint = (input.prevout.hash, input.prevout.index);
                        fork_spent.insert(outpoint);
                        fork_created.remove(&outpoint);
                    }
                }
                for (vout, output) in tx.outputs.iter().enumerate() {
                    if !crate::storage::ibd_engine::types::is_provably_unspendable(
                        output.script_pubkey.as_ref(),
                    ) {
                        fork_created.insert((txid, vout as u32));
                    }
                }
            }
        }
    }
    let utxo_backup = utxo_set.clone();
    let owned_utxo = std::mem::take(utxo_set);

    let blockstore_ref = blockstore;
    let get_undo = |hash: &Hash| blockstore_ref.get_undo_log(hash).ok().flatten();
    let put_undo = |hash: &Hash, log: &BlockUndoLog| {
        blockstore_ref.store_undo_log(hash, log).map_err(|e| {
            blvm_consensus::error::ConsensusError::BlockValidation(e.to_string().into())
        })
    };

    let fork_headers = headers_on_chain(storage, blockstore, &new_chain);
    let mtp_store = blockstore.clone();
    let mtp_headers = fork_headers.clone();
    let difficulty_store = blockstore.clone();
    let difficulty_headers = fork_headers.clone();
    let header_store = blockstore.clone();
    let recent_headers_overlay = fork_headers;
    let get_headers = move |height: u64| -> Option<Vec<BlockHeader>> {
        if height == 0 {
            return Some(Vec::new());
        }
        let lo = height.saturating_sub(11);
        let mut headers = Vec::new();
        for h in lo..height {
            if let Some(header) = header_at(&header_store, &recent_headers_overlay, h) {
                headers.push(header);
            }
        }
        Some(headers)
    };
    let hashcover_activation = protocol.hashcover_activation_height();
    let hashstone_activation = protocol.hashstone_activation_height();
    let panic_activation = protocol.panic_activation_height();
    let signet_challenge = protocol.get_network_params().signet_challenge.clone();
    let bip34_hash_matches = crate::node::sync::bip34_activation_hash_matches(network, |height| {
        storage.blocks().get_hash_by_height(height).ok().flatten()
    });
    let refused_context = std::cell::RefCell::new(None);
    let refused_slot = &refused_context;
    let mut connect_context = move |height: u64,
                                    recent_headers: Option<&[BlockHeader]>,
                                    network_time: u64,
                                    net: Network|
          -> blvm_consensus::block::BlockValidationContext {
        let mtp_store = mtp_store.clone();
        let mtp_headers = mtp_headers.clone();
        let difficulty_store = difficulty_store.clone();
        let difficulty_headers = difficulty_headers.clone();
        let built = crate::node::block_processor::strict_or_legacy_context(
            blvm_consensus::block::StrictConnectInputs {
                height,
                network: net,
                network_time,
                median_time_past: recent_headers
                    .map_or(0, blvm_protocol::bip113::get_median_time_past),
                difficulty_ancestor: Arc::new(move |height| {
                    header_at(&difficulty_store, &difficulty_headers, height)
                        .map(|header| (header.bits, header.timestamp))
                }),
                sequence_prev_mtp: Arc::new(move |height| {
                    median_with_overlay(&mtp_store, &mtp_headers, height)
                }),
                bip34_hash_matches,
                signet_challenge: signet_challenge.clone(),
                bip54_activation_override: None,
                bip54_boundary: None,
            },
            blvm_consensus::block::BlockValidationContext::strict,
            || {
                let mut ctx = blvm_consensus::block::block_validation_context_for_connect_ibd(
                    recent_headers,
                    network_time,
                    net,
                );
                ctx.signet_challenge = signet_challenge.clone();
                ctx
            },
        );
        let ctx = built.unwrap_or_else(|err| {
            // The callback cannot fail. Stop connect here and report `err` below.
            refused_slot.replace(Some(err));
            let mut ctx = blvm_consensus::block::BlockValidationContext::for_network(net);
            ctx.difficulty_ancestor = Some(Arc::new(|_| None));
            ctx
        });
        ctx.with_hashcover_activation(hashcover_activation)
            .with_hashstone_activation(hashstone_activation)
            .with_panic_activation(panic_activation)
    };

    let reorg_result = reorganize_chain_with_witnesses(
        &new_chain,
        &new_witnesses,
        None,
        &current_chain,
        owned_utxo,
        consensus_height,
        None::<fn(&Block) -> Option<Vec<Witness>>>,
        Some(get_headers),
        Some(get_undo),
        Some(put_undo),
        current_timestamp(),
        network,
        Some(&mut connect_context),
    );
    let reorg_result = match refused_context.take() {
        Some(err) => Err(err),
        None => reorg_result,
    };
    let result = match reorg_result {
        Ok(result) => result,
        Err(error) => {
            *utxo_set = utxo_backup;
            if let Some(tree) = &live_tree {
                abort_disconnected_reorg(
                    storage,
                    tree.as_ref(),
                    storage.utxo_value_codec(),
                    &disconnected_undos,
                    live_muhash.as_mut(),
                    chain_view_held,
                )?;
            }
            if matches!(
                error,
                blvm_consensus::error::ConsensusError::ContextUnavailable(_)
            ) {
                return Err(anyhow::Error::new(error)
                    .context("reorganize_chain_with_witnesses: local chain data unavailable"));
            }
            return Err(anyhow::anyhow!("reorganize_chain_with_witnesses: {error}"));
        }
    };

    *utxo_set = result.new_utxo_set;

    let codec = storage.utxo_value_codec();
    let mut connect_refs: Vec<&BlockUndoLog> = Vec::new();
    let mut rollback = ConnectedReorgRollback {
        connect_committed: false,
        connect_delta_recorded: false,
        muhash_persisted: false,
        memory_utxo_stored: false,
        original_tip_height: tip_height,
    };
    let finish = (|| -> Result<(Hash, u64, Block)> {
        let new_tip_block = result
            .connected_blocks
            .last()
            .or(new_chain.last())
            .cloned()
            .context("reorg produced no connected blocks")?;
        let new_tip_hash = blockstore.get_block_hash(&new_tip_block);
        let new_height = result.new_height;

        if let Some(tree) = &live_tree {
            connect_refs.reserve(result.connected_blocks.len());
            for block in &result.connected_blocks {
                let hash = blockstore.get_block_hash(block);
                let undo = result
                    .connected_block_undo_logs
                    .get(&hash)
                    .with_context(|| format!("missing undo for connected {}", hex::encode(hash)))?;
                connect_refs.push(undo);
            }
            let written = commit_utxo_snapshot_delta(
                tree.as_ref(),
                codec,
                &[],
                &connect_refs,
                Some((new_height, new_tip_hash)),
                live_muhash.as_mut(),
            )?;
            storage.note_chain_coins_changed();
            rollback.connect_committed = true;
            record_snapshot_coin_delta(
                storage,
                snapshot_batch_coin_delta(&[], &connect_refs),
                Some(new_height),
            )?;
            rollback.connect_delta_recorded = true;
            storage.chain().clear_export_count_before_reorg()?;
            info!("[REORG] wrote {written} connect rows on the live store");
            if let Some(mh) = live_muhash.as_ref() {
                storage
                    .chain()
                    .persist_ibd_utxo_muhash_running_only(&mh.serialize_running_state())?;
                rollback.muhash_persisted = true;
            }
        }

        if live_tree.is_none() {
            storage.utxos().store_utxo_set(utxo_set)?;
            rollback.memory_utxo_stored = true;
        }
        storage
            .chain()
            .update_tip(&new_tip_hash, &new_tip_block.header, new_height)?;
        Ok((new_tip_hash, new_height, new_tip_block))
    })();
    let (new_tip_hash, new_height, new_tip_block) = match finish {
        Ok(tip) => tip,
        Err(error) => {
            abort_connected_reorg(
                storage,
                live_tree.as_ref(),
                codec,
                &disconnected_undos,
                &connect_refs,
                rollback,
                live_muhash.as_mut(),
                chain_view_held,
                utxo_set,
                utxo_backup,
            )?;
            return Err(error);
        }
    };
    let ancestor_height = new_height.saturating_sub(result.connected_blocks.len() as u64);
    refresh_active_height_index(storage, blockstore, &new_tip_hash, Some(ancestor_height))?;
    if tip_height > new_height {
        for height in (new_height + 1)..=tip_height {
            let _ = blockstore.clear_height_index(height);
        }
    }
    let pin = blvm_consensus::block::get_assume_valid_height();
    if new_height < pin {
        let _ = blockstore.clear_height_index(pin);
    }
    if live_tree.is_some() {
        if let Some((_, tree)) = &snapshot {
            // The delta above leaves the snapshot at `new_height`. The forward-only
            // setter would keep the old tip and the next start would treat that
            // checkpoint as ahead of the chain.
            rewind_snapshot_height(storage, new_height)?;
            let _ = tree.remove(SNAPSHOT_REORG_JOURNAL_KEY);
            let _ = tree.remove(SNAPSHOT_MUHASH_KEY);
            let _ = tree.remove(SNAPSHOT_REORG_ROLLBACK_KEY);
        } else if let Some(tree) = &live_tree {
            // ChainTable reorg writes the journal into `utxos`. Leaving it there
            // makes every later `load_utxo_set` fail on the short key.
            let _ = tree.remove(SNAPSHOT_REORG_JOURNAL_KEY);
            let _ = tree.remove(SNAPSHOT_MUHASH_KEY);
            let _ = tree.remove(SNAPSHOT_REORG_ROLLBACK_KEY);
        }
        // The run loop keeps using the store. This map is only the coins the connect touched.
        *utxo_set = UtxoSet::default();
    } else if !result.disconnected_blocks.is_empty() {
        crate::node::chain_view::enter();
        chain_view_held = true;
    }

    let disconnected = if result.disconnected_blocks.is_empty() {
        disk_disconnected.as_slice()
    } else {
        result.disconnected_blocks.as_slice()
    };
    reindex_transactions_after_reorg(
        storage,
        blockstore,
        disconnected,
        &result.connected_blocks,
        ancestor_height,
        protocol,
    );
    // Filters are chained only once the height index names the new branch.
    for (offset, block) in result.connected_blocks.iter().enumerate() {
        let hash = blockstore.get_block_hash(block);
        let height = ancestor_height + offset as u64 + 1;
        if let Err(e) = crate::storage::basic_filter_index::index_connected(storage, &hash, height)
        {
            tracing::warn!("Failed to persist compact filter at height {height}: {e}");
        }
    }
    if let Some(pool) = mempool {
        let disconnected_witnesses =
            witnesses_for_chain_best_effort(blockstore, storage, disconnected, protocol);
        pool.apply_reorg_and_evict_missing(
            disconnected,
            &disconnected_witnesses,
            &result.connected_blocks,
            utxo_set,
            storage,
        );
    }
    if chain_view_held {
        crate::node::chain_view::clear();
    }

    publish_reorg_events(
        event_publisher,
        storage,
        blockstore,
        &active_tip,
        &new_tip_hash,
        disconnected,
    );

    info!(
        "Chain reorg: depth {}, new tip height {}, hash {:?}",
        result.reorganization_depth, new_height, new_tip_hash
    );
    Ok(true)
}

#[cfg(test)]
mod snapshot_delta_tests {
    use super::*;
    #[cfg(feature = "production")]
    use crate::storage::block_index::BlockIndexStatus;
    #[cfg(feature = "production")]
    use blvm_protocol::block::calculate_tx_id;
    #[cfg(feature = "production")]
    use blvm_protocol::mining::calculate_merkle_root;
    #[cfg(feature = "production")]
    use blvm_protocol::pow::check_proof_of_work;
    #[cfg(feature = "production")]
    use blvm_protocol::segwit::Witness;
    use blvm_protocol::types::{OutPoint, UTXO};
    #[cfg(feature = "production")]
    use blvm_protocol::{BitcoinProtocolEngine, ProtocolVersion};
    use blvm_protocol::{
        Block, BlockHeader, Hash, Transaction, TransactionInput, TransactionOutput, UtxoSet,
    };

    #[cfg(feature = "production")]
    fn coinbase_tx(height: u64, tag: u8) -> Transaction {
        let script_sig = vec![0x50 + height as u8, tag, 0, 0];
        Transaction {
            version: 2,
            inputs: vec![TransactionInput {
                prevout: OutPoint {
                    hash: [0u8; 32],
                    index: 0xffff_ffff,
                },
                script_sig,
                sequence: 0xffff_ffff,
            }]
            .into(),
            outputs: vec![TransactionOutput {
                value: 5_000_000_000,
                script_pubkey: vec![0x51],
            }]
            .into(),
            lock_time: 0,
        }
    }

    #[cfg(feature = "production")]
    fn mine_regtest_block(
        prev_hash: [u8; 32],
        timestamp: u64,
        transactions: Vec<Transaction>,
    ) -> Block {
        let merkle_root = calculate_merkle_root(&transactions).unwrap();
        let mut header = BlockHeader {
            version: 0x2000_0000,
            prev_block_hash: prev_hash,
            merkle_root,
            timestamp,
            bits: 0x207f_ffff,
            nonce: 0,
        };
        while !check_proof_of_work(&header).unwrap_or(false) {
            header.nonce = header.nonce.wrapping_add(1);
        }
        Block {
            header,
            transactions: transactions.into(),
        }
    }

    fn coin(value: i64, height: u64) -> UTXO {
        UTXO {
            value,
            script_pubkey: vec![0x51].into(),
            height,
            is_coinbase: false,
        }
    }

    fn spend_undo(outpoint: OutPoint, previous: UTXO) -> BlockUndoLog {
        BlockUndoLog {
            entries: vec![blvm_consensus::reorganization::UndoEntry {
                outpoint,
                previous_utxo: Some(Arc::new(previous)),
                new_utxo: None,
            }],
        }
    }

    fn create_undo(outpoint: OutPoint, created: UTXO) -> BlockUndoLog {
        BlockUndoLog {
            entries: vec![blvm_consensus::reorganization::UndoEntry {
                outpoint,
                previous_utxo: None,
                new_utxo: Some(Arc::new(created)),
            }],
        }
    }

    #[test]
    fn a_shorter_snapshot_tip_rewinds_the_height_label() {
        let dir = tempfile::tempdir().unwrap();
        let storage = Storage::new(dir.path()).unwrap();
        storage.chain().force_set_ibd_utxo_watermark(10).unwrap();
        storage.chain().force_set_engine_export_height(10).unwrap();
        note_snapshot_height(&storage, 4).unwrap();
        assert_eq!(storage.chain().get_utxo_watermark().unwrap(), Some(10));
        assert_eq!(
            storage.chain().get_engine_export_height().unwrap(),
            Some(10)
        );

        rewind_snapshot_height(&storage, 4).unwrap();

        assert_eq!(storage.chain().get_utxo_watermark().unwrap(), Some(4));
        assert_eq!(storage.chain().get_engine_export_height().unwrap(), Some(4));

        rewind_snapshot_height(&storage, 7).unwrap();

        assert_eq!(storage.chain().get_utxo_watermark().unwrap(), Some(7));
        assert_eq!(storage.chain().get_engine_export_height().unwrap(), Some(7));
    }

    #[test]
    fn a_snapshot_delta_updates_only_the_coins_the_fork_touches() {
        let dir = tempfile::tempdir().unwrap();
        let storage = Storage::new(dir.path()).unwrap();
        let tree = storage.open_tree("ibd_utxos").unwrap();
        let codec = storage.utxo_value_codec();
        let kept = OutPoint {
            hash: [1u8; 32],
            index: 0,
        };
        let spent = OutPoint {
            hash: [2u8; 32],
            index: 0,
        };
        let created_by_old = OutPoint {
            hash: [3u8; 32],
            index: 0,
        };
        let created_by_new = OutPoint {
            hash: [4u8; 32],
            index: 0,
        };
        for (op, utxo) in [
            (kept, coin(10, 1)),
            (spent, coin(20, 4)),
            (created_by_old, coin(30, 9)),
        ] {
            let key = outpoint_to_key(&op);
            tree.insert(&key, &encode_utxo_with_codec(codec, &utxo).unwrap())
                .unwrap();
        }

        let disconnect = create_undo(created_by_old, coin(30, 9));
        let connect = BlockUndoLog {
            entries: vec![
                blvm_consensus::reorganization::UndoEntry {
                    outpoint: created_by_new,
                    previous_utxo: None,
                    new_utxo: Some(Arc::new(coin(40, 10))),
                },
                blvm_consensus::reorganization::UndoEntry {
                    outpoint: spent,
                    previous_utxo: Some(Arc::new(coin(20, 4))),
                    new_utxo: None,
                },
            ],
        };
        let before = tree.len().unwrap();
        let delta = snapshot_batch_coin_delta(&[&disconnect], &[&connect]);
        commit_utxo_snapshot_delta(
            tree.as_ref(),
            codec,
            &[&disconnect],
            &[&connect],
            None,
            None,
        )
        .unwrap();
        assert_eq!(tree.len().unwrap() as i64 - before as i64, delta);
        assert_eq!(delta, -1);

        assert!(
            tree.get(SNAPSHOT_REORG_ROLLBACK_KEY).unwrap().is_none(),
            "a disconnect and connect in one batch leaves nothing to roll back"
        );
        assert!(tree.get(&outpoint_to_key(&kept)).unwrap().is_some());
        assert!(tree.get(&outpoint_to_key(&spent)).unwrap().is_none());
        assert!(
            tree.get(&outpoint_to_key(&created_by_old))
                .unwrap()
                .is_none()
        );
        let born = tree
            .get(&outpoint_to_key(&created_by_new))
            .unwrap()
            .unwrap();
        let born = decode_utxo_with_codec(codec, &born).unwrap();
        assert_eq!(born.value, 40);
        assert_eq!(born.height, 10);
    }

    #[test]
    fn a_snapshot_read_loads_the_input_and_leaves_the_other_coin() {
        let dir = tempfile::tempdir().unwrap();
        let storage = Storage::new(dir.path()).unwrap();
        let tree = storage.open_tree("ibd_utxos").unwrap();
        let codec = storage.utxo_value_codec();
        let spent = OutPoint {
            hash: [2u8; 32],
            index: 0,
        };
        let other = OutPoint {
            hash: [1u8; 32],
            index: 0,
        };
        for (op, utxo) in [(spent, coin(20, 4)), (other, coin(10, 1))] {
            tree.insert(
                &outpoint_to_key(&op),
                &encode_utxo_with_codec(codec, &utxo).unwrap(),
            )
            .unwrap();
        }
        let block = Block {
            header: BlockHeader::default(),
            transactions: vec![Transaction {
                version: 1,
                inputs: vec![TransactionInput {
                    prevout: spent,
                    script_sig: vec![].into(),
                    sequence: 0xffff_ffff,
                }]
                .into(),
                outputs: vec![TransactionOutput {
                    value: 10,
                    script_pubkey: vec![0x52],
                }]
                .into(),
                lock_time: 0,
            }]
            .into(),
        };
        let mut set = UtxoSet::default();
        let n = read_snapshot_inputs(tree.as_ref(), codec, &[block], &mut set).unwrap();
        assert_eq!(n, 1);
        assert!(set.contains_key(&spent));
        assert!(!set.contains_key(&other));
        let _ = spend_undo(spent, coin(20, 4));
    }

    #[test]
    fn an_export_without_a_snapshot_is_not_the_chainstate_table() {
        assert_eq!(
            disk_utxo_source(false, true),
            DiskUtxoSource::MissingSnapshot
        );
        assert_eq!(disk_utxo_source(true, true), DiskUtxoSource::Snapshot);
        assert_eq!(disk_utxo_source(false, false), DiskUtxoSource::ChainTable);
    }

    #[test]
    fn disconnect_bodies_are_loaded_eight_at_a_time() {
        let hashes: Vec<Hash> = (0..9u8)
            .map(|n| {
                let mut hash = [0u8; 32];
                hash[0] = n;
                hash
            })
            .collect();
        let windows = disconnect_body_windows(&hashes);
        assert_eq!(DISCONNECT_BODY_WINDOW, 8);
        assert_eq!(windows.len(), 2);
        assert_eq!(windows[0].len(), 8);
        assert_eq!(windows[1].len(), 1);
        assert_eq!(disconnect_body_windows(&hashes[..8]).len(), 1);
    }

    #[test]
    fn a_ninth_disconnect_body_is_not_applied_and_the_set_is_not_copied() {
        let dir = tempfile::tempdir().unwrap();
        let storage = Storage::new(dir.path()).unwrap();
        let hashes: Vec<Hash> = (0..9u8)
            .map(|n| {
                let mut hash = [0u8; 32];
                hash[0] = n;
                hash
            })
            .collect();
        crate::storage::utxostore::reset_get_all_utxos_calls();
        let error = apply_disconnect_window(
            storage.blocks().as_ref(),
            storage.utxos().utxo_tree().as_ref(),
            storage.utxo_value_codec(),
            &hashes,
            None,
        )
        .unwrap_err();
        assert!(error.to_string().contains("8"));
        assert_eq!(crate::storage::utxostore::get_all_utxos_calls(), 0);
    }

    #[test]
    fn a_committed_journal_finishes_the_tip_after_a_crash() {
        let dir = tempfile::tempdir().unwrap();
        let storage = Storage::new(dir.path()).unwrap();
        storage
            .chain()
            .set_ibd_utxo_canonical_tree("ibd_utxos")
            .unwrap();
        let tree = storage.open_tree("ibd_utxos").unwrap();
        let header = BlockHeader {
            version: 1,
            prev_block_hash: [0u8; 32],
            merkle_root: [5u8; 32],
            timestamp: 1_700_000_000,
            bits: 0x1d00ffff,
            nonce: 7,
        };
        let hash = blvm_consensus::block::block_header_hash(&header);
        storage.blocks().store_header(&hash, &header).unwrap();
        commit_utxo_snapshot_delta(
            tree.as_ref(),
            storage.utxo_value_codec(),
            &[],
            &[],
            Some((0, hash)),
            None,
        )
        .unwrap();
        recover_snapshot_commit(&storage, storage.blocks().as_ref()).unwrap();
        let (tip, height) = storage.chain().get_tip_hash_and_height().unwrap();
        assert_eq!(tip, hash);
        assert_eq!(height, 0);
        assert!(tree.get(SNAPSHOT_REORG_JOURNAL_KEY).unwrap().is_none());
        assert_eq!(storage.chain().get_engine_export_height().unwrap(), Some(0));
    }

    #[test]
    fn a_muhash_read_error_is_not_a_missing_hash() {
        let missing: Result<Option<[u8; blvm_muhash::MUHASH_RUNNING_STATE_BYTES]>> = Ok(None);
        assert!(running_hash_from_read(missing).unwrap().is_none());
        let err = running_hash_from_read(Err(anyhow::anyhow!("chain info"))).unwrap_err();
        assert!(err.to_string().contains("chain info"));
    }

    #[test]
    fn a_post_batch_error_finishes_the_journal() {
        let skipped = recover_if_snapshot_step_failed(Ok(()), || {
            panic!("recovery ran after a successful step");
        })
        .unwrap();
        assert!(!skipped);

        let wrapped = recover_if_snapshot_step_failed(Err(anyhow::anyhow!("note height")), || {
            Err(anyhow::anyhow!("no header"))
        })
        .unwrap_err();
        assert!(wrapped.to_string().contains("snapshot journal unfinished"));

        let dir = tempfile::tempdir().unwrap();
        let storage = Storage::new(dir.path()).unwrap();
        storage
            .chain()
            .set_ibd_utxo_canonical_tree("ibd_utxos")
            .unwrap();
        let tree = storage.open_tree("ibd_utxos").unwrap();
        let header = BlockHeader {
            version: 1,
            prev_block_hash: [0u8; 32],
            merkle_root: [5u8; 32],
            timestamp: 1_700_000_000,
            bits: 0x1d00ffff,
            nonce: 7,
        };
        let hash = blvm_consensus::block::block_header_hash(&header);
        storage.blocks().store_header(&hash, &header).unwrap();
        commit_utxo_snapshot_delta(
            tree.as_ref(),
            storage.utxo_value_codec(),
            &[],
            &[],
            Some((0, hash)),
            None,
        )
        .unwrap();
        let recovered =
            recover_if_snapshot_step_failed(Err(anyhow::anyhow!("note height")), || {
                recover_snapshot_commit(&storage, storage.blocks().as_ref())
            })
            .unwrap();
        assert!(recovered);
        let (tip, height) = storage.chain().get_tip_hash_and_height().unwrap();
        assert_eq!(tip, hash);
        assert_eq!(height, 0);
        assert!(tree.get(SNAPSHOT_REORG_JOURNAL_KEY).unwrap().is_none());
    }

    #[test]
    fn a_journal_without_a_header_fails_recovery() {
        let dir = tempfile::tempdir().unwrap();
        let storage = Storage::new(dir.path()).unwrap();
        storage
            .chain()
            .set_ibd_utxo_canonical_tree("ibd_utxos")
            .unwrap();
        let tree = storage.open_tree("ibd_utxos").unwrap();
        let header = BlockHeader {
            version: 1,
            prev_block_hash: [0u8; 32],
            merkle_root: [6u8; 32],
            timestamp: 1_700_000_001,
            bits: 0x1d00ffff,
            nonce: 8,
        };
        let hash = blvm_consensus::block::block_header_hash(&header);
        commit_utxo_snapshot_delta(
            tree.as_ref(),
            storage.utxo_value_codec(),
            &[],
            &[],
            Some((4, hash)),
            None,
        )
        .unwrap();
        let err = recover_snapshot_commit(&storage, storage.blocks().as_ref()).unwrap_err();
        assert!(err.to_string().contains("no header"));
        assert!(tree.get(SNAPSHOT_REORG_JOURNAL_KEY).unwrap().is_some());
    }

    #[test]
    fn a_disconnect_without_a_connect_is_restored_on_startup() {
        let dir = tempfile::tempdir().unwrap();
        let storage = Storage::new(dir.path()).unwrap();
        storage
            .chain()
            .set_ibd_utxo_canonical_tree("ibd_utxos")
            .unwrap();
        let tree = storage.open_tree("ibd_utxos").unwrap();
        let codec = storage.utxo_value_codec();
        let created = OutPoint {
            hash: [9u8; 32],
            index: 1,
        };
        let utxo = coin(50, 3);
        let key = outpoint_to_key(&created);
        tree.insert(&key, &encode_utxo_with_codec(codec, &utxo).unwrap())
            .unwrap();
        storage
            .chain()
            .force_set_engine_export_utxo_count(10)
            .unwrap();
        storage
            .chain()
            .remember_export_count_before_reorg()
            .unwrap();
        record_snapshot_coin_delta(&storage, -1, None).unwrap();
        let disconnect = create_undo(created, utxo);
        commit_utxo_snapshot_delta(tree.as_ref(), codec, &[&disconnect], &[], None, None).unwrap();
        assert!(tree.get(&key).unwrap().is_none());
        assert!(tree.get(SNAPSHOT_REORG_ROLLBACK_KEY).unwrap().is_some());

        recover_snapshot_commit(&storage, storage.blocks().as_ref()).unwrap();
        let restored = tree.get(&key).unwrap().expect("pre-image restored");
        let restored = decode_utxo_with_codec(codec, &restored).unwrap();
        assert_eq!(restored.value, 50);
        assert_eq!(restored.height, 3);
        assert!(tree.get(SNAPSHOT_REORG_ROLLBACK_KEY).unwrap().is_none());
        assert_eq!(
            storage.chain().get_engine_export_utxo_count().unwrap(),
            Some(10)
        );
    }

    #[test]
    fn a_connect_undo_net_is_creates_minus_spends() {
        let created = OutPoint {
            hash: [1u8; 32],
            index: 0,
        };
        let spent = OutPoint {
            hash: [2u8; 32],
            index: 1,
        };
        let connect = BlockUndoLog {
            entries: vec![
                blvm_consensus::reorganization::UndoEntry {
                    outpoint: spent,
                    previous_utxo: Some(Arc::new(coin(10, 2))),
                    new_utxo: None,
                },
                blvm_consensus::reorganization::UndoEntry {
                    outpoint: created,
                    previous_utxo: None,
                    new_utxo: Some(Arc::new(coin(20, 3))),
                },
            ],
        };
        assert_eq!(snapshot_connect_coin_delta(&[&connect]), 0);
        assert_eq!(snapshot_batch_coin_delta(&[&connect], &[]), 0);
        let only_create = create_undo(created, coin(20, 3));
        let only_spend = spend_undo(spent, coin(10, 2));
        assert_eq!(snapshot_connect_coin_delta(&[&only_create]), 1);
        assert_eq!(snapshot_connect_coin_delta(&[&only_spend]), -1);
        assert_eq!(
            snapshot_batch_coin_delta(&[&only_create], &[&only_spend]),
            -2
        );
    }

    #[test]
    fn unrecorded_connects_are_the_short_gap_after_the_slot() {
        assert_eq!(
            unrecorded_snapshot_heights(330796, 330797),
            Some(330797..=330797)
        );
        assert_eq!(unrecorded_snapshot_heights(330797, 330797), None);
        assert_eq!(unrecorded_snapshot_heights(0, 330797), None);
        assert_eq!(unrecorded_snapshot_heights(100, 165), None);
    }

    #[test]
    fn a_snapshot_connect_moves_the_export_count() {
        let dir = tempfile::tempdir().unwrap();
        let storage = Storage::new(dir.path()).unwrap();
        storage
            .chain()
            .force_set_engine_export_utxo_count(100)
            .unwrap();
        record_snapshot_coin_delta(
            &storage,
            snapshot_connect_coin_delta(&[&create_undo(
                OutPoint {
                    hash: [4u8; 32],
                    index: 0,
                },
                coin(1, 1),
            )]),
            Some(8),
        )
        .unwrap();
        assert_eq!(
            storage.chain().get_engine_export_utxo_count().unwrap(),
            Some(101)
        );
        assert_eq!(storage.chain().get_engine_export_count_height().unwrap(), 8);
        note_snapshot_height(&storage, 8).unwrap();
        assert_eq!(storage.chain().get_engine_ckpt_slot_height(0).unwrap(), 8);
    }

    #[cfg(feature = "production")]
    fn header_at(nonce: u64) -> (Hash, BlockHeader) {
        let header = BlockHeader {
            version: 1,
            prev_block_hash: [0u8; 32],
            merkle_root: [5u8; 32],
            timestamp: 1_700_000_000,
            bits: 0x1d00ffff,
            nonce,
        };
        let hash = blvm_consensus::block::block_header_hash(&header);
        (hash, header)
    }

    #[test]
    #[cfg(feature = "production")]
    fn a_one_block_gap_uses_the_undo_until_the_count_covers_it() {
        let dir = tempfile::tempdir().unwrap();
        let storage = Storage::new(dir.path()).unwrap();
        storage
            .chain()
            .force_set_engine_export_utxo_count(10)
            .unwrap();
        storage.chain().set_engine_ckpt_slot_height(0, 7).unwrap();
        let (hash, header) = header_at(8);
        storage.blocks().store_header(&hash, &header).unwrap();
        storage.blocks().store_height(8, &hash).unwrap();
        storage
            .blocks()
            .store_undo_log(
                &hash,
                &create_undo(
                    OutPoint {
                        hash: [4u8; 32],
                        index: 0,
                    },
                    coin(1, 1),
                ),
            )
            .unwrap();

        assert_eq!(
            export_count_including_unrecorded_connects(&storage, 8, 10).unwrap(),
            11
        );
        storage
            .chain()
            .force_set_engine_export_utxo_count_through(11, 8)
            .unwrap();
        assert_eq!(
            export_count_including_unrecorded_connects(&storage, 8, 11).unwrap(),
            11
        );
    }

    #[test]
    #[cfg(feature = "production")]
    fn a_journal_crash_adds_the_connect_before_the_slot_moves() {
        let dir = tempfile::tempdir().unwrap();
        let storage = Storage::new(dir.path()).unwrap();
        storage
            .chain()
            .set_ibd_utxo_canonical_tree("ibd_utxos")
            .unwrap();
        storage
            .chain()
            .force_set_engine_export_utxo_count(10)
            .unwrap();
        storage.chain().set_engine_ckpt_slot_height(0, 7).unwrap();
        let tree = storage.open_tree("ibd_utxos").unwrap();
        let (hash, header) = header_at(11);
        storage.blocks().store_header(&hash, &header).unwrap();
        storage.blocks().store_height(8, &hash).unwrap();
        storage
            .blocks()
            .store_undo_log(
                &hash,
                &create_undo(
                    OutPoint {
                        hash: [6u8; 32],
                        index: 0,
                    },
                    coin(1, 8),
                ),
            )
            .unwrap();
        commit_utxo_snapshot_delta(
            tree.as_ref(),
            storage.utxo_value_codec(),
            &[],
            &[],
            Some((8, hash)),
            None,
        )
        .unwrap();
        storage
            .chain()
            .store_chainwork(&header.prev_block_hash, blvm_consensus::pow::U256::zero())
            .unwrap();

        recover_snapshot_commit(&storage, storage.blocks().as_ref()).unwrap();

        assert_eq!(
            storage.chain().get_engine_export_utxo_count().unwrap(),
            Some(11)
        );
        assert_eq!(storage.chain().get_engine_export_count_height().unwrap(), 8);
        assert_eq!(storage.chain().get_engine_ckpt_slot_height(0).unwrap(), 8);
        assert_eq!(storage.chain().get_engine_export_height().unwrap(), Some(8));
    }

    #[test]
    fn refresh_active_height_index_rewrites_stale_sibling_below_matching_tip() {
        let dir = tempfile::tempdir().unwrap();
        let storage = Storage::new(dir.path()).unwrap();
        let (parent_hash, parent_header) = header_at(1);
        let (stale_hash, stale_header) = header_at(2);
        let winner_header = BlockHeader {
            version: 4,
            prev_block_hash: parent_hash,
            merkle_root: [0x22; 32],
            timestamp: 1_700_000_002,
            bits: 0x207fffff,
            nonce: 0,
        };
        let winner_hash = blvm_consensus::block::block_header_hash(&winner_header);
        let child_header = BlockHeader {
            version: 4,
            prev_block_hash: winner_hash,
            merkle_root: [0x33; 32],
            timestamp: 1_700_000_003,
            bits: 0x207fffff,
            nonce: 0,
        };
        let child_hash = blvm_consensus::block::block_header_hash(&child_header);

        let blocks = storage.blocks();
        blocks.store_header(&parent_hash, &parent_header).unwrap();
        blocks.store_header(&stale_hash, &stale_header).unwrap();
        blocks.store_header(&winner_hash, &winner_header).unwrap();
        blocks.store_header(&child_hash, &child_header).unwrap();
        // Contradictory height index: height 2 still points to stale, height 3 already points to child.
        blocks.store_height(1, &parent_hash).unwrap();
        blocks.store_height(2, &stale_hash).unwrap();
        blocks.store_height(3, &child_hash).unwrap();

        storage
            .chain()
            .record_connected_block(&parent_hash, 1, &parent_header.prev_block_hash)
            .unwrap();
        storage
            .chain()
            .record_connected_block(&winner_hash, 2, &parent_hash)
            .unwrap();
        storage
            .chain()
            .record_connected_block(&child_hash, 3, &winner_hash)
            .unwrap();

        refresh_active_height_index(&storage, blocks.as_ref(), &child_hash, Some(1)).unwrap();

        assert_eq!(blocks.get_hash_by_height(1).unwrap(), Some(parent_hash));
        assert_eq!(blocks.get_hash_by_height(2).unwrap(), Some(winner_hash));
        assert_eq!(blocks.get_hash_by_height(3).unwrap(), Some(child_hash));
    }

    #[test]
    fn recover_after_same_height_tip_rewrites_height_index() {
        let dir = tempfile::tempdir().unwrap();
        let storage = Storage::new(dir.path()).unwrap();
        storage
            .chain()
            .set_ibd_utxo_canonical_tree("ibd_utxos")
            .unwrap();
        let tree = storage.open_tree("ibd_utxos").unwrap();
        let genesis = BlockHeader {
            version: 1,
            prev_block_hash: [0u8; 32],
            merkle_root: [1u8; 32],
            timestamp: 1_700_000_000,
            bits: 0x207fffff,
            nonce: 0,
        };
        let genesis_hash = blvm_consensus::block::block_header_hash(&genesis);
        let stale = BlockHeader {
            version: 1,
            prev_block_hash: genesis_hash,
            merkle_root: [2u8; 32],
            timestamp: 1_700_000_001,
            bits: 0x207fffff,
            nonce: 1,
        };
        let stale_hash = blvm_consensus::block::block_header_hash(&stale);
        let winner = BlockHeader {
            version: 1,
            prev_block_hash: genesis_hash,
            merkle_root: [3u8; 32],
            timestamp: 1_700_000_002,
            bits: 0x207fffff,
            nonce: 2,
        };
        let winner_hash = blvm_consensus::block::block_header_hash(&winner);
        let blocks = storage.blocks();
        blocks.store_header(&genesis_hash, &genesis).unwrap();
        blocks.store_header(&stale_hash, &stale).unwrap();
        blocks.store_header(&winner_hash, &winner).unwrap();
        blocks.store_height(0, &genesis_hash).unwrap();
        blocks.store_height(1, &stale_hash).unwrap();
        storage
            .chain()
            .record_connected_block(&genesis_hash, 0, &genesis.prev_block_hash)
            .unwrap();
        storage
            .chain()
            .record_connected_block(&winner_hash, 1, &genesis_hash)
            .unwrap();
        storage
            .chain()
            .update_tip(&genesis_hash, &genesis, 0)
            .unwrap();
        storage
            .chain()
            .update_tip(&winner_hash, &winner, 1)
            .unwrap();
        // Crash after update_tip: tip is the winner, height 1 still names the stale sibling.
        blocks.store_height(1, &stale_hash).unwrap();
        commit_utxo_snapshot_delta(
            tree.as_ref(),
            storage.utxo_value_codec(),
            &[],
            &[],
            Some((1, winner_hash)),
            None,
        )
        .unwrap();

        recover_snapshot_commit(&storage, blocks.as_ref()).unwrap();

        assert_eq!(blocks.get_hash_by_height(1).unwrap(), Some(winner_hash));
        let (tip, height) = storage.chain().get_tip_hash_and_height().unwrap();
        assert_eq!(tip, winner_hash);
        assert_eq!(height, 1);
    }

    #[test]
    fn recover_shorter_fork_clears_stale_rows_above_the_new_tip() {
        let dir = tempfile::tempdir().unwrap();
        let storage = Storage::new(dir.path()).unwrap();
        storage
            .chain()
            .set_ibd_utxo_canonical_tree("ibd_utxos")
            .unwrap();
        let tree = storage.open_tree("ibd_utxos").unwrap();
        let genesis = BlockHeader {
            version: 1,
            prev_block_hash: [0u8; 32],
            merkle_root: [1u8; 32],
            timestamp: 1_700_000_000,
            bits: 0x207fffff,
            nonce: 0,
        };
        let genesis_hash = blvm_consensus::block::block_header_hash(&genesis);
        let old1 = BlockHeader {
            version: 1,
            prev_block_hash: genesis_hash,
            merkle_root: [2u8; 32],
            timestamp: 1_700_000_001,
            bits: 0x207fffff,
            nonce: 1,
        };
        let old1_hash = blvm_consensus::block::block_header_hash(&old1);
        let old2 = BlockHeader {
            version: 1,
            prev_block_hash: old1_hash,
            merkle_root: [3u8; 32],
            timestamp: 1_700_000_002,
            bits: 0x207fffff,
            nonce: 2,
        };
        let old2_hash = blvm_consensus::block::block_header_hash(&old2);
        let old3 = BlockHeader {
            version: 1,
            prev_block_hash: old2_hash,
            merkle_root: [4u8; 32],
            timestamp: 1_700_000_003,
            bits: 0x207fffff,
            nonce: 3,
        };
        let old3_hash = blvm_consensus::block::block_header_hash(&old3);
        let new1 = BlockHeader {
            version: 1,
            prev_block_hash: genesis_hash,
            merkle_root: [5u8; 32],
            timestamp: 1_700_000_011,
            bits: 0x207fffff,
            nonce: 11,
        };
        let new1_hash = blvm_consensus::block::block_header_hash(&new1);
        let new2 = BlockHeader {
            version: 1,
            prev_block_hash: new1_hash,
            merkle_root: [6u8; 32],
            timestamp: 1_700_000_012,
            bits: 0x207fffff,
            nonce: 12,
        };
        let new2_hash = blvm_consensus::block::block_header_hash(&new2);
        let blocks = storage.blocks();
        for (hash, header) in [
            (genesis_hash, &genesis),
            (old1_hash, &old1),
            (old2_hash, &old2),
            (old3_hash, &old3),
            (new1_hash, &new1),
            (new2_hash, &new2),
        ] {
            blocks.store_header(&hash, header).unwrap();
        }
        blocks.store_height(0, &genesis_hash).unwrap();
        blocks.store_height(1, &old1_hash).unwrap();
        blocks.store_height(2, &old2_hash).unwrap();
        blocks.store_height(3, &old3_hash).unwrap();
        storage
            .chain()
            .record_connected_block(&genesis_hash, 0, &genesis.prev_block_hash)
            .unwrap();
        storage
            .chain()
            .record_connected_block(&new1_hash, 1, &genesis_hash)
            .unwrap();
        storage
            .chain()
            .record_connected_block(&new2_hash, 2, &new1_hash)
            .unwrap();
        storage
            .chain()
            .update_tip(&genesis_hash, &genesis, 0)
            .unwrap();
        storage.chain().update_tip(&new1_hash, &new1, 1).unwrap();
        storage.chain().update_tip(&new2_hash, &new2, 2).unwrap();
        // Crash after update_tip: tip is the shorter fork, height index still names the old chain.
        blocks.store_height(1, &old1_hash).unwrap();
        blocks.store_height(2, &old2_hash).unwrap();
        blocks.store_height(3, &old3_hash).unwrap();
        commit_utxo_snapshot_delta(
            tree.as_ref(),
            storage.utxo_value_codec(),
            &[],
            &[],
            Some((2, new2_hash)),
            None,
        )
        .unwrap();

        recover_snapshot_commit(&storage, blocks.as_ref()).unwrap();

        assert_eq!(blocks.get_hash_by_height(1).unwrap(), Some(new1_hash));
        assert_eq!(blocks.get_hash_by_height(2).unwrap(), Some(new2_hash));
        assert_eq!(blocks.get_hash_by_height(3).unwrap(), None);
    }

    #[test]
    #[cfg(feature = "production")]
    fn snapshot_delta_and_coin_count_omit_provably_unspendable_outputs() {
        let dir = tempfile::tempdir().unwrap();
        let storage = Storage::new(dir.path()).unwrap();
        let tree = storage.open_tree("ibd_utxos").unwrap();

        let spendable_op = OutPoint {
            hash: [0x11; 32],
            index: 0,
        };
        let op_return_op = OutPoint {
            hash: [0x11; 32],
            index: 1,
        };
        let oversize_op = OutPoint {
            hash: [0x11; 32],
            index: 2,
        };
        let max_valid_op = OutPoint {
            hash: [0x11; 32],
            index: 3,
        };

        let spendable = Arc::new(UTXO {
            value: 5_000,
            script_pubkey: vec![0x51].into(),
            height: 900_000,
            is_coinbase: false,
        });
        let op_return = Arc::new(UTXO {
            value: 0,
            script_pubkey: vec![0x6a, 0x24, 0xaa, 0x21, 0xa9, 0xed].into(),
            height: 900_000,
            is_coinbase: true,
        });
        let oversize = Arc::new(UTXO {
            value: 1_000,
            script_pubkey: vec![0x51; 10_001].into(),
            height: 900_000,
            is_coinbase: false,
        });
        let max_valid = Arc::new(UTXO {
            value: 2_000,
            script_pubkey: vec![0x51; 10_000].into(),
            height: 900_000,
            is_coinbase: false,
        });

        let undo = BlockUndoLog {
            entries: vec![
                blvm_consensus::reorganization::UndoEntry {
                    outpoint: max_valid_op,
                    previous_utxo: None,
                    new_utxo: Some(Arc::clone(&max_valid)),
                },
                blvm_consensus::reorganization::UndoEntry {
                    outpoint: oversize_op,
                    previous_utxo: None,
                    new_utxo: Some(Arc::clone(&oversize)),
                },
                blvm_consensus::reorganization::UndoEntry {
                    outpoint: op_return_op,
                    previous_utxo: None,
                    new_utxo: Some(Arc::clone(&op_return)),
                },
                blvm_consensus::reorganization::UndoEntry {
                    outpoint: spendable_op,
                    previous_utxo: None,
                    new_utxo: Some(Arc::clone(&spendable)),
                },
            ],
        };

        assert_eq!(snapshot_connect_coin_delta(&[&undo]), 2);

        let mut actual_muhash = blvm_muhash::MuHash3072::new();
        let written = commit_utxo_snapshot_delta(
            tree.as_ref(),
            storage.utxo_value_codec(),
            &[],
            &[&undo],
            None,
            Some(&mut actual_muhash),
        )
        .unwrap();
        assert_eq!(written, 2);

        assert!(tree.get(&outpoint_to_key(&spendable_op)).unwrap().is_some());
        assert!(tree.get(&outpoint_to_key(&max_valid_op)).unwrap().is_some());
        assert!(tree.get(&outpoint_to_key(&op_return_op)).unwrap().is_none());
        assert!(tree.get(&outpoint_to_key(&oversize_op)).unwrap().is_none());

        let mut expected_muhash = blvm_muhash::MuHash3072::new();
        crate::storage::ibd_utxo_muhash::apply_snapshot_coin(
            &mut expected_muhash,
            &spendable_op,
            &spendable,
            true,
        );
        crate::storage::ibd_utxo_muhash::apply_snapshot_coin(
            &mut expected_muhash,
            &max_valid_op,
            &max_valid,
            true,
        );
        assert_eq!(
            actual_muhash.serialize_running_state(),
            expected_muhash.serialize_running_state()
        );
    }

    #[cfg(feature = "production")]
    #[test]
    fn reorg_enforces_protocol_hashcover_activation_on_heavier_fork() {
        let dir = tempfile::tempdir().unwrap();
        let storage = crate::storage::Storage::new(dir.path()).unwrap();
        let protocol_active = BitcoinProtocolEngine::new(ProtocolVersion::Regtest)
            .unwrap()
            .with_hashcover_activation_height(Some(1));
        let protocol_disabled = BitcoinProtocolEngine::new(ProtocolVersion::Regtest)
            .unwrap()
            .with_hashcover_activation_height(None);

        let genesis = protocol_active.get_network_params().genesis_block.clone();
        let genesis_hash = storage.blocks().get_block_hash(&genesis);
        storage.blocks().store_block(&genesis).unwrap();
        storage
            .blocks()
            .store_witness(&genesis_hash, &[vec![vec![]]])
            .unwrap();
        storage.blocks().store_height(0, &genesis_hash).unwrap();
        storage.chain().initialize(&genesis.header).unwrap();
        storage
            .chain()
            .block_index()
            .insert(&genesis_hash, 0, &[0u8; 32], BlockIndexStatus::Valid)
            .unwrap();
        storage
            .chain()
            .cache_block_chainwork(&genesis_hash, &genesis.header, 0)
            .unwrap();

        // Pre-existing P2MR witness v2 UTXO (OP_2 PUSH32 <32 bytes>) at height 0.
        let p2mr_outpoint = OutPoint {
            hash: [0x42; 32],
            index: 0,
        };
        let mut p2mr_spk = vec![0x52, 0x20];
        p2mr_spk.extend_from_slice(&[0x11; 32]);
        let p2mr_utxo = Arc::new(UTXO {
            value: 50_000,
            script_pubkey: p2mr_spk.into(),
            height: 0,
            is_coinbase: false,
        });

        // Active chain: genesis -> block 1a (coinbase only).
        let block_1a = mine_regtest_block(
            genesis_hash,
            genesis.header.timestamp + 60,
            vec![coinbase_tx(1, 0xaa)],
        );
        let hash_1a = storage.blocks().get_block_hash(&block_1a);
        let mut utxo_set = UtxoSet::default();
        utxo_set.insert(p2mr_outpoint, Arc::clone(&p2mr_utxo));

        let ctx_1a = protocol_active.connect_block_validation_context(
            Some(&[genesis.header.clone()]),
            block_1a.header.timestamp,
        );
        let (res_1a, new_utxo_set, undo_1a) =
            blvm_consensus::block::connect_block(&block_1a, &[vec![vec![]]], utxo_set, 1, &ctx_1a)
                .unwrap();
        assert!(
            matches!(res_1a, blvm_protocol::ValidationResult::Valid),
            "block 1a failed validation: {res_1a:?}"
        );
        utxo_set = new_utxo_set;

        storage.blocks().store_block(&block_1a).unwrap();
        storage
            .blocks()
            .store_witness(&hash_1a, &[vec![vec![]]])
            .unwrap();
        storage.blocks().store_height(1, &hash_1a).unwrap();
        storage.blocks().store_undo_log(&hash_1a, &undo_1a).unwrap();
        storage
            .chain()
            .block_index()
            .insert(&hash_1a, 1, &genesis_hash, BlockIndexStatus::Valid)
            .unwrap();
        storage
            .chain()
            .cache_block_chainwork(&hash_1a, &block_1a.header, 1)
            .unwrap();
        storage
            .chain()
            .update_tip(&hash_1a, &block_1a.header, 1)
            .unwrap();

        // Heavier fork: genesis -> block 1b (spends P2MR UTXO with empty witness) -> block 2b.
        // An empty-witness spend of a 34-byte witness v2 output is valid pre-activation
        // (anyone-can-spend unknown witness program) and invalid once Hashcover is active.
        let p2mr_spend = Transaction {
            version: 2,
            inputs: vec![TransactionInput {
                prevout: p2mr_outpoint,
                script_sig: vec![],
                sequence: 0xffff_ffff,
            }]
            .into(),
            outputs: vec![TransactionOutput {
                value: 49_000,
                script_pubkey: vec![0x51],
            }]
            .into(),
            lock_time: 0,
        };
        let _ = calculate_tx_id(&p2mr_spend);
        let block_1b = mine_regtest_block(
            genesis_hash,
            genesis.header.timestamp + 120,
            vec![coinbase_tx(1, 0xbb), p2mr_spend],
        );
        let hash_1b = storage.blocks().get_block_hash(&block_1b);
        storage.blocks().store_block(&block_1b).unwrap();
        storage
            .blocks()
            .store_witness(&hash_1b, &[vec![vec![]], vec![vec![]]])
            .unwrap();
        storage
            .chain()
            .block_index()
            .insert(&hash_1b, 1, &genesis_hash, BlockIndexStatus::Valid)
            .unwrap();
        storage
            .chain()
            .cache_block_chainwork(&hash_1b, &block_1b.header, 1)
            .unwrap();

        let block_2b = mine_regtest_block(
            hash_1b,
            genesis.header.timestamp + 180,
            vec![coinbase_tx(2, 0xcc)],
        );
        let hash_2b = storage.blocks().get_block_hash(&block_2b);
        storage.blocks().store_block(&block_2b).unwrap();
        storage
            .blocks()
            .store_witness(&hash_2b, &[vec![vec![]]])
            .unwrap();
        storage
            .chain()
            .block_index()
            .insert(&hash_2b, 2, &hash_1b, BlockIndexStatus::Valid)
            .unwrap();
        storage
            .chain()
            .cache_block_chainwork(&hash_2b, &block_2b.header, 2)
            .unwrap();

        // With Hashcover active at height 1, reorg MUST reject the heavier fork and preserve tip 1a.
        let err = try_activate_heavier_fork(
            &storage,
            storage.blocks().as_ref(),
            &protocol_active,
            &hash_2b,
            &mut utxo_set,
            None,
            None,
        );
        assert!(
            err.is_err(),
            "reorg must reject invalid empty-witness P2MR spend when Hashcover is active: {err:?}"
        );
        assert_eq!(storage.chain().get_tip_hash().unwrap(), Some(hash_1a));

        // With Hashcover disabled on protocol, the exact same heavier fork activates cleanly.
        let activated = try_activate_heavier_fork(
            &storage,
            storage.blocks().as_ref(),
            &protocol_disabled,
            &hash_2b,
            &mut utxo_set,
            None,
            None,
        )
        .expect("reorg with Hashcover disabled should succeed on pre-activation v2 witness");
        assert!(activated);
        assert_eq!(storage.chain().get_tip_hash().unwrap(), Some(hash_2b));
    }

    #[cfg(feature = "production")]
    fn anyone_can_spend(value: i64) -> TransactionOutput {
        TransactionOutput {
            value,
            script_pubkey: vec![0x51],
        }
    }

    #[cfg(feature = "production")]
    fn spend_op_true(prevout: OutPoint, value: i64) -> Transaction {
        Transaction {
            version: 2,
            inputs: vec![TransactionInput {
                prevout,
                script_sig: vec![],
                sequence: 0xffff_ffff,
            }]
            .into(),
            outputs: vec![anyone_can_spend(value)].into(),
            lock_time: 0,
        }
    }

    #[cfg(feature = "production")]
    fn coin_op_true(value: i64, height: u64) -> UTXO {
        UTXO {
            value,
            script_pubkey: vec![0x51].into(),
            height,
            is_coinbase: false,
        }
    }

    #[cfg(feature = "production")]
    struct Bip30ReorgFixture {
        _dir: tempfile::TempDir,
        storage: Storage,
        protocol: BitcoinProtocolEngine,
        active_tip: Hash,
        fork_tip: Hash,
        live_txid: Hash,
        spend_coin: OutPoint,
    }

    #[cfg(feature = "production")]
    fn index_connected_block(
        storage: &Storage,
        block: &Block,
        hash: Hash,
        height: u64,
        parent: Hash,
        undo: &BlockUndoLog,
        witnesses: &[Vec<Witness>],
    ) {
        storage.blocks().store_block(block).unwrap();
        storage.blocks().store_witness(&hash, witnesses).unwrap();
        storage.blocks().store_height(height, &hash).unwrap();
        storage.blocks().store_undo_log(&hash, undo).unwrap();
        storage
            .chain()
            .block_index()
            .insert(&hash, height, &parent, BlockIndexStatus::Valid)
            .unwrap();
        storage
            .chain()
            .cache_block_chainwork(&hash, &block.header, height)
            .unwrap();
        storage
            .chain()
            .update_tip(&hash, &block.header, height)
            .unwrap();
    }

    #[cfg(feature = "production")]
    fn index_side_block(
        storage: &Storage,
        block: &Block,
        hash: Hash,
        height: u64,
        parent: Hash,
        witnesses: &[Vec<Witness>],
    ) {
        storage.blocks().store_block(block).unwrap();
        storage.blocks().store_witness(&hash, witnesses).unwrap();
        storage.blocks().store_height(height, &hash).unwrap();
        storage
            .chain()
            .block_index()
            .insert(&hash, height, &parent, BlockIndexStatus::Valid)
            .unwrap();
        storage
            .chain()
            .cache_block_chainwork(&hash, &block.header, height)
            .unwrap();
    }

    /// ChainTable or snapshot reorg fixture. Active tip is height 2. The fork is
    /// height 3. When `fork_spends` is true the first fork block spends `S`, so
    /// the sparse connect map is non-empty. When `duplicate_live` is true that
    /// spend also recreates the still-unspent txid of `T`.
    #[cfg(feature = "production")]
    fn bip30_reorg_fixture(snapshot: bool, duplicate_live: bool) -> Bip30ReorgFixture {
        bip30_reorg_fixture_with_fork(snapshot, duplicate_live, true)
    }

    #[cfg(feature = "production")]
    fn bip30_reorg_fixture_with_fork(
        snapshot: bool,
        duplicate_live: bool,
        fork_spends: bool,
    ) -> Bip30ReorgFixture {
        assert!(
            fork_spends || !duplicate_live,
            "a coinbase-only fork cannot carry the duplicate spend"
        );
        let dir = tempfile::tempdir().unwrap();
        let storage = Storage::new(dir.path()).unwrap();
        let protocol = BitcoinProtocolEngine::new(ProtocolVersion::Regtest).unwrap();
        let genesis = protocol.get_network_params().genesis_block.clone();
        let genesis_hash = storage.blocks().get_block_hash(&genesis);
        storage.blocks().store_block(&genesis).unwrap();
        storage
            .blocks()
            .store_witness(&genesis_hash, &[vec![vec![]]])
            .unwrap();
        storage.blocks().store_height(0, &genesis_hash).unwrap();
        storage.chain().initialize(&genesis.header).unwrap();
        storage
            .chain()
            .block_index()
            .insert(&genesis_hash, 0, &[0u8; 32], BlockIndexStatus::Valid)
            .unwrap();
        storage
            .chain()
            .cache_block_chainwork(&genesis_hash, &genesis.header, 0)
            .unwrap();

        let spend_coin = OutPoint {
            hash: [0x22; 32],
            index: 0,
        };
        let duplicate = spend_op_true(spend_coin, 49_000);
        let live_txid = calculate_tx_id(&duplicate);
        let live_coin = OutPoint {
            hash: live_txid,
            index: 0,
        };
        let live_utxo = coin_op_true(40_000, 0);
        let spend_utxo = coin_op_true(50_000, 0);

        let mut utxo_set = UtxoSet::default();
        utxo_set.insert(live_coin, Arc::new(live_utxo.clone()));
        utxo_set.insert(spend_coin, Arc::new(spend_utxo.clone()));

        let block_1a = mine_regtest_block(
            genesis_hash,
            genesis.header.timestamp + 60,
            vec![coinbase_tx(1, 0xa1)],
        );
        let hash_1a = storage.blocks().get_block_hash(&block_1a);
        let ctx_1a = protocol.connect_block_validation_context(
            Some(std::slice::from_ref(&genesis.header)),
            block_1a.header.timestamp,
        );
        let (res_1a, next, undo_1a) =
            blvm_consensus::block::connect_block(&block_1a, &[vec![vec![]]], utxo_set, 1, &ctx_1a)
                .unwrap();
        assert!(
            matches!(res_1a, blvm_protocol::ValidationResult::Valid),
            "active block 1 failed: {res_1a:?}"
        );
        utxo_set = next;
        index_connected_block(
            &storage,
            &block_1a,
            hash_1a,
            1,
            genesis_hash,
            &undo_1a,
            &[vec![vec![]]],
        );

        let block_2a = mine_regtest_block(
            hash_1a,
            genesis.header.timestamp + 120,
            vec![coinbase_tx(2, 0xa2)],
        );
        let hash_2a = storage.blocks().get_block_hash(&block_2a);
        let ctx_2a = protocol.connect_block_validation_context(
            Some(&[genesis.header.clone(), block_1a.header.clone()]),
            block_2a.header.timestamp,
        );
        let (res_2a, next, undo_2a) =
            blvm_consensus::block::connect_block(&block_2a, &[vec![vec![]]], utxo_set, 2, &ctx_2a)
                .unwrap();
        assert!(
            matches!(res_2a, blvm_protocol::ValidationResult::Valid),
            "active block 2 failed: {res_2a:?}"
        );
        utxo_set = next;
        index_connected_block(
            &storage,
            &block_2a,
            hash_2a,
            2,
            hash_1a,
            &undo_2a,
            &[vec![vec![]]],
        );

        if snapshot {
            let tree = storage.open_tree("ibd_utxos_ckpt_a").unwrap();
            let codec = storage.utxo_value_codec();
            for (outpoint, utxo) in utxo_set.iter() {
                tree.insert(
                    &outpoint_to_key(outpoint),
                    &encode_utxo_with_codec(codec, utxo).unwrap(),
                )
                .unwrap();
            }
            storage.chain().force_set_engine_export_height(2).unwrap();
            assert!(storage.open_engine_resume_snapshot().unwrap().is_some());
        } else {
            storage.utxos().store_utxo_set(&utxo_set).unwrap();
            assert!(storage.open_engine_resume_snapshot().unwrap().is_none());
            assert_eq!(
                storage
                    .chain()
                    .get_engine_export_height()
                    .unwrap()
                    .unwrap_or(0),
                0
            );
        }
        assert!(storage.chain_txid_is_unspent(&live_txid).unwrap());

        let (block_1b, witnesses_1b) = if fork_spends {
            let fork_spend = if duplicate_live {
                duplicate
            } else {
                spend_op_true(spend_coin, 48_000)
            };
            (
                mine_regtest_block(
                    genesis_hash,
                    genesis.header.timestamp + 180,
                    vec![coinbase_tx(1, 0xb1), fork_spend],
                ),
                vec![vec![vec![]], vec![vec![]]],
            )
        } else {
            (
                mine_regtest_block(
                    genesis_hash,
                    genesis.header.timestamp + 180,
                    vec![coinbase_tx(1, 0xb1)],
                ),
                vec![vec![vec![]]],
            )
        };
        let hash_1b = storage.blocks().get_block_hash(&block_1b);
        index_side_block(&storage, &block_1b, hash_1b, 1, genesis_hash, &witnesses_1b);

        let block_2b = mine_regtest_block(
            hash_1b,
            genesis.header.timestamp + 240,
            vec![coinbase_tx(2, 0xb2)],
        );
        let hash_2b = storage.blocks().get_block_hash(&block_2b);
        index_side_block(&storage, &block_2b, hash_2b, 2, hash_1b, &[vec![vec![]]]);

        let block_3b = mine_regtest_block(
            hash_2b,
            genesis.header.timestamp + 300,
            vec![coinbase_tx(3, 0xb3)],
        );
        let hash_3b = storage.blocks().get_block_hash(&block_3b);
        index_side_block(&storage, &block_3b, hash_3b, 3, hash_2b, &[vec![vec![]]]);

        Bip30ReorgFixture {
            _dir: dir,
            storage,
            protocol,
            active_tip: hash_2a,
            fork_tip: hash_3b,
            live_txid,
            spend_coin,
        }
    }

    #[cfg(feature = "production")]
    fn assert_bip30_refuse(fixture: &Bip30ReorgFixture, err: anyhow::Error) {
        let msg = format!("{err:#}");
        assert!(msg.contains("BIP30"), "expected BIP30 refuse, got {msg}");
        assert_eq!(
            fixture.storage.chain().get_tip_hash().unwrap(),
            Some(fixture.active_tip)
        );
        assert!(
            fixture
                .storage
                .chain_txid_is_unspent(&fixture.live_txid)
                .unwrap()
        );
        assert!(
            fixture
                .storage
                .utxos()
                .get_utxo(&fixture.spend_coin)
                .unwrap()
                .is_some(),
            "abort must restore the ancestor spend coin"
        );
    }

    #[cfg(feature = "production")]
    #[test]
    fn chaintables_reorg_refuses_bip30_duplicate_unspent_txid() {
        let fixture = bip30_reorg_fixture(false, true);
        let mut utxo_set = UtxoSet::default();
        let err = try_activate_heavier_fork(
            &fixture.storage,
            fixture.storage.blocks().as_ref(),
            &fixture.protocol,
            &fixture.fork_tip,
            &mut utxo_set,
            None,
            None,
        )
        .expect_err("ChainTable reorg must refuse a BIP30 duplicate");
        let msg = format!("{err:#}");
        assert!(
            msg.contains("BIP30 duplicate txid"),
            "expected disk-walk BIP30 refuse, got {msg}"
        );
        assert_bip30_refuse(&fixture, err);
    }

    #[cfg(feature = "production")]
    #[test]
    fn chaintables_reorg_activates_when_fork_does_not_duplicate() {
        let fixture = bip30_reorg_fixture(false, false);
        let mut utxo_set = UtxoSet::default();
        let activated = try_activate_heavier_fork(
            &fixture.storage,
            fixture.storage.blocks().as_ref(),
            &fixture.protocol,
            &fixture.fork_tip,
            &mut utxo_set,
            None,
            None,
        )
        .expect("ChainTable reorg without a duplicate should activate");
        assert!(activated);
        assert_eq!(
            fixture.storage.chain().get_tip_hash().unwrap(),
            Some(fixture.fork_tip)
        );
        assert!(utxo_set.is_empty());
        assert!(
            fixture
                .storage
                .chain_txid_is_unspent(&fixture.live_txid)
                .unwrap()
        );
        assert!(
            fixture
                .storage
                .utxos()
                .get_utxo(&fixture.spend_coin)
                .unwrap()
                .is_none(),
            "accepted fork must spend S"
        );
    }

    #[cfg(feature = "production")]
    #[test]
    fn snapshot_reorg_refuses_bip30_duplicate_unspent_txid() {
        let fixture = bip30_reorg_fixture(true, true);
        let mut utxo_set = UtxoSet::default();
        let err = try_activate_heavier_fork(
            &fixture.storage,
            fixture.storage.blocks().as_ref(),
            &fixture.protocol,
            &fixture.fork_tip,
            &mut utxo_set,
            None,
            None,
        )
        .expect_err("snapshot reorg must refuse a BIP30 duplicate");
        let msg = format!("{err:#}");
        assert!(
            msg.contains("BIP30 duplicate txid"),
            "expected disk-walk BIP30 refuse, got {msg}"
        );
        assert_eq!(
            fixture.storage.chain().get_tip_hash().unwrap(),
            Some(fixture.active_tip)
        );
        assert!(
            fixture
                .storage
                .chain_txid_is_unspent(&fixture.live_txid)
                .unwrap()
        );
        let snapshot = fixture
            .storage
            .open_engine_resume_snapshot()
            .unwrap()
            .expect("snapshot refuse must leave the resume tree open");
        let key = outpoint_to_key(&fixture.spend_coin);
        assert!(
            snapshot.1.get(&key).unwrap().is_some(),
            "abort must restore the ancestor spend coin on the snapshot"
        );
    }

    #[cfg(feature = "production")]
    #[test]
    fn snapshot_reorg_activates_when_fork_does_not_duplicate() {
        let fixture = bip30_reorg_fixture(true, false);
        let mut utxo_set = UtxoSet::default();
        let activated = try_activate_heavier_fork(
            &fixture.storage,
            fixture.storage.blocks().as_ref(),
            &fixture.protocol,
            &fixture.fork_tip,
            &mut utxo_set,
            None,
            None,
        )
        .expect("snapshot reorg without a duplicate should activate");
        assert!(activated);
        assert_eq!(
            fixture.storage.chain().get_tip_hash().unwrap(),
            Some(fixture.fork_tip)
        );
        assert!(utxo_set.is_empty());
        assert!(
            fixture
                .storage
                .chain_txid_is_unspent(&fixture.live_txid)
                .unwrap()
        );
    }

    #[cfg(feature = "production")]
    #[test]
    fn chaintables_reorg_activates_coinbase_only_fork() {
        let fixture = bip30_reorg_fixture_with_fork(false, false, false);
        let mut utxo_set = UtxoSet::default();
        let activated = try_activate_heavier_fork(
            &fixture.storage,
            fixture.storage.blocks().as_ref(),
            &fixture.protocol,
            &fixture.fork_tip,
            &mut utxo_set,
            None,
            None,
        )
        .expect("coinbase-only ChainTable fork should activate");
        assert!(activated);
        assert_eq!(
            fixture.storage.chain().get_tip_hash().unwrap(),
            Some(fixture.fork_tip)
        );
        assert!(utxo_set.is_empty());
        assert!(
            fixture
                .storage
                .utxos()
                .get_utxo(&fixture.spend_coin)
                .unwrap()
                .is_some()
        );
        assert!(
            fixture
                .storage
                .chain_txid_is_unspent(&fixture.live_txid)
                .unwrap()
        );
    }

    #[cfg(feature = "production")]
    #[test]
    fn snapshot_reorg_activates_coinbase_only_fork() {
        let fixture = bip30_reorg_fixture_with_fork(true, false, false);
        let mut utxo_set = UtxoSet::default();
        let activated = try_activate_heavier_fork(
            &fixture.storage,
            fixture.storage.blocks().as_ref(),
            &fixture.protocol,
            &fixture.fork_tip,
            &mut utxo_set,
            None,
            None,
        )
        .expect("coinbase-only snapshot fork should activate");
        assert!(activated);
        assert_eq!(
            fixture.storage.chain().get_tip_hash().unwrap(),
            Some(fixture.fork_tip)
        );
        assert!(utxo_set.is_empty());
        let snapshot = fixture
            .storage
            .open_engine_resume_snapshot()
            .unwrap()
            .expect("accepted snapshot fork must keep the resume tree open");
        assert!(
            snapshot
                .1
                .get(&outpoint_to_key(&fixture.spend_coin))
                .unwrap()
                .is_some()
        );
        assert!(
            fixture
                .storage
                .chain_txid_is_unspent(&fixture.live_txid)
                .unwrap()
        );
    }

    #[cfg(feature = "production")]
    #[test]
    fn memory_set_reorg_refuses_bip30_duplicate_unspent_txid() {
        let fixture = bip30_reorg_fixture(false, true);
        let mut utxo_set = fixture.storage.load_chain_utxo_set().unwrap();
        assert!(
            !utxo_set.is_empty(),
            "memory-mode reorg needs the full chain set"
        );
        let err = try_activate_heavier_fork(
            &fixture.storage,
            fixture.storage.blocks().as_ref(),
            &fixture.protocol,
            &fixture.fork_tip,
            &mut utxo_set,
            None,
            None,
        )
        .expect_err("memory-mode reorg must refuse a BIP30 duplicate");
        let msg = format!("{err:#}");
        assert!(
            msg.contains("BIP30: duplicate transaction id"),
            "expected connect-block BIP30 refuse, got {msg}"
        );
        assert!(
            !msg.contains("BIP30 duplicate txid"),
            "memory-mode reorg must not take the disk walk, got {msg}"
        );
        assert_eq!(
            fixture.storage.chain().get_tip_hash().unwrap(),
            Some(fixture.active_tip)
        );
        assert!(
            fixture
                .storage
                .chain_txid_is_unspent(&fixture.live_txid)
                .unwrap()
        );
        assert!(
            fixture
                .storage
                .utxos()
                .get_utxo(&fixture.spend_coin)
                .unwrap()
                .is_some(),
            "memory-mode refuse must leave the ancestor spend coin"
        );
    }

    #[cfg(feature = "production")]
    #[test]
    fn memory_set_reorg_activates_when_fork_does_not_duplicate() {
        let fixture = bip30_reorg_fixture(false, false);
        let mut utxo_set = fixture.storage.load_chain_utxo_set().unwrap();
        assert!(
            !utxo_set.is_empty(),
            "memory-mode reorg needs the full chain set"
        );
        let activated = try_activate_heavier_fork(
            &fixture.storage,
            fixture.storage.blocks().as_ref(),
            &fixture.protocol,
            &fixture.fork_tip,
            &mut utxo_set,
            None,
            None,
        )
        .expect("memory-mode reorg without a duplicate should activate");
        assert!(activated);
        assert_eq!(
            fixture.storage.chain().get_tip_hash().unwrap(),
            Some(fixture.fork_tip)
        );
        assert!(
            !utxo_set.contains_key(&fixture.spend_coin),
            "accepted memory-mode fork must spend S"
        );
        assert!(
            fixture
                .storage
                .chain_txid_is_unspent(&fixture.live_txid)
                .unwrap()
        );
    }

    #[cfg(feature = "production")]
    fn drop_live_txid_output(fixture: &Bip30ReorgFixture, snapshot: bool) {
        let live_coin = OutPoint {
            hash: fixture.live_txid,
            index: 0,
        };
        if snapshot {
            let tree = fixture
                .storage
                .open_engine_resume_snapshot()
                .unwrap()
                .expect("snapshot fixture must keep the resume tree open")
                .1;
            tree.remove(&outpoint_to_key(&live_coin)).unwrap();
        } else {
            fixture.storage.utxos().remove_utxo(&live_coin).unwrap();
        }
        assert!(
            !fixture
                .storage
                .chain_txid_is_unspent(&fixture.live_txid)
                .unwrap(),
            "fully spent T must leave no unspent output"
        );
    }

    #[cfg(feature = "production")]
    fn index_three_block_fork(
        fixture: &Bip30ReorgFixture,
        block_1: Block,
        witnesses_1: &[Vec<Witness>],
        block_2_txs: Vec<Transaction>,
        witnesses_2: &[Vec<Witness>],
    ) -> Hash {
        let genesis = fixture
            .storage
            .blocks()
            .get_hash_by_height(0)
            .unwrap()
            .unwrap();
        let hash_1 = fixture.storage.blocks().get_block_hash(&block_1);
        index_side_block(&fixture.storage, &block_1, hash_1, 1, genesis, witnesses_1);
        let block_2 = mine_regtest_block(hash_1, block_1.header.timestamp + 60, block_2_txs);
        let hash_2 = fixture.storage.blocks().get_block_hash(&block_2);
        index_side_block(&fixture.storage, &block_2, hash_2, 2, hash_1, witnesses_2);
        let block_3 = mine_regtest_block(
            hash_2,
            block_2.header.timestamp + 60,
            vec![coinbase_tx(3, 0xc3)],
        );
        let hash_3 = fixture.storage.blocks().get_block_hash(&block_3);
        index_side_block(
            &fixture.storage,
            &block_3,
            hash_3,
            3,
            hash_2,
            &[vec![vec![]]],
        );
        hash_3
    }

    #[cfg(feature = "production")]
    #[test]
    fn chaintables_reorg_refuses_bip30_duplicate_on_later_fork_block() {
        let fixture = bip30_reorg_fixture_with_fork(false, false, false);
        let genesis = fixture
            .storage
            .blocks()
            .get_hash_by_height(0)
            .unwrap()
            .unwrap();
        let genesis_time = fixture
            .storage
            .blocks()
            .get_block(&genesis)
            .unwrap()
            .unwrap()
            .header
            .timestamp;
        let block_1 = mine_regtest_block(genesis, genesis_time + 180, vec![coinbase_tx(1, 0xc1)]);
        let recreate = spend_op_true(fixture.spend_coin, 49_000);
        assert_eq!(calculate_tx_id(&recreate), fixture.live_txid);
        let fork_tip = index_three_block_fork(
            &fixture,
            block_1,
            &[vec![vec![]]],
            vec![coinbase_tx(2, 0xc2), recreate],
            &[vec![vec![]], vec![vec![]]],
        );

        let mut utxo_set = UtxoSet::default();
        let err = try_activate_heavier_fork(
            &fixture.storage,
            fixture.storage.blocks().as_ref(),
            &fixture.protocol,
            &fork_tip,
            &mut utxo_set,
            None,
            None,
        )
        .expect_err("later fork block must still refuse a live BIP30 duplicate");
        let msg = format!("{err:#}");
        assert!(
            msg.contains("BIP30 duplicate txid"),
            "expected disk-walk BIP30 refuse, got {msg}"
        );
        assert_bip30_refuse(&fixture, err);
    }

    #[cfg(feature = "production")]
    #[test]
    fn chaintables_reorg_activates_when_fork_spends_then_recreates_txid() {
        let fixture = bip30_reorg_fixture_with_fork(false, false, false);
        let genesis = fixture
            .storage
            .blocks()
            .get_hash_by_height(0)
            .unwrap()
            .unwrap();
        let genesis_time = fixture
            .storage
            .blocks()
            .get_block(&genesis)
            .unwrap()
            .unwrap()
            .header
            .timestamp;
        let live_coin = OutPoint {
            hash: fixture.live_txid,
            index: 0,
        };
        let block_1 = mine_regtest_block(
            genesis,
            genesis_time + 180,
            vec![coinbase_tx(1, 0xd1), spend_op_true(live_coin, 39_000)],
        );
        let recreate = spend_op_true(fixture.spend_coin, 49_000);
        assert_eq!(calculate_tx_id(&recreate), fixture.live_txid);
        let fork_tip = index_three_block_fork(
            &fixture,
            block_1,
            &[vec![vec![]], vec![vec![]]],
            vec![coinbase_tx(2, 0xd2), recreate],
            &[vec![vec![]], vec![vec![]]],
        );

        let mut utxo_set = UtxoSet::default();
        let activated = try_activate_heavier_fork(
            &fixture.storage,
            fixture.storage.blocks().as_ref(),
            &fixture.protocol,
            &fork_tip,
            &mut utxo_set,
            None,
            None,
        )
        .expect("recreating a txid after the fork spent every output should activate");
        assert!(activated);
        assert_eq!(
            fixture.storage.chain().get_tip_hash().unwrap(),
            Some(fork_tip)
        );
        assert!(utxo_set.is_empty());
        assert!(
            fixture
                .storage
                .chain_txid_is_unspent(&fixture.live_txid)
                .unwrap(),
            "the recreating spend leaves a new unspent output of T"
        );
    }

    #[cfg(feature = "production")]
    #[test]
    fn chaintables_reorg_activates_when_duplicate_txid_is_fully_spent() {
        let fixture = bip30_reorg_fixture(false, true);
        drop_live_txid_output(&fixture, false);
        let mut utxo_set = UtxoSet::default();
        let activated = try_activate_heavier_fork(
            &fixture.storage,
            fixture.storage.blocks().as_ref(),
            &fixture.protocol,
            &fixture.fork_tip,
            &mut utxo_set,
            None,
            None,
        )
        .expect("recreating a fully spent txid should activate");
        assert!(activated);
        assert_eq!(
            fixture.storage.chain().get_tip_hash().unwrap(),
            Some(fixture.fork_tip)
        );
        assert!(utxo_set.is_empty());
        assert!(
            fixture
                .storage
                .chain_txid_is_unspent(&fixture.live_txid)
                .unwrap(),
            "the recreating spend leaves a new unspent output of T"
        );
        assert!(
            fixture
                .storage
                .utxos()
                .get_utxo(&fixture.spend_coin)
                .unwrap()
                .is_none(),
            "accepted fork must spend S"
        );
    }

    #[cfg(feature = "production")]
    #[test]
    fn snapshot_reorg_activates_when_duplicate_txid_is_fully_spent() {
        let fixture = bip30_reorg_fixture(true, true);
        drop_live_txid_output(&fixture, true);
        let mut utxo_set = UtxoSet::default();
        let activated = try_activate_heavier_fork(
            &fixture.storage,
            fixture.storage.blocks().as_ref(),
            &fixture.protocol,
            &fixture.fork_tip,
            &mut utxo_set,
            None,
            None,
        )
        .expect("snapshot reorg recreating a fully spent txid should activate");
        assert!(activated);
        assert_eq!(
            fixture.storage.chain().get_tip_hash().unwrap(),
            Some(fixture.fork_tip)
        );
        assert!(utxo_set.is_empty());
        assert!(
            fixture
                .storage
                .chain_txid_is_unspent(&fixture.live_txid)
                .unwrap(),
            "the recreating spend leaves a new unspent output of T"
        );
    }

    #[cfg(feature = "production")]
    #[test]
    fn snapshot_reorg_refuses_bip30_duplicate_on_later_fork_block() {
        let fixture = bip30_reorg_fixture_with_fork(true, false, false);
        let genesis = fixture
            .storage
            .blocks()
            .get_hash_by_height(0)
            .unwrap()
            .unwrap();
        let genesis_time = fixture
            .storage
            .blocks()
            .get_block(&genesis)
            .unwrap()
            .unwrap()
            .header
            .timestamp;
        let block_1 = mine_regtest_block(genesis, genesis_time + 180, vec![coinbase_tx(1, 0xc1)]);
        let recreate = spend_op_true(fixture.spend_coin, 49_000);
        assert_eq!(calculate_tx_id(&recreate), fixture.live_txid);
        let fork_tip = index_three_block_fork(
            &fixture,
            block_1,
            &[vec![vec![]]],
            vec![coinbase_tx(2, 0xc2), recreate],
            &[vec![vec![]], vec![vec![]]],
        );

        let mut utxo_set = UtxoSet::default();
        let err = try_activate_heavier_fork(
            &fixture.storage,
            fixture.storage.blocks().as_ref(),
            &fixture.protocol,
            &fork_tip,
            &mut utxo_set,
            None,
            None,
        )
        .expect_err("later snapshot fork block must still refuse a live BIP30 duplicate");
        let msg = format!("{err:#}");
        assert!(
            msg.contains("BIP30 duplicate txid"),
            "expected disk-walk BIP30 refuse, got {msg}"
        );
        assert_eq!(
            fixture.storage.chain().get_tip_hash().unwrap(),
            Some(fixture.active_tip)
        );
        assert!(
            fixture
                .storage
                .chain_txid_is_unspent(&fixture.live_txid)
                .unwrap()
        );
        let snapshot = fixture
            .storage
            .open_engine_resume_snapshot()
            .unwrap()
            .expect("snapshot refuse must leave the resume tree open");
        assert!(
            snapshot
                .1
                .get(&outpoint_to_key(&fixture.spend_coin))
                .unwrap()
                .is_some(),
            "abort must restore the ancestor spend coin on the snapshot"
        );
    }

    #[cfg(feature = "production")]
    #[test]
    fn snapshot_reorg_activates_when_fork_spends_then_recreates_txid() {
        let fixture = bip30_reorg_fixture_with_fork(true, false, false);
        let genesis = fixture
            .storage
            .blocks()
            .get_hash_by_height(0)
            .unwrap()
            .unwrap();
        let genesis_time = fixture
            .storage
            .blocks()
            .get_block(&genesis)
            .unwrap()
            .unwrap()
            .header
            .timestamp;
        let live_coin = OutPoint {
            hash: fixture.live_txid,
            index: 0,
        };
        let block_1 = mine_regtest_block(
            genesis,
            genesis_time + 180,
            vec![coinbase_tx(1, 0xd1), spend_op_true(live_coin, 39_000)],
        );
        let recreate = spend_op_true(fixture.spend_coin, 49_000);
        assert_eq!(calculate_tx_id(&recreate), fixture.live_txid);
        let fork_tip = index_three_block_fork(
            &fixture,
            block_1,
            &[vec![vec![]], vec![vec![]]],
            vec![coinbase_tx(2, 0xd2), recreate],
            &[vec![vec![]], vec![vec![]]],
        );

        let mut utxo_set = UtxoSet::default();
        let activated = try_activate_heavier_fork(
            &fixture.storage,
            fixture.storage.blocks().as_ref(),
            &fixture.protocol,
            &fork_tip,
            &mut utxo_set,
            None,
            None,
        )
        .expect("snapshot fork that spends then recreates the txid should activate");
        assert!(activated);
        assert_eq!(
            fixture.storage.chain().get_tip_hash().unwrap(),
            Some(fork_tip)
        );
        assert!(utxo_set.is_empty());
        assert!(
            fixture
                .storage
                .chain_txid_is_unspent(&fixture.live_txid)
                .unwrap(),
            "the recreating spend leaves a new unspent output of T"
        );
    }
}

#[cfg(test)]
mod invalidation_tests {
    use super::*;
    use blvm_consensus::reorganization::UndoEntry;
    use blvm_protocol::{BlockHeader, OutPoint, UTXO};
    use std::sync::Arc;

    fn header(prev: Hash, n: u64) -> BlockHeader {
        BlockHeader {
            version: 1,
            prev_block_hash: prev,
            merkle_root: [0u8; 32],
            timestamp: 1_600_000_000 + n,
            bits: 0,
            nonce: n,
        }
    }

    fn coin(n: u8) -> (OutPoint, UTXO) {
        (
            OutPoint {
                hash: [n; 32],
                index: 0,
            },
            UTXO {
                value: 10_000 + i64::from(n),
                script_pubkey: vec![0x51].into(),
                height: u64::from(n),
                is_coinbase: false,
            },
        )
    }

    fn muhash(coins: &[(OutPoint, UTXO)]) -> blvm_muhash::MuHash3072 {
        let mut m = blvm_muhash::MuHash3072::new();
        for (o, u) in coins {
            crate::storage::ibd_utxo_muhash::apply_snapshot_coin(&mut m, o, u, true);
        }
        m
    }

    /// Genesis plus three blocks, each creating one coin. Block 4 is a header only.
    fn chain(dir: &std::path::Path, snapshot: bool) -> (Storage, Vec<Hash>) {
        chain_on(Storage::new(dir).unwrap(), snapshot)
    }

    fn chain_on(s: Storage, snapshot: bool) -> (Storage, Vec<Hash>) {
        let genesis = header([0u8; 32], 0);
        s.chain().initialize(&genesis).unwrap();
        let mut hashes = vec![s.chain().get_tip_hash().unwrap().unwrap()];
        s.blocks().store_header(&hashes[0], &genesis).unwrap();
        s.blocks().store_height(0, &hashes[0]).unwrap();
        let tree = s
            .open_tree(crate::storage::ibd_engine::ckpt_tree_for_slot(0))
            .unwrap();
        let coins: Vec<_> = (0..4).map(coin).collect();
        for (o, u) in &coins {
            if snapshot {
                let bytes = crate::storage::utxo_value_codec::encode_utxo_with_codec(
                    s.utxo_value_codec(),
                    u,
                )
                .unwrap();
                tree.insert(&crate::storage::disk_utxo::outpoint_to_key(o), &bytes)
                    .unwrap();
            } else {
                s.utxos().add_utxo(o, u).unwrap();
            }
        }
        for h in 1..4u64 {
            let hdr = header(hashes[h as usize - 1], h);
            let hash = s.blocks().get_header_hash(&hdr);
            s.blocks().store_header(&hash, &hdr).unwrap();
            s.blocks().store_height(h, &hash).unwrap();
            let mut undo = BlockUndoLog::new();
            undo.push(UndoEntry {
                outpoint: coins[h as usize].0,
                previous_utxo: None,
                new_utxo: Some(Arc::new(coins[h as usize].1.clone())),
            });
            s.blocks().store_undo_log(&hash, &undo).unwrap();
            s.chain().update_tip(&hash, &hdr, h).unwrap();
            hashes.push(hash);
        }
        s.blocks().store_height(4, &[0x44; 32]).unwrap();
        if snapshot {
            rewind_snapshot_height(&s, 3).unwrap();
            s.chain()
                .force_set_engine_export_utxo_count_through(4, 3)
                .unwrap();
            s.chain()
                .persist_ibd_utxo_muhash_running_only(&muhash(&coins).serialize_running_state())
                .unwrap();
        }
        (s, hashes)
    }

    fn indexed_tx(n: u8) -> blvm_protocol::Transaction {
        blvm_protocol::Transaction {
            version: 1,
            inputs: vec![blvm_protocol::TransactionInput {
                prevout: coin(n).0,
                script_sig: vec![],
                sequence: 0xffffffff,
            }]
            .into(),
            outputs: vec![blvm_protocol::TransactionOutput {
                value: 5_000,
                script_pubkey: vec![0x52],
            }]
            .into(),
            lock_time: 0,
        }
    }

    fn index_chain(s: &Storage, hashes: &[Hash]) -> Vec<Hash> {
        hashes
            .iter()
            .enumerate()
            .map(|(h, hash)| {
                let tx = indexed_tx(h as u8);
                s.transactions()
                    .index_transaction(&tx, hash, h as u64, 0)
                    .unwrap();
                blvm_protocol::block::calculate_tx_id(&tx)
            })
            .collect()
    }

    fn indexed(s: &Storage, ids: &[Hash]) -> Vec<bool> {
        ids.iter()
            .map(|id| s.transactions().has_transaction(id).unwrap())
            .collect()
    }

    #[test]
    fn recovery_unindexes_invalidated_blocks() {
        for snapshot in [true, false] {
            let dir = tempfile::TempDir::new().unwrap();
            let (s, hashes) = chain(dir.path(), snapshot);
            let ids = index_chain(&s, &hashes);
            commit_invalidation_coins(&s, &[hashes[3], hashes[2]], 1, hashes[1]).unwrap();
            // Stop after the first block's rows are gone.
            unindex_disconnected_blocks(&s, &s.blocks(), &[hashes[3]]).unwrap();
            recover_snapshot_commit(&s, &s.blocks()).unwrap();
            assert_eq!(indexed(&s, &ids), [true, true, false, false]);
        }
    }

    #[test]
    fn startup_cleanup_spares_active_blocks() {
        let dir = tempfile::TempDir::new().unwrap();
        let (s, hashes) = chain(dir.path(), false);
        let ids = index_chain(&s, &hashes);
        commit_invalidation(&s, &[hashes[3]], 2, hashes[2]).unwrap();
        // Rows an older version left behind, and a mark on an active block.
        index_chain(&s, &hashes);
        s.chain().mark_invalid(&hashes[1]).unwrap();
        assert_eq!(unindex_invalid_blocks(&s).unwrap(), 1);
        assert_eq!(indexed(&s, &ids), [true, true, true, false]);
        assert_eq!(unindex_invalid_blocks(&s).unwrap(), 0);
    }

    #[test]
    fn invalidation_drops_the_spend_of_an_unindexed_parent() {
        let dir = tempfile::TempDir::new().unwrap();
        let s = address_indexed(dir.path());
        let (s, hashes) = chain_on(s, false);
        let (_, utxo) = coin(9);
        s.blocks()
            .store_undo_log(&hashes[3], &undo(vec![spend(9), create(3)]))
            .unwrap();
        let tx = indexed_tx(9);
        let txid = blvm_protocol::block::calculate_tx_id(&tx);
        let witnesses = vec![vec![vec![0x01]]];
        s.blocks()
            .store_witness(&hashes[3], std::slice::from_ref(&witnesses))
            .unwrap();
        let index = s.transactions();
        index.index_transaction(&tx, &hashes[3], 3, 0).unwrap();
        index.index_wtxid(&tx, Some(&witnesses)).unwrap();
        index.note_spend(&[0x51], utxo.value, &txid).unwrap();
        assert_eq!(index.spent_value_for_script(&[0x51]).unwrap(), utxo.value);

        commit_invalidation(&s, &[hashes[3]], 2, hashes[2]).unwrap();
        let wtxid = crate::network::txhash::calculate_wtxid(&tx, Some(&witnesses));
        assert!(!index.has_transaction_or_wtxid(&wtxid).unwrap());
        assert_eq!(index.spent_value_for_script(&[0x51]).unwrap(), 0);
        assert!(
            index
                .get_transactions_by_address(&[0x52])
                .unwrap()
                .is_empty()
        );
    }

    fn address_indexed(dir: &std::path::Path) -> Storage {
        Storage::with_backend_pruning_and_indexing(
            dir,
            crate::storage::database::default_backend(),
            None,
            Some(crate::config::IndexingConfig {
                enable_address_index: true,
                strategy: crate::config::IndexingStrategy::Eager,
                ..Default::default()
            }),
            None,
            None,
            None,
        )
        .unwrap()
    }

    #[test]
    fn unindexing_survives_missing_or_unreadable_undo_and_witnesses() {
        use blvm_protocol::block::calculate_tx_id;
        for corrupt in [false, true] {
            let dir = tempfile::TempDir::new().unwrap();
            let s = address_indexed(dir.path());
            let index = s.transactions();
            let parent = indexed_tx(1);
            let mut child = indexed_tx(2);
            child.inputs[0].prevout.hash = calculate_tx_id(&parent);
            child.outputs[0].script_pubkey = vec![0x53];
            let child_id = calculate_tx_id(&child);
            let witnesses = vec![vec![vec![0x01]]];
            let block = [0x22; 32];
            index.index_transaction(&parent, &[0x11; 32], 1, 0).unwrap();
            index.index_transaction(&child, &block, 2, 0).unwrap();
            index.index_wtxid(&child, Some(&witnesses)).unwrap();
            index.note_spend(&[0x52], 5_000, &child_id).unwrap();
            if corrupt {
                s.open_tree("block_undo")
                    .unwrap()
                    .insert(&block, &[0xff])
                    .unwrap();
                s.open_tree("witnesses")
                    .unwrap()
                    .insert(&block, &[0xff])
                    .unwrap();
                assert!(s.blocks().get_undo_log(&block).is_err());
                assert!(s.blocks().get_witness(&block).is_err());
            }
            let removed = unindex_disconnected_blocks(&s, &s.blocks(), &[[0x33; 32], block]);
            assert_eq!(removed.unwrap(), 1);
            let wtxid = crate::network::txhash::calculate_wtxid(&child, Some(&witnesses));
            assert!(!index.has_transaction_or_wtxid(&wtxid).unwrap());
            assert_eq!(index.spent_value_for_script(&[0x52]).unwrap(), 0);
        }
    }

    #[test]
    fn reorg_reindexing_moves_spend_records() {
        let dir = tempfile::TempDir::new().unwrap();
        let s = address_indexed(dir.path());
        let protocol = BitcoinProtocolEngine::new(blvm_protocol::ProtocolVersion::Regtest).unwrap();
        let (outpoint, utxo) = coin(9);
        let tx = indexed_tx(9);
        let txid = blvm_protocol::block::calculate_tx_id(&tx);
        let make = |n: u64| {
            let block = Block {
                header: header([0; 32], n),
                transactions: vec![tx.clone()].into(),
            };
            let hash = s.blocks().get_block_hash(&block);
            s.blocks()
                .store_undo_log(&hash, &undo(vec![spend(9)]))
                .unwrap();
            s.blocks()
                .store_witness(&hash, &[vec![Vec::new()]])
                .unwrap();
            (block, hash)
        };
        let (old, old_hash) = make(1);
        let (new, new_hash) = make(2);
        assert_eq!(tx.inputs[0].prevout, outpoint);
        let index = s.transactions();
        index.index_block(&old, &old_hash, 1).unwrap();
        index.note_spend(&[0x51], utxo.value, &txid).unwrap();

        reindex_transactions_after_reorg(&s, &s.blocks(), &[old], &[new.clone()], 0, &protocol);
        assert!(!index.has_block_rows(&old_hash).unwrap());
        assert_eq!(
            index.get_metadata(&txid).unwrap().unwrap().block_hash,
            new_hash
        );
        assert_eq!(index.spent_value_for_script(&[0x51]).unwrap(), utxo.value);

        // A repeated pass must not count the spend twice.
        reindex_transactions_after_reorg(
            &s,
            &s.blocks(),
            &[],
            std::slice::from_ref(&new),
            0,
            &protocol,
        );
        assert_eq!(index.spent_value_for_script(&[0x51]).unwrap(), utxo.value);

        reindex_transactions_after_reorg(&s, &s.blocks(), &[new], &[], 0, &protocol);
        assert_eq!(index.spent_value_for_script(&[0x51]).unwrap(), 0);
        assert!(!index.has_transaction(&txid).unwrap());
    }

    #[test]
    fn block_spends_sum_per_script_and_include_same_block_parents() {
        use crate::node::block_processor::index_block_spends;
        let dir = tempfile::TempDir::new().unwrap();
        let s = address_indexed(dir.path());
        let index = s.transactions();
        let mut parent = indexed_tx(8);
        parent.inputs.push(indexed_tx(9).inputs[0].clone());
        let mut child = indexed_tx(7);
        child.inputs[0].prevout.hash = blvm_protocol::block::calculate_tx_id(&parent);
        let block = Block {
            header: header([0; 32], 1),
            transactions: vec![parent, child.clone()].into(),
        };
        let mut created = create(7);
        created.outpoint = child.inputs[0].prevout;
        let mut consumed = spend(7);
        consumed.outpoint = child.inputs[0].prevout;
        let mut coin_in_block = coin(7).1;
        coin_in_block.value = 5_000;
        coin_in_block.script_pubkey = vec![0x52].into();
        consumed.previous_utxo = Some(Arc::new(coin_in_block));

        // With and without undo entries for the same-block spend.
        for log in [
            undo(vec![spend(8), spend(9), created, consumed]),
            undo(vec![spend(8), spend(9)]),
        ] {
            index.clear().unwrap();
            for _ in 0..2 {
                index_block_spends(&index, &block, &log);
                assert_eq!(index.spent_value_for_script(&[0x51]).unwrap(), 20_017);
                assert_eq!(index.spent_value_for_script(&[0x52]).unwrap(), 5_000);
            }
        }
    }

    #[test]
    fn startup_cleanup_needs_proof_that_a_block_is_inactive() {
        let dir = tempfile::TempDir::new().unwrap();
        let (s, hashes) = chain(dir.path(), false);
        let ids = index_chain(&s, &hashes);
        // Active by ancestry, though the height index no longer lists it.
        s.blocks().clear_height_index(1).unwrap();
        // Listed above the tip, so only the height index vouches for it.
        let above = [0x44; 32];
        let above_tx = indexed_tx(4);
        s.transactions()
            .index_transaction(&above_tx, &above, 4, 0)
            .unwrap();
        // No recorded height.
        let unknown = [0x55; 32];
        let unknown_tx = indexed_tx(5);
        s.transactions()
            .index_transaction(&unknown_tx, &unknown, 5, 0)
            .unwrap();
        // Replaced at its height by another block.
        let replaced = [0x66; 32];
        let replaced_tx = indexed_tx(6);
        s.blocks().store_hash_height(2, &replaced).unwrap();
        s.transactions()
            .index_transaction(&replaced_tx, &replaced, 2, 0)
            .unwrap();
        for hash in [hashes[1], above, unknown, replaced, [0x77; 32]] {
            s.chain().mark_invalid(&hash).unwrap();
        }
        assert_eq!(unindex_invalid_blocks(&s).unwrap(), 1);
        assert_eq!(indexed(&s, &ids), [true; 4]);
        let others =
            [above_tx, unknown_tx, replaced_tx].map(|t| blvm_protocol::block::calculate_tx_id(&t));
        assert_eq!(indexed(&s, &others), [true, true, false]);
    }

    #[test]
    fn interrupted_invalidation_is_finished_by_recovery() {
        for snapshot in [true, false] {
            for stage in 0..4 {
                let dir = tempfile::TempDir::new().unwrap();
                let (s, hashes) = chain(dir.path(), snapshot);
                let (tree, journal) =
                    commit_invalidation_coins(&s, &[hashes[3], hashes[2]], 1, hashes[1]).unwrap();
                assert_eq!(journal.snapshot, snapshot);
                assert!(tree.get(SNAPSHOT_REORG_ROLLBACK_KEY).unwrap().is_none());
                // Stop partway through the follow-up steps.
                if stage >= 1
                    && let Some(count) = journal.count
                {
                    s.chain()
                        .force_set_engine_export_utxo_count_through(count, 1)
                        .unwrap();
                }
                if stage >= 2 {
                    let hdr = s.blocks().get_header(&hashes[1]).unwrap().unwrap();
                    s.chain().update_tip(&hashes[1], &hdr, 1).unwrap();
                }
                if stage >= 3 {
                    s.blocks().clear_height_index(2).unwrap();
                    s.chain().mark_invalid(&hashes[2]).unwrap();
                }
                recover_snapshot_commit(&s, &s.blocks()).unwrap();
                recover_snapshot_commit(&s, &s.blocks()).unwrap();

                assert_eq!(s.chain().get_tip_hash().unwrap(), Some(hashes[1]));
                assert_eq!(s.blocks().get_hash_by_height(1).unwrap(), Some(hashes[1]));
                for h in 2..4 {
                    assert_eq!(s.blocks().get_hash_by_height(h).unwrap(), None);
                    assert!(s.chain().is_invalid(&hashes[h as usize]).unwrap());
                }
                assert!(!s.chain().is_invalid(&hashes[1]).unwrap());
                assert_eq!(s.blocks().get_hash_by_height(4).unwrap(), Some([0x44; 32]));
                for n in 0..4 {
                    assert_eq!(s.read_chain_prevout(&coin(n).0).unwrap().is_some(), n < 2);
                }
                assert!(tree.get(INVALIDATION_JOURNAL_KEY).unwrap().is_none());
                assert!(tree.get(SNAPSHOT_REORG_JOURNAL_KEY).unwrap().is_none());
                if snapshot {
                    assert_eq!(s.chain().get_engine_export_utxo_count().unwrap(), Some(2));
                    let running = s.chain().get_ibd_utxo_muhash_running().unwrap().unwrap();
                    assert_eq!(
                        blvm_muhash::MuHash3072::deserialize_running_state(&running).finalize(),
                        muhash(&[coin(0), coin(1)]).finalize()
                    );
                }
            }
        }
    }

    #[test]
    fn invalidating_down_to_genesis_drops_the_muhash() {
        let dir = tempfile::TempDir::new().unwrap();
        let (s, hashes) = chain(dir.path(), true);
        commit_invalidation(&s, &[hashes[3], hashes[2], hashes[1]], 0, hashes[0]).unwrap();
        assert_eq!(s.chain().get_tip_hash().unwrap(), Some(hashes[0]));
        assert!(s.chain().get_ibd_utxo_muhash_running().unwrap().is_none());
    }

    fn spend(n: u8) -> UndoEntry {
        let (outpoint, utxo) = coin(n);
        UndoEntry {
            outpoint,
            previous_utxo: Some(Arc::new(utxo)),
            new_utxo: None,
        }
    }

    fn create(n: u8) -> UndoEntry {
        let (outpoint, utxo) = coin(n);
        UndoEntry {
            outpoint,
            previous_utxo: None,
            new_utxo: Some(Arc::new(utxo)),
        }
    }

    fn undo(entries: Vec<UndoEntry>) -> BlockUndoLog {
        let mut log = BlockUndoLog::new();
        for entry in entries {
            log.push(entry);
        }
        log
    }

    fn live(s: &Storage) -> Vec<u8> {
        (0..10)
            .filter(|n| s.read_chain_prevout(&coin(*n).0).unwrap().is_some())
            .collect()
    }

    fn forget_header(s: &Storage, hash: &Hash) {
        let tree = s.open_tree("headers").unwrap();
        let keys: Vec<_> = tree.iter().map(|row| row.unwrap().0).collect();
        for key in keys.iter().filter(|k| k.ends_with(hash)) {
            tree.remove(key).unwrap();
        }
        assert!(s.blocks().get_header(hash).unwrap().is_none());
    }

    async fn invalidate(s: &Arc<Storage>, hash: &Hash) -> Result<serde_json::Value> {
        crate::rpc::blockchain::BlockchainRpc::with_dependencies(Arc::clone(s))
            .invalidate_block(&serde_json::json!([
                crate::storage::hashing::hash_to_rpc_hex(hash)
            ]))
            .await
    }

    #[test]
    fn journal_round_trips_and_rejects_damage() {
        for count in [None, Some(0), Some(42)] {
            let journal = InvalidationJournal {
                new_height: 7,
                new_tip: [1; 32],
                snapshot: true,
                count,
                disconnected: vec![[2; 32], [3; 32]],
            };
            let bytes = journal.encode();
            let back = InvalidationJournal::decode(&bytes).unwrap();
            assert_eq!(back.encode(), bytes);
            assert_eq!(back.count, count);
            for len in [0, 39, 40, 41, 49, 51] {
                assert!(InvalidationJournal::decode(&bytes[..len]).is_none());
            }
        }
        let dir = tempfile::TempDir::new().unwrap();
        let (s, _) = chain(dir.path(), false);
        s.utxos()
            .utxo_tree()
            .insert(INVALIDATION_JOURNAL_KEY, b"short")
            .unwrap();
        assert!(recover_snapshot_commit(&s, &s.blocks()).is_err());
    }

    #[test]
    fn invalidation_restores_coins_spent_across_blocks() {
        for snapshot in [true, false] {
            let dir = tempfile::TempDir::new().unwrap();
            let (s, hashes) = chain(dir.path(), snapshot);
            // Block 2 spends coin 1 for coin 5, block 3 spends coin 5 for coin 3.
            // Coin 2 stays outside these logs.
            s.blocks()
                .store_undo_log(&hashes[2], &undo(vec![spend(1), create(5)]))
                .unwrap();
            let mut burn = spend(9);
            burn.previous_utxo = Some(Arc::new(UTXO {
                script_pubkey: vec![0x6a].into(),
                ..coin(9).1
            }));
            s.blocks()
                .store_undo_log(&hashes[3], &undo(vec![spend(5), create(3), burn]))
                .unwrap();
            let (op, _) = coin(1);
            if snapshot {
                let (_, tree) = s.open_engine_resume_snapshot().unwrap().unwrap();
                tree.remove(&crate::storage::disk_utxo::outpoint_to_key(&op))
                    .unwrap();
                s.chain()
                    .force_set_engine_export_utxo_count_through(3, 3)
                    .unwrap();
                s.chain()
                    .persist_ibd_utxo_muhash_running_only(
                        &muhash(&[coin(0), coin(2), coin(3)]).serialize_running_state(),
                    )
                    .unwrap();
            } else {
                s.utxos().remove_utxo(&op).unwrap();
            }

            commit_invalidation(&s, &[hashes[3], hashes[2]], 1, hashes[1]).unwrap();
            assert_eq!(live(&s), vec![0, 1, 2], "snapshot={snapshot}");
            assert_eq!(s.read_chain_prevout(&op).unwrap().unwrap().value, 10_001);
            if snapshot {
                assert_eq!(s.chain().get_engine_export_utxo_count().unwrap(), Some(3));
                assert_eq!(s.chain().get_engine_export_count_height().unwrap(), 1);
                assert_eq!(s.chain().get_engine_export_height().unwrap(), Some(1));
                let running = s.chain().get_ibd_utxo_muhash_running().unwrap().unwrap();
                assert_eq!(
                    blvm_muhash::MuHash3072::deserialize_running_state(&running).finalize(),
                    muhash(&[coin(0), coin(1), coin(2)]).finalize()
                );
            }
        }
    }

    #[test]
    fn invalidation_folds_unrecorded_connects_and_skips_an_unknown_count() {
        let dir = tempfile::TempDir::new().unwrap();
        let (s, hashes) = chain(dir.path(), true);
        // The stored count covers only height 1.
        s.chain()
            .force_set_engine_export_utxo_count_through(2, 1)
            .unwrap();
        commit_invalidation(&s, &[hashes[3]], 2, hashes[2]).unwrap();
        assert_eq!(s.chain().get_engine_export_utxo_count().unwrap(), Some(3));

        s.chain()
            .force_set_engine_export_utxo_count_through(0, 2)
            .unwrap();
        commit_invalidation(&s, &[hashes[2]], 1, hashes[1]).unwrap();
        assert_eq!(s.chain().get_engine_export_utxo_count().unwrap(), Some(0));
        assert_eq!(s.chain().get_engine_export_count_height().unwrap(), 2);
    }

    #[test]
    fn recovery_finishes_an_invalidation_after_reopening() {
        for snapshot in [true, false] {
            let dir = tempfile::TempDir::new().unwrap();
            let (s, hashes) = chain(dir.path(), snapshot);
            commit_invalidation_coins(&s, &[hashes[3], hashes[2]], 1, hashes[1]).unwrap();
            s.flush().unwrap();
            drop(s);
            let s = Storage::new(dir.path()).unwrap();
            // Startup runs this before journal recovery.
            s.recover_chain_tip_from_blockstore().unwrap();
            recover_snapshot_commit(&s, &s.blocks()).unwrap();
            assert_eq!(s.chain().get_tip_hash().unwrap(), Some(hashes[1]));
            assert!(s.chain().is_invalid(&hashes[2]).unwrap());
            assert_eq!(live(&s), vec![0, 1]);
            assert!(s.utxos().get_all_utxos().is_ok());
        }
    }

    #[test]
    fn failed_follow_up_keeps_the_journal() {
        let dir = tempfile::TempDir::new().unwrap();
        let (s, hashes) = chain(dir.path(), false);
        let parent = s.blocks().get_header(&hashes[2]).unwrap().unwrap();
        forget_header(&s, &hashes[2]);
        assert!(commit_invalidation(&s, &[hashes[3]], 2, hashes[2]).is_err());
        assert_eq!(s.chain().get_tip_hash().unwrap(), Some(hashes[3]));
        assert!(!s.chain().is_invalid(&hashes[3]).unwrap());
        s.blocks().store_header(&hashes[2], &parent).unwrap();
        recover_snapshot_commit(&s, &s.blocks()).unwrap();
        assert_eq!(s.chain().get_tip_hash().unwrap(), Some(hashes[2]));
        assert!(s.chain().is_invalid(&hashes[3]).unwrap());
    }

    #[test]
    fn failed_reorg_rollback_clears_short_marker_keys() {
        for snapshot in [true, false] {
            let dir = tempfile::TempDir::new().unwrap();
            let (s, hashes) = chain(dir.path(), snapshot);
            let tree = if snapshot {
                s.open_engine_resume_snapshot().unwrap().unwrap().1
            } else {
                s.utxos().utxo_tree()
            };
            let undo = s
                .blocks()
                .get_undo_log(&hashes[3])
                .unwrap()
                .expect("undo for tip");
            let coins = (0..4).map(coin).collect::<Vec<_>>();
            s.chain()
                .persist_ibd_utxo_muhash_running_only(&muhash(&coins).serialize_running_state())
                .unwrap();
            let mut muhash = running_hash_from_read(s.chain().get_ibd_utxo_muhash_running())
                .unwrap()
                .map(|bytes| blvm_muhash::MuHash3072::deserialize_running_state(&bytes));
            commit_utxo_snapshot_delta(
                tree.as_ref(),
                s.utxo_value_codec(),
                &[&undo],
                &[],
                None,
                muhash.as_mut(),
            )
            .unwrap();
            assert!(tree.get(SNAPSHOT_MUHASH_KEY).unwrap().is_some());
            abort_disconnected_reorg(
                &s,
                tree.as_ref(),
                s.utxo_value_codec(),
                &[undo],
                muhash.as_mut(),
                false,
            )
            .unwrap();
            assert!(tree.get(SNAPSHOT_REORG_JOURNAL_KEY).unwrap().is_none());
            assert!(tree.get(SNAPSHOT_MUHASH_KEY).unwrap().is_none());
            assert!(tree.get(SNAPSHOT_REORG_ROLLBACK_KEY).unwrap().is_none());
            if !snapshot {
                assert!(s.utxos().get_all_utxos().is_ok());
            }
        }
    }

    #[tokio::test]
    async fn rpc_changes_nothing_when_history_is_incomplete() {
        let dir = tempfile::TempDir::new().unwrap();
        let (s, hashes) = chain(dir.path(), false);
        let s = Arc::new(s);
        let parent = s.blocks().get_header(&hashes[2]).unwrap().unwrap();
        forget_header(&s, &hashes[2]);
        let err = invalidate(&s, &hashes[3]).await.unwrap_err();
        assert!(err.to_string().contains("missing parent header"), "{err}");
        s.blocks().store_header(&hashes[2], &parent).unwrap();

        s.blocks().remove_block(&hashes[2]).unwrap();
        assert!(invalidate(&s, &hashes[1]).await.is_err());
        assert!(commit_invalidation(&s, &[hashes[3], hashes[2]], 1, hashes[1]).is_err());
        assert_eq!(live(&s), vec![0, 1, 2, 3]);
        assert_eq!(s.chain().get_tip_hash().unwrap(), Some(hashes[3]));
        assert!(!s.chain().is_invalid(&hashes[3]).unwrap());
    }

    #[tokio::test]
    async fn rpc_invalidates_several_blocks_and_genesis() {
        for snapshot in [true, false] {
            let dir = tempfile::TempDir::new().unwrap();
            let (s, hashes) = chain(dir.path(), snapshot);
            let s = Arc::new(s);
            invalidate(&s, &hashes[2]).await.unwrap();
            assert_eq!(s.chain().get_tip_hash().unwrap(), Some(hashes[1]));
            assert!(s.chain().is_invalid(&hashes[2]).unwrap());
            assert!(s.chain().is_invalid(&hashes[3]).unwrap());
            assert_eq!(live(&s), vec![0, 1]);

            s.blocks()
                .store_undo_log(&hashes[0], &undo(vec![create(0)]))
                .unwrap();
            invalidate(&s, &hashes[0]).await.unwrap();
            assert_eq!(s.chain().get_tip_hash().unwrap(), Some(hashes[0]));
            assert!(s.chain().is_invalid(&hashes[0]).unwrap());
            assert!(s.chain().is_invalid(&hashes[1]).unwrap());
            assert!(s.read_chain_prevout(&coin(1).0).unwrap().is_none());
        }
    }

    #[test]
    fn reorgs_load_genesis_without_a_stored_body() {
        let dir = tempfile::TempDir::new().unwrap();
        let s = Storage::new(dir.path()).unwrap();
        let protocol = BitcoinProtocolEngine::new(blvm_protocol::ProtocolVersion::Regtest).unwrap();
        let genesis = protocol.get_network_params().genesis_block.clone();
        let hash = s.blocks().get_block_hash(&genesis);
        let loaded = load_reorg_block(&s.blocks(), &hash).unwrap();
        assert_eq!(s.blocks().get_block_hash(&loaded), hash);
        let witnesses = witnesses_for_chain(&s.blocks(), &s, &[loaded], &protocol).unwrap();
        assert_eq!(witnesses[0].len(), 1);

        assert!(load_reorg_block(&s.blocks(), &[7; 32]).is_err());
        let mut other = genesis;
        other.header.nonce += 1;
        assert!(witnesses_for_chain(&s.blocks(), &s, &[other], &protocol).is_err());
    }

    #[test]
    fn invalidation_works_on_every_backend() {
        use crate::storage::database::DatabaseBackend;
        // Redb has no checkpoint tables, so `open_engine_resume_snapshot` fails there.
        let backends: &[DatabaseBackend] = &[
            #[cfg(feature = "heed3")]
            DatabaseBackend::Heed3,
            #[cfg(feature = "rocksdb")]
            DatabaseBackend::RocksDB,
        ];
        for &backend in backends {
            for snapshot in [true, false] {
                let dir = tempfile::TempDir::new().unwrap();
                let (s, hashes) = chain_on(
                    Storage::with_backend(dir.path(), backend).unwrap(),
                    snapshot,
                );
                // One log that replaces coin 1, so a batch deletes and rewrites it.
                let mut replace = spend(1);
                replace.new_utxo = Some(Arc::new(coin(1).1));
                s.blocks()
                    .store_undo_log(&hashes[3], &undo(vec![replace, create(3)]))
                    .unwrap();
                commit_invalidation_coins(&s, &[hashes[3], hashes[2]], 1, hashes[1]).unwrap();
                recover_snapshot_commit(&s, &s.blocks()).unwrap();
                assert_eq!(live(&s), vec![0, 1]);
                assert_eq!(s.chain().get_tip_hash().unwrap(), Some(hashes[1]));
                assert!(s.chain().is_invalid(&hashes[2]).unwrap());
            }
        }
    }
}
