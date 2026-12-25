//! Tests for BIP157 handler

use blvm_node::network::bip157_handler::{
    generate_cfilter_response, handle_getcfcheckpt_for_chain, handle_getcfheaders_for_chain,
    handle_getcfilters,
};
use blvm_node::network::filter_service::BlockFilterService;
use blvm_node::network::protocol::{
    GetCfcheckptMessage, GetCfheadersMessage, GetCfiltersMessage, ProtocolMessage,
};
use blvm_node::storage::Storage;
use blvm_protocol::{Block, BlockHeader, Transaction, TransactionOutput};
use std::sync::Arc;
use tempfile::TempDir;

fn create_test_filter_service() -> BlockFilterService {
    BlockFilterService::new()
}

fn create_test_storage() -> (TempDir, Arc<Storage>) {
    let temp_dir = TempDir::new().unwrap();
    let storage = Arc::new(Storage::new(temp_dir.path()).unwrap());
    (temp_dir, storage)
}

#[test]
fn test_handle_getcfilters_invalid_filter_type() {
    let filter_service = create_test_filter_service();
    let (_, storage) = create_test_storage();

    let request = GetCfiltersMessage {
        filter_type: 1, // Invalid (only 0 is supported)
        start_height: 0,
        stop_hash: [0u8; 32],
    };

    let result = handle_getcfilters(&request, &filter_service, Some(&storage));
    assert!(result.is_err());
    assert!(
        result
            .unwrap_err()
            .to_string()
            .contains("Unsupported filter type")
    );
}

#[test]
fn test_handle_getcfilters_valid_filter_type() {
    let filter_service = create_test_filter_service();
    let (_, storage) = create_test_storage();

    let request = GetCfiltersMessage {
        filter_type: 0, // Valid
        start_height: 0,
        stop_hash: [0u8; 32],
    };

    let result = handle_getcfilters(&request, &filter_service, Some(&storage));
    let responses = result.expect("empty chain has no filters");
    assert!(responses.is_empty());
}

#[test]
fn test_handle_getcfilters_no_storage() {
    let filter_service = create_test_filter_service();

    let request = GetCfiltersMessage {
        filter_type: 0,
        start_height: 0,
        stop_hash: [0u8; 32],
    };

    // Should return empty vec when no storage
    let result = handle_getcfilters(&request, &filter_service, None);
    assert!(result.is_ok());
    assert_eq!(result.unwrap().len(), 0);
}

#[test]
fn test_handle_getcfilters_uses_height_index_hash() {
    let filter_service = create_test_filter_service();
    let (_, storage) = create_test_storage();
    let block = Block {
        header: BlockHeader {
            version: 1,
            prev_block_hash: [0u8; 32],
            merkle_root: [0x11; 32],
            timestamp: 1_231_006_505,
            bits: 0x0f00ffff,
            nonce: 7,
        },
        transactions: vec![Transaction {
            version: 1,
            inputs: blvm_protocol::tx_inputs![],
            outputs: blvm_protocol::tx_outputs![TransactionOutput {
                value: 0,
                script_pubkey: vec![0x51],
            }],
            lock_time: 0,
        }]
        .into_boxed_slice(),
    };
    let block_hash = storage.blocks().get_block_hash(&block);
    storage.blocks().store_block(&block).unwrap();
    storage.blocks().store_height(0, &block_hash).unwrap();
    blvm_node::network::bip157_handler::persist_connected_basic_filter(&storage, &block_hash, 0)
        .unwrap();

    let request = GetCfiltersMessage {
        filter_type: 0,
        start_height: 0,
        stop_hash: block_hash,
    };
    let responses = handle_getcfilters(&request, &filter_service, Some(&storage)).unwrap();
    match responses.as_slice() {
        [ProtocolMessage::Cfilter(message)] => {
            assert_eq!(message.block_hash, block_hash);
            assert!(message.num_elements >= 1);
        }
        other => panic!("expected one cfilter, got {other:?}"),
    }
    assert!(storage.blocks().get_filter(&block_hash).unwrap().is_some());

    let again = handle_getcfilters(&request, &filter_service, Some(&storage)).unwrap();
    match again.as_slice() {
        [ProtocolMessage::Cfilter(message)] => assert_eq!(message.block_hash, block_hash),
        other => panic!("expected the cached cfilter, got {other:?}"),
    }
}

