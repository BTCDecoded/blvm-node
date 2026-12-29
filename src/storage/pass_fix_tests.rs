use super::Storage;
use super::blockstore::BlockStore;
use super::chainstate::{ChainState, utxo_money_total};
use super::database::{DatabaseBackend, create_database};
use super::hashing::double_sha256;
use super::pruning::PruningManager;
use super::txindex::TxIndex;
use super::utxostore::UtxoStore;
use crate::config::{PruningConfig, PruningMode};
use blvm_consensus::reorganization::BlockUndoLog;
use blvm_protocol::constants::MAX_MONEY;
use blvm_protocol::{
    Block, BlockHeader, OutPoint, Transaction, TransactionInput, TransactionOutput, UTXO,
};
use std::sync::Arc;

fn temp_db() -> (tempfile::TempDir, Arc<dyn super::database::Database>) {
    let dir = tempfile::tempdir().unwrap();
    let db = Arc::from(create_database(dir.path(), DatabaseBackend::Heed3, None).unwrap());
    (dir, db)
}

fn header_hash(header: &BlockHeader) -> [u8; 32] {
    let mut data = [0u8; 80];
    data[0..4].copy_from_slice(&(header.version as i32).to_le_bytes());
    data[4..36].copy_from_slice(&header.prev_block_hash);
    data[36..68].copy_from_slice(&header.merkle_root);
    data[68..72].copy_from_slice(&(header.timestamp as u32).to_le_bytes());
    data[72..76].copy_from_slice(&(header.bits as u32).to_le_bytes());
    data[76..80].copy_from_slice(&(header.nonce as u32).to_le_bytes());
    double_sha256(&data)
}

fn sample_block(nonce: u64) -> Block {
    Block {
        header: BlockHeader {
            version: 1,
            prev_block_hash: [0; 32],
            merkle_root: [2; 32],
            timestamp: 1_231_006_505,
            bits: 0x1d00_ffff,
            nonce,
        },
        transactions: vec![Transaction {
            version: 1,
            inputs: blvm_protocol::tx_inputs![TransactionInput {
                prevout: OutPoint {
                    hash: [3; 32],
                    index: 0,
                },
                sequence: 0xffff_ffff,
                script_sig: vec![1, 2, 3],
            }],
            outputs: blvm_protocol::tx_outputs![TransactionOutput {
                value: 50,
                script_pubkey: vec![0x51],
            }],
            lock_time: 0,
        }]
        .into_boxed_slice(),
    }
}

fn store_body(store: &BlockStore, block: &Block, height: u64) {
    let hash = header_hash(&block.header);
    store.store_block(block).unwrap();
    store.store_height(height, &hash).unwrap();
    store.store_undo_log(&hash, &BlockUndoLog::new()).unwrap();
}

#[test]
fn money_total_rejects_a_value_outside_the_range() {
    assert_eq!(utxo_money_total([MAX_MONEY]).unwrap(), MAX_MONEY as u128);
    assert!(utxo_money_total([MAX_MONEY + 1]).is_err());
    assert!(utxo_money_total([-1]).is_err());
}

#[test]
fn legacy_36_byte_utxo_key_is_readable() {
    let (_dir, db) = temp_db();
    let store = UtxoStore::new(Arc::clone(&db)).unwrap();
    let outpoint = OutPoint {
        hash: [9; 32],
        index: 7,
    };
    let utxo = UTXO {
        value: 50,
        script_pubkey: vec![0x51].into(),
        height: 3,
        is_coinbase: false,
    };
    let bytes =
        crate::storage::utxo_value_codec::encode_utxo_with_codec(store.value_codec(), &utxo)
            .unwrap();
    let mut key = [0u8; 36];
    key[..32].copy_from_slice(&outpoint.hash);
    key[32..].copy_from_slice(&outpoint.index.to_be_bytes());
    db.open_tree("utxos").unwrap().insert(&key, &bytes).unwrap();
    let loaded = store.get_utxo(&outpoint).unwrap().expect("legacy key");
    assert_eq!(loaded.value, 50);
    store.remove_utxo(&outpoint).unwrap();
    assert!(store.get_utxo(&outpoint).unwrap().is_none());
}

#[test]
fn wire_body_is_indexed_by_hash() {
    let (_dir, db) = temp_db();
    let store = BlockStore::new(Arc::clone(&db)).unwrap();
    let block = sample_block(7);
    let hash = header_hash(&block.header);
    let wire = blvm_protocol::serialization::serialize_transaction(&block.transactions[0]);
    store.store_block_wire_bytes(&block, 7, &wire).unwrap();
    assert!(store.has_block_body(&hash).unwrap());
    assert_eq!(store.get_height_by_hash(&hash).unwrap(), Some(7));
    assert!(store.get_block(&hash).is_err());
    assert!(!store.has_nonempty_witness(&hash).unwrap());
}

#[test]
fn remove_witness_clears_persist_time_bit() {
    let (_dir, db) = temp_db();
    let store = BlockStore::new(Arc::clone(&db)).unwrap();
    let block = sample_block(8);
    let hash = header_hash(&block.header);
    store.store_block(&block).unwrap();
    store.store_height(8, &hash).unwrap();
    store
        .store_witness(&hash, &[vec![vec![vec![0xab]]]])
        .unwrap();
    assert!(store.has_nonempty_witness(&hash).unwrap());
    store.remove_witness(&hash).unwrap();
    assert!(!store.has_nonempty_witness(&hash).unwrap());
}

