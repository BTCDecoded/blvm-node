//! Tests for block processing and validation

use blvm_node::node::block_processor::{
    load_witnesses_for_block, parse_block_from_wire, prepare_block_validation_context,
    store_block_with_context, store_block_with_context_and_index, validate_block_with_context,
};
use blvm_node::storage::Storage;
use blvm_node::{Block, BlockHeader, UtxoSet};
use blvm_protocol::{BitcoinProtocolEngine, ProtocolVersion, segwit::Witness};
use std::sync::Arc;
use tempfile::TempDir;

fn create_test_block() -> Block {
    Block {
        header: BlockHeader {
            version: 1,
            prev_block_hash: [0u8; 32],
            merkle_root: [0u8; 32],
            timestamp: 1231006505,
            bits: 0x1d00ffff,
            nonce: 0,
        },
        transactions: vec![].into_boxed_slice(),
    }
}

fn create_empty_witnesses() -> Vec<Vec<Witness>> {
    vec![]
}

fn create_test_witnesses() -> Vec<Vec<Witness>> {
    // One transaction with one witness containing one stack item [0x01, 0x02, 0x03]
    vec![vec![vec![vec![0x01, 0x02, 0x03]]]]
}

fn create_test_storage() -> (TempDir, Arc<Storage>) {
    let temp_dir = TempDir::new().unwrap();
    let storage = Arc::new(Storage::new(temp_dir.path()).unwrap());
    (temp_dir, storage)
}

#[test]
fn test_parse_block_from_wire_invalid_data() {
    let invalid_data = b"invalid block data";
    let result = parse_block_from_wire(invalid_data);
    assert!(result.is_err());
}

#[test]
fn test_store_block_with_context() {
    let (_temp_dir, storage) = create_test_storage();
    let block = create_test_block();
    let witnesses = create_empty_witnesses();

    let result = store_block_with_context(&storage.blocks(), &block, &witnesses, 0);
    assert!(result.is_ok());

    // Verify block was stored
    let block_hash = storage.blocks().get_block_hash(&block);
    let stored_block = storage.blocks().get_block(&block_hash).unwrap();
    assert!(stored_block.is_some());
}

#[test]
fn test_store_block_with_context_and_witnesses() {
    let (_temp_dir, storage) = create_test_storage();
    let block = create_test_block();
    let witnesses = create_test_witnesses();

    let result = store_block_with_context(&storage.blocks(), &block, &witnesses, 0);
    assert!(result.is_ok());

    // Verify witness was stored
    let block_hash = storage.blocks().get_block_hash(&block);
    let stored_witness = storage.blocks().get_witness(&block_hash).unwrap();
    assert!(stored_witness.is_some());
    assert!(!stored_witness.unwrap().is_empty());
}

#[test]
fn test_store_block_with_context_and_index() {
    let (_temp_dir, storage) = create_test_storage();
    let block = create_test_block();
    let witnesses = create_empty_witnesses();

    let result = store_block_with_context_and_index(
        &storage.blocks(),
        Some(&storage),
        &block,
        &witnesses,
        0,
        true,
    );
    assert!(result.is_ok());
}

#[test]
fn test_store_block_with_context_updates_height_index() {
    let (_temp_dir, storage) = create_test_storage();
    let block = create_test_block();
    let witnesses = create_empty_witnesses();

    let result = store_block_with_context(&storage.blocks(), &block, &witnesses, 100);
    assert!(result.is_ok());

    // Verify block was stored (height index update is internal)
    let block_hash = storage.blocks().get_block_hash(&block);
    let stored_block = storage.blocks().get_block(&block_hash).unwrap();
    assert!(stored_block.is_some());
}

#[test]
fn test_store_block_with_context_stores_recent_header() {
    let (_temp_dir, storage) = create_test_storage();
    let block = create_test_block();
    let witnesses = create_empty_witnesses();

    let result = store_block_with_context(&storage.blocks(), &block, &witnesses, 0);
    assert!(result.is_ok());

    // Verify recent header was stored
    let recent_headers = storage.blocks().get_recent_headers(11).unwrap();
    assert!(!recent_headers.is_empty());
    assert_eq!(recent_headers[0].version, block.header.version);
}

