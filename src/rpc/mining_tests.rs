use super::MiningRpc;
use crate::node::mempool::MempoolManager;
use crate::storage::Storage;
use blvm_protocol::opcodes::OP_1;
use blvm_protocol::{OutPoint, Transaction, TransactionInput, TransactionOutput, UTXO, UtxoSet};
use std::sync::Arc;

fn spend(prevout: OutPoint, output_value: i64) -> Transaction {
    Transaction {
        version: 1,
        inputs: vec![TransactionInput {
            prevout,
            script_sig: Vec::new(),
            sequence: blvm_protocol::constants::SEQUENCE_FINAL as u64,
        }]
        .into(),
        outputs: vec![TransactionOutput {
            value: output_value,
            script_pubkey: {
                let mut script = vec![0x00, 0x14];
                script.extend_from_slice(&[0u8; 20]);
                script
            },
        }]
        .into(),
        lock_time: 0,
    }
}

#[test]
fn mining_fee_counts_a_mempool_parent_and_ignores_an_out_of_range_value() {
    let temp = tempfile::TempDir::new().unwrap();
    let storage = Arc::new(Storage::new(temp.path()).unwrap());
    let mempool = Arc::new(MempoolManager::new());

    let funding = OutPoint {
        hash: [1u8; 32],
        index: 0,
    };
    let negative = OutPoint {
        hash: [9u8; 32],
        index: 0,
    };
    let mut utxo_set = UtxoSet::default();
    utxo_set.insert(
        funding,
        Arc::new(UTXO {
            value: 50_000,
            script_pubkey: vec![OP_1].into(),
            height: 0,
            is_coinbase: false,
        }),
    );
    utxo_set.insert(
        negative,
        Arc::new(UTXO {
            value: -1,
            script_pubkey: vec![OP_1].into(),
            height: 0,
            is_coinbase: false,
        }),
    );
    for (outpoint, utxo) in &utxo_set {
        storage.utxos().add_utxo(outpoint, utxo).unwrap();
    }
    mempool.set_utxo_set_arc(Arc::new(tokio::sync::Mutex::new(utxo_set)));

    let parent = spend(funding, 40_000);
    assert!(mempool.add_transaction(parent.clone()).unwrap());
    let child = spend(
        OutPoint {
            hash: blvm_protocol::block::calculate_tx_id(&parent),
            index: 0,
        },
        25_000,
    );

    let mining = MiningRpc::with_dependencies(storage, mempool);
    assert_eq!(mining.calculate_transaction_fee(&child), 15_000);
    assert_eq!(mining.calculate_transaction_fee(&spend(negative, 1_000)), 0);
}

#[test]
fn witness_sigop_cost_is_the_template_sigops() {
    use blvm_protocol::opcodes::OP_CHECKSIG;
    use blvm_protocol::segwit::Witness;

    let temp = tempfile::TempDir::new().unwrap();
    let storage = Arc::new(Storage::new(temp.path()).unwrap());
    let mempool = Arc::new(MempoolManager::new());
    let prevout = OutPoint {
        hash: [4u8; 32],
        index: 0,
    };
    let mut script_pubkey = vec![0x00, 0x20];
    script_pubkey.extend_from_slice(&[0u8; 32]);
    let utxo = UTXO {
        value: 50_000,
        script_pubkey: script_pubkey.into(),
        height: 1,
        is_coinbase: false,
    };
    storage.utxos().add_utxo(&prevout, &utxo).unwrap();
    let tx = spend(prevout, 40_000);
    let witness: Witness = vec![vec![OP_CHECKSIG]];
    let mining = MiningRpc::with_dependencies(storage, mempool);
    assert_eq!(blvm_protocol::sigop::get_legacy_sigop_count(&tx), 0);
    assert_eq!(
        mining.count_sigops(&tx, Some(std::slice::from_ref(&witness))),
        1
    );
}

#[test]
fn mining_fee_does_not_wrap_a_negative_output() {
    let temp = tempfile::TempDir::new().unwrap();
    let storage = Arc::new(Storage::new(temp.path()).unwrap());
    let mempool = Arc::new(MempoolManager::new());

    let funding = OutPoint {
        hash: [1u8; 32],
        index: 0,
    };
    let utxo = UTXO {
        value: 50_000,
        script_pubkey: vec![OP_1].into(),
        height: 0,
        is_coinbase: false,
    };
    storage.utxos().add_utxo(&funding, &utxo).unwrap();
    let mut utxo_set = UtxoSet::default();
    utxo_set.insert(funding, Arc::new(utxo));
    mempool.set_utxo_set_arc(Arc::new(tokio::sync::Mutex::new(utxo_set)));

    let mut wrapped = spend(funding, 1_000);
    wrapped.outputs.push(TransactionOutput {
        value: -1,
        script_pubkey: vec![OP_1],
    });

    let mining = MiningRpc::with_dependencies(storage, mempool);
    assert_eq!(mining.calculate_transaction_fee(&wrapped), 0);
    assert_eq!(
        mining.calculate_transaction_fee(&spend(funding, 40_000)),
        10_000
    );
}

#[tokio::test]
async fn submitblock_without_storage_returns_an_error() {
    let mining = MiningRpc::new();
    assert!(
        mining
            .submit_block(&serde_json::json!(["00"]))
            .await
            .is_err()
    );
}

#[tokio::test]
async fn listfeeestimators_and_a_named_estimator_are_one_call_views() {
    let (_dir, _storage, mempool, mining) = regtest_mining();
    let listed = mining.list_fee_estimators().unwrap();
    let rows = listed.as_array().unwrap();
    assert_eq!(rows[0]["name"], "native");
    assert_eq!(rows[0]["active"], true);

    let verbose = mining
        .estimate_smart_fee(&serde_json::json!([1, "conservative", "none", 1]))
        .await
        .unwrap();
    assert_eq!(verbose["requested_estimator"], "auto");
    assert_eq!(verbose["active_estimator"], "native");
    assert_eq!(verbose["degraded"], false);

    let unknown = mining
        .estimate_smart_fee(&serde_json::json!([1, "conservative", "no-such"]))
        .await
        .unwrap_err();
    assert!(
        unknown.message.contains("registered estimator"),
        "{}",
        unknown.message
    );

    let estimator = mempool.fee_estimator().unwrap();
    let id = "fees_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    estimator.register_estimators(
        id,
        vec![crate::node::fee_estimator::FeeEstimatorSpec {
            name: "blend".to_string(),
            description: "blend".to_string(),
            modes: vec![crate::node::fee_estimator::FeeMode::Conservative],
            default_merge: crate::node::fee_estimator::ExternalMode::Replace,
            auto_priority: None,
        }],
    );
    estimator
        .submit_fee_table(
            id,
            crate::node::fee_estimator::ExternalFeeTable {
                estimator: "blend".to_string(),
                tip_hash: [0u8; 32],
                upstream_height: 0,
                mode: None,
                quotes: vec![(1, 80_000)],
            },
            std::time::Instant::now(),
        )
        .unwrap();
    let named = mining
        .estimate_smart_fee(&serde_json::json!([1, "conservative", "blend", 1]))
        .await
        .unwrap();
    assert_eq!(named["source"], "external");
    assert_eq!(named["active_estimator"], "native");
    assert!((named["feerate"].as_f64().unwrap() - 0.0008).abs() < 1e-12);
    let again = mining.list_fee_estimators().unwrap();
    assert!(
        again
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["name"] == "blend" && row["fresh"] == true && row["active"] == false)
    );
}

fn regtest_mining() -> (
    tempfile::TempDir,
    Arc<Storage>,
    Arc<MempoolManager>,
    MiningRpc,
) {
    regtest_mining_on(|dir| Storage::new(dir).unwrap())
}

fn regtest_mining_on(
    open: impl FnOnce(&std::path::Path) -> Storage,
) -> (
    tempfile::TempDir,
    Arc<Storage>,
    Arc<MempoolManager>,
    MiningRpc,
) {
    use blvm_protocol::{BitcoinProtocolEngine, ProtocolVersion};
    let protocol = Arc::new(BitcoinProtocolEngine::new(ProtocolVersion::Regtest).unwrap());
    let genesis = protocol.get_network_params().genesis_block.header.clone();
    let dir = tempfile::TempDir::new().unwrap();
    let storage = Arc::new(open(dir.path()));
    storage.chain().initialize(&genesis).unwrap();
    let mempool = Arc::new(MempoolManager::new());
    let mut fees = crate::config::FeeEstimatorConfig::default();
    fees.health_required = Some(false);
    fees.projection_full_threshold = 0.0;
    let estimator = Arc::new(crate::node::fee_estimator::FeeEstimator::new(fees, true));
    estimator.mark_table_stale_for_test();
    mempool.set_fee_estimator(Some(estimator));
    let mining = MiningRpc::with_dependencies(Arc::clone(&storage), Arc::clone(&mempool))
        .with_protocol_engine(protocol);
    (dir, storage, mempool, mining)
}

fn one_block_params() -> serde_json::Value {
    serde_json::json!([
        1u64,
        "bcrt1qw508d6qejxtdg4y5r3zarvary0c5xw7kygt080",
        2_000_000u64
    ])
}

#[tokio::test]
async fn empty_pool_is_coinbase_only_and_the_hash_matches_get_block() {
    use crate::rpc::blockchain::BlockchainRpc;
    use crate::storage::hashing::hash_to_rpc_hex;
    use blvm_protocol::block::calculate_tx_id;

    let (_dir, storage, _mempool, mining) = regtest_mining();
    let mined = mining
        .generate_to_address(&one_block_params())
        .await
        .unwrap();
    let block_hash = mined[0].as_str().unwrap().to_string();
    let tip = storage.chain().get_tip_hash().unwrap().unwrap();
    let block = storage.blocks().get_block(&tip).unwrap().unwrap();
    assert_eq!(block.transactions.len(), 1);
    assert_eq!(block_hash, hash_to_rpc_hex(&tip));

    let chain = BlockchainRpc::with_dependencies(Arc::clone(&storage));
    let best = chain.get_best_block_hash().await.unwrap();
    assert_eq!(best.as_str(), Some(block_hash.as_str()));
    let shown = chain.get_block(&block_hash).await.unwrap();
    assert_eq!(
        shown["merkleroot"].as_str(),
        Some(hash_to_rpc_hex(&block.header.merkle_root).as_str())
    );
    assert_eq!(
        shown["tx"][0].as_str(),
        Some(hash_to_rpc_hex(&calculate_tx_id(&block.transactions[0])).as_str())
    );
}