#[test]
fn remove_block_body_refreshes_persist_time_bit() {
    let (_dir, db) = temp_db();
    let store = BlockStore::new(Arc::clone(&db)).unwrap();
    let block = sample_block(9);
    let hash = header_hash(&block.header);
    let wire = blvm_protocol::serialization::block::serialize_block_with_witnesses(
        &block,
        &[vec![vec![vec![0xcd]]]],
        true,
    );
    store.store_block_wire_bytes(&block, 9, &wire).unwrap();
    assert!(store.has_nonempty_witness(&hash).unwrap());
    store.remove_block_body(&hash).unwrap();
    assert!(!store.has_nonempty_witness(&hash).unwrap());
}

type WitnessRows = Vec<Vec<Vec<Vec<u8>>>>;

fn witness_rows(filled: bool) -> WitnessRows {
    if filled {
        vec![vec![vec![vec![0xcd]]]]
    } else {
        vec![vec![vec![]]]
    }
}

fn wire_with(block: &Block, filled: bool) -> Vec<u8> {
    blvm_protocol::serialization::block::serialize_block_with_witnesses(
        block,
        &witness_rows(filled),
        true,
    )
}

/// The stored bit itself. `has_nonempty_witness` would hide a missing bit
/// behind its fallback, so store-path tests read the tree directly.
fn stored_bit(db: &Arc<dyn super::database::Database>, hash: &[u8; 32]) -> Option<bool> {
    let tree = db.open_tree("block_witnessed").unwrap();
    tree.get(hash.as_slice()).unwrap().map(|row| row[0] != 0)
}

fn drop_stored_bits(db: &Arc<dyn super::database::Database>) {
    db.open_tree("block_witnessed").unwrap().clear().unwrap();
}

fn assert_every_store_path_records_the_bit(backend: DatabaseBackend) {
    let dir = tempfile::tempdir().unwrap();
    let db: Arc<dyn super::database::Database> =
        Arc::from(create_database(dir.path(), backend, None).unwrap());
    let store = BlockStore::new(Arc::clone(&db)).unwrap();
    let mut next = 0u64;
    let mut fresh = || {
        next += 1;
        let block = sample_block(next);
        let hash = header_hash(&block.header);
        (block, hash, next)
    };

    let (block, hash, _) = fresh();
    store.store_block(&block).unwrap();
    assert_eq!(stored_bit(&db, &hash), Some(false), "store_block");

    for filled in [true, false] {
        let rows = witness_rows(filled);
        let want = Some(filled);

        let (block, hash, height) = fresh();
        store
            .store_block_wire_bytes(&block, height, &wire_with(&block, filled))
            .unwrap();
        assert_eq!(stored_bit(&db, &hash), want, "store_block_wire_bytes");

        let (block, hash, height) = fresh();
        store
            .store_blocks_wire_bytes_batch(&[(&block, height, &wire_with(&block, filled))])
            .unwrap();
        assert_eq!(
            stored_bit(&db, &hash),
            want,
            "store_blocks_wire_bytes_batch"
        );

        let (block, hash, height) = fresh();
        store
            .store_block_with_witness(&block, &rows, height)
            .unwrap();
        assert_eq!(stored_bit(&db, &hash), want, "store_block_with_witness");

        let (block, hash, height) = fresh();
        store
            .store_blocks_with_witness_batch(&[(&block, &rows, height)])
            .unwrap();
        assert_eq!(
            stored_bit(&db, &hash),
            want,
            "store_blocks_with_witness_batch"
        );

        let (block, hash, height) = fresh();
        let flat = blvm_primitives::FlatBlock::parse(Arc::from(wire_with(&block, filled))).unwrap();
        store.store_flat_block(&flat, height).unwrap();
        assert_eq!(stored_bit(&db, &hash), want, "store_flat_block");

        let (block, hash, height) = fresh();
        let flat = blvm_primitives::FlatBlock::parse(Arc::from(wire_with(&block, filled))).unwrap();
        store.store_flat_blocks_batch(&[(&flat, height)]).unwrap();
        assert_eq!(stored_bit(&db, &hash), want, "store_flat_blocks_batch");

        let (block, hash, height) = fresh();
        store.store_block(&block).unwrap();
        store.store_height(height, &hash).unwrap();
        drop_stored_bits(&db);
        store.store_witness(&hash, &rows).unwrap();
        assert_eq!(stored_bit(&db, &hash), want, "store_witness");

        let (block, hash, height) = fresh();
        store.store_block(&block).unwrap();
        store.store_height(height, &hash).unwrap();
        drop_stored_bits(&db);
        store.store_witness_at_height(&hash, height, &rows).unwrap();
        assert_eq!(stored_bit(&db, &hash), want, "store_witness_at_height");

        // Tip connect stores the body first and the height second.
        let (block, hash, height) = fresh();
        store
            .store_block_with_witness(&block, &rows, height)
            .unwrap();
        store.store_height(height, &hash).unwrap();
        assert_eq!(store.has_nonempty_witness(&hash).unwrap(), filled);

        let (block, hash, height) = fresh();
        store.store_block(&block).unwrap();
        store.store_witness_at_height(&hash, height, &rows).unwrap();
        store.store_height(height, &hash).unwrap();
        assert_eq!(store.has_nonempty_witness(&hash).unwrap(), filled);
    }
}