#[test]
fn test_handle_getcfilters_reads_wire_output_scripts() {
    let filter_service = create_test_filter_service();
    let (_, storage) = create_test_storage();
    let block = Block {
        header: BlockHeader {
            version: 1,
            prev_block_hash: [0u8; 32],
            merkle_root: [0x22; 32],
            timestamp: 1_231_006_505,
            bits: 0x0f00ffff,
            nonce: 8,
        },
        transactions: vec![Transaction {
            version: 1,
            inputs: blvm_protocol::tx_inputs![],
            outputs: blvm_protocol::tx_outputs![TransactionOutput {
                value: 1,
                script_pubkey: vec![0x51, 0x52],
            }],
            lock_time: 0,
        }]
        .into_boxed_slice(),
    };
    let block_hash = storage.blocks().get_block_hash(&block);
    let payload = blvm_protocol::serialization::serialize_block(&block);
    storage
        .blocks()
        .store_block_wire_bytes(&block, 0, &payload)
        .unwrap();
    storage.blocks().store_height(0, &block_hash).unwrap();
    blvm_node::network::bip157_handler::persist_connected_basic_filter(&storage, &block_hash, 0)
        .unwrap();
    let expected =
        blvm_protocol::bip158::build_block_filter(&block_hash, block.transactions.as_ref(), &[])
            .unwrap();

    let request = GetCfiltersMessage {
        filter_type: 0,
        start_height: 0,
        stop_hash: block_hash,
    };
    let responses = handle_getcfilters(&request, &filter_service, Some(&storage)).unwrap();
    match responses.as_slice() {
        [ProtocolMessage::Cfilter(message)] => {
            assert_eq!(message.block_hash, block_hash);
            assert_eq!(message.num_elements, expected.num_elements);
            assert_eq!(
                message.filter_data.as_slice(),
                expected.filter_data.as_slice()
            );
        }
        other => panic!("expected one cfilter, got {other:?}"),
    }
}

#[test]
fn test_handle_getcfheaders_invalid_filter_type() {
    let filter_service = create_test_filter_service();

    let request = GetCfheadersMessage {
        filter_type: 1, // Invalid
        start_height: 0,
        stop_hash: [0u8; 32],
    };

    let (_, storage) = create_test_storage();
    let result = handle_getcfheaders_for_chain(&request, &filter_service, Some(&storage));
    assert!(result.is_err());
    assert!(
        result
            .unwrap_err()
            .to_string()
            .contains("Unsupported filter type")
    );
}

#[test]
fn test_handle_getcfheaders_valid_filter_type() {
    let filter_service = create_test_filter_service();
    let (_, storage) = create_test_storage();

    let request = GetCfheadersMessage {
        filter_type: 0, // Valid
        start_height: 0,
        stop_hash: [0u8; 32],
    };

    let result = handle_getcfheaders_for_chain(&request, &filter_service, Some(&storage)).unwrap();
    assert!(result.is_none(), "unknown stop hash stays silent");
}

#[test]
fn test_handle_getcfcheckpt_invalid_filter_type() {
    let filter_service = create_test_filter_service();

    let request = GetCfcheckptMessage {
        filter_type: 1, // Invalid
        stop_hash: [0u8; 32],
    };

    let (_, storage) = create_test_storage();
    let result = handle_getcfcheckpt_for_chain(&request, &filter_service, Some(&storage));
    assert!(result.is_err());
    assert!(
        result
            .unwrap_err()
            .to_string()
            .contains("Unsupported filter type")
    );
}

#[test]
fn test_handle_getcfcheckpt_valid_filter_type() {
    let filter_service = create_test_filter_service();
    let (_, storage) = create_test_storage();

    let request = GetCfcheckptMessage {
        filter_type: 0, // Valid
        stop_hash: [0u8; 32],
    };

    let result = handle_getcfcheckpt_for_chain(&request, &filter_service, Some(&storage)).unwrap();
    assert!(result.is_none(), "unknown stop hash stays silent");
}