#[test]
fn test_prepare_block_validation_context() {
    let (_temp_dir, storage) = create_test_storage();
    let block = create_test_block();

    // Store block first (witness blob stored separately for SegWit-era validation)
    let witnesses = create_empty_witnesses();
    store_block_with_context(&storage.blocks(), &block, &witnesses, 0).unwrap();
    let block_hash = storage.blocks().get_block_hash(&block);
    storage
        .blocks()
        .store_witness(&block_hash, &witnesses)
        .unwrap();

    // Prepare validation context
    let (witnesses_result, recent_headers) =
        prepare_block_validation_context(&storage.blocks(), &block, 0, ProtocolVersion::Regtest)
            .unwrap();

    // Should return witnesses (empty in this case)
    assert_eq!(witnesses_result.len(), block.transactions.len());

    // Should return recent headers if available
    if let Some(headers) = recent_headers {
        assert!(!headers.is_empty());
    }
}

#[test]
fn test_prepare_block_validation_context_with_no_headers() {
    let (_temp_dir, storage) = create_test_storage();
    let block = create_test_block();

    // Without stored witnesses, regtest (SegWit active) fails closed.
    let err =
        prepare_block_validation_context(&storage.blocks(), &block, 0, ProtocolVersion::Regtest)
            .unwrap_err();
    assert!(
        err.to_string().contains("missing witness data"),
        "unexpected error: {err}"
    );
}

#[test]
fn test_load_witnesses_missing_post_segwit_fails_closed() {
    let (_temp_dir, storage) = create_test_storage();
    let block = create_test_block();
    store_block_with_context(&storage.blocks(), &block, &[], 0).unwrap();

    let err = load_witnesses_for_block(&storage.blocks(), &block, 0, ProtocolVersion::Regtest)
        .unwrap_err();
    assert!(
        err.to_string().contains("missing witness data"),
        "unexpected error: {err}"
    );
}

#[test]
fn test_validate_block_with_context() {
    let (_temp_dir, storage) = create_test_storage();
    let protocol = BitcoinProtocolEngine::new(ProtocolVersion::Regtest).unwrap();
    let block = protocol.get_network_params().genesis_block.clone();
    let mut utxo_set = UtxoSet::default();
    let witnesses: Vec<Vec<Witness>> = block
        .transactions
        .iter()
        .map(|tx| tx.inputs.iter().map(|_| Witness::default()).collect())
        .collect();

    // Store block first
    store_block_with_context(&storage.blocks(), &block, &witnesses, 0).unwrap();

    // Validate block
    let result = validate_block_with_context(
        &storage.blocks(),
        &protocol,
        &block,
        &witnesses,
        &mut utxo_set,
        0,
    );

    // Validation should succeed for the regtest genesis block
    assert!(result.is_ok(), "{result:?}");
}

#[test]
fn test_store_block_with_context_multiple_blocks() {
    let (_temp_dir, storage) = create_test_storage();
    let witnesses = create_empty_witnesses();

    // Store multiple blocks
    let mut prev_hash = [0u8; 32];
    for height in 0..5 {
        let mut block = create_test_block();
        if height > 0 {
            block.header.prev_block_hash = prev_hash;
        }

        let result = store_block_with_context(&storage.blocks(), &block, &witnesses, height);
        assert!(result.is_ok());

        // Update prev_hash for next iteration
        prev_hash = storage.blocks().get_block_hash(&block);
    }

    // Verify blocks were stored by checking block count
    let block_count = storage.blocks().block_count().unwrap();
    assert_eq!(block_count, 5);
}

#[test]
fn test_store_block_with_context_empty_witnesses() {
    let (_temp_dir, storage) = create_test_storage();
    let block = create_test_block();
    let empty_witnesses = create_empty_witnesses();

    let result = store_block_with_context(&storage.blocks(), &block, &empty_witnesses, 0);
    assert!(result.is_ok());

    // Block should still be stored even without witnesses
    let block_hash = storage.blocks().get_block_hash(&block);
    let stored_block = storage.blocks().get_block(&block_hash).unwrap();
    assert!(stored_block.is_some());
}