#[test]
fn every_store_path_records_the_witnessed_bit() {
    assert_every_store_path_records_the_bit(DatabaseBackend::Heed3);
}

#[cfg(feature = "rocksdb")]
#[test]
fn every_store_path_records_the_witnessed_bit_on_rocksdb() {
    assert_every_store_path_records_the_bit(DatabaseBackend::RocksDB);
}

#[cfg(feature = "redb")]
#[test]
fn every_store_path_records_the_witnessed_bit_on_redb() {
    assert_every_store_path_records_the_bit(DatabaseBackend::Redb);
}

#[test]
fn rows_without_a_witnessed_bit_fall_back_and_write_it_back() {
    let (_dir, db) = temp_db();
    let store = BlockStore::new(Arc::clone(&db)).unwrap();
    let mut next = 0u64;
    let mut fresh = || {
        next += 1;
        let block = sample_block(next);
        let hash = header_hash(&block.header);
        (block, hash, next)
    };
    for filled in [true, false] {
        let rows = witness_rows(filled);
        let mut hashes = Vec::new();

        // W5 body under the height key.
        let (block, hash, height) = fresh();
        store
            .store_block_wire_bytes(&block, height, &wire_with(&block, filled))
            .unwrap();
        hashes.push(hash);

        // Witness row under the height key.
        let (block, hash, height) = fresh();
        store.store_block(&block).unwrap();
        store.store_height(height, &hash).unwrap();
        store.store_witness_at_height(&hash, height, &rows).unwrap();
        hashes.push(hash);

        // Witness row under the hash key, with and without a height.
        let (block, hash, height) = fresh();
        store.store_block(&block).unwrap();
        store.store_height(height, &hash).unwrap();
        store.store_witness(&hash, &rows).unwrap();
        hashes.push(hash);
        let (block, hash, _) = fresh();
        store.store_block(&block).unwrap();
        store.store_witness(&hash, &rows).unwrap();
        hashes.push(hash);

        // W5 body under the hash key.
        let (block, hash, _) = fresh();
        let blob = super::blockstore::encode_wire_body_blob(&wire_with(&block, filled));
        store.blocks_tree().unwrap().insert(&hash, &blob).unwrap();
        hashes.push(hash);

        drop_stored_bits(&db);
        let before = store.witness_load_count();
        for hash in &hashes {
            assert_eq!(stored_bit(&db, hash), None);
            assert_eq!(store.has_nonempty_witness(hash).unwrap(), filled);
            assert_eq!(stored_bit(&db, hash), Some(filled));
        }
        assert_eq!(store.witness_load_count() - before, 0);
    }
    assert!(!store.has_nonempty_witness(&[0xee; 32]).unwrap());
}

#[test]
fn has_nonempty_witness_trusts_the_stored_bit() {
    let (_dir, db) = temp_db();
    let store = BlockStore::new(Arc::clone(&db)).unwrap();
    let block = sample_block(3);
    let hash = header_hash(&block.header);
    store
        .store_block_wire_bytes(&block, 3, &wire_with(&block, false))
        .unwrap();
    // A bit that disagrees with the body proves the body is not reread.
    store.write_back_witnessed(&[(hash, true)]);
    assert!(store.has_nonempty_witness(&hash).unwrap());
    assert!(store.clone().has_nonempty_witness(&hash).unwrap());
    drop(store);
    let reopened = BlockStore::new(Arc::clone(&db)).unwrap();
    assert!(reopened.has_nonempty_witness(&hash).unwrap());
}

#[test]
fn a_bit_stored_before_the_height_is_still_found() {
    let (_dir, db) = temp_db();
    let store = BlockStore::new(Arc::clone(&db)).unwrap();
    let block = sample_block(4);
    let hash = header_hash(&block.header);
    store.store_block(&block).unwrap();
    store.store_witness(&hash, &witness_rows(true)).unwrap();
    store.store_height(4, &hash).unwrap();
    let key = super::blockstore::block_height_row_key(4, &hash);
    let tree = db.open_tree("block_witnessed").unwrap();
    assert!(tree.get(&key).unwrap().is_none());
    // Hide the witness row so only the hash-keyed bit can answer true.
    store.witnesses_tree().unwrap().remove(&hash).unwrap();
    assert!(store.has_nonempty_witness(&hash).unwrap());
}

#[test]
fn removal_drops_the_bit_and_keeps_witness_data_that_remains() {
    let (_dir, db) = temp_db();
    let store = BlockStore::new(Arc::clone(&db)).unwrap();

    // A W5 body still carries its witnesses after the tree row goes.
    let block = sample_block(5);
    let hash = header_hash(&block.header);
    store
        .store_block_wire_bytes(&block, 5, &wire_with(&block, true))
        .unwrap();
    store.remove_witness(&hash).unwrap();
    assert_eq!(stored_bit(&db, &hash), None);
    assert!(store.has_nonempty_witness(&hash).unwrap());
    store.remove_block(&hash).unwrap();
    assert_eq!(stored_bit(&db, &hash), None);
    assert!(!store.has_nonempty_witness(&hash).unwrap());

    // A tree row still holds witnesses after the body goes.
    let block = sample_block(6);
    let hash = header_hash(&block.header);
    store.store_block(&block).unwrap();
    store.store_height(6, &hash).unwrap();
    store
        .store_witness_at_height(&hash, 6, &witness_rows(true))
        .unwrap();
    store.remove_block_by_height(6).unwrap();
    assert_eq!(stored_bit(&db, &hash), None);
    assert!(store.has_nonempty_witness(&hash).unwrap());
    store.remove_witness(&hash).unwrap();
    assert_eq!(stored_bit(&db, &hash), None);
    // A later prune pass over the same block writes nothing.
    store.remove_witness(&hash).unwrap();
    store.remove_block(&hash).unwrap();
    assert_eq!(stored_bit(&db, &hash), None);
    assert!(!store.has_nonempty_witness(&hash).unwrap());
}