#[tokio::test]
async fn fee_paying_pool_transaction_is_mined() {
    let (_dir, storage, mempool, mining) = regtest_mining();
    let funding = OutPoint {
        hash: [3u8; 32],
        index: 0,
    };
    let utxo = UTXO {
        value: 50_000,
        script_pubkey: vec![OP_1].into(),
        height: 0,
        is_coinbase: false,
    };
    storage.utxos().add_utxo(&funding, &utxo).unwrap();
    let mut set = UtxoSet::default();
    set.insert(funding, Arc::new(utxo));
    mempool.set_utxo_set_arc(Arc::new(tokio::sync::Mutex::new(set)));
    let tx = spend(funding, 40_000);
    assert!(mempool.add_transaction(tx.clone()).unwrap());

    mining
        .generate_to_address(&one_block_params())
        .await
        .unwrap();
    let tip = storage.chain().get_tip_hash().unwrap().unwrap();
    let block = storage.blocks().get_block(&tip).unwrap().unwrap();
    assert!(
        block.transactions.len() > 1,
        "pool transaction must follow the coinbase"
    );
    assert_eq!(block.transactions[1].outputs[0].value, 40_000);
}

#[tokio::test]
async fn pruned_body_keeps_the_template_at_the_next_height() {
    let (_dir, storage, _mempool, mining) = regtest_mining();
    mining
        .generate_to_address(&one_block_params())
        .await
        .unwrap();
    let tip = storage.chain().get_tip_hash().unwrap().unwrap();
    let height = storage.chain().get_height().unwrap().unwrap();
    storage.blocks().remove_block_body(&tip).unwrap();
    let template = mining
        .get_block_template(&serde_json::json!([]))
        .await
        .unwrap();
    assert_eq!(template["height"].as_u64(), Some(height + 1));
}

#[tokio::test]
async fn submitblock_returns_null_only_after_the_block_connects() {
    use crate::module::api::events::EventManager;
    use crate::module::traits::EventType;
    use crate::node::event_publisher::EventPublisher;
    use blvm_protocol::serialization::serialize_block_with_witnesses;
    use blvm_protocol::{BitcoinProtocolEngine, ProtocolVersion};

    let (_dir, storage, _mempool, mining) = regtest_mining();
    mining
        .generate_to_address(&one_block_params())
        .await
        .unwrap();
    let tip = storage.chain().get_tip_hash().unwrap().unwrap();
    let block = storage.blocks().get_block(&tip).unwrap().unwrap();
    let witnesses = storage
        .blocks()
        .get_witness(&tip)
        .unwrap()
        .unwrap_or_else(|| vec![vec![]; block.transactions.len()]);
    let bytes = serialize_block_with_witnesses(&block, &witnesses, true);

    let protocol = Arc::new(BitcoinProtocolEngine::new(ProtocolVersion::Regtest).unwrap());
    let genesis = protocol.get_network_params().genesis_block.header.clone();
    let dir = tempfile::TempDir::new().unwrap();
    let fresh = Arc::new(Storage::new(dir.path()).unwrap());
    fresh.chain().initialize(&genesis).unwrap();
    let genesis_hash = fresh.chain().get_tip_hash().unwrap().unwrap();
    fresh
        .blocks()
        .store_header(&genesis_hash, &genesis)
        .unwrap();
    fresh.blocks().store_height(0, &genesis_hash).unwrap();
    fresh.blocks().store_recent_header(0, &genesis).unwrap();
    let events = Arc::new(EventManager::new());
    let (tx, mut rx) = tokio::sync::mpsc::channel(4);
    events
        .subscribe_module("lock".into(), vec![EventType::BlockMined], tx)
        .await
        .unwrap();
    let publisher = Arc::new(EventPublisher::new(Arc::clone(&events)));
    let submit = MiningRpc::with_dependencies(Arc::clone(&fresh), Arc::new(MempoolManager::new()))
        .with_protocol_engine(protocol)
        .with_event_publisher(Some(publisher));
    let result = submit
        .submit_block(&serde_json::json!([hex::encode(&bytes)]))
        .await
        .unwrap();
    assert!(result.is_null());
    assert_eq!(fresh.chain().get_height().unwrap().unwrap(), 1);
    assert!(rx.try_recv().is_ok());

    let rejected = submit
        .submit_block(&serde_json::json!([hex::encode(&bytes)]))
        .await;
    assert!(rejected.is_err());
    assert!(rx.try_recv().is_err());
}

#[tokio::test]
async fn stored_parent_is_handed_to_connect_when_it_is_not_the_tip() {
    use blvm_protocol::serialization::serialize_block_with_witnesses;
    use blvm_protocol::{BitcoinProtocolEngine, ProtocolVersion};

    let (_dir, storage, _mempool, mining) = regtest_mining();
    mining
        .generate_to_address(&one_block_params())
        .await
        .unwrap();
    let tip = storage.chain().get_tip_hash().unwrap().unwrap();
    let block = storage.blocks().get_block(&tip).unwrap().unwrap();
    let parent = block.header.prev_block_hash;
    let genesis = BitcoinProtocolEngine::new(ProtocolVersion::Regtest)
        .unwrap()
        .get_network_params()
        .genesis_block
        .header
        .clone();
    storage.blocks().store_header(&parent, &genesis).unwrap();
    let mut sibling = block;
    // Regtest's easiest target still rejects about half of the nonces.
    // One past the mined nonce is not a header this node can store.
    let mut met_target = false;
    for _ in 0..200_000 {
        sibling.header.nonce = sibling.header.nonce.wrapping_add(1);
        if blvm_protocol::pow::check_proof_of_work(&sibling.header).unwrap_or(false) {
            met_target = true;
            break;
        }
    }
    assert!(met_target, "sibling did not meet the regtest target");
    let bytes =
        serialize_block_with_witnesses(&sibling, &vec![vec![]; sibling.transactions.len()], true);
    let result = mining
        .submit_block(&serde_json::json!([hex::encode(&bytes)]))
        .await;
    match &result {
        Ok(value) => assert!(value.is_null()),
        Err(err) => assert!(!err.to_string().contains("current chain tip"), "{err}"),
    }
    assert!(result.is_ok());
}

#[tokio::test]
async fn one_sat_per_virtual_byte_quotes_before_the_mode_multiplier() {
    use blvm_protocol::segwit::transaction_weight_from_stacks;

    let (_dir, storage, mempool, mining) = regtest_mining();
    let mut policy = crate::config::mempool::MempoolPolicyConfig::default();
    policy.require_standard = false;
    policy.min_tx_fee = 0;
    policy.min_relay_fee_rate = 0;
    let funding = OutPoint {
        hash: [4u8; 32],
        index: 0,
    };
    let mut tx = spend(funding, 50_000);
    tx.inputs[0].script_sig = vec![OP_1];
    let vsize = transaction_weight_from_stacks(&tx, None)
        .unwrap()
        .div_ceil(4)
        .max(1) as i64;
    tx.outputs[0].value = 50_000;
    let utxo = UTXO {
        value: 50_000 + vsize,
        script_pubkey: vec![OP_1].into(),
        height: 0,
        is_coinbase: false,
    };
    storage.utxos().add_utxo(&funding, &utxo).unwrap();
    let mut set = UtxoSet::default();
    set.insert(funding, Arc::new(utxo));
    mempool.set_utxo_set_arc(Arc::new(tokio::sync::Mutex::new(set)));
    mempool.set_policy_config(Some(policy));
    assert!(mempool.add_transaction(tx).unwrap());

    let quote = mining
        .estimate_smart_fee(&serde_json::json!([1u64, "unset"]))
        .await
        .unwrap();
    assert!((quote["feerate"].as_f64().unwrap() - 0.00001).abs() < 1e-12);
    assert_eq!(quote["blocks"].as_u64(), Some(1));
    let conservative = mining
        .estimate_smart_fee(&serde_json::json!([1u64, "CONSERVATIVE"]))
        .await
        .unwrap();
    assert!((conservative["feerate"].as_f64().unwrap() - 0.00001).abs() < 1e-12);
}

#[tokio::test]
async fn estimate_smart_fee_prices_a_snapshot_coin_the_table_does_not_hold() {
    use blvm_protocol::segwit::transaction_weight_from_stacks;

    let (_dir, storage, mempool, mining) = regtest_mining();
    let mut policy = crate::config::mempool::MempoolPolicyConfig::default();
    policy.require_standard = false;
    policy.min_tx_fee = 0;
    policy.min_relay_fee_rate = 0;
    let funding = OutPoint {
        hash: [5u8; 32],
        index: 0,
    };
    let mut tx = spend(funding, 50_000);
    tx.inputs[0].script_sig = vec![OP_1];
    let vsize = transaction_weight_from_stacks(&tx, None)
        .unwrap()
        .div_ceil(4)
        .max(1) as i64;
    tx.outputs[0].value = 50_000;
    let utxo = UTXO {
        value: 50_000 + vsize,
        script_pubkey: vec![OP_1].into(),
        height: 0,
        is_coinbase: false,
    };
    let tree = storage.open_tree("ibd_utxos_ckpt_a").unwrap();
    let key = crate::storage::disk_utxo::outpoint_to_key(&funding);
    let bytes =
        crate::storage::utxo_value_codec::encode_utxo_with_codec(storage.utxo_value_codec(), &utxo)
            .unwrap();
    tree.insert(&key, &bytes).unwrap();
    mempool.set_storage(Arc::clone(&storage));
    mempool.set_utxo_set_arc(Arc::new(tokio::sync::Mutex::new(UtxoSet::default())));
    mempool.set_policy_config(Some(policy));
    assert!(mempool.add_transaction(tx).unwrap());

    let quote = mining
        .estimate_smart_fee(&serde_json::json!([1u64, "Unset"]))
        .await
        .unwrap();
    assert!(
        (quote["feerate"].as_f64().unwrap() - 0.00001).abs() < 1e-12,
        "{quote}"
    );
}

#[tokio::test]
async fn economical_estimate_stays_at_the_relay_floor() {
    use blvm_protocol::segwit::transaction_weight_from_stacks;

    let (_dir, storage, mempool, mining) = regtest_mining();
    let mut policy = crate::config::mempool::MempoolPolicyConfig::default();
    policy.require_standard = false;
    policy.min_tx_fee = 0;
    // The transaction pays 1 sat/vB, which is this relay floor.
    policy.min_relay_fee_rate = 1_000;
    let funding = OutPoint {
        hash: [4u8; 32],
        index: 0,
    };
    let mut tx = spend(funding, 50_000);
    tx.inputs[0].script_sig = vec![OP_1];
    let vsize = transaction_weight_from_stacks(&tx, None)
        .unwrap()
        .div_ceil(4)
        .max(1) as i64;
    tx.outputs[0].value = 50_000;
    let utxo = UTXO {
        value: 50_000 + vsize,
        script_pubkey: vec![OP_1].into(),
        height: 0,
        is_coinbase: false,
    };
    storage.utxos().add_utxo(&funding, &utxo).unwrap();
    let mut set = UtxoSet::default();
    set.insert(funding, Arc::new(utxo));
    mempool.set_utxo_set_arc(Arc::new(tokio::sync::Mutex::new(set)));
    mempool.set_policy_config(Some(policy));
    assert!(mempool.add_transaction(tx).unwrap());

    let quote = mining
        .estimate_smart_fee(&serde_json::json!([1u64, "economical"]))
        .await
        .unwrap();
    assert!((quote["feerate"].as_f64().unwrap() - 0.00001).abs() < 1e-12);
}

