//! Blockchain RPC methods with seeded chain storage.

use blvm_node::rpc::blockchain::BlockchainRpc;
use blvm_node::storage::Storage;
use blvm_protocol::BitcoinProtocolEngine;
use blvm_protocol::ProtocolVersion;
use std::sync::Arc;
use tempfile::TempDir;

mod common;
use common::{DIFFICULTY_INTERVAL, setup_mining_chain};

/// Block hash as stored in `BlockStore` (80-byte wire header), not bincode.
fn wire_block_hash(header: &blvm_node::BlockHeader) -> blvm_node::Hash {
    let mut header_data = [0u8; 80];
    header_data[0..4].copy_from_slice(&(header.version as i32).to_le_bytes());
    header_data[4..36].copy_from_slice(&header.prev_block_hash);
    header_data[36..68].copy_from_slice(&header.merkle_root);
    header_data[68..72].copy_from_slice(&(header.timestamp as u32).to_le_bytes());
    header_data[72..76].copy_from_slice(&(header.bits as u32).to_le_bytes());
    header_data[76..80].copy_from_slice(&(header.nonce as u32).to_le_bytes());
    blvm_node::storage::hashing::double_sha256(&header_data)
}

fn rpc_with_chain() -> (TempDir, Arc<Storage>, BlockchainRpc) {
    let temp_dir = TempDir::new().unwrap();
    let storage = Arc::new(Storage::new(temp_dir.path()).unwrap());
    setup_mining_chain(&storage, DIFFICULTY_INTERVAL).unwrap();
    let protocol = Arc::new(BitcoinProtocolEngine::new(ProtocolVersion::Regtest).unwrap());
    let rpc = BlockchainRpc::with_dependencies_and_protocol(storage.clone(), protocol);
    (temp_dir, storage, rpc)
}

#[tokio::test]
async fn test_get_block_count_and_best_hash_with_chain() {
    let (_dir, storage, rpc) = rpc_with_chain();
    let count = rpc.get_block_count().await.unwrap();
    assert_eq!(count.as_u64().unwrap(), DIFFICULTY_INTERVAL - 1);

    let best = rpc
        .get_best_block_hash()
        .await
        .unwrap()
        .as_str()
        .unwrap()
        .to_string();
    let tip = storage.chain().get_tip_hash().unwrap().expect("tip");
    assert_eq!(best, blvm_node::storage::hashing::hash_to_rpc_hex(&tip));
}

#[tokio::test]
async fn test_get_block_hash_by_height() {
    let (_dir, _storage, rpc) = rpc_with_chain();
    let hash = rpc.get_block_hash(0).await.unwrap();
    assert!(hash.as_str().unwrap().len() >= 64);
    let hash_tip = rpc.get_block_hash(DIFFICULTY_INTERVAL - 1).await.unwrap();
    assert!(hash_tip.as_str().unwrap().len() >= 64);
}

#[tokio::test]
async fn test_get_difficulty_and_chain_tips() {
    let (_dir, _storage, rpc) = rpc_with_chain();
    let diff = rpc.get_difficulty().await.unwrap();
    assert!(diff.as_f64().unwrap_or(0.0) > 0.0);

    let tips = rpc.get_chain_tips().await.unwrap();
    assert!(tips.is_array());
    assert!(!tips.as_array().unwrap().is_empty());
}

#[tokio::test]
async fn test_get_block_header_verbose_and_non_verbose() {
    let (_dir, storage, rpc) = rpc_with_chain();
    let tip_header = storage
        .chain()
        .get_tip_header()
        .unwrap()
        .expect("tip header");
    let tip = wire_block_hash(&tip_header);
    let hex = blvm_node::storage::hashing::hash_to_rpc_hex(&tip);

    let verbose = rpc.get_block_header(&hex, true).await.unwrap();
    assert!(verbose.get("height").is_some());
    assert!(verbose.get("hash").is_some());

    let raw = rpc.get_block_header(&hex, false).await.unwrap();
    assert!(raw.as_str().is_some());
}