#[test]
fn each_block_stores_one_witnessed_bit() {
    let (_dir, db) = temp_db();
    let store = BlockStore::new(Arc::clone(&db)).unwrap();
    let block = sample_block(11);
    let hash = header_hash(&block.header);
    store
        .store_block_with_witness(&block, &witness_rows(true), 11)
        .unwrap();
    store.store_height(11, &hash).unwrap();
    let tree = db.open_tree("block_witnessed").unwrap();
    assert_eq!(tree.len().unwrap(), 1);
    assert_eq!(stored_bit(&db, &hash), Some(true));
}

#[test]
fn deferred_witnessed_bits_are_written_back_together() {
    let (_dir, db) = temp_db();
    let store = BlockStore::new(Arc::clone(&db)).unwrap();
    let mut want = Vec::new();
    for height in 1..=4u64 {
        let block = sample_block(height);
        let filled = height % 2 == 0;
        store
            .store_block_wire_bytes(&block, height, &wire_with(&block, filled))
            .unwrap();
        want.push((header_hash(&block.header), filled));
    }
    drop_stored_bits(&db);
    let mut missing = Vec::new();
    for (hash, filled) in &want {
        assert_eq!(
            store.nonempty_witness_deferred(hash, &mut missing).unwrap(),
            *filled
        );
        assert_eq!(stored_bit(&db, hash), None);
    }
    assert_eq!(missing, want);
    store.write_back_witnessed(&missing);
    missing.clear();
    for (hash, filled) in &want {
        assert_eq!(stored_bit(&db, hash), Some(*filled));
        store.nonempty_witness_deferred(hash, &mut missing).unwrap();
    }
    assert!(missing.is_empty());
}

#[test]
fn a_store_records_the_bit_of_rows_that_outrank_it() {
    let (_dir, db) = temp_db();
    let store = BlockStore::new(Arc::clone(&db)).unwrap();
    let agrees = |hash: &[u8; 32], want: bool| {
        assert_eq!(stored_bit(&db, hash), Some(want));
        drop_stored_bits(&db);
        assert_eq!(store.has_nonempty_witness(hash).unwrap(), want);
    };

    // A height-keyed witness row outranks every later write.
    let block = sample_block(12);
    let hash = header_hash(&block.header);
    store.store_height(12, &hash).unwrap();
    store
        .store_witness_at_height(&hash, 12, &witness_rows(true))
        .unwrap();
    store.store_block(&block).unwrap();
    agrees(&hash, true);
    store.store_witness(&hash, &witness_rows(false)).unwrap();
    agrees(&hash, true);
    store.store_block_with_witness(&block, &[], 12).unwrap();
    agrees(&hash, true);
    store
        .store_blocks_with_witness_batch(&[(&block, &[], 12)])
        .unwrap();
    agrees(&hash, true);
    store
        .store_block_wire_bytes(&block, 12, &wire_with(&block, false))
        .unwrap();
    agrees(&hash, true);
    store
        .store_blocks_wire_bytes_batch(&[(&block, 12, &wire_with(&block, false))])
        .unwrap();
    agrees(&hash, true);

    // A W5 body outranks a hash-keyed witness row.
    let block = sample_block(13);
    let hash = header_hash(&block.header);
    store
        .store_block_wire_bytes(&block, 13, &wire_with(&block, true))
        .unwrap();
    store.store_witness(&hash, &witness_rows(false)).unwrap();
    agrees(&hash, true);
    // Replacing that body with bincode exposes the hash-keyed row.
    store.store_block_with_witness(&block, &[], 13).unwrap();
    agrees(&hash, false);

    // A hash-keyed witness row survives a later bincode body.
    let block = sample_block(14);
    let hash = header_hash(&block.header);
    store.store_witness(&hash, &witness_rows(true)).unwrap();
    store.store_block(&block).unwrap();
    agrees(&hash, true);
    store.store_height(14, &hash).unwrap();
    store.store_block_with_witness(&block, &[], 14).unwrap();
    agrees(&hash, true);
}

#[test]
fn a_height_gap_stays_off_the_contiguous_tip() {
    let (_dir, db) = temp_db();
    let store = BlockStore::new(db).unwrap();
    let block = sample_block(2);
    let hash = header_hash(&block.header);
    store.store_height(2, &hash).unwrap();
    assert_eq!(store.highest_stored_height().unwrap(), None);
    assert_eq!(store.stored_height_gap().unwrap(), Some(0));
}

#[test]
fn indexed_size_matches_the_wire_length() {
    let (_dir, db) = temp_db();
    let index = TxIndex::new(db).unwrap();
    let block = sample_block(4);
    let tx = &block.transactions[0];
    let wire = blvm_protocol::serialization::serialize_transaction(tx).len() as u32;
    index.index_transaction(tx, &[5; 32], 1, 0).unwrap();
    let txid = blvm_protocol::block::calculate_tx_id(tx);
    let meta = index.get_metadata(&txid).unwrap().unwrap();
    assert_eq!(meta.size, wire);
    assert_eq!(meta.weight, wire * 4);
}