#[tokio::test]
async fn estimate_uses_the_spent_prevout_when_another_row_is_bad() {
    let (_dir, storage, mempool, mining) = regtest_mining();
    let mut policy = crate::config::mempool::MempoolPolicyConfig::default();
    policy.require_standard = false;
    policy.min_tx_fee = 0;
    policy.min_relay_fee_rate = 0;
    mempool.set_policy_config(Some(policy));
    let funding = OutPoint {
        hash: [8u8; 32],
        index: 0,
    };
    let utxo = UTXO {
        value: 50_000,
        script_pubkey: vec![OP_1].into(),
        height: 1,
        is_coinbase: false,
    };
    storage.utxos().add_utxo(&funding, &utxo).unwrap();
    storage
        .utxos()
        .insert_undecodable_utxo(&OutPoint {
            hash: [9u8; 32],
            index: 1,
        })
        .unwrap();
    let mut set = UtxoSet::default();
    set.insert(funding, Arc::new(utxo));
    mempool.set_utxo_set_arc(Arc::new(tokio::sync::Mutex::new(set)));
    let tx = spend(funding, 40_000);
    assert!(mempool.add_transaction(tx).unwrap());
    let quote = mining
        .estimate_smart_fee(&serde_json::json!([1u64, "unset"]))
        .await
        .unwrap();
    assert!(quote["feerate"].as_f64().unwrap() > 0.0, "{quote}");
}

#[tokio::test]
async fn getblocktemplate_reads_the_utxo_set_once() {
    let (_dir, _storage, _mempool, mining) = regtest_mining();
    crate::storage::utxostore::reset_get_all_utxos_calls();
    mining
        .get_block_template(&serde_json::json!([]))
        .await
        .unwrap();
    assert_eq!(crate::storage::utxostore::get_all_utxos_calls(), 0);
}

#[tokio::test]
async fn getblocktemplate_coinbase_value_is_subsidy_plus_fees() {
    let (_dir, storage, mempool, mining) = regtest_mining();
    let empty = mining
        .get_block_template(&serde_json::json!([]))
        .await
        .unwrap();
    let subsidy = blvm_protocol::ConsensusProof::new()
        .get_block_subsidy_for_network(1, blvm_protocol::types::Network::Regtest)
        as u64;
    assert_eq!(
        empty["coinbasevalue"],
        serde_json::json!(subsidy),
        "{empty}"
    );

    let funding = OutPoint {
        hash: [3u8; 32],
        index: 0,
    };
    let utxo = UTXO {
        value: 50_000,
        script_pubkey: vec![OP_1].into(),
        height: 1,
        is_coinbase: false,
    };
    storage.utxos().add_utxo(&funding, &utxo).unwrap();
    let mut set = UtxoSet::default();
    set.insert(funding, Arc::new(utxo));
    mempool.set_utxo_set_arc(Arc::new(tokio::sync::Mutex::new(set)));
    let tx = spend(funding, 40_000);
    assert!(mempool.add_transaction(tx).unwrap());

    let priced = mining
        .get_block_template(&serde_json::json!([]))
        .await
        .unwrap();
    assert_eq!(
        priced["coinbasevalue"],
        serde_json::json!(subsidy + 10_000),
        "{priced}"
    );
}

#[tokio::test]
async fn generatetoaddress_loads_the_utxo_table_once() {
    let (_dir, _storage, _mempool, mining) = regtest_mining();
    crate::storage::utxostore::reset_get_all_utxos_calls();
    mining
        .generate_to_address(&serde_json::json!([
            2u64,
            "bcrt1qw508d6qejxtdg4y5r3zarvary0c5xw7kygt080",
            2_000_000u64
        ]))
        .await
        .unwrap();
    assert_eq!(crate::storage::utxostore::get_all_utxos_calls(), 1);
}

#[tokio::test]
async fn empty_pool_is_not_a_fee_estimate_or_a_mined_block() {
    let (_dir, _storage, _mempool, mining) = regtest_mining();
    let quote = mining
        .estimate_smart_fee(&serde_json::json!([6u64, "conservative"]))
        .await
        .unwrap();
    assert!(quote.get("feerate").is_none());
    assert!(!quote["errors"].as_array().unwrap().is_empty());
    assert_eq!(quote["blocks"].as_u64(), Some(6));
    assert!(
        mining
            .estimate_smart_fee(&serde_json::json!([0u64]))
            .await
            .is_err()
    );

    let info = mining.get_mining_info().await.unwrap();
    assert_eq!(info["pooledtx"].as_u64(), Some(0));
    assert_eq!(info["currentblocktx"].as_u64(), Some(0));
    assert_eq!(info["currentblocksize"].as_u64(), Some(0));
    assert_eq!(info["currentblockweight"].as_u64(), Some(0));
}

#[tokio::test]
async fn the_next_block_quotes_the_higher_rate_and_a_longer_target_keeps_it() {
    use blvm_protocol::segwit::transaction_weight_from_stacks;

    let (_dir, storage, mempool, mining) = regtest_mining();
    let mut policy = crate::config::mempool::MempoolPolicyConfig::default();
    policy.require_standard = false;
    policy.min_tx_fee = 0;
    policy.min_relay_fee_rate = 0;
    mempool.set_policy_config(Some(policy));
    let coins = Arc::new(tokio::sync::Mutex::new(UtxoSet::default()));
    mempool.set_utxo_set_arc(Arc::clone(&coins));

    for (byte, sats_per_vb) in [([5u8; 32], 1i64), ([6u8; 32], 10)] {
        let funding = OutPoint {
            hash: byte,
            index: 0,
        };
        let mut tx = spend(funding, 50_000);
        tx.inputs[0].script_sig = vec![OP_1];
        let vsize = transaction_weight_from_stacks(&tx, None)
            .unwrap()
            .div_ceil(4)
            .max(1) as i64;
        tx.outputs[0].value = 50_000;
        let utxo = UTXO {
            value: 50_000 + vsize * sats_per_vb,
            script_pubkey: vec![OP_1].into(),
            height: 0,
            is_coinbase: false,
        };
        storage.utxos().add_utxo(&funding, &utxo).unwrap();
        coins.lock().await.insert(funding, Arc::new(utxo));
        assert!(mempool.add_transaction(tx).unwrap());
    }

    let soon = mining
        .estimate_smart_fee(&serde_json::json!([1u64, "unset"]))
        .await
        .unwrap();
    let later = mining
        .estimate_smart_fee(&serde_json::json!([1008u64, "unset"]))
        .await
        .unwrap();
    assert!(
        (soon["feerate"].as_f64().unwrap() - 0.00010).abs() < 1e-12,
        "{soon}"
    );
    assert!(
        (later["feerate"].as_f64().unwrap() - soon["feerate"].as_f64().unwrap()).abs() < 1e-12,
        "{later}"
    );
    assert_eq!(later["blocks"].as_u64(), Some(1008));
}

#[tokio::test]
async fn estimator_and_verbosity_select_the_column_and_the_diagnostics() {
    use crate::node::fee_estimator::{BlockObservation, TxAdmission};
    use blvm_protocol::segwit::transaction_weight_from_stacks;

    let (_dir, storage, mempool, mining) = regtest_mining();
    let estimator = mempool.fee_estimator().unwrap();
    let mut tx_weights = Vec::new();
    for index in 0..20u8 {
        let mut txid = [8u8; 32];
        txid[0] = index;
        estimator.on_tx_admitted(TxAdmission {
            txid,
            fee_sats: 500,
            vsize: 100,
            admit_height: 0,
            parents: Vec::new(),
            from_reload: false,
            from_package: false,
        });
        tx_weights.push((txid, 400));
    }
    estimator.on_block_connected(&BlockObservation {
        height: 1,
        hash: [1u8; 32],
        weight: 8_000,
        tx_weights,
    });
    for height in 2..=5 {
        estimator.on_block_connected(&BlockObservation {
            height,
            hash: [height as u8; 32],
            weight: 8_000,
            tx_weights: Vec::new(),
        });
    }

    let mut policy = crate::config::mempool::MempoolPolicyConfig::default();
    policy.require_standard = false;
    policy.min_tx_fee = 0;
    policy.min_relay_fee_rate = 0;
    mempool.set_policy_config(Some(policy));
    let funding = OutPoint {
        hash: [6u8; 32],
        index: 0,
    };
    let mut tx = spend(funding, 50_000);
    tx.inputs[0].script_sig = vec![OP_1];
    let vsize = transaction_weight_from_stacks(&tx, None)
        .unwrap()
        .div_ceil(4)
        .max(1) as i64;
    tx.outputs[0].value = 50_000 - 10 * vsize;
    let utxo = UTXO {
        value: 50_000,
        script_pubkey: vec![OP_1].into(),
        height: 0,
        is_coinbase: false,
    };
    storage.utxos().add_utxo(&funding, &utxo).unwrap();
    let mut set = UtxoSet::default();
    set.insert(funding, Arc::new(utxo));
    mempool.set_utxo_set_arc(Arc::new(tokio::sync::Mutex::new(set)));
    assert!(mempool.add_transaction(tx).unwrap());

    let plain = mining
        .estimate_smart_fee(&serde_json::json!([1u64, "unset"]))
        .await
        .unwrap();
    assert!(plain.get("source").is_none());
    assert!((plain["feerate"].as_f64().unwrap() - 0.00005).abs() < 1e-12);

    let combined = mining
        .estimate_smart_fee(&serde_json::json!([1u64, "unset", "none", 1]))
        .await
        .unwrap();
    assert_eq!(combined["source"].as_str(), Some("min"));
    assert_eq!(combined["mempool_healthy"].as_bool(), Some(true));
    assert_eq!(combined["blocks"].as_u64(), Some(1));
    assert!(combined.get("tip_height").is_none());

    let history = mining
        .estimate_smart_fee(&serde_json::json!([1u64, "CONSERVATIVE", "History", 1]))
        .await
        .unwrap();
    assert_eq!(history["source"].as_str(), Some("history"));
    assert!((history["feerate"].as_f64().unwrap() - 0.00005).abs() < 1e-12);
    assert_eq!(history["blocks"].as_u64(), Some(2));

    let mempool_view = mining
        .estimate_smart_fee(&serde_json::json!([1u64, "economical", "MEMPOOL", 2]))
        .await
        .unwrap();
    assert_eq!(mempool_view["source"].as_str(), Some("mempool"));
    assert!((mempool_view["feerate"].as_f64().unwrap() - 0.00010).abs() < 1e-12);
    assert_eq!(mempool_view["tip_height"].as_u64(), Some(5));
    assert_eq!(
        mempool_view["tip_hash"].as_str(),
        Some("0505050505050505050505050505050505050505050505050505050505050505")
    );
    assert!(mempool_view["table_age_secs"].as_f64().unwrap() < 30.0);
    assert_eq!(mempool_view["health"]["window"].as_u64(), Some(6));
    assert!((mempool_view["health"]["ratio"].as_f64().unwrap() - 0.2).abs() < 1e-9);
    assert!((mempool_view["health"]["required_ratio"].as_f64().unwrap() - 0.75).abs() < 1e-12);
}