#[test]
fn test_generate_cfilter_response_invalid_filter_type() {
    let filter_service = create_test_filter_service();
    let block_hash = [0u8; 32];

    let result = generate_cfilter_response(block_hash, 1, &filter_service);
    assert!(result.is_err());
    assert!(
        result
            .unwrap_err()
            .to_string()
            .contains("Unsupported filter type")
    );
}

#[test]
fn test_generate_cfilter_response_valid_filter_type_no_filter() {
    let filter_service = create_test_filter_service();
    let block_hash = [0u8; 32];

    // Should error when filter not found (expected with empty service)
    let result = generate_cfilter_response(block_hash, 0, &filter_service);
    assert!(result.is_err());
    assert!(result.unwrap_err().to_string().contains("Filter not found"));
}

#[test]
fn test_getcfilters_message_structure() {
    let request = GetCfiltersMessage {
        filter_type: 0,
        start_height: 100,
        stop_hash: [1u8; 32],
    };

    assert_eq!(request.filter_type, 0);
    assert_eq!(request.start_height, 100);
    assert_eq!(request.stop_hash, [1u8; 32]);
}

#[test]
fn test_getcfheaders_message_structure() {
    let request = GetCfheadersMessage {
        filter_type: 0,
        start_height: 100,
        stop_hash: [1u8; 32],
    };

    assert_eq!(request.filter_type, 0);
    assert_eq!(request.start_height, 100);
    assert_eq!(request.stop_hash, [1u8; 32]);
}

#[test]
fn test_getcfcheckpt_message_structure() {
    let request = GetCfcheckptMessage {
        filter_type: 0,
        stop_hash: [1u8; 32],
    };

    assert_eq!(request.filter_type, 0);
    assert_eq!(request.stop_hash, [1u8; 32]);
}

#[test]
fn test_handle_getcfilters_unknown_stop_sends_nothing() {
    let filter_service = create_test_filter_service();
    let (_, storage) = create_test_storage();
    let request = GetCfiltersMessage {
        filter_type: 0,
        start_height: 0,
        stop_hash: [0xabu8; 32],
    };
    let responses = handle_getcfilters(&request, &filter_service, Some(&storage)).unwrap();
    assert!(responses.is_empty());
}

#[test]
fn test_handle_getcfilters_start_near_u32_max_does_not_panic() {
    let filter_service = create_test_filter_service();
    let (_, storage) = create_test_storage();
    let request = GetCfiltersMessage {
        filter_type: 0,
        start_height: u32::MAX - 1,
        stop_hash: [0xcdu8; 32],
    };
    let responses = handle_getcfilters(&request, &filter_service, Some(&storage)).unwrap();
    assert!(responses.is_empty());
}

#[test]
fn test_handle_getcfilters_span_of_1000_sends_nothing() {
    let filter_service = create_test_filter_service();
    let (_, storage) = create_test_storage();
    let stop_hash = [0xabu8; 32];
    storage
        .blocks()
        .store_hash_height(1000, &stop_hash)
        .unwrap();
    storage.blocks().store_height(1000, &stop_hash).unwrap();
    let request = GetCfiltersMessage {
        filter_type: 0,
        start_height: 0,
        stop_hash,
    };
    let responses = handle_getcfilters(&request, &filter_service, Some(&storage)).unwrap();
    assert!(responses.is_empty());
}

#[test]
fn test_handle_getcfheaders_genesis_previous_header_is_zero() {
    let filter_service = create_test_filter_service();
    let block = Block {
        header: BlockHeader {
            version: 1,
            prev_block_hash: [0u8; 32],
            merkle_root: [0x11; 32],
            timestamp: 1_231_006_505,
            bits: 0x0f00ffff,
            nonce: 7,
        },
        transactions: vec![Transaction {
            version: 1,
            inputs: blvm_protocol::tx_inputs![],
            outputs: blvm_protocol::tx_outputs![TransactionOutput {
                value: 0,
                script_pubkey: vec![0x51],
            }],
            lock_time: 0,
        }]
        .into_boxed_slice(),
    };
    let (_, storage) = create_test_storage();
    let block_hash = storage.blocks().get_block_hash(&block);
    storage.blocks().store_block(&block).unwrap();
    storage.blocks().store_height(0, &block_hash).unwrap();
    blvm_node::network::bip157_handler::persist_connected_basic_filter(&storage, &block_hash, 0)
        .unwrap();
    let request = GetCfheadersMessage {
        filter_type: 0,
        start_height: 0,
        stop_hash: block_hash,
    };
    let message = handle_getcfheaders_for_chain(&request, &filter_service, Some(&storage))
        .unwrap()
        .expect("known active stop");
    match message {
        ProtocolMessage::Cfheaders(cfheaders) => {
            assert_eq!(cfheaders.prev_header.filter_hash, [0u8; 32]);
            assert_eq!(cfheaders.filter_headers.len(), 1);
            assert_eq!(
                cfheaders.filter_headers[0],
                blvm_protocol::bip157::hash256(
                    storage
                        .blocks()
                        .get_filter(&block_hash)
                        .unwrap()
                        .unwrap()
                        .1
                        .as_slice()
                )
            );
        }
        other => panic!("expected cfheaders, got {other:?}"),
    }
}