#[test]
fn test_store_block_with_context_and_index_without_storage() {
    let (_temp_dir, storage) = create_test_storage();
    let block = create_test_block();
    let witnesses = create_empty_witnesses();

    // Pass None for storage (should still work, just won't index)
    let result =
        store_block_with_context_and_index(&storage.blocks(), None, &block, &witnesses, 0, true);
    assert!(result.is_ok());
}

#[test]
fn side_block_does_not_replace_the_active_height() {
    let (_temp_dir, storage) = create_test_storage();
    let mut active = create_test_block();
    active.header.nonce = 1;
    let mut side = create_test_block();
    side.header.nonce = 2;
    let witnesses = create_empty_witnesses();
    store_block_with_context_and_index(
        &storage.blocks(),
        Some(&storage),
        &active,
        &witnesses,
        5,
        true,
    )
    .unwrap();
    let active_hash = storage.blocks().get_block_hash(&active);
    store_block_with_context_and_index(
        &storage.blocks(),
        Some(&storage),
        &side,
        &witnesses,
        5,
        false,
    )
    .unwrap();
    assert_eq!(
        storage.blocks().get_hash_by_height(5).unwrap().unwrap(),
        active_hash
    );
    let side_hash = storage.blocks().get_block_hash(&side);
    assert_eq!(
        storage.blocks().get_height_by_hash(&side_hash).unwrap(),
        Some(5)
    );
    let parent = storage
        .blocks()
        .get_header_at_height(5)
        .unwrap()
        .expect("active header");
    assert_eq!(
        blvm_consensus::block::block_header_hash(&parent),
        active_hash
    );
    let mut child = create_test_block();
    child.header.prev_block_hash = active_hash;
    assert!(blvm_consensus::block::validate_prev_block_hash(
        &child.header,
        &parent
    ));
    storage.blocks().store_height(5, &side_hash).unwrap();
    assert_eq!(
        storage.blocks().get_hash_by_height(5).unwrap().unwrap(),
        side_hash
    );
}

#[cfg(feature = "production")]
fn build_valid_regtest_block(
    prev_block_hash: [u8; 32],
    height: u64,
    timestamp: u64,
) -> (Block, Vec<Vec<Witness>>) {
    use blvm_protocol::mining::{
        append_witness_commitment_from_nested, calculate_merkle_root_from_tx_ids,
    };
    use blvm_protocol::{OutPoint, Transaction, TransactionInput, TransactionOutput};

    let mut coinbase = Transaction {
        version: 1,
        inputs: vec![TransactionInput {
            prevout: OutPoint {
                hash: [0u8; 32],
                index: 0xffffffff,
            },
            script_sig: blvm_protocol::bip_validation::encode_bip34_coinbase_script(height),
            sequence: 0xfffffffe,
        }]
        .into(),
        outputs: vec![TransactionOutput {
            value: 5_000_000_000,
            script_pubkey: vec![0x51],
        }]
        .into(),
        lock_time: height.saturating_sub(1),
    };
    let witnesses = vec![vec![vec![vec![0u8; 32]]]];
    let mut txs = vec![coinbase.clone()];
    append_witness_commitment_from_nested(&mut coinbase, &mut txs, Some(&witnesses)).unwrap();
    let tx_ids: Vec<_> = txs
        .iter()
        .map(blvm_protocol::block::calculate_tx_id)
        .collect();
    let merkle_root = calculate_merkle_root_from_tx_ids(&tx_ids).unwrap();
    let mut header = BlockHeader {
        version: 4,
        prev_block_hash,
        merkle_root,
        timestamp,
        bits: 0x207fffff,
        nonce: 0,
    };
    blvm_protocol::pow::meet_regtest_proof_of_work(&mut header);
    (
        Block {
            header,
            transactions: txs.into_boxed_slice(),
        },
        witnesses,
    )
}