#[tokio::test]
async fn test_get_blockchain_info_fields() {
    let (_dir, _storage, rpc) = rpc_with_chain();
    let info = rpc.get_blockchain_info().await.unwrap();
    assert_eq!(info.get("chain").unwrap().as_str().unwrap(), "main");
    assert_eq!(
        info.get("blocks").unwrap().as_u64().unwrap(),
        DIFFICULTY_INTERVAL - 1
    );
    assert!(info.get("bestblockhash").is_some());
    assert!(info.get("difficulty").is_some());
}

#[tokio::test]
async fn test_validate_address_regtest() {
    let (_dir, _storage, rpc) = rpc_with_chain();
    let params = serde_json::json!(["bcrt1qw508d6qejxtdg4y5r3zarvary0c5xw7kygt080"]);
    let result = rpc.validate_address(&params).await.unwrap();
    assert_eq!(result.get("isvalid").unwrap().as_bool(), Some(true));
}

#[tokio::test]
async fn test_get_block_by_wire_hash() {
    let (_dir, storage, rpc) = rpc_with_chain();
    let tip_header = storage
        .chain()
        .get_tip_header()
        .unwrap()
        .expect("tip header");
    let tip = wire_block_hash(&tip_header);
    let hex = blvm_node::storage::hashing::hash_to_rpc_hex(&tip);
    let block = rpc.get_block(&hex).await.unwrap();
    assert!(block.get("hash").is_some() || block.get("hex").is_some());
}

#[tokio::test]
async fn test_get_chain_tx_stats_with_chain() {
    let (_dir, _storage, rpc) = rpc_with_chain();
    let stats = rpc
        .get_chain_tx_stats(&serde_json::json!([10]))
        .await
        .unwrap();
    assert!(stats.get("window_block_count").is_some());
    assert!(stats.get("txcount").is_some());
}

#[tokio::test]
async fn test_verify_chain_reports_missing_witnesses() {
    let temp_dir = TempDir::new().unwrap();
    let storage = Arc::new(Storage::new(temp_dir.path()).unwrap());
    let block = blvm_node::Block {
        header: blvm_protocol::BlockHeader {
            version: 1,
            prev_block_hash: [0u8; 32],
            merkle_root: [0u8; 32],
            timestamp: 1_231_006_505,
            bits: 0x0f00ffff,
            nonce: 1,
        },
        transactions: vec![].into_boxed_slice(),
    };
    let hash = storage.blocks().get_block_hash(&block);
    storage.blocks().store_block(&block).unwrap();
    storage.blocks().store_height(0, &hash).unwrap();
    storage
        .blocks()
        .store_undo_log(&hash, &blvm_consensus::reorganization::BlockUndoLog::new())
        .unwrap();
    storage.chain().initialize(&block.header).unwrap();

    let block1 = blvm_node::Block {
        header: blvm_protocol::BlockHeader {
            version: 1,
            prev_block_hash: hash,
            merkle_root: [1u8; 32],
            timestamp: 1_231_006_605,
            bits: 0x0f00ffff,
            nonce: 2,
        },
        transactions: vec![].into_boxed_slice(),
    };
    let hash1 = storage.blocks().get_block_hash(&block1);
    storage.blocks().store_block(&block1).unwrap();
    storage.blocks().store_height(1, &hash1).unwrap();
    storage
        .blocks()
        .store_undo_log(&hash1, &blvm_consensus::reorganization::BlockUndoLog::new())
        .unwrap();
    storage
        .chain()
        .update_tip(&hash1, &block1.header, 1)
        .unwrap();

    let protocol = Arc::new(BitcoinProtocolEngine::new(ProtocolVersion::Regtest).unwrap());
    let rpc = BlockchainRpc::with_dependencies_and_protocol(storage, protocol);
    // Witness rows are loaded at checklevel 4. The fixture stores no witness data.
    let result = rpc.verify_chain(Some(4), Some(1)).await.unwrap();
    assert_eq!(result.get("valid").and_then(|v| v.as_bool()), Some(false));
    let errors = result.get("errors").unwrap().as_array().unwrap();
    assert!(
        errors
            .iter()
            .any(|e| { e.as_str().is_some_and(|s| s.contains("witness load error")) }),
        "expected witness load error, got {errors:?}"
    );
}