#[test]
fn test_getcfilters_without_undo_includes_spent_scripts() {
    let filter_service = create_test_filter_service();
    let (_, storage) = create_test_storage();

    let genesis = Block {
        header: BlockHeader {
            version: 1,
            prev_block_hash: [0u8; 32],
            merkle_root: [0x11; 32],
            timestamp: 1_231_006_505,
            bits: 0x0f00ffff,
            nonce: 7,
        },
        transactions: vec![Transaction {
            version: 1,
            inputs: blvm_protocol::tx_inputs![],
            outputs: blvm_protocol::tx_outputs![TransactionOutput {
                value: 50,
                script_pubkey: vec![0x52],
            }],
            lock_time: 0,
        }]
        .into_boxed_slice(),
    };
    let genesis_hash = storage.blocks().get_block_hash(&genesis);
    let genesis_txid = blvm_protocol::block::calculate_tx_id(&genesis.transactions[0]);
    storage.blocks().store_block(&genesis).unwrap();
    storage.blocks().store_height(0, &genesis_hash).unwrap();
    storage.index_block(&genesis, &genesis_hash, 0).unwrap();
    blvm_node::network::bip157_handler::persist_connected_basic_filter(&storage, &genesis_hash, 0)
        .unwrap();

    let spend = Block {
        header: BlockHeader {
            version: 1,
            prev_block_hash: genesis_hash,
            merkle_root: [0x22; 32],
            timestamp: 1_231_006_506,
            bits: 0x0f00ffff,
            nonce: 8,
        },
        transactions: vec![
            Transaction {
                version: 1,
                inputs: blvm_protocol::tx_inputs![],
                outputs: blvm_protocol::tx_outputs![TransactionOutput {
                    value: 0,
                    script_pubkey: vec![0x51],
                }],
                lock_time: 0,
            },
            Transaction {
                version: 1,
                inputs: blvm_protocol::tx_inputs![blvm_protocol::TransactionInput {
                    prevout: blvm_protocol::OutPoint {
                        hash: genesis_txid,
                        index: 0,
                    },
                    script_sig: vec![],
                    sequence: 0xffffffff,
                }],
                outputs: blvm_protocol::tx_outputs![TransactionOutput {
                    value: 49,
                    script_pubkey: vec![0x51],
                }],
                lock_time: 0,
            },
        ]
        .into_boxed_slice(),
    };
    let spend_hash = storage.blocks().get_block_hash(&spend);
    storage.blocks().store_block(&spend).unwrap();
    storage.blocks().store_height(1, &spend_hash).unwrap();
    blvm_node::network::bip157_handler::persist_connected_basic_filter(&storage, &spend_hash, 1)
        .unwrap();

    let expected = blvm_protocol::bip158::build_block_filter(
        &spend_hash,
        spend.transactions.as_ref(),
        &[vec![0x52]],
    )
    .unwrap();
    let outputs_only =
        blvm_protocol::bip158::build_block_filter(&spend_hash, spend.transactions.as_ref(), &[])
            .unwrap();
    assert_ne!(
        expected.filter_data.as_slice(),
        outputs_only.filter_data.as_slice()
    );

    let request = GetCfiltersMessage {
        filter_type: 0,
        start_height: 1,
        stop_hash: spend_hash,
    };
    let responses = handle_getcfilters(&request, &filter_service, Some(&storage)).unwrap();
    match responses.as_slice() {
        [ProtocolMessage::Cfilter(message)] => {
            assert_eq!(
                message.filter_data.as_slice(),
                expected.filter_data.as_slice()
            );
        }
        other => panic!("expected one cfilter, got {other:?}"),
    }

    let headers = handle_getcfheaders_for_chain(
        &GetCfheadersMessage {
            filter_type: 0,
            start_height: 1,
            stop_hash: spend_hash,
        },
        &filter_service,
        Some(&storage),
    )
    .unwrap()
    .expect("active stop");
    match headers {
        ProtocolMessage::Cfheaders(msg) => {
            assert_eq!(msg.filter_headers.len(), 1);
            assert_eq!(
                msg.filter_headers[0],
                blvm_protocol::bip157::hash256(expected.filter_data.as_slice())
            );
        }
        other => panic!("expected cfheaders, got {other:?}"),
    }
}