#[tokio::test]
async fn a_missing_quote_names_the_reason_and_a_bad_parameter_is_rejected() {
    let (_dir, _storage, mempool, mining) = regtest_mining();
    let empty = mining
        .estimate_smart_fee(&serde_json::json!([6u64, "conservative", "none", 1]))
        .await
        .unwrap();
    assert!(empty.get("feerate").is_none());
    assert_eq!(empty["blocks"].as_u64(), Some(6));
    assert_eq!(empty["reason"].as_str(), Some("empty_mempool"));
    assert_eq!(
        empty["errors"][0].as_str(),
        Some("Insufficient data or no feerate found")
    );

    let mut fees = crate::config::FeeEstimatorConfig::default();
    fees.enabled = false;
    fees.health_required = Some(false);
    mempool
        .fee_estimator()
        .unwrap()
        .configure(fees, true)
        .unwrap();
    let disabled = mining
        .estimate_smart_fee(&serde_json::json!([6u64, "conservative", "none", 2]))
        .await
        .unwrap();
    assert_eq!(disabled["reason"].as_str(), Some("disabled"));
    assert!(disabled.get("health").is_none());

    let bare = MiningRpc::new();
    let missing = bare
        .estimate_smart_fee(&serde_json::json!([4u64]))
        .await
        .unwrap();
    assert!(missing.get("reason").is_none());
    assert_eq!(missing["blocks"].as_u64(), Some(4));
    let named = bare
        .estimate_smart_fee(&serde_json::json!([4u64, "unset", "none", 1]))
        .await
        .unwrap();
    assert_eq!(named["reason"].as_str(), Some("disabled"));

    assert!(
        mining
            .estimate_smart_fee(&serde_json::json!([1u64, "unset", "median"]))
            .await
            .is_err()
    );
    assert!(
        mining
            .estimate_smart_fee(&serde_json::json!([1u64, "unset", "none", 3]))
            .await
            .is_err()
    );
    assert!(
        mining
            .estimate_smart_fee(&serde_json::json!([1u64, "unset", "none", "loud"]))
            .await
            .is_err()
    );
}

#[tokio::test]
async fn one_pool_transaction_sets_the_template_size() {
    let (_dir, _storage, mempool, mining) = regtest_mining();
    let funding = OutPoint {
        hash: [7u8; 32],
        index: 0,
    };
    let mut tx = spend(funding, 40_000);
    tx.inputs[0].script_sig = vec![OP_1];
    assert!(mempool.add_transaction(tx.clone()).unwrap());

    let info = mining.get_mining_info().await.unwrap();
    let coinbase = MiningRpc::template_coinbase(1);
    let expected = blvm_protocol::serialization::serialize_transaction(&tx).len()
        + blvm_protocol::serialization::serialize_transaction(&coinbase).len();
    assert_eq!(info["pooledtx"].as_u64(), Some(1));
    assert_eq!(info["currentblocktx"].as_u64(), Some(2));
    assert_eq!(info["currentblocksize"].as_u64(), Some(expected as u64));
    assert_eq!(
        info["currentblockweight"].as_u64(),
        Some((expected as u64).saturating_mul(4))
    );
}

#[test]
fn a_template_sigop_count_sees_a_mempool_parent() {
    use blvm_protocol::block::calculate_tx_id;
    use blvm_protocol::opcodes::{OP_0, PUSH_32_BYTES};
    use sha2::{Digest, Sha256};

    let spend = vec![
        0xa9, 0x14, 0xda, 0x17, 0x45, 0xe9, 0xb5, 0x49, 0xbd, 0x0b, 0xfa, 0x1a, 0x56, 0x99, 0x71,
        0xc7, 0x7e, 0xba, 0x30, 0xcd, 0x5a, 0x4b, 0x87,
    ];
    let mut script = vec![0x00, 0x63];
    for _ in 0..199 {
        script.push(0x60);
        script.push(0xae);
    }
    script.push(0x68);
    script.push(0x51);
    let mut output_script = vec![OP_0, PUSH_32_BYTES];
    output_script.extend_from_slice(&Sha256::digest(&script));
    let witness: blvm_protocol::segwit::Witness = vec![script];

    let child_of = |prevout: OutPoint| Transaction {
        version: 1,
        inputs: vec![TransactionInput {
            prevout,
            script_sig: Vec::new(),
            sequence: 0xffffffff,
        }]
        .into(),
        outputs: vec![TransactionOutput {
            value: 50_000,
            script_pubkey: vec![0x6a, 0x03, 0x00, 0x00, 0x00],
        }]
        .into(),
        lock_time: 0,
    };

    let temp = tempfile::TempDir::new().unwrap();
    let storage = Arc::new(Storage::new(temp.path()).unwrap());
    let confirmed_out = OutPoint {
        hash: [3u8; 32],
        index: 0,
    };
    storage
        .utxos()
        .add_utxo(
            &confirmed_out,
            &UTXO {
                value: 100_000,
                script_pubkey: output_script.clone().into(),
                height: 1,
                is_coinbase: false,
            },
        )
        .unwrap();
    let confirmed_mining =
        MiningRpc::with_dependencies(Arc::clone(&storage), Arc::new(MempoolManager::new()));
    let confirmed = confirmed_mining.count_sigops(
        &child_of(confirmed_out),
        Some(std::slice::from_ref(&witness)),
    );

    let funding = OutPoint {
        hash: [4u8; 32],
        index: 0,
    };
    let mempool = Arc::new(MempoolManager::new());
    let mut utxo_set = UtxoSet::default();
    utxo_set.insert(
        funding,
        Arc::new(UTXO {
            value: 200_000,
            script_pubkey: spend.into(),
            height: 1,
            is_coinbase: false,
        }),
    );
    mempool.set_utxo_set_arc(Arc::new(tokio::sync::Mutex::new(utxo_set)));
    let parent = Transaction {
        version: 1,
        inputs: vec![TransactionInput {
            prevout: funding,
            script_sig: vec![0x01, 0x51],
            sequence: 0xffffffff,
        }]
        .into(),
        outputs: vec![TransactionOutput {
            value: 100_000,
            script_pubkey: output_script,
        }]
        .into(),
        lock_time: 0,
    };
    let parent_id = calculate_tx_id(&parent);
    assert!(mempool.add_transaction(parent).unwrap());
    let child = child_of(OutPoint {
        hash: parent_id,
        index: 0,
    });
    let mining = MiningRpc::with_dependencies(storage, mempool);
    let reported = mining.count_sigops(&child, Some(std::slice::from_ref(&witness)));
    eprintln!("confirmed reported={confirmed}; mempool parent reported={reported}");
    assert_eq!(confirmed, 3184);
    assert_eq!(reported, 3184);
}

#[tokio::test]
async fn a_mining_info_weight_counts_the_witness() {
    use blvm_protocol::segwit::transaction_weight_from_stacks;

    let tx_of = || {
        let funding = OutPoint {
            hash: [7u8; 32],
            index: 0,
        };
        let mut tx = spend(funding, 40_000);
        tx.inputs[0].script_sig = vec![OP_1];
        tx.outputs[0].script_pubkey = vec![0x6a, 0x03, 0x00, 0x00, 0x00];
        tx
    };
    let coinbase = MiningRpc::template_coinbase(1);
    let coinbase_weight = transaction_weight_from_stacks(&coinbase, None).unwrap();

    let (_plain_dir, _plain_storage, plain_pool, plain_mining) = regtest_mining();
    let plain_tx = tx_of();
    assert!(plain_pool.add_transaction(plain_tx.clone()).unwrap());
    let plain_info = plain_mining.get_mining_info().await.unwrap();
    let plain_reported = plain_info["currentblockweight"].as_u64().unwrap();
    let plain_real = coinbase_weight + transaction_weight_from_stacks(&plain_tx, None).unwrap();

    let (_wit_dir, _wit_storage, wit_pool, wit_mining) = regtest_mining();
    let wit_tx = tx_of();
    let witnesses = vec![vec![vec![0u8; 400]]];
    assert!(
        wit_pool
            .add_transaction_with_witness(wit_tx.clone(), Some(witnesses.clone()))
            .unwrap()
    );
    let wit_info = wit_mining.get_mining_info().await.unwrap();
    let wit_reported = wit_info["currentblockweight"].as_u64().unwrap();
    let wit_real = coinbase_weight
        + transaction_weight_from_stacks(&wit_tx, Some(witnesses.as_slice())).unwrap();
    eprintln!(
        "plain reported={plain_reported} real={plain_real}; witness reported={wit_reported} real={wit_real}"
    );
    assert_eq!(plain_reported, plain_real);
    assert_eq!(wit_reported, wit_real);
}

#[tokio::test]
async fn a_gbt_coinbase_carries_the_reserved_witness() {
    use blvm_protocol::segwit::validate_witness_commitment;
    use blvm_protocol::serialization::transaction::deserialize_transaction_with_witness;

    let (_dir, _storage, _mempool, mining) = regtest_mining();
    let template = mining
        .get_block_template(&serde_json::json!([{
            "capabilities": ["coinbasetxn"]
        }]))
        .await
        .unwrap();
    let hex_data = template["coinbasetxn"]["data"].as_str().unwrap();
    let bytes = hex::decode(hex_data).unwrap();
    let (tx, witnesses, _) = deserialize_transaction_with_witness(&bytes).unwrap();
    let root = [0u8; 32];
    let published_ok = validate_witness_commitment(&tx, &root, &witnesses).unwrap();
    let empty_ok = validate_witness_commitment(&tx, &root, &[]).unwrap();
    eprintln!("published_ok={published_ok}; empty_ok={empty_ok}");
    assert!(published_ok);
    assert!(!empty_ok);
}