#[cfg(feature = "production")]
#[test]
fn validate_block_protocol_only_rejects_future_timestamp() {
    use blvm_node::node::block_processor::validate_block_protocol_only;

    let (_temp_dir, storage) = create_test_storage();
    let protocol = BitcoinProtocolEngine::new(ProtocolVersion::Regtest).unwrap();
    let genesis = protocol.get_network_params().genesis_block.clone();
    let genesis_witnesses: Vec<Vec<Witness>> = genesis
        .transactions
        .iter()
        .map(|tx| tx.inputs.iter().map(|_| Witness::default()).collect())
        .collect();
    store_block_with_context(&storage.blocks(), &genesis, &genesis_witnesses, 0).unwrap();
    let genesis_hash = storage.blocks().get_block_hash(&genesis);

    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let too_far = now + blvm_consensus::constants::MAX_FUTURE_BLOCK_TIME + 600;
    let (block, witnesses) = build_valid_regtest_block(genesis_hash, 1, too_far);

    let err = validate_block_protocol_only(
        &storage.blocks(),
        &protocol,
        &block,
        &witnesses,
        1,
        &UtxoSet::default(),
    )
    .expect_err("side-chain block > +2h in the future must be rejected");
    assert!(
        err.to_string().contains("too far in the future"),
        "unexpected error: {err}"
    );
}

#[cfg(feature = "production")]
#[test]
fn validate_block_protocol_only_uses_side_chain_ancestry_mtp() {
    use blvm_node::node::block_processor::validate_block_protocol_only;
    use blvm_protocol::ValidationResult;

    let (_temp_dir, storage) = create_test_storage();
    let protocol = BitcoinProtocolEngine::new(ProtocolVersion::Regtest).unwrap();
    let genesis = protocol.get_network_params().genesis_block.clone();
    let genesis_ts = genesis.header.timestamp;
    let genesis_witnesses: Vec<Vec<Witness>> = genesis
        .transactions
        .iter()
        .map(|tx| tx.inputs.iter().map(|_| Witness::default()).collect())
        .collect();
    store_block_with_context(&storage.blocks(), &genesis, &genesis_witnesses, 0).unwrap();
    let genesis_hash = storage.blocks().get_block_hash(&genesis);

    // Active chain at height 1 has a high timestamp; side chain A has a low timestamp.
    let (main1, main1_w) = build_valid_regtest_block(genesis_hash, 1, genesis_ts + 5_000);
    store_block_with_context_and_index(
        &storage.blocks(),
        Some(&storage),
        &main1,
        &main1_w,
        1,
        true,
    )
    .unwrap();

    let (side_low, side_low_w) = build_valid_regtest_block(genesis_hash, 1, genesis_ts + 100);
    let side_low_hash = storage.blocks().get_block_hash(&side_low);
    store_block_with_context_and_index(
        &storage.blocks(),
        Some(&storage),
        &side_low,
        &side_low_w,
        1,
        false,
    )
    .unwrap();

    // Child of side_low with timestamp between side_low MTP (T0+100) and main1 MTP (T0+5000):
    // must be accepted using side_low's own ancestry.
    let (valid_side_child, valid_side_child_w) =
        build_valid_regtest_block(side_low_hash, 2, genesis_ts + 2_000);
    let valid_res = validate_block_protocol_only(
        &storage.blocks(),
        &protocol,
        &valid_side_child,
        &valid_side_child_w,
        2,
        &UtxoSet::default(),
    )
    .expect("side-chain block above its own ancestry MTP must be valid");
    assert!(matches!(valid_res, ValidationResult::Valid));

    // Side chain B at height 1 has an even higher timestamp than active main1 (T0+8000 > T0+5000).
    let (side_high, side_high_w) = build_valid_regtest_block(genesis_hash, 1, genesis_ts + 8_000);
    let side_high_hash = storage.blocks().get_block_hash(&side_high);
    store_block_with_context_and_index(
        &storage.blocks(),
        Some(&storage),
        &side_high,
        &side_high_w,
        1,
        false,
    )
    .unwrap();

    // Child of side_high with timestamp above main1 MTP (T0+5000) but <= side_high MTP (T0+8000):
    // must be rejected using side_high's own ancestry.
    let (stale_side_child, stale_side_child_w) =
        build_valid_regtest_block(side_high_hash, 2, genesis_ts + 6_000);
    let err = validate_block_protocol_only(
        &storage.blocks(),
        &protocol,
        &stale_side_child,
        &stale_side_child_w,
        2,
        &UtxoSet::default(),
    )
    .expect_err("side-chain block at or below its own ancestry MTP must be rejected");
    assert!(
        err.to_string().contains("median time-past"),
        "unexpected error: {err}"
    );
}