#[tokio::test]
async fn test_verify_chain_smoke() {
    let (_dir, _storage, rpc) = rpc_with_chain();
    let ok = rpc.verify_chain(Some(1), Some(32)).await.unwrap();
    assert!(ok.is_boolean() || ok.get("valid").is_some());
}

#[tokio::test]
async fn test_get_prune_info_smoke() {
    let (_dir, _storage, rpc) = rpc_with_chain();
    let info = rpc.get_prune_info(&serde_json::json!([])).await.unwrap();
    assert!(info.get("pruning_enabled").is_some());
}

#[tokio::test]
async fn test_get_txoutset_info_with_chain() {
    let (_dir, _storage, rpc) = rpc_with_chain();
    let info = rpc.get_txoutset_info().await.unwrap();
    assert!(info.get("height").is_some());
    assert!(info.get("txouts").is_some());
}

#[tokio::test]
async fn test_get_blockchain_state_with_chain() {
    let (_dir, _storage, rpc) = rpc_with_chain();
    let state = rpc.get_blockchain_state().await.unwrap();
    assert!(state.get("bestblockhash").is_some());
    assert!(state.get("difficulty").is_some());
    assert_eq!(state.get("chain").unwrap().as_str().unwrap(), "regtest");
}

#[tokio::test]
async fn test_get_index_info_with_chain() {
    let (_dir, _storage, rpc) = rpc_with_chain();
    let info = rpc.get_index_info(&serde_json::json!([])).await.unwrap();
    assert!(info.get("txindex").is_some());
}

fn seed_wire_block(storage: &Storage) -> blvm_node::Hash {
    let block = blvm_node::Block {
        header: blvm_protocol::BlockHeader {
            version: 1,
            prev_block_hash: [0u8; 32],
            merkle_root: [0u8; 32],
            timestamp: 1_231_006_505,
            bits: 0x0f00ffff,
            nonce: 1,
        },
        transactions: vec![].into_boxed_slice(),
    };
    let hash = storage.blocks().get_block_hash(&block);
    storage.blocks().store_block(&block).unwrap();
    storage.blocks().store_height(0, &hash).unwrap();
    hash
}

#[tokio::test]
async fn test_get_block_stats_by_height() {
    let temp_dir = TempDir::new().unwrap();
    let storage = Arc::new(Storage::new(temp_dir.path()).unwrap());
    seed_wire_block(&storage);
    let protocol = Arc::new(BitcoinProtocolEngine::new(ProtocolVersion::Regtest).unwrap());
    let rpc = BlockchainRpc::with_dependencies_and_protocol(storage, protocol);
    let stats = rpc.get_block_stats(&serde_json::json!([0])).await.unwrap();
    assert!(stats.get("height").is_some());
    assert!(stats.get("txs").is_some());
}

fn rpc_with_address_index() -> (TempDir, BlockchainRpc, String) {
    use blvm_node::config::IndexingConfig;
    use blvm_node::storage::database::default_backend;

    let temp_dir = TempDir::new().unwrap();
    let mut indexing = IndexingConfig::default();
    indexing.enable_address_index = true;
    let storage = Arc::new(
        Storage::with_backend_pruning_and_indexing(
            temp_dir.path(),
            default_backend(),
            None,
            Some(indexing),
            None,
            None,
            None,
        )
        .unwrap(),
    );
    let tx = common::valid_transaction();
    let script_hex = hex::encode(&tx.outputs[0].script_pubkey);
    use blvm_protocol::block::calculate_tx_id;
    let tx_hash = calculate_tx_id(&tx);
    storage
        .transactions()
        .index_transaction(&tx, &[0xde; 32], 1, 0)
        .unwrap();
    storage
        .utxos()
        .add_utxo(
            &blvm_node::OutPoint {
                hash: tx_hash,
                index: 0,
            },
            &blvm_node::UTXO {
                value: tx.outputs[0].value,
                script_pubkey: tx.outputs[0].script_pubkey.clone().into(),
                height: 1,
                is_coinbase: false,
            },
        )
        .unwrap();
    let protocol = Arc::new(BitcoinProtocolEngine::new(ProtocolVersion::Regtest).unwrap());
    let rpc = BlockchainRpc::with_dependencies_and_protocol(storage, protocol);
    (temp_dir, rpc, script_hex)
}