#[tokio::test]
async fn a_gbt_coinbase_script_starts_with_the_height() {
    use blvm_protocol::ValidationResult;
    use blvm_protocol::bip_validation::encode_bip34_coinbase_script;
    use blvm_protocol::serialization::transaction::deserialize_transaction_with_witness;
    use blvm_protocol::transaction::check_transaction;

    let (_dir, _storage, _mempool, mining) = regtest_mining();
    let template = mining
        .get_block_template(&serde_json::json!([{
            "capabilities": ["coinbasetxn"]
        }]))
        .await
        .unwrap();
    let height = template["height"].as_u64().unwrap();
    let bytes = hex::decode(template["coinbasetxn"]["data"].as_str().unwrap()).unwrap();
    let (mut tx, _, _) = deserialize_transaction_with_witness(&bytes).unwrap();
    assert_eq!(
        tx.inputs[0].script_sig,
        encode_bip34_coinbase_script(height)
    );
    let published_ok = matches!(check_transaction(&tx).unwrap(), ValidationResult::Valid);
    tx.inputs[0].script_sig.clear();
    let cleared_ok = matches!(check_transaction(&tx).unwrap(), ValidationResult::Valid);
    eprintln!("published_ok={published_ok}; cleared_ok={cleared_ok}");
    assert!(published_ok);
    assert!(!cleared_ok);
}

#[tokio::test]
async fn a_child_sorted_ahead_of_its_parent_is_still_in_the_template() {
    use crate::storage::hashing::hash_to_rpc_hex;
    use blvm_protocol::block::calculate_tx_id;

    let redeem = vec![0x51u8];
    let hash = crate::storage::hashing::hash160(&redeem);
    let mut spend_script = vec![0xa9, 0x14];
    spend_script.extend(hash);
    spend_script.push(0x87);
    let origin = OutPoint {
        hash: [4u8; 32],
        index: 0,
    };
    let run = |child_value: i64| {
        let spend_script = spend_script.clone();
        async move {
            let (_dir, storage, mempool, mining) = regtest_mining();
            storage
                .utxos()
                .add_utxo(
                    &origin,
                    &UTXO {
                        value: 200_000,
                        script_pubkey: spend_script.clone().into(),
                        height: 0,
                        is_coinbase: false,
                    },
                )
                .unwrap();
            mempool.set_policy_config(Some(crate::config::MempoolPolicyConfig::default()));
            mempool.set_utxo_set_arc(Arc::new(tokio::sync::Mutex::new({
                let mut set = UtxoSet::default();
                set.insert(
                    origin,
                    Arc::new(UTXO {
                        value: 200_000,
                        script_pubkey: spend_script.clone().into(),
                        height: 0,
                        is_coinbase: false,
                    }),
                );
                set
            })));
            let parent = Transaction {
                version: 1,
                inputs: vec![TransactionInput {
                    prevout: origin,
                    script_sig: vec![0x01, 0x51],
                    sequence: 0xffffffff,
                }]
                .into(),
                outputs: vec![TransactionOutput {
                    value: 190_000,
                    script_pubkey: spend_script.clone(),
                }]
                .into(),
                lock_time: 0,
            };
            let parent_id = calculate_tx_id(&parent);
            let child = Transaction {
                version: 1,
                inputs: vec![TransactionInput {
                    prevout: OutPoint {
                        hash: parent_id,
                        index: 0,
                    },
                    script_sig: vec![0x01, 0x51],
                    sequence: 0xffffffff,
                }]
                .into(),
                outputs: vec![TransactionOutput {
                    value: child_value,
                    script_pubkey: vec![0x6a, 0x03, 0x00, 0x00, 0x00],
                }]
                .into(),
                lock_time: 0,
            };
            assert!(mempool.add_transaction(parent).unwrap());
            assert!(mempool.add_transaction(child.clone()).unwrap());
            let template = mining
                .get_block_template(&serde_json::json!([]))
                .await
                .unwrap();
            let ids: Vec<String> = template["transactions"]
                .as_array()
                .unwrap()
                .iter()
                .map(|tx| tx["txid"].as_str().unwrap().to_string())
                .collect();
            let child_id = hash_to_rpc_hex(&calculate_tx_id(&child));
            (ids.len(), ids.iter().any(|id| id == &child_id))
        }
    };
    let (low_fee_n, low_fee_child) = run(188_000).await;
    let (high_fee_n, high_fee_child) = run(100_000).await;
    eprintln!(
        "child fee 2000 n={low_fee_n} child={low_fee_child}; child fee 90000 n={high_fee_n} child={high_fee_child}"
    );
    assert!(low_fee_child);
    assert!(high_fee_child);
    assert_eq!(low_fee_n, 2);
    assert_eq!(high_fee_n, 2);
}