#[test]
fn test_getcfilters_without_undo_or_txindex_walks_ancestors() {
    let filter_service = create_test_filter_service();
    let (_, storage) = create_test_storage();

    let genesis = Block {
        header: BlockHeader {
            version: 1,
            prev_block_hash: [0u8; 32],
            merkle_root: [0x11; 32],
            timestamp: 1_231_006_505,
            bits: 0x0f00ffff,
            nonce: 7,
        },
        transactions: vec![Transaction {
            version: 1,
            inputs: blvm_protocol::tx_inputs![],
            outputs: blvm_protocol::tx_outputs![TransactionOutput {
                value: 50,
                script_pubkey: vec![0x52],
            }],
            lock_time: 0,
        }]
        .into_boxed_slice(),
    };
    let genesis_hash = storage.blocks().get_block_hash(&genesis);
    let genesis_txid = blvm_protocol::block::calculate_tx_id(&genesis.transactions[0]);
    storage.blocks().store_block(&genesis).unwrap();
    storage.blocks().store_height(0, &genesis_hash).unwrap();
    blvm_node::network::bip157_handler::persist_connected_basic_filter(&storage, &genesis_hash, 0)
        .unwrap();

    let spend = Block {
        header: BlockHeader {
            version: 1,
            prev_block_hash: genesis_hash,
            merkle_root: [0x22; 32],
            timestamp: 1_231_006_506,
            bits: 0x0f00ffff,
            nonce: 8,
        },
        transactions: vec![
            Transaction {
                version: 1,
                inputs: blvm_protocol::tx_inputs![],
                outputs: blvm_protocol::tx_outputs![TransactionOutput {
                    value: 0,
                    script_pubkey: vec![0x51],
                }],
                lock_time: 0,
            },
            Transaction {
                version: 1,
                inputs: blvm_protocol::tx_inputs![blvm_protocol::TransactionInput {
                    prevout: blvm_protocol::OutPoint {
                        hash: genesis_txid,
                        index: 0,
                    },
                    script_sig: vec![],
                    sequence: 0xffffffff,
                }],
                outputs: blvm_protocol::tx_outputs![TransactionOutput {
                    value: 49,
                    script_pubkey: vec![0x51],
                }],
                lock_time: 0,
            },
        ]
        .into_boxed_slice(),
    };
    let spend_hash = storage.blocks().get_block_hash(&spend);
    storage.blocks().store_block(&spend).unwrap();
    storage.blocks().store_height(1, &spend_hash).unwrap();
    blvm_node::network::bip157_handler::persist_connected_basic_filter(&storage, &spend_hash, 1)
        .unwrap();

    let expected = blvm_protocol::bip158::build_block_filter(
        &spend_hash,
        spend.transactions.as_ref(),
        &[vec![0x52]],
    )
    .unwrap();

    let request = GetCfiltersMessage {
        filter_type: 0,
        start_height: 1,
        stop_hash: spend_hash,
    };
    let responses = handle_getcfilters(&request, &filter_service, Some(&storage)).unwrap();
    match responses.as_slice() {
        [ProtocolMessage::Cfilter(message)] => {
            assert_eq!(
                message.filter_data.as_slice(),
                expected.filter_data.as_slice()
            );
        }
        other => panic!("expected one cfilter, got {other:?}"),
    }
}