#[test]
fn undo_batch_and_recent_header_batch_round_trip() {
    let (_dir, db) = temp_db();
    let store = BlockStore::new(db).unwrap();
    let hash = [6u8; 32];
    store
        .store_undo_logs_batch(&[(&hash, &BlockUndoLog::new())])
        .unwrap();
    assert!(store.get_undo_log(&hash).unwrap().is_some());
    let block = sample_block(12);
    let header = block.header.clone();
    store.store_height(0, &[1u8; 32]).unwrap();
    store
        .store_recent_headers_ibd_batch(&[(0, &header)])
        .unwrap();
    let recent = store.get_recent_headers(1).unwrap();
    assert_eq!(recent[0].nonce, header.nonce);
}

#[test]
fn nosync_switch_returns() {
    let dir = tempfile::tempdir().unwrap();
    let storage = Storage::with_backend(dir.path(), DatabaseBackend::Heed3).unwrap();
    storage.set_ibd_nosync(true).unwrap();
    let tree = storage.open_tree("chain_info").unwrap();
    tree.insert(b"nosync", b"1").unwrap();
    storage.set_ibd_nosync(false).unwrap();
    tree.insert(b"sync", b"1").unwrap();
    assert_eq!(tree.get(b"sync").unwrap().unwrap(), b"1");
}

#[test]
fn normal_prune_stops_at_the_keep_window() {
    let (_dir, db) = temp_db();
    let blockstore = Arc::new(BlockStore::new(db).unwrap());
    let early = sample_block(1);
    let kept = sample_block(8);
    store_body(&blockstore, &early, 0);
    store_body(&blockstore, &kept, 8);
    let config = PruningConfig {
        mode: PruningMode::Normal,
        keep_blocks: 292,
        ..PruningConfig::default()
    };
    let manager = PruningManager::new(config, Arc::clone(&blockstore));
    manager.prune_to_height(8, 300, false).unwrap();
    assert!(
        blockstore
            .get_block(&header_hash(&early.header))
            .unwrap()
            .is_none()
    );
    assert!(
        blockstore
            .get_block(&header_hash(&kept.header))
            .unwrap()
            .is_some()
    );
}

#[test]
fn normal_prune_keeps_nothing_below_the_keep_window() {
    let (_dir, db) = temp_db();
    let blockstore = Arc::new(BlockStore::new(db).unwrap());
    let put = |block: &Block, height: u64, body: bool, undo: bool| {
        let hash = header_hash(&block.header);
        blockstore.store_height(height, &hash).unwrap();
        if body {
            blockstore.store_block(block).unwrap();
        }
        if undo {
            blockstore
                .store_undo_log(&hash, &BlockUndoLog::new())
                .unwrap();
        }
    };
    let pruned = sample_block(1);
    let undo_only = sample_block(2);
    let body_only = sample_block(3);
    let kept = sample_block(8);
    put(&pruned, 0, true, true);
    put(&undo_only, 1, false, true); // what IBD left below the prune horizon
    put(&body_only, 2, true, false); // e.g. stored before a switch to pruning
    put(&kept, 8, true, true);
    let config = PruningConfig {
        mode: PruningMode::Normal,
        keep_blocks: 292,
        ..PruningConfig::default()
    };
    let manager = PruningManager::new(config, Arc::clone(&blockstore));
    manager.prune_to_height(8, 300, false).unwrap();
    let has_body = |block: &Block| {
        blockstore
            .has_block_body(&header_hash(&block.header))
            .unwrap()
    };
    let has_undo = |block: &Block| {
        blockstore
            .has_undo_log(&header_hash(&block.header))
            .unwrap()
    };
    for block in [&pruned, &undo_only, &body_only] {
        assert!(!has_body(block) && !has_undo(block));
    }
    assert!(has_body(&kept) && has_undo(&kept));
}

#[test]
fn strip_range_drops_the_body_and_keeps_undo() {
    let (_dir, db) = temp_db();
    let blockstore = BlockStore::new(db).unwrap();
    let block = sample_block(4);
    let hash = header_hash(&block.header);
    blockstore.store_height(1, &hash).unwrap();
    blockstore.store_block(&block).unwrap();
    blockstore
        .store_undo_log(&hash, &BlockUndoLog::new())
        .unwrap();
    assert_eq!(blockstore.remove_blocks_by_height_range(1, 1).unwrap(), 1);
    assert!(!blockstore.has_block_body(&hash).unwrap());
    assert!(blockstore.has_undo_log(&hash).unwrap());
    assert_eq!(blockstore.get_hash_by_height(1).unwrap(), Some(hash));
}

#[test]
fn aggressive_prune_runs() {
    let (_dir, db) = temp_db();
    let blockstore = Arc::new(BlockStore::new(db).unwrap());
    let config = PruningConfig {
        mode: PruningMode::Aggressive,
        keep_blocks: 1,
        ..PruningConfig::default()
    };
    let manager = PruningManager::new(config, blockstore);
    assert!(manager.prune_to_height(10, 300, false).is_ok());
}