#[tokio::test]
async fn a_template_publishes_the_witness_commitment() {
    use crate::storage::hashing::hash_to_rpc_hex;
    use blvm_protocol::block::calculate_tx_id;
    use blvm_protocol::segwit::{
        compute_witness_merkle_root_from_nested, witness_commitment_script,
    };
    use blvm_protocol::serialization::transaction::deserialize_transaction_with_witness;
    use blvm_protocol::{Block, BlockHeader};
    use sha2::{Digest, Sha256};

    let script = vec![0x51u8];
    let program: [u8; 32] = Sha256::digest(&script).into();
    let mut spend_script = vec![0x00, 0x20];
    spend_script.extend(program);
    let origin = OutPoint {
        hash: [8u8; 32],
        index: 0,
    };
    let (_dir, storage, mempool, mining) = regtest_mining();
    storage
        .utxos()
        .add_utxo(
            &origin,
            &UTXO {
                value: 100_000,
                script_pubkey: spend_script.clone().into(),
                height: 0,
                is_coinbase: false,
            },
        )
        .unwrap();
    mempool.set_policy_config(Some(crate::config::MempoolPolicyConfig::default()));
    mempool.set_utxo_set_arc(Arc::new(tokio::sync::Mutex::new({
        let mut set = UtxoSet::default();
        set.insert(
            origin,
            Arc::new(UTXO {
                value: 100_000,
                script_pubkey: spend_script.into(),
                height: 0,
                is_coinbase: false,
            }),
        );
        set
    })));
    let tx = Transaction {
        version: 1,
        inputs: vec![TransactionInput {
            prevout: origin,
            script_sig: Vec::new(),
            sequence: 0xffffffff,
        }]
        .into(),
        outputs: vec![TransactionOutput {
            value: 0,
            script_pubkey: vec![0x6a, 0x03, 0x00, 0x00, 0x00],
        }]
        .into(),
        lock_time: 0,
    };
    let stored_witness = vec![vec![script]];
    assert!(
        mempool
            .add_transaction_with_witness(tx.clone(), Some(stored_witness.clone()))
            .unwrap()
    );
    let template = mining
        .get_block_template(&serde_json::json!([]))
        .await
        .unwrap();
    let published = template["default_witness_commitment"]
        .as_str()
        .expect("default witness commitment");
    let with_coinbase = mining
        .get_block_template(&serde_json::json!([{
            "capabilities": ["coinbasetxn"]
        }]))
        .await
        .unwrap();
    let (coinbase, _, _) = deserialize_transaction_with_witness(
        &hex::decode(with_coinbase["coinbasetxn"]["data"].as_str().unwrap()).unwrap(),
    )
    .unwrap();
    let txid = hash_to_rpc_hex(&calculate_tx_id(&tx));
    let entry = with_coinbase["transactions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["txid"].as_str() == Some(txid.as_str()))
        .expect("spend is in the template");
    let (published_tx, _, _) = deserialize_transaction_with_witness(
        &hex::decode(entry["data"].as_str().unwrap()).unwrap(),
    )
    .unwrap();
    let header = BlockHeader {
        version: 1,
        prev_block_hash: [0u8; 32],
        merkle_root: [0u8; 32],
        timestamp: 0,
        bits: 0,
        nonce: 0,
    };
    let matches = |witness: &[blvm_protocol::segwit::Witness]| {
        let block = Block {
            header: header.clone(),
            transactions: vec![coinbase.clone(), published_tx.clone()].into_boxed_slice(),
        };
        let nested = vec![vec![vec![vec![0u8; 32]]], witness.to_vec()];
        let root = compute_witness_merkle_root_from_nested(&block, &nested, None).unwrap();
        hex::encode(witness_commitment_script(&root, &[0u8; 32])) == published
    };
    let stored_ok = matches(&stored_witness);
    let empty_ok = matches(&[vec![]]);
    eprintln!("stored_ok={stored_ok}; empty_ok={empty_ok}");
    assert!(stored_ok);
    assert!(!empty_ok);
}

#[tokio::test]
async fn a_supplied_coinbase_script_still_starts_with_the_height() {
    use blvm_protocol::bip_validation::check_bip34_network;
    use blvm_protocol::serialization::transaction::deserialize_transaction_with_witness;
    use blvm_protocol::{Block, BlockHeader};

    let (_dir, _storage, _mempool, mining) = regtest_mining();
    let template = mining
        .get_block_template(&serde_json::json!([{
            "capabilities": ["coinbasetxn"],
            "coinbasetxn": { "data": "00ff" }
        }]))
        .await
        .unwrap();
    let height = template["height"].as_u64().unwrap();
    let (mut coinbase, _, _) = deserialize_transaction_with_witness(
        &hex::decode(template["coinbasetxn"]["data"].as_str().unwrap()).unwrap(),
    )
    .unwrap();
    let header = BlockHeader {
        version: 1,
        prev_block_hash: [0u8; 32],
        merkle_root: [0u8; 32],
        timestamp: 0,
        bits: 0,
        nonce: 0,
    };
    let bip34 = |tx: &Transaction| {
        let block = Block {
            header: header.clone(),
            transactions: vec![tx.clone()].into_boxed_slice(),
        };
        check_bip34_network(&block, height, blvm_consensus::Network::Regtest).unwrap()
    };
    let supplied_ok = bip34(&coinbase);
    coinbase.inputs[0].script_sig = vec![0x00, 0xff];
    let restored_ok = bip34(&coinbase);
    eprintln!("supplied_ok={supplied_ok}; restored_ok={restored_ok}");
    assert!(supplied_ok);
    assert!(!restored_ok);
}

#[tokio::test]
async fn a_one_byte_height_prefix_is_a_valid_coinbase_script() {
    use blvm_protocol::ValidationResult;
    use blvm_protocol::serialization::transaction::deserialize_transaction_with_witness;
    use blvm_protocol::transaction::check_transaction;

    let (_dir, _storage, _mempool, mining) = regtest_mining();
    let template = mining
        .get_block_template(&serde_json::json!([{
            "capabilities": ["coinbasetxn"],
            "coinbasetxn": { "data": "51" }
        }]))
        .await
        .unwrap();
    let (mut coinbase, _, _) = deserialize_transaction_with_witness(
        &hex::decode(template["coinbasetxn"]["data"].as_str().unwrap()).unwrap(),
    )
    .unwrap();
    let published_ok = matches!(
        check_transaction(&coinbase).unwrap(),
        ValidationResult::Valid
    );
    coinbase.inputs[0].script_sig = vec![0x51];
    let restored_ok = matches!(
        check_transaction(&coinbase).unwrap(),
        ValidationResult::Valid
    );
    eprintln!("published_ok={published_ok}; restored_ok={restored_ok}");
    assert!(published_ok);
    assert!(!restored_ok);
}

#[test]
fn checkmultisig_counts_as_twenty_and_a_push_payload_does_not() {
    let rpc = MiningRpc::new();
    let multisig = Transaction {
        version: 1,
        inputs: vec![TransactionInput {
            prevout: OutPoint {
                hash: [1u8; 32],
                index: 0,
            },
            script_sig: Vec::new(),
            sequence: 0xffff_ffff,
        }]
        .into(),
        outputs: vec![TransactionOutput {
            value: 1,
            script_pubkey: vec![0xae],
        }]
        .into(),
        lock_time: 0,
    };
    let pushed = Transaction {
        outputs: vec![TransactionOutput {
            value: 1,
            script_pubkey: vec![0x01, 0xae],
        }]
        .into(),
        ..multisig.clone()
    };
    #[cfg(not(feature = "sigop"))]
    {
        assert_eq!(rpc.count_sigops(&multisig, None), 20);
        assert_eq!(rpc.count_sigops(&pushed, None), 0);
    }
    #[cfg(feature = "sigop")]
    {
        assert_eq!(
            blvm_protocol::sigop::count_sigops_in_script(&vec![0xae].into(), false),
            20
        );
        assert_eq!(
            blvm_protocol::sigop::count_sigops_in_script(&vec![0x01, 0xae].into(), false),
            0
        );
        let _ = rpc;
    }
}

mod side_blocks {
    use super::*;
    use crate::module::api::events::EventManager;
    use crate::module::traits::EventType;
    use crate::node::event_publisher::EventPublisher;
    use blvm_protocol::block::calculate_tx_id;
    use blvm_protocol::serialization::serialize_block_with_witnesses;
    use blvm_protocol::{BitcoinProtocolEngine, Block, Hash, ProtocolVersion};

    fn setup() -> (
        tempfile::TempDir,
        Arc<Storage>,
        Arc<MempoolManager>,
        MiningRpc,
        Arc<BitcoinProtocolEngine>,
    ) {
        setup_on(regtest_mining())
    }

    fn setup_on(
        (dir, storage, pool, mining): (
            tempfile::TempDir,
            Arc<Storage>,
            Arc<MempoolManager>,
            MiningRpc,
        ),
    ) -> (
        tempfile::TempDir,
        Arc<Storage>,
        Arc<MempoolManager>,
        MiningRpc,
        Arc<BitcoinProtocolEngine>,
    ) {
        let protocol = Arc::new(BitcoinProtocolEngine::new(ProtocolVersion::Regtest).unwrap());
        let genesis = &protocol.get_network_params().genesis_block.header;
        let hash = storage.chain().get_tip_hash().unwrap().unwrap();
        storage.blocks().store_header(&hash, genesis).unwrap();
        storage.blocks().store_height(0, &hash).unwrap();
        storage.blocks().store_recent_header(0, genesis).unwrap();
        (dir, storage, pool, mining, protocol)
    }

    async fn mine(storage: &Storage, mining: &MiningRpc) -> Hash {
        mining
            .generate_to_address(&one_block_params())
            .await
            .unwrap();
        storage.chain().get_tip_hash().unwrap().unwrap()
    }

    fn sibling(storage: &Storage, of: &Hash, extra: Option<Transaction>) -> Block {
        let mut block = storage.blocks().get_block(of).unwrap().unwrap();
        if let Some(tx) = extra {
            let mut txs = block.transactions.to_vec();
            txs.push(tx);
            block.transactions = txs.into_boxed_slice();
        }
        let ids: Vec<_> = block.transactions.iter().map(calculate_tx_id).collect();
        block.header.merkle_root =
            blvm_protocol::mining::calculate_merkle_root_from_tx_ids(&ids).unwrap();
        loop {
            block.header.nonce = block.header.nonce.wrapping_add(1);
            if blvm_protocol::pow::check_proof_of_work(&block.header).unwrap_or(false) {
                break;
            }
        }
        block
    }

    async fn submit(storage: &Storage, mining: &MiningRpc, of: &Hash, block: &Block) -> Hash {
        let mut witnesses = storage
            .blocks()
            .get_witness(of)
            .unwrap()
            .unwrap_or_default();
        witnesses.resize(block.transactions.len(), vec![Vec::new()]);
        let bytes = serialize_block_with_witnesses(block, &witnesses, true);
        let result = mining
            .submit_block(&serde_json::json!([hex::encode(&bytes)]))
            .await
            .unwrap();
        assert!(result.is_null());
        let hash = storage.blocks().get_block_hash(block);
        assert!(storage.blocks().get_block(&hash).unwrap().is_some());
        hash
    }

    #[tokio::test]
    async fn stale_sibling_keeps_mempool_and_emits_no_event() {
        let (_dir, storage, pool, mining, protocol) = setup();
        let tip = mine(&storage, &mining).await;
        let funding = OutPoint {
            hash: [4u8; 32],
            index: 0,
        };
        let utxo = UTXO {
            value: 60_000,
            script_pubkey: vec![OP_1].into(),
            height: 0,
            is_coinbase: false,
        };
        storage.utxos().add_utxo(&funding, &utxo).unwrap();
        let mut set = UtxoSet::default();
        set.insert(funding, Arc::new(utxo));
        pool.set_utxo_set_arc(Arc::new(tokio::sync::Mutex::new(set)));
        let mut policy = crate::config::mempool::MempoolPolicyConfig::default();
        policy.require_standard = false;
        pool.set_policy_config(Some(policy));
        let mut tx = spend(funding, 50_000);
        tx.inputs[0].script_sig = vec![OP_1];
        assert!(pool.add_transaction(tx.clone()).unwrap());

        let events = Arc::new(EventManager::new());
        let (sender, mut rx) = tokio::sync::mpsc::channel(4);
        events
            .subscribe_module("stale".into(), vec![EventType::BlockMined], sender)
            .await
            .unwrap();
        let rpc = MiningRpc::with_dependencies(Arc::clone(&storage), Arc::clone(&pool))
            .with_protocol_engine(protocol)
            .with_event_publisher(Some(Arc::new(EventPublisher::new(events))));

        let block = sibling(&storage, &tip, Some(tx.clone()));
        submit(&storage, &rpc, &tip, &block).await;
        assert_eq!(storage.chain().get_tip_hash().unwrap(), Some(tip));
        assert!(pool.get_transaction(&calculate_tx_id(&tx)).is_some());
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn invalidateblock_activates_a_stored_sibling() {
        for depth in [1u64, 2] {
            let (_dir, storage, _pool, mining, protocol) = setup();
            let mut tip = [0u8; 32];
            for _ in 0..depth {
                tip = mine(&storage, &mining).await;
            }
            let other = submit(&storage, &mining, &tip, &sibling(&storage, &tip, None)).await;
            assert_eq!(storage.chain().get_tip_hash().unwrap(), Some(tip));

            let rpc = crate::rpc::blockchain::BlockchainRpc::with_dependencies_and_protocol(
                Arc::clone(&storage),
                protocol,
            );
            rpc.invalidate_block(&serde_json::json!([
                crate::storage::hashing::hash_to_rpc_hex(&tip)
            ]))
            .await
            .unwrap();
            assert_eq!(storage.chain().get_tip_hash().unwrap(), Some(other));
            assert_eq!(
                storage.blocks().get_hash_by_height(depth).unwrap(),
                Some(other)
            );
            assert!(storage.chain().is_invalid(&tip).unwrap());
            assert_eq!(
                crate::storage::basic_filter_index::indexed_tip(&storage)
                    .unwrap()
                    .map(|t| (t.height, t.hash)),
                Some((depth, other))
            );
        }
    }

    #[tokio::test]
    async fn reorg_moves_the_filter_index() {
        let (_dir, storage, _pool, mining, _protocol) = setup();
        let tip = mine(&storage, &mining).await;
        let other = submit(&storage, &mining, &tip, &sibling(&storage, &tip, None)).await;
        let mut child = storage.blocks().get_block(&tip).unwrap().unwrap();
        child.header.prev_block_hash = other;
        child.header.timestamp += 1;
        let mut txs = child.transactions.to_vec();
        txs[0].inputs[0].script_sig = vec![0x52, 0x00];
        child.transactions = txs.into_boxed_slice();
        let ids: Vec<_> = child.transactions.iter().map(calculate_tx_id).collect();
        child.header.merkle_root =
            blvm_protocol::mining::calculate_merkle_root_from_tx_ids(&ids).unwrap();
        while !blvm_protocol::pow::check_proof_of_work(&child.header).unwrap_or(false) {
            child.header.nonce = child.header.nonce.wrapping_add(1);
        }
        let new_tip = submit(&storage, &mining, &tip, &child).await;
        assert_eq!(storage.chain().get_tip_hash().unwrap(), Some(new_tip));
        assert_eq!(
            crate::storage::basic_filter_index::indexed_tip(&storage)
                .unwrap()
                .map(|t| (t.height, t.hash)),
            Some((2, new_tip))
        );
        assert!(crate::node::sync::mined_block_is_active(&storage, &other).unwrap());
        assert!(!crate::node::sync::mined_block_is_active(&storage, &tip).unwrap());
    }

    fn chain_rpc(
        storage: &Arc<Storage>,
        protocol: Arc<BitcoinProtocolEngine>,
    ) -> crate::rpc::blockchain::BlockchainRpc {
        crate::rpc::blockchain::BlockchainRpc::with_dependencies_and_protocol(
            Arc::clone(storage),
            protocol,
        )
    }

    fn param(hash: &Hash) -> serde_json::Value {
        serde_json::json!([crate::storage::hashing::hash_to_rpc_hex(hash)])
    }

    fn tip_of(storage: &Storage) -> Hash {
        storage.chain().get_tip_hash().unwrap().unwrap()
    }

    /// Store a child of `parent` at `height`, copying the coinbase of `like`.
    async fn extend(
        storage: &Storage,
        mining: &MiningRpc,
        parent: &Hash,
        like: &Hash,
        height: u8,
        extra: Option<Transaction>,
    ) -> Hash {
        let mut block = storage.blocks().get_block(like).unwrap().unwrap();
        let above = storage.blocks().get_header(parent).unwrap().unwrap();
        block.header.prev_block_hash = *parent;
        block.header.timestamp = above.timestamp + 1;
        let mut txs = vec![block.transactions[0].clone()];
        txs[0].inputs[0].script_sig =
            blvm_consensus::bip_validation::encode_bip34_coinbase_script(u64::from(height));
        txs[0].inputs[0].script_sig.push(0x00);
        let commits = extra.is_some();
        txs.extend(extra);
        block.transactions = txs.into_boxed_slice();
        if commits {
            let nested = vec![vec![vec![vec![0u8; 32]]], vec![Vec::new()]];
            let root = blvm_consensus::segwit::compute_witness_merkle_root_from_nested(
                &block, &nested, None,
            )
            .unwrap();
            block.transactions[0]
                .outputs
                .last_mut()
                .unwrap()
                .script_pubkey =
                blvm_consensus::segwit::witness_commitment_script(&root, &[0u8; 32]);
        }
        let ids: Vec<_> = block.transactions.iter().map(calculate_tx_id).collect();
        block.header.merkle_root =
            blvm_protocol::mining::calculate_merkle_root_from_tx_ids(&ids).unwrap();
        while !blvm_protocol::pow::check_proof_of_work(&block.header).unwrap_or(false) {
            block.header.nonce = block.header.nonce.wrapping_add(1);
        }
        submit(storage, mining, like, &block).await
    }

    /// Active chain of `n` blocks and an equally long side branch from genesis.
    async fn two_branches(storage: &Storage, mining: &MiningRpc, n: u8) -> (Vec<Hash>, Vec<Hash>) {
        let mut active = Vec::new();
        for _ in 0..n {
            active.push(mine(storage, mining).await);
        }
        let first = submit(
            storage,
            mining,
            &active[0],
            &sibling(storage, &active[0], None),
        )
        .await;
        let mut side = vec![first];
        for height in 2..=n {
            let parent = *side.last().unwrap();
            side.push(extend(storage, mining, &parent, &active[0], height, None).await);
        }
        assert_eq!(tip_of(storage), *active.last().unwrap());
        (active, side)
    }

    #[tokio::test]
    async fn invalidateblock_unindexes_and_reconsiderblock_reindexes() {
        let (_dir, storage, pool, mining, protocol) = setup();
        let parent = mine(&storage, &mining).await;
        let funding = OutPoint {
            hash: [4u8; 32],
            index: 0,
        };
        let utxo = UTXO {
            value: 60_000,
            script_pubkey: vec![OP_1].into(),
            height: 0,
            is_coinbase: false,
        };
        storage.utxos().add_utxo(&funding, &utxo).unwrap();
        let mut set = UtxoSet::default();
        set.insert(funding, Arc::new(utxo));
        pool.set_utxo_set_arc(Arc::new(tokio::sync::Mutex::new(set)));
        let mut policy = crate::config::mempool::MempoolPolicyConfig::default();
        policy.require_standard = false;
        pool.set_policy_config(Some(policy));
        let mut tx = spend(funding, 50_000);
        tx.inputs[0].script_sig = vec![OP_1];
        let tip = extend(&storage, &mining, &parent, &parent, 2, Some(tx.clone())).await;
        assert_eq!(tip_of(&storage), tip);

        let block = storage.blocks().get_block(&tip).unwrap().unwrap();
        let ids: Vec<Hash> = block.transactions.iter().map(calculate_tx_id).collect();
        let index = storage.transactions();
        let owners = || -> Vec<Option<Hash>> {
            ids.iter()
                .map(|id| index.get_metadata(id).unwrap().map(|m| m.block_hash))
                .collect()
        };
        assert_eq!(owners(), [Some(tip), Some(tip)]);

        let rpc = chain_rpc(&storage, protocol).with_mempool(Some(Arc::clone(&pool)));
        rpc.invalidate_block(&param(&tip)).await.unwrap();
        assert_eq!(tip_of(&storage), parent);
        assert_eq!(owners(), [None, None]);
        assert!(!index.has_block_rows(&tip).unwrap());
        assert!(index.has_block_rows(&parent).unwrap());
        pool.remove_transaction(&ids[1]);
        let raw = crate::rpc::rawtx::RawTxRpc::with_dependencies(
            Arc::clone(&storage),
            Arc::clone(&pool),
            None,
            None,
        );
        for id in &ids {
            assert!(!index.has_transaction(id).unwrap());
            assert!(raw.getrawtransaction(&param(id)).await.is_err());
        }

        rpc.reconsider_block(&param(&tip)).await.unwrap();
        assert_eq!(tip_of(&storage), tip);
        assert_eq!(owners(), [Some(tip), Some(tip)]);
    }

    #[tokio::test]
    async fn a_connected_block_records_its_spends_in_the_address_index() {
        let (_dir, storage, _pool, mining, protocol) = setup_on(regtest_mining_on(|dir| {
            Storage::with_backend_pruning_and_indexing(
                dir,
                crate::storage::database::default_backend(),
                None,
                Some(crate::config::IndexingConfig {
                    enable_address_index: true,
                    ..Default::default()
                }),
                None,
                None,
                None,
            )
            .unwrap()
        }));
        let parent = mine(&storage, &mining).await;
        let funding = OutPoint {
            hash: [4u8; 32],
            index: 0,
        };
        let utxo = UTXO {
            value: 60_000,
            script_pubkey: vec![OP_1].into(),
            height: 0,
            is_coinbase: false,
        };
        storage.utxos().add_utxo(&funding, &utxo).unwrap();
        let mut tx = spend(funding, 50_000);
        tx.inputs[0].script_sig = vec![OP_1];
        let tip = extend(&storage, &mining, &parent, &parent, 2, Some(tx)).await;
        assert_eq!(tip_of(&storage), tip);

        let index = storage.transactions();
        let sent = || index.spent_value_for_script(&[OP_1]).unwrap();
        assert_eq!(sent(), 60_000);
        assert_eq!(index.get_transactions_by_address(&[OP_1]).unwrap().len(), 1);

        let rpc = chain_rpc(&storage, protocol);
        rpc.invalidate_block(&param(&tip)).await.unwrap();
        assert_eq!(sent(), 0);
        rpc.reconsider_block(&param(&tip)).await.unwrap();
        assert_eq!(tip_of(&storage), tip);
        assert_eq!(sent(), 60_000);
    }

    #[tokio::test]
    async fn a_reorg_unindexes_the_replaced_branch() {
        let (_dir, storage, _pool, mining, _protocol) = setup();
        let (active, side) = two_branches(&storage, &mining, 3).await;
        let index = storage.transactions();
        assert!(index.has_block_rows(&active[2]).unwrap());
        let new_tip = extend(&storage, &mining, &side[2], &active[0], 4, None).await;
        assert_eq!(tip_of(&storage), new_tip);
        for hash in &active {
            assert!(!index.has_block_rows(hash).unwrap());
        }
        for hash in &side {
            assert!(index.has_block_rows(hash).unwrap());
        }
        // The side branch shares the first coinbase with the replaced one.
        let block = storage.blocks().get_block(&side[0]).unwrap().unwrap();
        let shared = calculate_tx_id(&block.transactions[0]);
        assert_eq!(
            index.get_metadata(&shared).unwrap().unwrap().block_hash,
            side[0]
        );
    }

    #[tokio::test]
    async fn invalidateblock_picks_the_last_valid_block_of_a_branch() {
        // The invalid block is the branch tip, then an inner block.
        for bad in [3usize, 2] {
            let (_dir, storage, _pool, mining, protocol) = setup();
            let (active, side) = two_branches(&storage, &mining, 4).await;
            storage.chain().mark_invalid(&side[bad]).unwrap();
            let rpc = chain_rpc(&storage, protocol);
            rpc.invalidate_block(&param(&active[0])).await.unwrap();
            assert_eq!(tip_of(&storage), side[bad - 1]);
            for hash in &active {
                assert!(storage.chain().is_invalid(hash).unwrap());
            }

            rpc.reconsider_block(&param(&active[0])).await.unwrap();
            assert!(storage.chain().is_invalid(&side[bad]).unwrap());
            assert_eq!(tip_of(&storage), active[3]);
            let indexed = crate::storage::basic_filter_index::indexed_tip(&storage)
                .unwrap()
                .unwrap();
            assert_eq!((indexed.height, indexed.hash), (4, active[3]));
        }
    }

    #[tokio::test]
    async fn reconsiderblock_clears_only_ancestors_and_descendants() {
        let (_dir, storage, _pool, mining, protocol) = setup();
        let (active, side) = two_branches(&storage, &mining, 4).await;
        // A branch that forks off an ancestor of the reconsidered block.
        let fork = submit(
            &storage,
            &mining,
            &side[1],
            &sibling(&storage, &side[1], None),
        )
        .await;
        for hash in side.iter().chain([&fork]) {
            storage.chain().mark_invalid(hash).unwrap();
        }
        let rpc = chain_rpc(&storage, protocol);
        rpc.reconsider_block(&param(&side[2])).await.unwrap();
        for hash in &side {
            assert!(!storage.chain().is_invalid(hash).unwrap());
        }
        assert!(storage.chain().is_invalid(&fork).unwrap());
        assert_eq!(tip_of(&storage), active[3]);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn concurrent_reconsiders_activate_the_chain_once() {
        let (_dir, storage, pool, mining, protocol) = setup();
        let (mut active, _side) = two_branches(&storage, &mining, 3).await;
        // Equal work would leave the already active sibling in place.
        active.push(mine(&storage, &mining).await);
        let rpc = chain_rpc(&storage, protocol).with_mempool(Some(pool));
        rpc.invalidate_block(&param(&active[0])).await.unwrap();
        assert_ne!(tip_of(&storage), *active.last().unwrap());

        let calls: Vec<_> = active
            .iter()
            .chain(&active)
            .map(|hash| {
                let (rpc, params) = (rpc.clone(), param(hash));
                tokio::spawn(async move { rpc.reconsider_block(&params).await })
            })
            .collect();
        for call in calls {
            call.await.unwrap().unwrap();
        }
        assert_eq!(tip_of(&storage), *active.last().unwrap());
        assert!(storage.chain().get_invalid_blocks().unwrap().is_empty());
        for hash in &active {
            assert!(storage.transactions().has_block_rows(hash).unwrap());
        }
    }

    #[tokio::test]
    async fn an_abandoned_reconsider_still_finishes() {
        let (_dir, storage, _pool, mining, protocol) = setup();
        mine(&storage, &mining).await;
        let tip = mine(&storage, &mining).await;
        let rpc = chain_rpc(&storage, protocol);
        rpc.invalidate_block(&param(&tip)).await.unwrap();

        let params = param(&tip);
        let mut call = Box::pin(rpc.reconsider_block(&params));
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        // Keep polling until the blocking task has started. A single poll can
        // return while this call is still waiting for another chain edit.
        loop {
            match futures::poll!(call.as_mut()) {
                std::task::Poll::Ready(result) => {
                    result.unwrap();
                    break;
                }
                std::task::Poll::Pending => {
                    if !storage.chain().is_invalid(&tip).unwrap() {
                        drop(call);
                        break;
                    }
                }
            }
            assert!(
                std::time::Instant::now() < deadline,
                "reconsider did not start"
            );
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        while tip_of(&storage) != tip {
            assert!(std::time::Instant::now() < deadline, "tip was not restored");
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        // The next edit waits for that task and sees its result.
        rpc.invalidate_block(&params).await.unwrap();
        assert_ne!(tip_of(&storage), tip);
    }

    #[tokio::test]
    async fn blockhash_lookup_matches_the_index_on_a_mined_block() {
        let (_dir, storage, pool, mining, protocol) = setup();
        let tip = mine(&storage, &mining).await;
        let block = storage.blocks().get_block(&tip).unwrap().unwrap();
        let txid = calculate_tx_id(&block.transactions[0]);
        let raw =
            crate::rpc::rawtx::RawTxRpc::with_dependencies(Arc::clone(&storage), pool, None, None);
        let hex = crate::storage::hashing::hash_to_rpc_hex;
        let indexed = raw
            .getrawtransaction(&serde_json::json!([hex(&txid), true]))
            .await
            .unwrap();
        let scoped = serde_json::json!([hex(&txid), true, hex(&tip)]);
        assert_eq!(raw.getrawtransaction(&scoped).await.unwrap(), indexed);

        chain_rpc(&storage, protocol)
            .invalidate_block(&param(&tip))
            .await
            .unwrap();
        assert!(raw.getrawtransaction(&param(&txid)).await.is_err());
        assert_eq!(raw.getrawtransaction(&scoped).await.unwrap(), indexed);
    }

    #[tokio::test]
    async fn equal_work_branches_resolve_the_same_way() {
        let (_dir, storage, _pool, mining, protocol) = setup();
        let (active, side) = two_branches(&storage, &mining, 1).await;
        let mut others = vec![side[0]];
        for _ in 0..4 {
            let last = *others.last().unwrap();
            others.push(submit(&storage, &mining, &last, &sibling(&storage, &last, None)).await);
        }
        let rpc = chain_rpc(&storage, protocol);
        rpc.invalidate_block(&param(&active[0])).await.unwrap();
        assert_eq!(Some(&tip_of(&storage)), others.iter().min());
    }

    #[tokio::test]
    async fn invalidateblock_skips_a_bodiless_branch_tip() {
        let (_dir, storage, _pool, mining, protocol) = setup();
        let (active, side) = two_branches(&storage, &mining, 2).await;
        storage.blocks().remove_block_body(&side[1]).unwrap();
        let rpc = chain_rpc(&storage, protocol);
        rpc.invalidate_block(&param(&active[0])).await.unwrap();
        assert_eq!(tip_of(&storage), side[0]);
    }

    #[tokio::test]
    async fn invalidateblock_falls_back_when_a_heavier_fork_fails() {
        for fallback in [true, false] {
            let (_dir, storage, _pool, mining, protocol) = setup();
            let (active, side) = two_branches(&storage, &mining, 3).await;
            let genesis = storage.blocks().get_hash_by_height(0).unwrap().unwrap();
            let light = extend(&storage, &mining, &genesis, &active[0], 1, None).await;
            if !fallback {
                storage.chain().mark_invalid(&light).unwrap();
            }
            // The branch tip is stored but its parent is gone.
            storage.blocks().remove_block_body(&side[1]).unwrap();

            let rpc = chain_rpc(&storage, protocol);
            let reply = rpc.invalidate_block(&param(&active[0])).await.unwrap();
            assert!(reply.is_null());
            assert!(storage.chain().is_invalid(&active[0]).unwrap());
            let expected = if fallback { light } else { genesis };
            assert_eq!(tip_of(&storage), expected);
        }
    }

    #[tokio::test]
    async fn mined_block_check_follows_the_active_chain() {
        use crate::node::sync::mined_block_is_active;
        let (_dir, storage, _pool, mining, _protocol) = setup();
        let (active, side) = two_branches(&storage, &mining, 3).await;
        for hash in &active {
            assert!(mined_block_is_active(&storage, hash).unwrap());
        }
        for hash in &side {
            assert!(!mined_block_is_active(&storage, hash).unwrap());
        }
        assert!(!mined_block_is_active(&storage, &[9; 32]).unwrap());
    }

    #[tokio::test]
    async fn submitblock_that_reorgs_updates_the_mempool_and_announces() {
        let (_dir, storage, pool, mining, protocol) = setup();
        let (active, side) = two_branches(&storage, &mining, 1).await;
        let funding = OutPoint {
            hash: [4u8; 32],
            index: 0,
        };
        let utxo = UTXO {
            value: 60_000,
            script_pubkey: vec![0x51, 0x75, 0x51].into(),
            height: 0,
            is_coinbase: false,
        };
        storage.utxos().add_utxo(&funding, &utxo).unwrap();
        let mut set = UtxoSet::default();
        set.insert(funding, Arc::new(utxo));
        pool.set_utxo_set_arc(Arc::new(tokio::sync::Mutex::new(set)));
        let mut policy = crate::config::mempool::MempoolPolicyConfig::default();
        policy.require_standard = false;
        pool.set_policy_config(Some(policy));
        let tx = spend(funding, 50_000);
        assert!(pool.add_transaction(tx.clone()).unwrap());

        let events = Arc::new(EventManager::new());
        let (sender, mut rx) = tokio::sync::mpsc::channel(4);
        events
            .subscribe_module("reorg".into(), vec![EventType::BlockMined], sender)
            .await
            .unwrap();
        let rpc = MiningRpc::with_dependencies(Arc::clone(&storage), Arc::clone(&pool))
            .with_protocol_engine(protocol)
            .with_event_publisher(Some(Arc::new(EventPublisher::new(events))));
        let winner = extend(&storage, &rpc, &side[0], &active[0], 2, Some(tx.clone())).await;
        assert_eq!(tip_of(&storage), winner);
        assert!(pool.get_transaction(&calculate_tx_id(&tx)).is_none());
        assert!(rx.try_recv().is_ok());

        // The filter of the reorged block includes the spent script.
        let block = storage.blocks().get_block(&winner).unwrap().unwrap();
        let expected = blvm_protocol::bip158::build_block_filter(
            &winner,
            &block.transactions,
            &[vec![0x51, 0x75, 0x51]],
        )
        .unwrap();
        let (_, stored) = storage.blocks().get_filter(&winner).unwrap().unwrap();
        assert_eq!(&stored, expected.filter_data.as_ref());
    }

    #[tokio::test]
    async fn every_connect_mode_indexes_filters() {
        for mode in ["table", "snapshot", "memory"] {
            let (_dir, storage, _pool, mining, protocol) = setup();
            let first = mine(&storage, &mining).await;
            let funding = OutPoint {
                hash: [4u8; 32],
                index: 0,
            };
            let utxo = UTXO {
                value: 60_000,
                script_pubkey: vec![OP_1].into(),
                height: 0,
                is_coinbase: false,
            };
            let mut set = UtxoSet::default();
            if mode == "snapshot" {
                let tree = storage
                    .open_tree(crate::storage::ibd_engine::ckpt_tree_for_slot(0))
                    .unwrap();
                for (op, coin) in storage.utxos().get_all_utxos().unwrap() {
                    let bytes = crate::storage::utxo_value_codec::encode_utxo_with_codec(
                        storage.utxo_value_codec(),
                        &coin,
                    )
                    .unwrap();
                    tree.insert(&crate::storage::disk_utxo::outpoint_to_key(&op), &bytes)
                        .unwrap();
                    storage.utxos().remove_utxo(&op).unwrap();
                }
                crate::node::reorg_executor::rewind_snapshot_height(&storage, 1).unwrap();
                storage
                    .chain()
                    .force_set_engine_export_utxo_count_through(1, 1)
                    .unwrap();
            } else if mode == "memory" {
                set.insert(funding, Arc::new(utxo));
            }

            let mut block = storage.blocks().get_block(&first).unwrap().unwrap();
            block.header.prev_block_hash = first;
            block.header.timestamp += 1;
            block.transactions[0].inputs[0].script_sig = vec![0x52, 0x00];
            let ids = [calculate_tx_id(&block.transactions[0])];
            block.header.merkle_root =
                blvm_protocol::mining::calculate_merkle_root_from_tx_ids(&ids).unwrap();
            while !blvm_protocol::pow::check_proof_of_work(&block.header).unwrap_or(false) {
                block.header.nonce = block.header.nonce.wrapping_add(1);
            }
            let witnesses = storage.blocks().get_witness(&first).unwrap().unwrap();
            let mut coord = crate::node::sync::SyncCoordinator::default();
            assert!(
                coord
                    .connect_mined_block(
                        storage.blocks().as_ref(),
                        &protocol,
                        &storage,
                        &block,
                        &witnesses,
                        2,
                        &mut set,
                    )
                    .unwrap(),
                "{mode}"
            );
            let hash = storage.blocks().get_block_hash(&block);
            let indexed = crate::storage::basic_filter_index::indexed_tip(&storage)
                .unwrap()
                .unwrap();
            assert_eq!((indexed.height, indexed.hash), (2, hash), "{mode}");

            if mode == "snapshot" {
                let coin = OutPoint {
                    hash: ids[0],
                    index: 0,
                };
                assert!(storage.read_chain_prevout(&coin).unwrap().is_some());
                let rpc = chain_rpc(&storage, protocol);
                rpc.invalidate_block(&param(&hash)).await.unwrap();
                assert_eq!(tip_of(&storage), first);
                assert!(storage.read_chain_prevout(&coin).unwrap().is_none());
                assert_eq!(
                    storage.chain().get_engine_export_utxo_count().unwrap(),
                    Some(1)
                );
            }
        }
    }
}