#[tokio::test]
async fn test_getaddresstxids_with_indexed_script() {
    let (_dir, rpc, script_hex) = rpc_with_address_index();
    let ids = rpc
        .getaddresstxids(&serde_json::json!([script_hex]))
        .await
        .unwrap();
    let arr = ids.as_array().unwrap();
    assert_eq!(arr.len(), 1);
}

#[tokio::test]
async fn test_getaddressbalance_with_indexed_script() {
    let (_dir, rpc, script_hex) = rpc_with_address_index();
    let balance = rpc
        .getaddressbalance(&serde_json::json!([script_hex]))
        .await
        .unwrap();
    assert!(balance.get("balance").unwrap().as_i64().unwrap() > 0);
}

#[tokio::test]
async fn test_getaddresstxids_with_bech32_address() {
    use blvm_protocol::address::BitcoinAddress;
    use blvm_protocol::{TransactionInput, TransactionOutput};

    let address = "bcrt1qw508d6qejxtdg4y5r3zarvary0c5xw7kygt080";
    let decoded = BitcoinAddress::decode(address).expect("regtest bech32 test vector");
    let mut script = vec![0x00, decoded.witness_program.len() as u8];
    script.extend_from_slice(&decoded.witness_program);

    use blvm_node::config::IndexingConfig;
    use blvm_node::storage::database::default_backend;

    let temp_dir = TempDir::new().unwrap();
    let mut indexing = IndexingConfig::default();
    indexing.enable_address_index = true;
    let storage = Arc::new(
        Storage::with_backend_pruning_and_indexing(
            temp_dir.path(),
            default_backend(),
            None,
            Some(indexing),
            None,
            None,
            None,
        )
        .unwrap(),
    );
    let tx = blvm_protocol::Transaction {
        version: 1,
        inputs: blvm_protocol::tx_inputs![TransactionInput {
            prevout: blvm_node::OutPoint {
                hash: [0x11; 32],
                index: 0,
            },
            script_sig: vec![0x51],
            sequence: 0xffffffff,
        }],
        outputs: blvm_protocol::tx_outputs![TransactionOutput {
            value: 50_000,
            script_pubkey: script.clone().into(),
        }],
        lock_time: 0,
    };
    storage
        .transactions()
        .index_transaction(&tx, &[0xee; 32], 1, 0)
        .unwrap();
    let protocol = Arc::new(BitcoinProtocolEngine::new(ProtocolVersion::Regtest).unwrap());
    let rpc = BlockchainRpc::with_dependencies_and_protocol(storage, protocol);

    let ids = rpc
        .getaddresstxids(&serde_json::json!([address]))
        .await
        .unwrap();
    assert_eq!(ids.as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn test_get_block_filter_for_wire_block() {
    let temp_dir = TempDir::new().unwrap();
    let storage = Arc::new(Storage::new(temp_dir.path()).unwrap());
    let hash = seed_wire_block(&storage);
    let protocol = Arc::new(BitcoinProtocolEngine::new(ProtocolVersion::Regtest).unwrap());
    let rpc = BlockchainRpc::with_dependencies_and_protocol(storage, protocol);
    let hash_hex = blvm_node::storage::hashing::hash_to_rpc_hex(&hash);
    let filter = rpc
        .get_block_filter(&serde_json::json!([hash_hex, 0]))
        .await
        .unwrap();
    assert!(filter.get("filter").is_some());
}

#[tokio::test]
async fn test_get_block_filter_chains_from_parent_header() {
    let temp_dir = TempDir::new().unwrap();
    let storage = Arc::new(Storage::new(temp_dir.path()).unwrap());
    let genesis = seed_wire_block(&storage);
    let child = blvm_node::Block {
        header: blvm_protocol::BlockHeader {
            version: 1,
            prev_block_hash: genesis,
            merkle_root: [0u8; 32],
            timestamp: 1_231_006_506,
            bits: 0x0f00ffff,
            nonce: 2,
        },
        transactions: vec![].into_boxed_slice(),
    };
    let child_hash = storage.blocks().get_block_hash(&child);
    storage.blocks().store_block(&child).unwrap();
    let protocol = Arc::new(BitcoinProtocolEngine::new(ProtocolVersion::Regtest).unwrap());
    let rpc = BlockchainRpc::with_dependencies_and_protocol(storage.clone(), protocol);
    let child_hex = blvm_node::storage::hashing::hash_to_rpc_hex(&child_hash);

    assert!(
        rpc.get_block_filter(&serde_json::json!([child_hex.clone(), 0]))
            .await
            .is_err()
    );
    assert!(
        storage
            .blocks()
            .get_filter_header(&child_hash)
            .unwrap()
            .is_none()
    );

    let genesis_hex = blvm_node::storage::hashing::hash_to_rpc_hex(&genesis);
    let genesis_filter = rpc
        .get_block_filter(&serde_json::json!([genesis_hex, 0]))
        .await
        .unwrap();
    let genesis_header = hex::decode(genesis_filter["header"].as_str().unwrap()).unwrap();
    let child_filter = rpc
        .get_block_filter(&serde_json::json!([child_hex, 0]))
        .await
        .unwrap();
    let child_filter_bytes = hex::decode(child_filter["filter"].as_str().unwrap()).unwrap();
    let filter_hash = blvm_node::storage::hashing::double_sha256(&child_filter_bytes);
    let mut chained = Vec::from(filter_hash);
    chained.extend_from_slice(&genesis_header);
    let expected = blvm_node::storage::hashing::double_sha256(&chained);
    let got = hex::decode(child_filter["header"].as_str().unwrap()).unwrap();
    assert_eq!(got, expected.as_slice());
}

#[tokio::test]
async fn test_invalidate_and_reconsider_block_wire_hash() {
    let temp_dir = TempDir::new().unwrap();
    let storage = Arc::new(Storage::new(temp_dir.path()).unwrap());
    let hash = seed_wire_block(&storage);
    let protocol = Arc::new(BitcoinProtocolEngine::new(ProtocolVersion::Regtest).unwrap());
    let rpc = BlockchainRpc::with_dependencies_and_protocol(storage, protocol);
    let hash_hex = blvm_node::storage::hashing::hash_to_rpc_hex(&hash);
    rpc.invalidate_block(&serde_json::json!([hash_hex.clone()]))
        .await
        .unwrap();
    rpc.reconsider_block(&serde_json::json!([hash_hex]))
        .await
        .unwrap();
}

#[tokio::test]
async fn test_get_address_info_with_hex_script() {
    let (_dir, rpc, script_hex) = rpc_with_address_index();
    let info = rpc
        .get_address_info(&serde_json::json!([script_hex]))
        .await
        .unwrap();
    assert_eq!(info.get("tx_count").unwrap().as_u64(), Some(1));
}

fn rpc_with_pruning_chain() -> (TempDir, Arc<Storage>, BlockchainRpc) {
    use blvm_node::config::PruningConfig;
    use blvm_node::storage::database::default_backend;

    let temp_dir = TempDir::new().unwrap();
    let pruning = Some(PruningConfig {
        mode: blvm_node::config::PruningMode::Normal,
        keep_blocks: 50,
        auto_prune: true,
        ..PruningConfig::default()
    });
    let storage = Arc::new(
        Storage::with_backend_pruning_and_indexing(
            temp_dir.path(),
            default_backend(),
            pruning,
            None,
            None,
            None,
            None,
        )
        .unwrap(),
    );
    setup_mining_chain(&storage, 120).unwrap();
    let protocol = Arc::new(BitcoinProtocolEngine::new(ProtocolVersion::Regtest).unwrap());
    let rpc = BlockchainRpc::with_dependencies_and_protocol(storage.clone(), protocol);
    (temp_dir, storage, rpc)
}

#[tokio::test]
async fn test_prune_blockchain_when_enabled() {
    let (_dir, _storage, rpc) = rpc_with_pruning_chain();
    let result = rpc
        .prune_blockchain(&serde_json::json!([20]))
        .await
        .unwrap();
    assert_eq!(result.get("pruned_height").unwrap().as_u64(), Some(20));
}

#[tokio::test]
async fn test_prune_blockchain_without_pruning_errors() {
    let (_dir, _storage, rpc) = rpc_with_chain();
    assert!(
        rpc.prune_blockchain(&serde_json::json!([10]))
            .await
            .is_err()
    );
}

#[tokio::test]
async fn test_load_txoutset_missing_path_errors() {
    let (_dir, _storage, rpc) = rpc_with_chain();
    assert!(rpc.load_txout_set(&serde_json::json!([])).await.is_err());
}

#[tokio::test]
async fn test_load_txoutset_rejects_uncompiled_snapshot_hash() {
    let temp_dir = TempDir::new().unwrap();
    let storage = Arc::new(Storage::new(temp_dir.path()).unwrap());
    let snap_dir = TempDir::new().unwrap();
    let manager = blvm_node::storage::assumeutxo::AssumeUtxoManager::new(snap_dir.path());
    let mut utxo_set = blvm_protocol::UtxoSet::default();
    for index in 0..3u32 {
        utxo_set.insert(
            blvm_protocol::OutPoint {
                hash: [0x44; 32],
                index,
            },
            Arc::new(blvm_protocol::UTXO {
                value: 1_000,
                script_pubkey: vec![0x51].into(),
                height: 1,
                is_coinbase: false,
            }),
        );
    }
    let snapshot_block = blvm_node::Block {
        header: blvm_protocol::BlockHeader {
            version: 1,
            prev_block_hash: [0u8; 32],
            merkle_root: [0u8; 32],
            timestamp: 1_231_006_505,
            bits: 0x0f00ffff,
            nonce: 9,
        },
        transactions: vec![].into_boxed_slice(),
    };
    let snapshot_hash = storage.blocks().get_block_hash(&snapshot_block);
    storage.blocks().store_block(&snapshot_block).unwrap();
    storage.blocks().store_height(9, &snapshot_hash).unwrap();
    manager
        .create_snapshot(&utxo_set, snapshot_hash, 9)
        .unwrap();
    let path = snap_dir.path().join("utxo_snapshot_9.dat");
    let path_str = path.to_string_lossy().to_string();
    let protocol = Arc::new(BitcoinProtocolEngine::new(ProtocolVersion::Regtest).unwrap());
    let rpc = BlockchainRpc::with_dependencies_and_protocol(storage, protocol);

    let wrong = blvm_node::storage::hashing::hash_to_rpc_hex(&[0x11; 32]);
    assert!(
        rpc.load_txout_set(&serde_json::json!([path_str.clone(), wrong]))
            .await
            .is_err()
    );
    let before = rpc.get_txoutset_info().await.unwrap();
    assert_eq!(before["txouts"], 0);

    // Decision: docs/decisions/loadtxoutset-compiled-hash-required.md
    let right = blvm_node::storage::hashing::hash_to_rpc_hex(&snapshot_hash);
    let err = rpc
        .load_txout_set(&serde_json::json!([path_str, right]))
        .await
        .unwrap_err();
    assert!(
        err.to_string()
            .contains("snapshot block hash is not a compiled AssumeUTXO entry"),
        "{err}"
    );
    let info = rpc.get_txoutset_info().await.unwrap();
    assert_eq!(info["txouts"], 0);
}

#[tokio::test]
async fn test_verify_chain_default_params() {
    let (_dir, _storage, rpc) = rpc_with_chain();
    let ok = rpc.verify_chain(None, None).await.unwrap();
    assert!(ok.is_boolean() || ok.get("valid").is_some());
}

#[tokio::test]
async fn test_get_block_header_at_genesis_height() {
    let (_dir, storage, rpc) = rpc_with_chain();
    let genesis_hash = storage
        .blocks()
        .get_hash_by_height(0)
        .unwrap()
        .expect("genesis");
    let hex = blvm_node::storage::hashing::hash_to_rpc_hex(&genesis_hash);
    let header = rpc.get_block_header(&hex, true).await.unwrap();
    assert_eq!(header.get("height").unwrap().as_u64(), Some(0));
}

#[tokio::test]
async fn test_get_block_stats_bip141_weight() {
    let (_dir, storage, rpc) = rpc_with_chain();
    let genesis_hash = storage
        .blocks()
        .get_hash_by_height(0)
        .unwrap()
        .expect("genesis");
    let block = storage
        .blocks()
        .get_block(&genesis_hash)
        .unwrap()
        .expect("genesis block");
    use blvm_protocol::serialization::transaction::serialize_transaction;
    let stripped_size: usize = block
        .transactions
        .iter()
        .map(|tx| serialize_transaction(tx).len())
        .sum::<usize>()
        + 80;

    let stats = rpc.get_block_stats(&serde_json::json!([0])).await.unwrap();
    let block_size = stats.get("total_size").unwrap().as_u64().unwrap();
    let block_weight = stats.get("total_weight").unwrap().as_u64().unwrap();
    assert_eq!(block_size, stripped_size as u64);
    assert_eq!(block_weight, (3 * stripped_size + stripped_size) as u64);
}

#[tokio::test]
async fn test_getblockstats_totalfee_coinbase_minus_subsidy() {
    let (_dir, _storage, rpc) = rpc_with_chain();
    let stats = rpc.get_block_stats(&serde_json::json!([0])).await.unwrap();
    assert_eq!(stats.get("totalfee").unwrap().as_f64(), Some(0.0));
}

#[tokio::test]
async fn test_getchaintxstats_cumulative_txcount() {
    let (_dir, _storage, rpc) = rpc_with_chain();
    let stats = rpc
        .get_chain_tx_stats(&serde_json::json!([5]))
        .await
        .unwrap();
    assert_eq!(stats.get("window_tx_count").unwrap().as_u64(), Some(5));
    assert_eq!(
        stats.get("txcount").unwrap().as_u64(),
        Some(DIFFICULTY_INTERVAL)
    );
}

#[tokio::test]
async fn test_blockchain_state_is_caught_up_when_headers_match_the_tip() {
    let (_dir, storage, rpc) = rpc_with_chain();
    let state = rpc.get_blockchain_state().await.unwrap();
    assert_eq!(state["verificationprogress"].as_f64(), Some(1.0));
    assert_eq!(state["initialblockdownload"].as_bool(), Some(false));
    assert_eq!(
        state["pruned"].as_bool(),
        Some(storage.is_pruning_enabled())
    );
    let info = rpc.get_blockchain_info().await.unwrap();
    assert_eq!(info["initialblockdownload"].as_bool(), Some(false));
    assert_eq!(info["verificationprogress"].as_f64(), Some(1.0));
    assert_eq!(state["mediantime"], info["mediantime"]);
}

#[tokio::test]
async fn test_address_queries_error_when_the_index_is_off() {
    let (_dir, _storage, rpc) = rpc_with_chain();
    let address = "51";
    let balance = rpc.getaddressbalance(&serde_json::json!([address])).await;
    let txids = rpc.getaddresstxids(&serde_json::json!([address])).await;
    let info = rpc.get_address_info(&serde_json::json!([address])).await;
    for result in [balance, txids, info] {
        let err = result.unwrap_err().to_string();
        assert!(err.contains("address index is not enabled"), "{err}");
    }
}

#[tokio::test]
async fn test_verifychain_without_storage_is_an_error() {
    let bare = BlockchainRpc::new();
    assert!(bare.verify_chain(Some(3), Some(288)).await.is_err());
}