#[test]
fn snapshot_clear_removes_every_resume_tree() {
    let dir = tempfile::tempdir().unwrap();
    let storage = Storage::with_backend(dir.path(), DatabaseBackend::Heed3).unwrap();
    for name in ["ibd_utxos", "ibd_utxos_ckpt_a", "ibd_utxos_ckpt_b"] {
        storage
            .open_tree(name)
            .unwrap()
            .insert(b"row", b"1")
            .unwrap();
    }
    storage.clear_ibd_snapshot_trees();
    for name in ["ibd_utxos", "ibd_utxos_ckpt_a", "ibd_utxos_ckpt_b"] {
        assert!(
            storage.open_tree(name).unwrap().is_empty().unwrap(),
            "{name}"
        );
    }
    assert!(storage.open_engine_resume_snapshot().unwrap().is_none());
}

#[test]
fn tip_update_stores_the_header_with_the_index() {
    let (_dir, db) = temp_db();
    let chain = ChainState::new(db).unwrap();
    let block = sample_block(9);
    let hash = header_hash(&block.header);
    chain.update_tip(&hash, &block.header, 0).unwrap();
    let info = chain.load_chain_info().unwrap().unwrap();
    assert_eq!(info.tip_hash, hash);
    assert_eq!(info.tip_header.nonce, 9);
    assert!(chain.block_index().get(&hash).unwrap().is_some());
    chain.mark_invalid(&hash).unwrap();
    assert!(chain.is_invalid(&hash).unwrap());
    chain.reconsider(&hash).unwrap();
    assert!(!chain.is_invalid(&hash).unwrap());
    assert_eq!(
        chain.block_index().get(&hash).unwrap().unwrap().status,
        super::block_index::BlockIndexStatus::Valid
    );
}

const COUNT_SYNC_C: &str = r#"
#define _GNU_SOURCE
#include <dlfcn.h>
#include <stdio.h>
#include <unistd.h>
static int (*real_fdatasync)(int);
static int (*real_fsync)(int);
static int (*real_msync)(void *, size_t, int);
static int fd_count;
static int fs_count;
static int ms_count;
int fdatasync(int fd) {
    if (!real_fdatasync) real_fdatasync = dlsym(RTLD_NEXT, "fdatasync");
    fd_count++;
    fprintf(stderr, "SYNC fdatasync\n");
    return real_fdatasync(fd);
}
int fsync(int fd) {
    if (!real_fsync) real_fsync = dlsym(RTLD_NEXT, "fsync");
    fs_count++;
    fprintf(stderr, "SYNC fsync\n");
    return real_fsync(fd);
}
int msync(void *addr, size_t len, int flags) {
    if (!real_msync) real_msync = dlsym(RTLD_NEXT, "msync");
    ms_count++;
    fprintf(stderr, "SYNC msync\n");
    return real_msync(addr, len, flags);
}
__attribute__((destructor)) static void report(void) {
    fprintf(stderr, "SYNC_TOTAL fdatasync=%d fsync=%d msync=%d\n", fd_count, fs_count, ms_count);
}
"#;

fn count_sync_so() -> std::path::PathBuf {
    if let Ok(path) = std::env::var("COUNT_SYNC_SO") {
        return std::path::PathBuf::from(path);
    }
    let dir = std::env::temp_dir().join(format!("count-sync-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("count-sync dir");
    let source = dir.join("count-sync.c");
    let so = dir.join("count-sync.so");
    if !so.exists() {
        std::fs::write(&source, COUNT_SYNC_C).expect("count-sync source");
        let output = std::process::Command::new("cc")
            .args(["-shared", "-fPIC", "-o"])
            .arg(&so)
            .arg(&source)
            .arg("-ldl")
            .output()
            .expect("cc");
        assert!(
            output.status.success(),
            "cc failed to build count-sync.so\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    so
}

fn fdatasync_total(mode: &str) -> i32 {
    let so = count_sync_so();
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .arg("storage::pass_fix_tests::update_tip_syncs_once")
        .arg("--exact")
        .arg("--test-threads=1")
        .env("F2_SYNC_MODE", mode)
        .env("LD_PRELOAD", &so)
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let text = format!("{stdout}{stderr}");
    assert!(output.status.success(), "sync child {mode} failed\n{text}");
    assert!(
        text.contains("update_tip_syncs_once"),
        "sync child {mode} did not run the test\n{text}"
    );
    let line = text
        .lines()
        .rev()
        .find(|line| line.contains("SYNC_TOTAL fdatasync="))
        .unwrap_or_else(|| panic!("no sync total\n{stderr}"));
    line.split("fdatasync=")
        .nth(1)
        .unwrap()
        .split_whitespace()
        .next()
        .unwrap()
        .parse()
        .unwrap()
}

#[test]
fn assumeutxo_activation_keeps_network_params_and_sets_watermark() {
    let temp = tempfile::TempDir::new().unwrap();
    let storage = Storage::new(temp.path()).unwrap();
    let genesis = BlockHeader {
        version: 1,
        prev_block_hash: [0u8; 32],
        merkle_root: [0u8; 32],
        timestamp: 1_600_000_000,
        bits: 0x207fffff,
        nonce: 1,
    };
    storage
        .chain()
        .initialize_from_network_metadata(&genesis, "regtest", 0x207fffff, 150)
        .unwrap();
    let genesis_hash = header_hash(&genesis);
    storage
        .blocks()
        .store_header(&genesis_hash, &genesis)
        .unwrap();
    let snap_header = BlockHeader {
        version: 4,
        prev_block_hash: genesis_hash,
        merkle_root: [1u8; 32],
        timestamp: 1_600_000_003,
        bits: 0x207fffff,
        nonce: 3,
    };
    let block_hash = header_hash(&snap_header);
    storage
        .blocks()
        .store_header(&block_hash, &snap_header)
        .unwrap();
    let outpoint = OutPoint {
        hash: [8u8; 32],
        index: 0,
    };
    let mut utxo_set = blvm_protocol::UtxoSet::default();
    utxo_set.insert(
        outpoint,
        Arc::new(UTXO {
            value: 10_000,
            script_pubkey: vec![blvm_protocol::opcodes::OP_1].into(),
            height: 3,
            is_coinbase: false,
        }),
    );
    let metadata = crate::storage::assumeutxo::SnapshotMetadata {
        version: 1,
        block_hash,
        block_height: 1,
        utxo_hash: [0u8; 32],
        utxo_count: 1,
    };
    storage
        .activate_assumeutxo_snapshot(&utxo_set, &metadata, Some(&snap_header))
        .unwrap();
    let info = storage.chain().load_chain_info().unwrap().unwrap();
    assert_eq!(info.chain_params.network, "regtest");
    assert_eq!(info.height, 1);
    assert_eq!(storage.chain().get_utxo_watermark().unwrap(), Some(1));
    assert_eq!(
        crate::storage::assumeutxo::read_base_blockhash_marker(temp.path()).unwrap(),
        Some(block_hash)
    );
}

#[test]
fn assumeutxo_activation_refuses_missing_chain_info() {
    let temp = tempfile::TempDir::new().unwrap();
    let storage = Storage::new(temp.path()).unwrap();
    let snap_header = BlockHeader {
        version: 4,
        prev_block_hash: [0u8; 32],
        merkle_root: [1u8; 32],
        timestamp: 1_600_000_003,
        bits: 0x207fffff,
        nonce: 3,
    };
    let metadata = crate::storage::assumeutxo::SnapshotMetadata {
        version: 1,
        block_hash: header_hash(&snap_header),
        block_height: 1,
        utxo_hash: [0u8; 32],
        utxo_count: 0,
    };
    let err = storage
        .activate_assumeutxo_snapshot(
            &blvm_protocol::UtxoSet::default(),
            &metadata,
            Some(&snap_header),
        )
        .unwrap_err();
    assert!(
        err.to_string()
            .contains("AssumeUTXO requires initialized chainstate"),
        "{err}"
    );
}

#[test]
fn assumeutxo_activation_clears_stale_ibd_snapshot_trees() {
    let temp = tempfile::TempDir::new().unwrap();
    let storage = Storage::new(temp.path()).unwrap();
    let genesis = BlockHeader {
        version: 1,
        prev_block_hash: [0u8; 32],
        merkle_root: [0u8; 32],
        timestamp: 1_600_000_000,
        bits: 0x207fffff,
        nonce: 1,
    };
    storage
        .chain()
        .initialize_from_network_metadata(&genesis, "regtest", 0x207fffff, 150)
        .unwrap();
    let genesis_hash = header_hash(&genesis);
    storage
        .blocks()
        .store_header(&genesis_hash, &genesis)
        .unwrap();
    let snap_header = BlockHeader {
        version: 4,
        prev_block_hash: genesis_hash,
        merkle_root: [1u8; 32],
        timestamp: 1_600_000_003,
        bits: 0x207fffff,
        nonce: 3,
    };
    let block_hash = header_hash(&snap_header);
    storage
        .blocks()
        .store_header(&block_hash, &snap_header)
        .unwrap();
    let tree = storage.open_tree("ibd_utxos_ckpt_a").unwrap();
    tree.insert(b"stale", b"coin").unwrap();
    assert_eq!(tree.len().unwrap(), 1);
    let metadata = crate::storage::assumeutxo::SnapshotMetadata {
        version: 1,
        block_hash,
        block_height: 1,
        utxo_hash: [0u8; 32],
        utxo_count: 0,
    };
    storage
        .activate_assumeutxo_snapshot(
            &blvm_protocol::UtxoSet::default(),
            &metadata,
            Some(&snap_header),
        )
        .unwrap();
    assert_eq!(
        storage
            .open_tree("ibd_utxos_ckpt_a")
            .unwrap()
            .len()
            .unwrap(),
        0
    );
}

#[test]
fn update_tip_syncs_once() {
    if let Ok(mode) = std::env::var("F2_SYNC_MODE") {
        let (_dir, db) = temp_db();
        let chain = ChainState::new(db).unwrap();
        if mode == "tip" {
            let block = sample_block(9);
            let hash = header_hash(&block.header);
            chain.update_tip(&hash, &block.header, 0).unwrap();
        }
        return;
    }
    let open = fdatasync_total("open");
    let both = fdatasync_total("tip");
    assert_eq!(both - open, 1, "open={open} tip={both}");
}

fn prune_manager(blockstore: &Arc<BlockStore>, mode: PruningMode) -> PruningManager {
    let config = PruningConfig {
        mode,
        keep_blocks: 292,
        ..PruningConfig::default()
    };
    PruningManager::new(config, Arc::clone(blockstore))
}

/// Every way a witness is stored goes with its body, and only below the line.
fn check_witness_pruning(backend: DatabaseBackend, mode: PruningMode) {
    let dir = tempfile::tempdir().unwrap();
    let db: Arc<dyn super::database::Database> =
        Arc::from(create_database(dir.path(), backend, None).unwrap());
    let store = Arc::new(BlockStore::new(Arc::clone(&db)).unwrap());
    let blocks: Vec<Block> = (0..9).map(sample_block).collect();
    let hashes: Vec<[u8; 32]> = blocks.iter().map(|b| header_hash(&b.header)).collect();
    let filled = witness_rows(true);
    for (height, hash) in hashes.iter().enumerate() {
        store.store_height(height as u64, hash).unwrap();
    }

    store
        .store_block_with_witness(&blocks[0], &filled, 0)
        .unwrap();
    store
        .store_block_with_witness(&blocks[1], &witness_rows(false), 1)
        .unwrap();
    store
        .store_block_wire_bytes(&blocks[2], 2, &wire_with(&blocks[2], true))
        .unwrap();
    // Both the height-keyed and the hash-keyed row.
    store
        .store_block_with_witness(&blocks[3], &filled, 3)
        .unwrap();
    store.store_witness(&hashes[3], &filled).unwrap();
    // Witness and undo without a body.
    store.store_height(4, &hashes[4]).unwrap();
    store.store_witness(&hashes[4], &filled).unwrap();
    store
        .store_undo_log(&hashes[4], &BlockUndoLog::new())
        .unwrap();
    // A legacy row with no witnessed bit.
    store.store_height(5, &hashes[5]).unwrap();
    store.store_witness(&hashes[5], &filled).unwrap();
    db.open_tree("block_witnessed")
        .unwrap()
        .remove(hashes[5].as_slice())
        .unwrap();
    store.store_block_with_witness(&blocks[6], &[], 6).unwrap();
    store
        .store_block_with_witness(&blocks[7], &filled, 7)
        .unwrap();
    store
        .store_block_with_witness(&blocks[8], &filled, 8)
        .unwrap();
    store
        .store_witness_at_height(&hashes[1], 1, &witness_rows(false))
        .unwrap();
    assert!(store.has_witness_blob(&hashes[1]).unwrap());

    let manager = prune_manager(&store, mode);
    let stats = manager.prune_to_height(8, 300, false).unwrap();
    assert_eq!(stats.blocks_pruned, 7);
    for (height, hash) in hashes.iter().enumerate().take(8) {
        assert!(!store.has_block_body(hash).unwrap(), "{height}");
        assert!(!store.has_undo_log(hash).unwrap(), "{height}");
        assert!(!store.has_witness_blob(hash).unwrap(), "{height}");
        assert_eq!(stored_bit(&db, hash), None, "{height}");
        assert!(store.get_witness(hash).unwrap().is_none(), "{height}");
        assert_eq!(
            store.get_hash_by_height(height as u64).unwrap(),
            Some(*hash)
        );
    }
    assert!(store.get_header(&hashes[0]).unwrap().is_some());
    assert!(store.has_block_body(&hashes[8]).unwrap());
    assert_eq!(store.get_witness(&hashes[8]).unwrap(), Some(filled));
    assert_eq!(stored_bit(&db, &hashes[8]), Some(true));
    assert_eq!(
        manager
            .prune_to_height(8, 300, false)
            .unwrap()
            .blocks_pruned,
        0
    );
}

#[test]
fn normal_prune_drops_every_witness_layout() {
    for backend in [
        DatabaseBackend::Heed3,
        #[cfg(feature = "rocksdb")]
        DatabaseBackend::RocksDB,
        #[cfg(feature = "redb")]
        DatabaseBackend::Redb,
    ] {
        check_witness_pruning(backend, PruningMode::Normal);
    }
}

#[cfg(feature = "utxo-commitments")]
#[test]
fn aggressive_prune_drops_every_witness_layout() {
    check_witness_pruning(DatabaseBackend::Heed3, PruningMode::Aggressive);
}

#[test]
fn a_refused_prune_keeps_witness_rows() {
    let (_dir, db) = temp_db();
    let store = Arc::new(BlockStore::new(db).unwrap());
    let block = sample_block(1);
    let hash = header_hash(&block.header);
    store
        .store_block_with_witness(&block, &witness_rows(true), 1)
        .unwrap();
    let manager = prune_manager(&store, PruningMode::Normal);
    assert!(manager.prune_to_height(8, 300, true).is_err());
    assert!(manager.prune_to_height(9, 300, false).is_err());
    assert!(manager.prune_to_height(300, 300, false).is_err());
    let disabled = prune_manager(&store, PruningMode::Disabled);
    assert!(disabled.prune_to_height(8, 300, false).is_err());
    assert!(store.has_witness_blob(&hash).unwrap());
    assert!(store.has_nonempty_witness(&hash).unwrap());
}

#[test]
fn witness_presence_covers_both_keys() {
    let (_dir, db) = temp_db();
    let store = BlockStore::new(db).unwrap();
    let (legacy, indexed) = ([1u8; 32], [2u8; 32]);
    assert!(!store.has_witness_blob(&legacy).unwrap());
    store.store_witness(&legacy, &witness_rows(false)).unwrap();
    assert!(store.has_witness_blob(&legacy).unwrap());
    store.store_height(1, &legacy).unwrap();
    assert!(store.has_witness_blob(&legacy).unwrap());

    store.store_height(2, &indexed).unwrap();
    assert!(!store.has_witness_blob(&indexed).unwrap());
    store
        .store_witness_at_height(&indexed, 2, &witness_rows(true))
        .unwrap();
    assert!(store.has_witness_blob(&indexed).unwrap());
    for hash in [legacy, indexed] {
        store.remove_witness(&hash).unwrap();
        assert!(!store.has_witness_blob(&hash).unwrap());
    }
}
