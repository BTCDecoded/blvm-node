use super::*;
use crate::network::inventory::{MSG_TX, MSG_WITNESS_TX};
use crate::network::peer::Peer;
use crate::network::protocol::{
    FeeFilterMessage, GetDataMessage, HeadersMessage, InvMessage, InventoryVector,
};
use crate::network::transport::TransportAddr;
use crate::node::mempool::MempoolManager;
use crate::storage::Storage;
use blvm_protocol::constants::SEQUENCE_FINAL;
use blvm_protocol::network::PeerState;
use blvm_protocol::opcodes::OP_1;
use blvm_protocol::{
    BitcoinProtocolEngine, BlockHeader, OutPoint, ProtocolVersion, Transaction, TransactionInput,
    TransactionOutput, UTXO, UtxoSet,
};
use std::sync::Arc;

#[test]
fn easy_self_target_does_not_meet_the_next_height() {
    let parent_time = 1_600_000_000u64;
    let mut header = BlockHeader {
        version: 4,
        prev_block_hash: [1u8; 32],
        merkle_root: [2u8; 32],
        timestamp: parent_time + 1,
        bits: 0x207fffff,
        nonce: 0,
    };
    while !blvm_protocol::pow::check_proof_of_work(&header).unwrap_or(false) {
        header.nonce = header.nonce.wrapping_add(1);
        if header.nonce == 0 {
            panic!("easy target never met");
        }
    }
    let ancestor = |h: u64| {
        if h == 100 {
            Some((0x1d00ffffu64, parent_time))
        } else {
            None
        }
    };
    assert!(!crate::network::header_work::header_meets_required_work(
        &header,
        101,
        blvm_protocol::types::Network::Mainnet,
        &ancestor,
        None,
    ));
}

struct Wired {
    manager: NetworkManager,
    peer: SocketAddr,
    incoming: tokio::sync::mpsc::Receiver<Vec<u8>>,
    storage: Arc<Storage>,
    mempool: Arc<MempoolManager>,
    _dir: tempfile::TempDir,
}

static HEADER_GATE_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

struct HeaderGateGuard {
    _lock: tokio::sync::MutexGuard<'static, ()>,
}

impl HeaderGateGuard {
    async fn open() -> Self {
        let lock = HEADER_GATE_LOCK.lock().await;
        crate::node::parallel_ibd::set_unsolicited_headers_open(true);
        crate::node::parallel_ibd::PARALLEL_IBD_SESSION_ACTIVE
            .store(false, std::sync::atomic::Ordering::Release);
        Self { _lock: lock }
    }

    async fn closed() -> Self {
        let lock = HEADER_GATE_LOCK.lock().await;
        crate::node::parallel_ibd::set_unsolicited_headers_open(false);
        crate::node::parallel_ibd::PARALLEL_IBD_SESSION_ACTIVE
            .store(false, std::sync::atomic::Ordering::Release);
        Self { _lock: lock }
    }
}

impl Drop for HeaderGateGuard {
    fn drop(&mut self) {
        crate::node::parallel_ibd::set_unsolicited_headers_open(true);
        crate::node::parallel_ibd::PARALLEL_IBD_SESSION_ACTIVE
            .store(false, std::sync::atomic::Ordering::Release);
    }
}

async fn wired() -> Wired {
    let dir = tempfile::TempDir::new().unwrap();
    let storage = Arc::new(Storage::new(dir.path()).unwrap());
    let mempool = Arc::new(MempoolManager::new());
    let protocol = Arc::new(BitcoinProtocolEngine::new(ProtocolVersion::Regtest).unwrap());
    let listen: SocketAddr = "127.0.0.1:0".parse().unwrap();
    let manager = crate::network::NetworkManager::new(listen).with_dependencies(
        protocol,
        Arc::clone(&storage),
        Arc::clone(&mempool),
    );
    let peer: SocketAddr = "127.0.0.1:18444".parse().unwrap();
    let (peer_conn, incoming) = Peer::pair_for_testing(peer);
    manager
        .peer_manager_mutex()
        .lock()
        .await
        .add_peer(TransportAddr::Tcp(peer), peer_conn)
        .unwrap();
    let mut state = PeerState::new();
    state.version = 70015;
    state.handshake_complete = true;
    manager.peer_states().write().await.insert(peer, state);
    Wired {
        manager,
        peer,
        incoming,
        storage,
        mempool,
        _dir: dir,
    }
}

#[tokio::test]
async fn tx_block_and_getdata_before_verack_are_ignored() {
    use crate::network::inventory::MSG_TX;
    use crate::network::protocol::{BlockMessage, TxMessage};
    use blvm_protocol::Block;

    let mut node = wired().await;
    {
        let mut states = node.manager.peer_states().write().await;
        states.get_mut(&node.peer).unwrap().handshake_complete = false;
    }
    let _ = node.manager.process_pending_messages().await.unwrap();
    let tx = ProtocolMessage::Tx(TxMessage {
        transaction: spend(
            blvm_protocol::OutPoint {
                hash: [3u8; 32],
                index: 0,
            },
            1000,
        ),
        witnesses: Vec::new(),
    });
    node.manager
        .dispatch_protocol_message(node.peer, &tx, vec![1])
        .await
        .unwrap();
    assert_eq!(node.manager.process_pending_messages().await.unwrap(), 0);
    let getdata = ProtocolMessage::GetData(GetDataMessage {
        inventory: vec![InventoryVector {
            inv_type: MSG_TX,
            hash: [9u8; 32],
        }],
    });
    node.manager
        .dispatch_protocol_message(node.peer, &getdata, Vec::new())
        .await
        .unwrap();
    assert!(node.incoming.try_recv().is_err());
    let block = Block {
        header: BlockHeader {
            version: 4,
            prev_block_hash: [0u8; 32],
            merkle_root: [5u8; 32],
            timestamp: 1_700_000_011,
            bits: 0x207fffff,
            nonce: 4,
        },
        transactions: vec![spend(
            blvm_protocol::OutPoint {
                hash: [8u8; 32],
                index: 0,
            },
            1000,
        )]
        .into(),
    };
    let mut frame = vec![0u8; 28];
    frame[16..20].copy_from_slice(&4u32.to_le_bytes());
    node.manager
        .handle_block_wire_message(
            node.peer,
            BlockMessage {
                block,
                witnesses: Vec::new(),
            },
            frame,
        )
        .await
        .unwrap();
    assert!(node.manager.try_recv_block().is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unsolicited_blocks_stop_at_the_in_flight_window() {
    use crate::network::protocol::BlockMessage;
    use blvm_protocol::Block;

    let node = wired().await;
    for nonce in 0..17u64 {
        let block = Block {
            header: BlockHeader {
                version: 4,
                prev_block_hash: [0u8; 32],
                merkle_root: [5u8; 32],
                timestamp: 1_700_000_011,
                bits: 0x207fffff,
                nonce,
            },
            transactions: vec![spend(
                blvm_protocol::OutPoint {
                    hash: [8u8; 32],
                    index: nonce as u32,
                },
                1000,
            )]
            .into(),
        };
        let mut frame = vec![0u8; 28];
        frame[16..20].copy_from_slice(&4u32.to_le_bytes());
        node.manager
            .handle_block_wire_message(
                node.peer,
                BlockMessage {
                    block,
                    witnesses: Vec::new(),
                },
                frame,
            )
            .await
            .unwrap();
    }
    let mut queued = Vec::new();
    while let Some(block) = node.manager.try_recv_block() {
        queued.push(block);
    }
    assert_eq!(
        queued.len(),
        16,
        "17 unsolicited blocks must leave 16 queued"
    );

    node.manager.queue_block(b"compact-completion".to_vec());
    assert_eq!(
        node.manager.try_recv_block().as_deref(),
        Some(b"compact-completion".as_slice()),
        "a direct queue_block must still append"
    );

    let requested = Block {
        header: BlockHeader {
            version: 4,
            prev_block_hash: [1u8; 32],
            merkle_root: [9u8; 32],
            timestamp: 1_700_000_099,
            bits: 0x207fffff,
            nonce: 99,
        },
        transactions: vec![spend(
            blvm_protocol::OutPoint {
                hash: [4u8; 32],
                index: 0,
            },
            1000,
        )]
        .into(),
    };
    let hash = block_hash_from_header(&requested.header);
    let mut waiting = node.manager.register_block_request(node.peer, hash);
    for nonce in 0..16u64 {
        let block = Block {
            header: BlockHeader {
                version: 4,
                prev_block_hash: [2u8; 32],
                merkle_root: [6u8; 32],
                timestamp: 1_700_000_200,
                bits: 0x207fffff,
                nonce,
            },
            transactions: vec![spend(
                blvm_protocol::OutPoint {
                    hash: [7u8; 32],
                    index: nonce as u32,
                },
                1000,
            )]
            .into(),
        };
        let mut frame = vec![0u8; 28];
        frame[16..20].copy_from_slice(&4u32.to_le_bytes());
        node.manager
            .handle_block_wire_message(
                node.peer,
                BlockMessage {
                    block,
                    witnesses: Vec::new(),
                },
                frame,
            )
            .await
            .unwrap();
    }
    let mut frame = vec![0u8; 28];
    frame[16..20].copy_from_slice(&4u32.to_le_bytes());
    node.manager
        .handle_block_wire_message(
            node.peer,
            BlockMessage {
                block: requested,
                witnesses: Vec::new(),
            },
            frame,
        )
        .await
        .unwrap();
    assert!(
        waiting.try_recv().is_ok(),
        "a requested block must not be dropped when the unsolicited queue is full"
    );
    let mut still_queued = 0;
    while node.manager.try_recv_block().is_some() {
        still_queued += 1;
    }
    assert_eq!(still_queued, 16);
}

fn spend(prevout: OutPoint, value: i64) -> Transaction {
    Transaction {
        version: 1,
        inputs: vec![TransactionInput {
            prevout,
            script_sig: Vec::new(),
            sequence: SEQUENCE_FINAL as u64,
        }]
        .into(),
        outputs: vec![TransactionOutput {
            value,
            script_pubkey: vec![OP_1],
        }]
        .into(),
        lock_time: 0,
    }
}

#[tokio::test]
async fn peer_at_ten_sat_per_vb_is_not_offered_a_one_sat_transaction() {
    use blvm_protocol::block::calculate_tx_id;
    use blvm_protocol::segwit::transaction_weight_from_stacks;

    let mut node = wired().await;
    let mut policy = crate::config::mempool::MempoolPolicyConfig::default();
    policy.require_standard = false;
    policy.min_tx_fee = 0;
    policy.min_relay_fee_rate = 1;
    node.mempool.set_policy_config(Some(policy));
    let cheap_prev = OutPoint {
        hash: [1u8; 32],
        index: 0,
    };
    let rich_prev = OutPoint {
        hash: [2u8; 32],
        index: 0,
    };
    let mut cheap = spend(cheap_prev, 50_000);
    let mut rich = spend(rich_prev, 50_000);
    cheap.inputs[0].script_sig = vec![OP_1];
    rich.inputs[0].script_sig = vec![OP_1];
    let vsize = transaction_weight_from_stacks(&cheap, None)
        .unwrap()
        .div_ceil(4)
        .max(1) as i64;
    cheap.outputs[0].value = 50_000;
    rich.outputs[0].value = 50_000;
    let mut set = UtxoSet::default();
    for (prev, extra) in [(cheap_prev, vsize), (rich_prev, vsize * 20)] {
        let utxo = UTXO {
            value: 50_000 + extra,
            script_pubkey: vec![OP_1].into(),
            height: 1,
            is_coinbase: false,
        };
        set.insert(prev, Arc::new(utxo));
    }
    node.mempool
        .set_utxo_set_arc(Arc::new(tokio::sync::Mutex::new(set)));
    assert!(node.mempool.add_transaction(cheap.clone()).unwrap());
    assert!(node.mempool.add_transaction(rich.clone()).unwrap());
    node.manager
        .dispatch_protocol_message(
            node.peer,
            &ProtocolMessage::FeeFilter(FeeFilterMessage { feerate: 10_000 }),
            Vec::new(),
        )
        .await
        .unwrap();
    node.manager
        .dispatch_protocol_message(node.peer, &ProtocolMessage::MemPool, Vec::new())
        .await
        .unwrap();
    let bytes = node.incoming.recv().await.unwrap();
    let parsed = ProtocolParser::parse_message(&bytes).unwrap();
    let ProtocolMessage::Inv(InvMessage { inventory }) = parsed else {
        panic!("mempool reply was not an inv");
    };
    let cheap_id = calculate_tx_id(&cheap);
    let rich_id = calculate_tx_id(&rich);
    assert!(
        inventory
            .iter()
            .any(|item| { item.hash == rich_id && item.inv_type == MSG_WITNESS_TX })
    );
    assert!(inventory.iter().all(|item| item.hash != cheap_id));
}

#[tokio::test]
async fn unknown_transaction_inv_produces_one_getdata() {
    let mut node = wired().await;
    let hash = [9u8; 32];
    node.manager
        .dispatch_protocol_message(
            node.peer,
            &ProtocolMessage::Inv(InvMessage {
                inventory: vec![InventoryVector {
                    inv_type: MSG_TX,
                    hash,
                }],
            }),
            Vec::new(),
        )
        .await
        .unwrap();
    let bytes = node.incoming.recv().await.unwrap();
    let parsed = ProtocolParser::parse_message(&bytes).unwrap();
    let ProtocolMessage::GetData(GetDataMessage { inventory }) = parsed else {
        panic!("inv reply was not getdata");
    };
    assert_eq!(inventory.len(), 1);
    assert_eq!(inventory[0].inv_type, MSG_WITNESS_TX);
    assert_eq!(inventory[0].hash, hash);
}

fn numbered_hash(n: u16) -> [u8; 32] {
    let mut hash = [0u8; 32];
    hash[0] = (n >> 8) as u8;
    hash[1] = n as u8;
    hash
}

#[tokio::test]
async fn a_peer_holds_one_hundred_requests_and_notfound_releases_the_next() {
    use crate::network::inventory::MSG_WITNESS_TX;
    use crate::network::protocol::NotFoundMessage;
    use crate::network::tx_inflight::MAX_PEER_IN_FLIGHT;

    let mut node = wired().await;
    let inventory: Vec<_> = (0..=MAX_PEER_IN_FLIGHT as u16)
        .map(|n| InventoryVector {
            inv_type: MSG_TX,
            hash: numbered_hash(n),
        })
        .collect();
    node.manager
        .dispatch_protocol_message(
            node.peer,
            &ProtocolMessage::Inv(InvMessage { inventory }),
            Vec::new(),
        )
        .await
        .unwrap();
    let bytes = node.incoming.recv().await.unwrap();
    let ProtocolMessage::GetData(GetDataMessage { inventory }) =
        ProtocolParser::parse_message(&bytes).unwrap()
    else {
        panic!("inv reply was not getdata");
    };
    assert_eq!(inventory.len(), MAX_PEER_IN_FLIGHT);
    assert!(inventory.iter().all(|item| item.inv_type == MSG_WITNESS_TX));
    assert!(
        inventory
            .iter()
            .all(|item| item.hash != numbered_hash(MAX_PEER_IN_FLIGHT as u16))
    );
    node.manager
        .dispatch_protocol_message(
            node.peer,
            &ProtocolMessage::NotFound(NotFoundMessage {
                inventory: vec![InventoryVector {
                    inv_type: MSG_WITNESS_TX,
                    hash: numbered_hash(0),
                }],
            }),
            Vec::new(),
        )
        .await
        .unwrap();
    let bytes = node.incoming.recv().await.unwrap();
    let ProtocolMessage::GetData(GetDataMessage { inventory }) =
        ProtocolParser::parse_message(&bytes).unwrap()
    else {
        panic!("notfound follow-up was not getdata");
    };
    assert_eq!(inventory.len(), 1);
    assert_eq!(inventory[0].hash, numbered_hash(MAX_PEER_IN_FLIGHT as u16));
    assert_eq!(inventory[0].inv_type, MSG_WITNESS_TX);
}

#[tokio::test]
async fn a_hash_already_requested_is_not_requested_again() {
    let mut node = wired().await;
    let first = [7u8; 32];
    let second = [8u8; 32];
    node.manager
        .dispatch_protocol_message(
            node.peer,
            &ProtocolMessage::Inv(InvMessage {
                inventory: vec![InventoryVector {
                    inv_type: MSG_TX,
                    hash: first,
                }],
            }),
            Vec::new(),
        )
        .await
        .unwrap();
    let _ = node.incoming.recv().await.unwrap();
    node.manager
        .dispatch_protocol_message(
            node.peer,
            &ProtocolMessage::Inv(InvMessage {
                inventory: vec![
                    InventoryVector {
                        inv_type: MSG_TX,
                        hash: first,
                    },
                    InventoryVector {
                        inv_type: MSG_WITNESS_TX,
                        hash: second,
                    },
                ],
            }),
            Vec::new(),
        )
        .await
        .unwrap();
    let bytes = node.incoming.recv().await.unwrap();
    let ProtocolMessage::GetData(GetDataMessage { inventory }) =
        ProtocolParser::parse_message(&bytes).unwrap()
    else {
        panic!("second inv reply was not getdata");
    };
    assert_eq!(inventory.len(), 1);
    assert_eq!(inventory[0].hash, second);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_transaction_and_a_block_notfound_do_not_share_the_set() {
    use crate::network::inventory::MSG_BLOCK;
    use crate::network::protocol::{NotFoundMessage, TxMessage};

    let mut node = wired().await;
    let tx = spend(
        OutPoint {
            hash: [3u8; 32],
            index: 0,
        },
        1_000,
    );
    let txid = blvm_protocol::block::calculate_tx_id(&tx);
    node.manager
        .dispatch_protocol_message(
            node.peer,
            &ProtocolMessage::Inv(InvMessage {
                inventory: vec![InventoryVector {
                    inv_type: MSG_TX,
                    hash: txid,
                }],
            }),
            Vec::new(),
        )
        .await
        .unwrap();
    let _ = node.incoming.recv().await.unwrap();
    node.manager
        .dispatch_protocol_message(
            node.peer,
            &ProtocolMessage::NotFound(NotFoundMessage {
                inventory: vec![InventoryVector {
                    inv_type: MSG_BLOCK,
                    hash: txid,
                }],
            }),
            Vec::new(),
        )
        .await
        .unwrap();
    let other = [6u8; 32];
    node.manager
        .dispatch_protocol_message(
            node.peer,
            &ProtocolMessage::Inv(InvMessage {
                inventory: vec![
                    InventoryVector {
                        inv_type: MSG_TX,
                        hash: txid,
                    },
                    InventoryVector {
                        inv_type: MSG_TX,
                        hash: other,
                    },
                ],
            }),
            Vec::new(),
        )
        .await
        .unwrap();
    let bytes = node.incoming.recv().await.unwrap();
    let ProtocolMessage::GetData(GetDataMessage { inventory }) =
        ProtocolParser::parse_message(&bytes).unwrap()
    else {
        panic!("inv after block notfound was not getdata");
    };
    assert_eq!(inventory.len(), 1);
    assert_eq!(inventory[0].hash, other);
    node.manager
        .dispatch_protocol_message(
            node.peer,
            &ProtocolMessage::Tx(TxMessage {
                transaction: tx,
                witnesses: Vec::new(),
            }),
            Vec::new(),
        )
        .await
        .unwrap();
    node.manager
        .dispatch_protocol_message(
            node.peer,
            &ProtocolMessage::Inv(InvMessage {
                inventory: vec![InventoryVector {
                    inv_type: MSG_TX,
                    hash: txid,
                }],
            }),
            Vec::new(),
        )
        .await
        .unwrap();
    let bytes = node.incoming.recv().await.unwrap();
    let ProtocolMessage::GetData(GetDataMessage { inventory }) =
        ProtocolParser::parse_message(&bytes).unwrap()
    else {
        panic!("inv after tx was not getdata");
    };
    assert_eq!(inventory.len(), 1);
    assert_eq!(inventory[0].hash, txid);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unsolicited_header_on_the_tip_extends_the_header_chain() {
    let _gate = HeaderGateGuard::open().await;
    let node = wired().await;
    let genesis = BlockHeader {
        version: 4,
        prev_block_hash: [0u8; 32],
        merkle_root: [2u8; 32],
        timestamp: 1_500_000_000,
        bits: 0x207fffff,
        nonce: 0,
    };
    node.storage.chain().initialize(&genesis).unwrap();
    let tip = node.storage.chain().get_tip_hash().unwrap().unwrap();
    node.storage.blocks().store_header(&tip, &genesis).unwrap();
    node.storage.blocks().store_height(0, &tip).unwrap();
    let child = BlockHeader {
        version: 4,
        prev_block_hash: tip,
        merkle_root: [3u8; 32],
        timestamp: 1_500_000_001,
        bits: 0x207fffff,
        nonce: 1,
    };
    node.manager
        .dispatch_protocol_message(
            node.peer,
            &ProtocolMessage::Headers(HeadersMessage {
                headers: vec![child],
            }),
            Vec::new(),
        )
        .await
        .unwrap();
    assert_eq!(
        node.storage.blocks().highest_stored_height().unwrap(),
        Some(1)
    );
    node.manager
        .dispatch_protocol_message(node.peer, &ProtocolMessage::SendHeaders, Vec::new())
        .await
        .unwrap();
    let states = node.manager.peer_states().read().await;
    assert!(states.get(&node.peer).unwrap().prefer_headers);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mainnet_unsolicited_headers_do_not_persist_before_the_work_floor() {
    let _gate = HeaderGateGuard::open().await;
    let dir = tempfile::TempDir::new().unwrap();
    let storage = Arc::new(Storage::new(dir.path()).unwrap());
    let mempool = Arc::new(MempoolManager::new());
    let protocol = Arc::new(BitcoinProtocolEngine::new(ProtocolVersion::BitcoinV1).unwrap());
    let listen: SocketAddr = "127.0.0.1:0".parse().unwrap();
    let manager = crate::network::NetworkManager::new(listen).with_dependencies(
        protocol,
        Arc::clone(&storage),
        mempool,
    );
    let genesis = BlockHeader {
        version: 4,
        prev_block_hash: [0u8; 32],
        merkle_root: [2u8; 32],
        timestamp: 1_500_000_000,
        bits: 0x207fffff,
        nonce: 0,
    };
    storage.chain().initialize(&genesis).unwrap();
    let tip = storage.chain().get_tip_hash().unwrap().unwrap();
    storage.blocks().store_header(&tip, &genesis).unwrap();
    storage.blocks().store_height(0, &tip).unwrap();
    assert!(!manager.unsolicited_headers_may_persist());

    let peer: SocketAddr = "127.0.0.1:18445".parse().unwrap();
    let (peer_conn, _incoming) = Peer::pair_for_testing(peer);
    manager
        .peer_manager_mutex()
        .lock()
        .await
        .add_peer(TransportAddr::Tcp(peer), peer_conn)
        .unwrap();
    let mut state = PeerState::new();
    state.version = 70015;
    state.handshake_complete = true;
    manager.peer_states().write().await.insert(peer, state);
    let child = BlockHeader {
        version: 4,
        prev_block_hash: tip,
        merkle_root: [3u8; 32],
        timestamp: 1_500_000_001,
        bits: 0x207fffff,
        nonce: 1,
    };
    manager
        .dispatch_protocol_message(
            peer,
            &ProtocolMessage::Headers(HeadersMessage {
                headers: vec![child],
            }),
            Vec::new(),
        )
        .await
        .unwrap();
    assert_eq!(storage.blocks().highest_stored_height().unwrap(), Some(0));
    assert_eq!(storage.blocks().get_hash_by_height(1).unwrap(), None);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_historical_one_block_getdata_is_refused_when_ibd_serving_is_exhausted() {
    use crate::network::inventory::MSG_BLOCK;
    let mut node = wired().await;
    let block = serve_fixture_block(vec![fixture_spend(4)]);
    let hash = node.storage.blocks().get_block_hash(&block);
    node.storage.blocks().store_block(&block).unwrap();
    node.storage.blocks().store_height(1, &hash).unwrap();
    node.storage.blocks().store_witness(&hash, &[]).unwrap();
    node.storage
        .chain()
        .cache_block_chainwork(&block.header.prev_block_hash, &block.header, 0)
        .unwrap();
    node.storage
        .chain()
        .update_tip(&hash, &block.header, 20)
        .unwrap();
    node.manager
        .ibd_protection()
        .record_bandwidth(node.peer, 50 * 1024 * 1024 * 1024)
        .await;
    node.manager
        .dispatch_protocol_message(
            node.peer,
            &ProtocolMessage::GetData(GetDataMessage {
                inventory: vec![InventoryVector {
                    inv_type: MSG_BLOCK,
                    hash,
                }],
            }),
            Vec::new(),
        )
        .await
        .unwrap();
    let bytes = node.incoming.recv().await.unwrap();
    match ProtocolParser::parse_message(&bytes).unwrap() {
        ProtocolMessage::NotFound(_) => {}
        other => panic!("expected notfound for historical getdata, got {other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_deep_getblocktxn_fallback_is_refused_when_ibd_serving_is_exhausted() {
    let mut node = wired().await;
    let block = serve_fixture_block(vec![fixture_spend(5)]);
    let hash = node.storage.blocks().get_block_hash(&block);
    node.storage.blocks().store_block(&block).unwrap();
    node.storage.blocks().store_height(1, &hash).unwrap();
    node.storage
        .chain()
        .cache_block_chainwork(&block.header.prev_block_hash, &block.header, 0)
        .unwrap();
    node.storage
        .chain()
        .update_tip(&hash, &block.header, 20)
        .unwrap();
    node.manager
        .ibd_protection()
        .record_bandwidth(node.peer, 50 * 1024 * 1024 * 1024)
        .await;
    node.manager
        .handle_getblocktxn(
            node.peer,
            &crate::network::protocol::GetBlockTxnMessage {
                block_hash: hash,
                indices: vec![0],
            },
        )
        .await
        .unwrap();
    assert!(node.incoming.try_recv().is_err());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn empty_getblocktxn_disconnects_the_peer() {
    let node = wired().await;
    let err = node
        .manager
        .dispatch_protocol_message(
            node.peer,
            &ProtocolMessage::GetBlockTxn(crate::network::protocol::GetBlockTxnMessage {
                block_hash: [7u8; 32],
                indices: vec![],
            }),
            Vec::new(),
        )
        .await
        .unwrap_err();
    assert!(err.to_string().contains("no indices"), "{err}");
    node.manager.process_pending_messages().await.unwrap();
    assert!(
        node.manager
            .peer_manager_mutex()
            .lock()
            .await
            .get_peer(&TransportAddr::Tcp(node.peer))
            .is_none()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn closed_header_window_refuses_a_regtest_header_that_would_otherwise_persist() {
    let _gate = HeaderGateGuard::closed().await;
    let (node, tip, _) = unsolicited_genesis().await;
    let child = BlockHeader {
        version: 4,
        prev_block_hash: tip,
        merkle_root: [3u8; 32],
        timestamp: 1_500_000_001,
        bits: 0x207fffff,
        nonce: 1,
    };
    assert!(!node.manager.unsolicited_headers_may_persist());
    node.manager
        .dispatch_protocol_message(
            node.peer,
            &ProtocolMessage::Headers(HeadersMessage {
                headers: vec![child],
            }),
            Vec::new(),
        )
        .await
        .unwrap();
    assert_eq!(
        node.storage.blocks().highest_stored_height().unwrap(),
        Some(0)
    );
    assert_eq!(node.storage.blocks().get_hash_by_height(1).unwrap(), None);
}

#[test]
fn persist_gate_refuses_while_a_parallel_ibd_session_is_active() {
    let src = include_str!("wire_dispatch.rs");
    let body = src
        .split("fn unsolicited_headers_may_persist")
        .nth(1)
        .expect("unsolicited_headers_may_persist");
    let body = body
        .split("pub(crate) async fn handle_getblocktxn")
        .next()
        .unwrap();
    assert!(
        body.contains("PARALLEL_IBD_SESSION_ACTIVE"),
        "unsolicited persist must stay closed while IBD owns header storage"
    );
    assert!(
        body.contains("UNSOLICITED_HEADERS_OPEN"),
        "unsolicited persist must stay closed until the startup window opens"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_tip_block_getdata_is_still_served_when_ibd_serving_is_exhausted() {
    use crate::network::inventory::MSG_BLOCK;
    let mut node = wired().await;
    let block = serve_fixture_block(vec![fixture_spend(6)]);
    let hash = node.storage.blocks().get_block_hash(&block);
    node.storage.blocks().store_block(&block).unwrap();
    node.storage.blocks().store_height(20, &hash).unwrap();
    node.storage.blocks().store_witness(&hash, &[]).unwrap();
    node.storage
        .chain()
        .cache_block_chainwork(&block.header.prev_block_hash, &block.header, 0)
        .unwrap();
    node.storage
        .chain()
        .update_tip(&hash, &block.header, 20)
        .unwrap();
    node.manager
        .ibd_protection()
        .record_bandwidth(node.peer, 50 * 1024 * 1024 * 1024)
        .await;
    node.manager
        .dispatch_protocol_message(
            node.peer,
            &ProtocolMessage::GetData(GetDataMessage {
                inventory: vec![InventoryVector {
                    inv_type: MSG_BLOCK,
                    hash,
                }],
            }),
            Vec::new(),
        )
        .await
        .unwrap();
    let bytes = node.incoming.recv().await.unwrap();
    match ProtocolParser::parse_message(&bytes).unwrap() {
        ProtocolMessage::Block(_) => {}
        other => panic!("expected tip block, got {other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn getblocktxn_at_depth_ten_is_served_when_ibd_serving_is_exhausted() {
    let mut node = wired().await;
    let block = serve_fixture_block(vec![fixture_spend(7)]);
    let hash = node.storage.blocks().get_block_hash(&block);
    node.storage.blocks().store_block(&block).unwrap();
    node.storage.blocks().store_height(10, &hash).unwrap();
    node.storage
        .blocks()
        .store_witness(&hash, &[vec![vec![vec![0x09]]]])
        .unwrap();
    node.storage
        .chain()
        .cache_block_chainwork(&block.header.prev_block_hash, &block.header, 0)
        .unwrap();
    node.storage
        .chain()
        .update_tip(&hash, &block.header, 20)
        .unwrap();
    node.manager
        .ibd_protection()
        .record_bandwidth(node.peer, 50 * 1024 * 1024 * 1024)
        .await;
    node.manager
        .dispatch_protocol_message(
            node.peer,
            &ProtocolMessage::GetBlockTxn(crate::network::protocol::GetBlockTxnMessage {
                block_hash: hash,
                indices: vec![0],
            }),
            Vec::new(),
        )
        .await
        .unwrap();
    let bytes = node.incoming.recv().await.unwrap();
    match ProtocolParser::parse_message(&bytes).unwrap() {
        ProtocolMessage::BlockTxn(_) => {}
        other => panic!("expected blocktxn at depth 10, got {other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn getblocktxn_at_depth_eleven_is_refused_when_ibd_serving_is_exhausted() {
    let mut node = wired().await;
    let block = serve_fixture_block(vec![fixture_spend(8)]);
    let hash = node.storage.blocks().get_block_hash(&block);
    node.storage.blocks().store_block(&block).unwrap();
    node.storage.blocks().store_height(9, &hash).unwrap();
    node.storage
        .blocks()
        .store_witness(&hash, &[vec![vec![vec![0x09]]]])
        .unwrap();
    node.storage
        .chain()
        .cache_block_chainwork(&block.header.prev_block_hash, &block.header, 0)
        .unwrap();
    node.storage
        .chain()
        .update_tip(&hash, &block.header, 20)
        .unwrap();
    node.manager
        .ibd_protection()
        .record_bandwidth(node.peer, 50 * 1024 * 1024 * 1024)
        .await;
    node.manager
        .dispatch_protocol_message(
            node.peer,
            &ProtocolMessage::GetBlockTxn(crate::network::protocol::GetBlockTxnMessage {
                block_hash: hash,
                indices: vec![0],
            }),
            Vec::new(),
        )
        .await
        .unwrap();
    assert!(node.incoming.try_recv().is_err());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_served_blocktxn_counts_against_ibd_bandwidth() {
    let mut node = wired().await;
    let block = serve_fixture_block(vec![fixture_spend(9)]);
    let hash = node.storage.blocks().get_block_hash(&block);
    node.storage.blocks().store_block(&block).unwrap();
    node.storage.blocks().store_height(20, &hash).unwrap();
    node.storage
        .blocks()
        .store_witness(&hash, &[vec![vec![vec![0x09]]]])
        .unwrap();
    node.storage
        .chain()
        .cache_block_chainwork(&block.header.prev_block_hash, &block.header, 0)
        .unwrap();
    node.storage
        .chain()
        .update_tip(&hash, &block.header, 20)
        .unwrap();
    let hourly = node
        .manager
        .ibd_protection()
        .get_config()
        .max_bandwidth_per_peer_per_hour;
    node.manager
        .ibd_protection()
        .record_bandwidth(node.peer, hourly - 1)
        .await;
    assert!(
        node.manager
            .ibd_protection()
            .can_serve_ibd(node.peer)
            .await
            .unwrap()
    );
    node.manager
        .dispatch_protocol_message(
            node.peer,
            &ProtocolMessage::GetBlockTxn(crate::network::protocol::GetBlockTxnMessage {
                block_hash: hash,
                indices: vec![0],
            }),
            Vec::new(),
        )
        .await
        .unwrap();
    let bytes = node.incoming.recv().await.unwrap();
    match ProtocolParser::parse_message(&bytes).unwrap() {
        ProtocolMessage::BlockTxn(_) => {}
        other => panic!("expected blocktxn, got {other:?}"),
    }
    assert!(
        !node
            .manager
            .ibd_protection()
            .can_serve_ibd(node.peer)
            .await
            .unwrap()
    );
}

async fn unsolicited_genesis() -> (Wired, [u8; 32], BlockHeader) {
    let node = wired().await;
    let genesis = BlockHeader {
        version: 4,
        prev_block_hash: [0u8; 32],
        merkle_root: [2u8; 32],
        timestamp: 1_500_000_000,
        bits: 0x207fffff,
        nonce: 0,
    };
    node.storage.chain().initialize(&genesis).unwrap();
    let tip = node.storage.chain().get_tip_hash().unwrap().unwrap();
    node.storage.blocks().store_header(&tip, &genesis).unwrap();
    node.storage.blocks().store_height(0, &tip).unwrap();
    (node, tip, genesis)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unsolicited_header_rejects_now_plus_7201() {
    let (node, tip, _) = unsolicited_genesis().await;
    let now = crate::utils::current_timestamp();
    let child = BlockHeader {
        version: 4,
        prev_block_hash: tip,
        merkle_root: [3u8; 32],
        timestamp: now + 7201,
        bits: 0x207fffff,
        nonce: 1,
    };
    node.manager
        .dispatch_protocol_message(
            node.peer,
            &ProtocolMessage::Headers(HeadersMessage {
                headers: vec![child],
            }),
            Vec::new(),
        )
        .await
        .unwrap();
    assert_eq!(
        node.storage.blocks().highest_stored_height().unwrap(),
        Some(0)
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unsolicited_header_rejects_timestamp_at_or_before_parent_mtp() {
    let (node, tip, genesis) = unsolicited_genesis().await;
    let child = BlockHeader {
        version: 4,
        prev_block_hash: tip,
        merkle_root: [3u8; 32],
        timestamp: genesis.timestamp,
        bits: 0x207fffff,
        nonce: 1,
    };
    node.manager
        .dispatch_protocol_message(
            node.peer,
            &ProtocolMessage::Headers(HeadersMessage {
                headers: vec![child],
            }),
            Vec::new(),
        )
        .await
        .unwrap();
    assert_eq!(
        node.storage.blocks().highest_stored_height().unwrap(),
        Some(0)
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unsolicited_pending_parent_timestamp_feeds_the_median() {
    let _gate = HeaderGateGuard::open().await;
    let (node, tip, _) = unsolicited_genesis().await;
    let first = BlockHeader {
        version: 4,
        prev_block_hash: tip,
        merkle_root: [3u8; 32],
        timestamp: 1_500_000_001,
        bits: 0x207fffff,
        nonce: 1,
    };
    let first_hash = blvm_consensus::block::block_header_hash(&first);
    let second = BlockHeader {
        version: 4,
        prev_block_hash: first_hash,
        merkle_root: [4u8; 32],
        timestamp: 1_500_000_001,
        bits: 0x207fffff,
        nonce: 2,
    };
    node.manager
        .dispatch_protocol_message(
            node.peer,
            &ProtocolMessage::Headers(HeadersMessage {
                headers: vec![first, second],
            }),
            Vec::new(),
        )
        .await
        .unwrap();
    assert_eq!(
        node.storage.blocks().highest_stored_height().unwrap(),
        Some(1)
    );
    assert_eq!(node.storage.blocks().get_hash_by_height(2).unwrap(), None);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unsolicited_invalid_header_does_not_reclaim_height() {
    let (node, tip, _) = unsolicited_genesis().await;
    let child = BlockHeader {
        version: 4,
        prev_block_hash: tip,
        merkle_root: [3u8; 32],
        timestamp: 1_500_000_001,
        bits: 0x207fffff,
        nonce: 1,
    };
    let hash = blvm_consensus::block::block_header_hash(&child);
    node.storage.chain().mark_invalid(&hash).unwrap();
    node.manager
        .dispatch_protocol_message(
            node.peer,
            &ProtocolMessage::Headers(HeadersMessage {
                headers: vec![child],
            }),
            Vec::new(),
        )
        .await
        .unwrap();
    assert_eq!(
        node.storage.blocks().highest_stored_height().unwrap(),
        Some(0)
    );
    assert_eq!(node.storage.blocks().get_hash_by_height(1).unwrap(), None);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn getblocktxn_lock_reply_includes_the_stored_witness() {
    use blvm_protocol::Block;
    let mut node = wired().await;
    let tx = spend(
        OutPoint {
            hash: [9u8; 32],
            index: 0,
        },
        1000,
    );
    let block = Block {
        header: BlockHeader {
            version: 4,
            prev_block_hash: [0u8; 32],
            merkle_root: [4u8; 32],
            timestamp: 1_700_000_010,
            bits: 0x207fffff,
            nonce: 3,
        },
        transactions: vec![tx].into(),
    };
    let hash = node.storage.blocks().get_block_hash(&block);
    node.storage.blocks().store_block(&block).unwrap();
    let tx_witnesses = vec![vec![vec![0x09u8, 0x08, 0x07]]];
    let stacks = vec![tx_witnesses];
    node.storage.blocks().store_witness(&hash, &stacks).unwrap();
    node.manager
        .handle_getblocktxn(
            node.peer,
            &crate::network::protocol::GetBlockTxnMessage {
                block_hash: hash,
                indices: vec![0],
            },
        )
        .await
        .unwrap();
    let bytes = node.incoming.recv().await.unwrap();
    match ProtocolParser::parse_message(&bytes).unwrap() {
        ProtocolMessage::BlockTxn(msg) => {
            assert_eq!(msg.witnesses.as_ref(), Some(&stacks));
        }
        other => panic!("expected blocktxn, got {other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tip_getdata_lock_serves_two_blocks_inside_the_hour() {
    use crate::network::inventory::MSG_BLOCK;
    use blvm_protocol::Block;
    let mut node = wired().await;
    let block = Block {
        header: BlockHeader {
            version: 4,
            prev_block_hash: [0u8; 32],
            merkle_root: [5u8; 32],
            timestamp: 1_700_000_011,
            bits: 0x207fffff,
            nonce: 4,
        },
        transactions: vec![spend(
            OutPoint {
                hash: [8u8; 32],
                index: 0,
            },
            1000,
        )]
        .into(),
    };
    let hash = node.storage.blocks().get_block_hash(&block);
    node.storage.blocks().store_block(&block).unwrap();
    node.storage.blocks().store_height(0, &hash).unwrap();
    node.storage.blocks().store_witness(&hash, &[]).unwrap();
    let getdata = ProtocolMessage::GetData(GetDataMessage {
        inventory: vec![InventoryVector {
            inv_type: MSG_BLOCK,
            hash,
        }],
    });
    for _ in 0..2 {
        node.manager
            .dispatch_protocol_message(node.peer, &getdata, Vec::new())
            .await
            .unwrap();
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        let bytes = node.incoming.recv().await.unwrap();
        match ProtocolParser::parse_message(&bytes).unwrap() {
            ProtocolMessage::Block(_) => {}
            other => panic!("expected a block, got {other:?}"),
        }
    }
    let reputation = node
        .manager
        .ibd_protection()
        .get_peer_reputation(node.peer)
        .await
        .unwrap_or(0);
    assert_eq!(reputation, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn getblocks_lock_69_byte_locator_returns_the_next_header() {
    use crate::network::inventory::MSG_BLOCK;
    use crate::network::protocol::GetBlocksMessage;
    let mut node = wired().await;
    let header_zero = BlockHeader {
        version: 4,
        prev_block_hash: [0u8; 32],
        merkle_root: [6u8; 32],
        timestamp: 1_700_000_012,
        bits: 0x207fffff,
        nonce: 5,
    };
    let header_one = BlockHeader {
        version: 4,
        prev_block_hash: [0x11; 32],
        merkle_root: [7u8; 32],
        timestamp: 1_700_000_013,
        bits: 0x207fffff,
        nonce: 6,
    };
    node.storage
        .blocks()
        .store_headers_batch(&[
            ([0x11; 32], header_zero.clone(), 0),
            ([0x33; 32], header_one.clone(), 1),
        ])
        .unwrap();
    // GetBlocks stops at the first header that has no body. This lock is the
    // 69-byte locator, so both headers need a stored body.
    for header in [header_zero, header_one.clone()] {
        let block = blvm_protocol::Block {
            header,
            transactions: vec![spend(
                OutPoint {
                    hash: [9u8; 32],
                    index: 0,
                },
                1000,
            )]
            .into(),
        };
        node.storage.blocks().store_block(&block).unwrap();
    }
    let mut payload = vec![0x80, 0x11, 0x01, 0x00, 0x01];
    payload.extend(std::iter::repeat(0x11).take(32));
    payload.extend(std::iter::repeat(0x22).take(32));
    assert_eq!(payload.len(), 69);
    let framed = ProtocolParser::serialize_message(&ProtocolMessage::GetBlocks(GetBlocksMessage {
        version: 70016,
        block_locator_hashes: vec![[0x11; 32]],
        hash_stop: [0x22; 32],
    }))
    .unwrap();
    assert_eq!(&framed[24..], payload.as_slice());
    let parsed = ProtocolParser::parse_message(&framed).unwrap();
    node.manager
        .dispatch_protocol_message(node.peer, &parsed, Vec::new())
        .await
        .unwrap();
    let bytes = node.incoming.recv().await.unwrap();
    let next_hash = blvm_consensus::block::block_header_hash(&header_one);
    match ProtocolParser::parse_message(&bytes).unwrap() {
        ProtocolMessage::Inv(InvMessage { inventory }) => {
            assert!(
                inventory
                    .iter()
                    .any(|item| { item.inv_type == MSG_BLOCK && item.hash == next_hash })
            );
        }
        other => panic!("expected inv, got {other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn getblocks_reply_for_a_witness_block_uses_witness_inventory() {
    use crate::network::inventory::{MSG_BLOCK, MSG_WITNESS_BLOCK};
    use crate::network::protocol::GetBlocksMessage;
    let mut node = wired().await;
    let header = BlockHeader {
        version: 4,
        prev_block_hash: [0u8; 32],
        merkle_root: [7u8; 32],
        timestamp: 1_700_000_013,
        bits: 0x207fffff,
        nonce: 6,
    };
    let block = blvm_protocol::Block {
        header: header.clone(),
        transactions: vec![spend(
            OutPoint {
                hash: [9u8; 32],
                index: 0,
            },
            1000,
        )]
        .into(),
    };
    let hash = blvm_consensus::block::block_header_hash(&header);
    node.storage.blocks().store_block(&block).unwrap();
    node.storage.blocks().store_height(0, &hash).unwrap();
    node.storage
        .blocks()
        .store_witness(&hash, &[vec![vec![vec![0x01]]]])
        .unwrap();
    let parsed = ProtocolMessage::GetBlocks(GetBlocksMessage {
        version: 70016,
        block_locator_hashes: vec![],
        hash_stop: hash,
    });
    let before = node.storage.blocks().witness_load_count();
    node.manager
        .dispatch_protocol_message(node.peer, &parsed, Vec::new())
        .await
        .unwrap();
    assert_eq!(node.storage.blocks().witness_load_count() - before, 0);
    let bytes = node.incoming.recv().await.unwrap();
    match ProtocolParser::parse_message(&bytes).unwrap() {
        ProtocolMessage::Inv(InvMessage { inventory }) => {
            assert!(
                inventory
                    .iter()
                    .any(|item| item.inv_type == MSG_WITNESS_BLOCK && item.hash == hash)
            );
            assert!(inventory.iter().all(|item| item.inv_type != MSG_BLOCK));
        }
        other => panic!("expected inv, got {other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn announce_lock_block_and_tx_leave_as_inv() {
    use crate::network::inventory::MSG_WITNESS_TX;
    use crate::network::protocol::HeadersMessage;
    let mut node = wired().await;
    let header = BlockHeader {
        version: 4,
        prev_block_hash: [0u8; 32],
        merkle_root: [8u8; 32],
        timestamp: 1_700_000_014,
        bits: 0x207fffff,
        nonce: 7,
    };
    let block_hash = [0x44; 32];
    node.storage.blocks().store_height(1, &block_hash).unwrap();
    node.manager
        .peer_states()
        .write()
        .await
        .get_mut(&node.peer)
        .unwrap()
        .known_header_height = Some(0);
    node.manager
        .announce_connected_block(block_hash, header.clone())
        .await;
    let bytes = tokio::time::timeout(std::time::Duration::from_secs(5), node.incoming.recv())
        .await
        .expect("headers announcement")
        .unwrap();
    match ProtocolParser::parse_message(&bytes).unwrap() {
        ProtocolMessage::Headers(HeadersMessage { headers }) => {
            assert_eq!(headers, vec![header]);
        }
        other => panic!("expected headers, got {other:?}"),
    }
    let txid = [0x55; 32];
    node.manager.announce_accepted_transaction(txid, None).await;
    let bytes = tokio::time::timeout(std::time::Duration::from_secs(5), node.incoming.recv())
        .await
        .expect("tx inv")
        .unwrap();
    match ProtocolParser::parse_message(&bytes).unwrap() {
        ProtocolMessage::Inv(InvMessage { inventory }) => {
            assert!(
                inventory
                    .iter()
                    .any(|item| item.inv_type == MSG_WITNESS_TX && item.hash == txid)
            );
        }
        other => panic!("expected tx inv, got {other:?}"),
    }
}

#[tokio::test]
async fn rejected_child_before_parent_does_not_enter_the_mempool() {
    use crate::network::protocol::PkgTxnMessage;
    use blvm_protocol::block::calculate_tx_id;

    let node = wired().await;
    let mut policy = crate::config::MempoolPolicyConfig::default();
    policy.require_standard = false;
    policy.min_relay_fee_rate = 0;
    policy.min_tx_fee = 0;
    node.mempool.set_policy_config(Some(policy));
    let prev = OutPoint {
        hash: [7u8; 32],
        index: 0,
    };
    let mut parent = spend(prev, 40_000);
    parent.inputs[0].script_sig = vec![OP_1];
    parent.outputs[0].script_pubkey = vec![OP_1];
    let parent_id = calculate_tx_id(&parent);
    let mut child = spend(
        OutPoint {
            hash: parent_id,
            index: 0,
        },
        20_000,
    );
    child.inputs[0].script_sig = vec![OP_1];
    let mut set = UtxoSet::default();
    set.insert(
        prev,
        Arc::new(UTXO {
            value: 50_000,
            script_pubkey: vec![OP_1].into(),
            height: 1,
            is_coinbase: false,
        }),
    );
    node.mempool.set_utxo_set_arc(node.manager.utxo_set_arc());
    node.manager.replace_utxo_snapshot(set).await;
    let msg = PkgTxnMessage {
        package_id: vec![1u8; 32],
        transactions: vec![
            bincode::serialize(&child).unwrap(),
            bincode::serialize(&parent).unwrap(),
        ],
    };
    let wire = ProtocolParser::serialize_message(&ProtocolMessage::PkgTxn(msg)).unwrap();
    node.manager
        .handle_pkgtxn_request(wire, node.peer)
        .await
        .unwrap();
    assert!(node.mempool.get_transaction(&parent_id).is_none());
    assert!(node.mempool.add_transaction(parent).unwrap());
}

#[tokio::test]
async fn a_package_the_mempool_refuses_is_rejected() {
    use crate::network::package_relay::TransactionPackage;
    use crate::network::protocol::PkgTxnMessage;
    use blvm_protocol::block::calculate_tx_id;

    let mut node = wired().await;
    let mut policy = crate::config::MempoolPolicyConfig::default();
    policy.require_standard = false;
    policy.min_relay_fee_rate = 0;
    policy.min_tx_fee = 0;
    node.mempool.set_policy_config(Some(policy));
    let prev = OutPoint {
        hash: [7u8; 32],
        index: 0,
    };
    let mut set = UtxoSet::default();
    set.insert(
        prev,
        Arc::new(UTXO {
            value: 50_000,
            script_pubkey: vec![OP_1].into(),
            height: 1,
            is_coinbase: false,
        }),
    );
    node.mempool.set_utxo_set_arc(node.manager.utxo_set_arc());
    node.manager.replace_utxo_snapshot(set).await;

    let make = |prevout| {
        let mut tx = spend(prevout, 40_000);
        tx.inputs[0].script_sig = vec![OP_1];
        tx
    };
    let orphan = make(OutPoint {
        hash: [8u8; 32],
        index: 0,
    });
    let funded = make(prev);
    let mut child = make(OutPoint {
        hash: calculate_tx_id(&funded),
        index: 0,
    });
    child.outputs[0].value = 20_000;
    // Already pooled members count as accepted, and their children still enter.
    for (txs, expect_reject) in [
        (vec![orphan], true),
        (vec![funded.clone()], false),
        (vec![funded.clone()], false),
        (vec![funded.clone(), child.clone()], false),
    ] {
        let id = TransactionPackage::new(txs.clone()).unwrap().package_id;
        let msg = PkgTxnMessage {
            package_id: id.0.to_vec(),
            transactions: txs
                .iter()
                .map(blvm_protocol::serialization::serialize_transaction)
                .collect(),
        };
        let wire = ProtocolParser::serialize_message(&ProtocolMessage::PkgTxn(msg)).unwrap();
        node.manager
            .handle_pkgtxn_request(wire, node.peer)
            .await
            .unwrap();
        let mut rejected = false;
        while let Some(reply) = next_reply(&mut node) {
            rejected |= matches!(reply, ProtocolMessage::PkgTxnReject(_));
        }
        assert_eq!(rejected, expect_reject);
        let relay = node.manager.package_relay().lock().unwrap();
        assert!(relay.get_package(&id).is_none());
    }
    for tx in [funded, child] {
        assert!(
            node.mempool
                .get_transaction(&calculate_tx_id(&tx))
                .is_some()
        );
    }
}

async fn package_node(coins: u8) -> Wired {
    let node = wired().await;
    let mut policy = crate::config::MempoolPolicyConfig::default();
    policy.require_standard = false;
    policy.min_relay_fee_rate = 0;
    policy.min_tx_fee = 0;
    node.mempool.set_policy_config(Some(policy));
    let mut set = UtxoSet::default();
    for tag in 1..=coins {
        set.insert(
            package_coin(tag),
            Arc::new(UTXO {
                value: 50_000,
                script_pubkey: vec![OP_1].into(),
                height: 1,
                is_coinbase: false,
            }),
        );
    }
    node.mempool.set_utxo_set_arc(node.manager.utxo_set_arc());
    node.manager.replace_utxo_snapshot(set).await;
    node
}

fn package_coin(tag: u8) -> OutPoint {
    OutPoint {
        hash: [tag; 32],
        index: 0,
    }
}

fn package_spend(prevout: OutPoint, value: i64) -> Transaction {
    let mut tx = spend(prevout, value);
    tx.inputs[0].script_sig = vec![OP_1];
    tx
}

fn package_child(parent: &Transaction) -> Transaction {
    package_spend(
        OutPoint {
            hash: blvm_protocol::block::calculate_tx_id(parent),
            index: 0,
        },
        parent.outputs[0].value - 10_000,
    )
}

fn package_wire(txs: &[Transaction]) -> (Vec<u8>, Vec<u8>) {
    use crate::network::package_relay::TransactionPackage;
    let id = TransactionPackage::new(txs.to_vec())
        .unwrap()
        .package_id
        .0
        .to_vec();
    let msg = crate::network::protocol::PkgTxnMessage {
        package_id: id.clone(),
        transactions: txs
            .iter()
            .map(blvm_protocol::serialization::serialize_transaction)
            .collect(),
    };
    let wire = ProtocolParser::serialize_message(&ProtocolMessage::PkgTxn(msg)).unwrap();
    (id, wire)
}

async fn send_package(
    node: &mut Wired,
    txs: &[Transaction],
) -> Option<crate::network::protocol::PkgTxnRejectMessage> {
    let (_, wire) = package_wire(txs);
    node.manager
        .handle_pkgtxn_request(wire, node.peer)
        .await
        .unwrap();
    let mut reject = None;
    while let Some(reply) = next_reply(node) {
        if let ProtocolMessage::PkgTxnReject(msg) = reply {
            reject = Some(msg);
        }
    }
    reject
}

fn in_pool(node: &Wired, tx: &Transaction) -> bool {
    node.mempool
        .get_transaction(&blvm_protocol::block::calculate_tx_id(tx))
        .is_some()
}

#[tokio::test]
async fn a_fresh_parent_and_child_package_is_accepted() {
    let mut node = package_node(1).await;
    let parent = package_spend(package_coin(1), 40_000);
    let child = package_child(&parent);
    let txs = [parent, child];
    assert!(send_package(&mut node, &txs).await.is_none());
    assert!(txs.iter().all(|tx| in_pool(&node, tx)));
    // Resending the whole package is accepted too.
    assert!(send_package(&mut node, &txs).await.is_none());
}

#[tokio::test]
async fn several_new_descendants_extend_a_pooled_parent() {
    let mut node = package_node(1).await;
    let parent = package_spend(package_coin(1), 40_000);
    let child = package_child(&parent);
    let grandchild = package_child(&child);
    assert!(node.mempool.add_transaction(parent.clone()).unwrap());
    let txs = [parent, child, grandchild];
    assert!(send_package(&mut node, &txs).await.is_none());
    assert!(txs.iter().all(|tx| in_pool(&node, tx)));
}

#[tokio::test]
async fn a_partly_refused_package_is_rejected_with_its_id() {
    let mut node = package_node(1).await;
    let good = package_spend(package_coin(1), 40_000);
    let orphan = package_spend(package_coin(9), 40_000);
    let txs = [good, orphan];
    let reject = send_package(&mut node, &txs).await.expect("rejection");
    assert_eq!(reject.package_id, package_wire(&txs).0);
    assert_eq!(
        reject.reason,
        crate::network::package_relay::PackageRejectReason::InvalidStructure as u8
    );
    assert_eq!(
        reject.reason_text.as_deref(),
        Some("mempool rejected package")
    );
    assert!(in_pool(&node, &txs[0]));
    assert!(!in_pool(&node, &txs[1]));
}

#[tokio::test]
async fn a_refused_child_of_a_pooled_parent_is_rejected() {
    let mut node = package_node(1).await;
    let parent = package_spend(package_coin(1), 40_000);
    let mut child = package_child(&parent);
    child.outputs[0].value = 45_000;
    assert!(node.mempool.add_transaction(parent.clone()).unwrap());
    let txs = [parent, child];
    assert!(send_package(&mut node, &txs).await.is_some());
    assert!(in_pool(&node, &txs[0]));
    assert!(!in_pool(&node, &txs[1]));
}

#[tokio::test]
async fn a_conflict_after_an_unknown_input_is_refused_up_front() {
    let mut node = package_node(1).await;
    let txs = [
        package_spend(package_coin(9), 40_000),
        package_spend(package_coin(9), 30_000),
    ];
    let reject = send_package(&mut node, &txs).await.expect("rejection");
    assert_eq!(
        reject.reason_text.as_deref(),
        Some("invalid package structure")
    );
}

#[tokio::test]
async fn package_submission_without_a_mempool_manager_reports_success() {
    let manager = crate::network::NetworkManager::new("127.0.0.1:18499".parse().unwrap());
    let tx = package_spend(package_coin(1), 40_000);
    assert!(
        manager
            .submit_transactions_to_mempool(&[(tx, None)])
            .await
            .unwrap()
    );
}

#[tokio::test]
async fn empty_locator_getheaders_does_not_take_an_ibd_slot() {
    use crate::network::protocol::{GetHeadersMessage, HeadersMessage};

    let mut node = wired().await;
    let genesis = BlockHeader {
        version: 4,
        prev_block_hash: [0u8; 32],
        merkle_root: [1u8; 32],
        timestamp: 1_700_000_000,
        bits: 0x207fffff,
        nonce: 1,
    };
    let genesis_hash = blvm_consensus::block::block_header_hash(&genesis);
    let next = BlockHeader {
        version: 4,
        prev_block_hash: genesis_hash,
        merkle_root: [2u8; 32],
        timestamp: 1_700_000_001,
        bits: 0x207fffff,
        nonce: 2,
    };
    let next_hash = blvm_consensus::block::block_header_hash(&next);
    node.storage
        .blocks()
        .store_headers_batch(&[(genesis_hash, genesis.clone(), 0), (next_hash, next, 1)])
        .unwrap();
    for _ in 0..3 {
        let msg = ProtocolMessage::GetHeaders(GetHeadersMessage {
            version: 70015,
            block_locator_hashes: vec![],
            hash_stop: [0u8; 32],
        });
        node.manager
            .dispatch_protocol_message(node.peer, &msg, Vec::new())
            .await
            .unwrap();
    }
    assert_eq!(
        node.manager
            .ibd_protection()
            .concurrent_ibd_serving_count()
            .await,
        0
    );
    assert_eq!(
        node.manager
            .ibd_protection()
            .get_peer_reputation(node.peer)
            .await
            .unwrap_or(0),
        0
    );
    assert!(
        node.manager
            .ibd_protection()
            .can_serve_ibd(node.peer)
            .await
            .unwrap()
    );
    for _ in 0..3 {
        let bytes = node.incoming.recv().await.unwrap();
        match ProtocolParser::parse_message(&bytes).unwrap() {
            ProtocolMessage::Headers(HeadersMessage { headers }) => {
                assert!(
                    headers.is_empty(),
                    "an empty locator with a zero hash_stop returns no headers"
                );
            }
            other => panic!("expected headers, got {other:?}"),
        }
    }
}

/// Asks a node with headers through `header_height` and blocks through `block_height` for
/// everything after genesis, and returns how many headers it sends.
async fn headers_served_at(header_height: u64, block_height: u64) -> usize {
    use crate::network::protocol::GetHeadersMessage;

    let mut node = wired().await;
    let mut indexed = Vec::new();
    let mut prev_block_hash = [0u8; 32];
    for height in 0..=header_height {
        let header = BlockHeader {
            version: 4,
            prev_block_hash,
            merkle_root: [1u8; 32],
            timestamp: 1_700_000_000 + height,
            bits: 0x207fffff,
            nonce: height,
        };
        prev_block_hash = blvm_consensus::block::block_header_hash(&header);
        indexed.push((prev_block_hash, header, height));
    }
    node.storage.blocks().store_headers_batch(&indexed).unwrap();
    node.storage.chain().initialize(&indexed[0].1).unwrap();
    let (tip_hash, tip_header, _) = indexed[block_height as usize].clone();
    let mut info = node.storage.chain().load_chain_info().unwrap().unwrap();
    info.tip_hash = tip_hash;
    info.tip_header = tip_header;
    info.height = block_height;
    node.storage.chain().store_chain_info(&info).unwrap();

    let msg = ProtocolMessage::GetHeaders(GetHeadersMessage {
        version: 70015,
        block_locator_hashes: vec![indexed[0].0],
        hash_stop: [0u8; 32],
    });
    node.manager
        .dispatch_protocol_message(node.peer, &msg, Vec::new())
        .await
        .unwrap();
    match ProtocolParser::parse_message(&node.incoming.recv().await.unwrap()).unwrap() {
        ProtocolMessage::Headers(HeadersMessage { headers }) => headers.len(),
        other => panic!("expected headers, got {other:?}"),
    }
}

#[test]
fn getheaders_is_withheld_until_minimum_chain_work() {
    use blvm_consensus::pow::U256;

    let floor = crate::config::minimum_chain_work_for_network("mainnet");
    assert!(getheaders_withheld_below_minimum_work(
        false, None, "mainnet"
    ));
    assert!(getheaders_withheld_below_minimum_work(
        true,
        Some(U256::from_u128(floor - 1)),
        "mainnet"
    ));
    assert!(getheaders_withheld_below_minimum_work(
        true, None, "mainnet"
    ));
    assert!(!getheaders_withheld_below_minimum_work(
        true,
        Some(U256::from_u128(floor)),
        "mainnet"
    ));
    // Regtest has a zero floor, so a present tip is enough even with no stored work.
    assert!(!getheaders_withheld_below_minimum_work(
        true, None, "regtest"
    ));
    assert!(getheaders_withheld_below_minimum_work(
        false, None, "regtest"
    ));
}

#[tokio::test]
async fn getheaders_is_served_when_blocks_are_one_behind_headers() {
    // The wired fixture is regtest, whose minimum chain work is zero.
    assert_eq!(headers_served_at(20, 19).await, 20);
    assert_eq!(headers_served_at(20, 0).await, 20);
}

#[tokio::test]
async fn getheaders_is_served_at_the_tip() {
    assert_eq!(headers_served_at(20, 20).await, 20);
}

#[tokio::test]
async fn getblockchaininfo_still_reports_ibd_when_blocks_are_one_behind() {
    let temp = tempfile::TempDir::new().unwrap();
    let storage = Arc::new(Storage::new(temp.path()).unwrap());
    let header = BlockHeader {
        version: 1,
        prev_block_hash: [0u8; 32],
        merkle_root: [0u8; 32],
        timestamp: 1_231_006_505,
        bits: 0x1d00ffff,
        nonce: 0,
    };
    storage.chain().initialize(&header).unwrap();
    let mut prev = storage.chain().get_tip_hash().unwrap().unwrap();
    for height in 1..=3 {
        let mut child = header.clone();
        child.prev_block_hash = prev;
        child.nonce = height;
        storage.chain().update_tip(&prev, &child, height).unwrap();
        prev = storage.chain().get_tip_hash().unwrap().unwrap();
    }
    for height in 0..=4 {
        storage
            .blocks()
            .store_height(height, &[height as u8; 32])
            .unwrap();
    }
    let info = crate::rpc::blockchain::BlockchainRpc::with_dependencies(storage)
        .get_blockchain_info()
        .await
        .unwrap();
    assert_eq!(info["blocks"], 3);
    assert_eq!(info["headers"], 4);
    assert_eq!(info["initialblockdownload"], true);
}

#[tokio::test(flavor = "multi_thread")]
async fn unsolicited_header_without_proof_is_not_stored() {
    use crate::network::protocol::HeadersMessage;

    let _gate = HeaderGateGuard::open().await;
    let node = wired().await;
    let tip_hash = [4u8; 32];
    let tip = BlockHeader {
        version: 4,
        prev_block_hash: [0u8; 32],
        merkle_root: [1u8; 32],
        timestamp: 1_700_000_000,
        bits: 0x207fffff,
        nonce: 3,
    };
    node.storage
        .chain()
        .cache_block_chainwork(&tip.prev_block_hash, &tip, 0)
        .unwrap();
    node.storage.chain().update_tip(&tip_hash, &tip, 5).unwrap();
    let mut indexed = Vec::new();
    let mut prev_hash = [0u8; 32];
    for height in 0..5u64 {
        let header = BlockHeader {
            version: 4,
            prev_block_hash: prev_hash,
            merkle_root: [height as u8; 32],
            timestamp: 1_700_000_000 - (5 - height) * 600,
            bits: 0x207fffff,
            nonce: height,
        };
        let hash = blvm_consensus::block::block_header_hash(&header);
        indexed.push((hash, header, height));
        prev_hash = hash;
    }
    indexed.push((tip_hash, tip.clone(), 5));
    node.storage.blocks().store_headers_batch(&indexed).unwrap();
    let bad = BlockHeader {
        version: 4,
        prev_block_hash: tip_hash,
        merkle_root: [8u8; 32],
        timestamp: 1_700_000_010,
        bits: 1,
        nonce: 0,
    };
    let msg = ProtocolMessage::Headers(HeadersMessage { headers: vec![bad] });
    node.manager
        .dispatch_protocol_message(node.peer, &msg, Vec::new())
        .await
        .unwrap();
    assert!(
        node.storage
            .blocks()
            .get_hash_by_height(6)
            .unwrap()
            .is_none()
    );

    let mut good = BlockHeader {
        version: 4,
        prev_block_hash: tip_hash,
        merkle_root: [9u8; 32],
        timestamp: 1_700_000_011,
        bits: 0x207fffff,
        nonce: 0,
    };
    for nonce in 0..200_000 {
        good.nonce = nonce;
        if blvm_protocol::pow::check_proof_of_work(&good).unwrap_or(false) {
            break;
        }
    }
    let msg = ProtocolMessage::Headers(HeadersMessage {
        headers: vec![good.clone()],
    });
    node.manager
        .dispatch_protocol_message(node.peer, &msg, Vec::new())
        .await
        .unwrap();
    let stored = node
        .storage
        .blocks()
        .get_header_at_height(6)
        .unwrap()
        .expect("header with proof");
    assert_eq!(stored.merkle_root, good.merkle_root);
}

#[test]
fn fee_filter_keeps_a_fractional_satoshi() {
    assert!(fee_rate_meets_filter(1999, 1000, 1_500));
    assert!(!fee_rate_meets_filter(1000, 1000, 1_500));
    assert!(fee_rate_meets_filter(1000, 1000, 1_000));
    assert!(!fee_rate_meets_filter(0, 1000, 999));
}

#[test]
fn missing_fee_basis_is_omitted_from_a_filtered_mempool_inv() {
    assert!(!mempool_inv_includes(None, Some(1_000)));
    assert!(mempool_inv_includes(Some((1_000, 1)), Some(1_000)));
    assert!(mempool_inv_includes(None, None));
}

#[test]
fn mempool_inv_chunks_stay_within_fifty_thousand() {
    let items: Vec<u32> = (0..50_001).collect();
    let chunks = chunk_inventory(items.clone(), 50_000);
    assert!(chunks.iter().all(|chunk| chunk.len() <= 50_000));
    assert_eq!(chunks.iter().map(Vec::len).sum::<usize>(), 50_001);
    assert_eq!(chunks.into_iter().flatten().collect::<Vec<_>>(), items);
}

fn header() -> BlockHeader {
    let mut header = BlockHeader {
        version: 4,
        prev_block_hash: [0u8; 32],
        merkle_root: [1u8; 32],
        timestamp: 1_700_000_000,
        bits: 0x207f_ffff,
        nonce: 0,
    };
    blvm_protocol::pow::meet_regtest_proof_of_work(&mut header);
    header
}

#[tokio::test]
async fn compact_relay_accepts_twelve_thousand_and_rejects_past_fifty_thousand() {
    use crate::network::protocol::{BlockTxnMessage, CompactBlockMessage, GetBlockTxnMessage};
    let node = wired().await;
    assert!(blvm_protocol::pow::check_proof_of_work(&header()).unwrap_or(false));
    let compact = blvm_protocol::bip152::CompactBlock {
        header: header(),
        nonce: 1,
        short_ids: vec![[7u8; 6]; 12_239],
        prefilled_txs: Vec::new(),
    };
    node.manager
        .dispatch_protocol_message(
            node.peer,
            &ProtocolMessage::CmpctBlock(CompactBlockMessage {
                compact_block: compact,
            }),
            Vec::new(),
        )
        .await
        .expect("12239 short ids stay connected");
    node.manager
        .dispatch_protocol_message(
            node.peer,
            &ProtocolMessage::GetBlockTxn(GetBlockTxnMessage {
                block_hash: [3u8; 32],
                indices: vec![1u16; 12_239],
            }),
            Vec::new(),
        )
        .await
        .expect("12239 indexes stay connected");
    let tx = spend(
        OutPoint {
            hash: [4u8; 32],
            index: 0,
        },
        1,
    );
    let transactions = vec![tx; 12_239];
    node.manager
        .dispatch_protocol_message(
            node.peer,
            &ProtocolMessage::BlockTxn(BlockTxnMessage {
                block_hash: [5u8; 32],
                transactions,
                witnesses: None,
            }),
            Vec::new(),
        )
        .await
        .expect("12239 blocktxn transactions stay connected");

    let too_many = blvm_protocol::bip152::CompactBlock {
        header: header(),
        nonce: 2,
        short_ids: vec![[8u8; 6]; 50_001],
        prefilled_txs: Vec::new(),
    };
    let err = node
        .manager
        .dispatch_protocol_message(
            node.peer,
            &ProtocolMessage::CmpctBlock(CompactBlockMessage {
                compact_block: too_many,
            }),
            Vec::new(),
        )
        .await
        .unwrap_err();
    assert!(err.to_string().contains("too many"), "{err}");
}

#[tokio::test]
async fn fee_filter_rates_gate_the_one_sat_transaction() {
    use blvm_protocol::block::calculate_tx_id;
    use blvm_protocol::segwit::transaction_weight_from_stacks;

    let mut node = wired().await;
    let mut policy = crate::config::mempool::MempoolPolicyConfig::default();
    policy.require_standard = false;
    policy.min_tx_fee = 0;
    policy.min_relay_fee_rate = 1;
    node.mempool.set_policy_config(Some(policy));
    let prev = OutPoint {
        hash: [1u8; 32],
        index: 0,
    };
    let mut tx = spend(prev, 50_000);
    tx.inputs[0].script_sig = vec![OP_1];
    let vsize = transaction_weight_from_stacks(&tx, None)
        .unwrap()
        .div_ceil(4)
        .max(1) as i64;
    tx.outputs[0].value = 50_000;
    let mut set = UtxoSet::default();
    set.insert(
        prev,
        Arc::new(UTXO {
            value: 50_000 + vsize,
            script_pubkey: vec![OP_1].into(),
            height: 1,
            is_coinbase: false,
        }),
    );
    node.mempool
        .set_utxo_set_arc(Arc::new(tokio::sync::Mutex::new(set)));
    assert!(node.mempool.add_transaction(tx.clone()).unwrap());
    let txid = calculate_tx_id(&tx);
    for (feerate, offered) in [(1_500u64, false), (1_000, true), (999, true)] {
        node.manager
            .dispatch_protocol_message(
                node.peer,
                &ProtocolMessage::FeeFilter(FeeFilterMessage { feerate }),
                Vec::new(),
            )
            .await
            .unwrap();
        node.manager
            .dispatch_protocol_message(node.peer, &ProtocolMessage::MemPool, Vec::new())
            .await
            .unwrap();
        let bytes = node.incoming.recv().await.unwrap();
        let parsed = ProtocolParser::parse_message(&bytes).unwrap();
        let ProtocolMessage::Inv(InvMessage { inventory }) = parsed else {
            panic!("mempool reply was not an inv");
        };
        assert!(inventory.len() <= 50_000);
        assert_eq!(inventory.iter().any(|item| item.hash == txid), offered);
    }
}

#[tokio::test]
async fn getaddr_reply_stops_at_one_thousand() {
    use crate::network::protocol::NetworkAddress;
    let mut node = wired().await;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as u32;
    {
        let mut db = node.manager.address_database().write().await;
        for i in 1u32..=2500 {
            let mut ip = [0u8; 16];
            ip[10] = 0xff;
            ip[11] = 0xff;
            ip[12] = 1;
            ip[13] = 2;
            ip[14] = (i >> 8) as u8;
            ip[15] = i as u8;
            db.add_address(
                NetworkAddress {
                    services: 1,
                    ip,
                    port: 8333,
                    time: now,
                },
                1,
            );
        }
    }
    node.manager
        .dispatch_protocol_message(node.peer, &ProtocolMessage::GetAddr, Vec::new())
        .await
        .unwrap();
    let bytes = node.incoming.recv().await.unwrap();
    let parsed = ProtocolParser::parse_message(&bytes).unwrap();
    let ProtocolMessage::Addr(msg) = parsed else {
        panic!("getaddr reply was not addr");
    };
    assert_eq!(msg.addresses.len(), 1000);
}

#[tokio::test]
async fn getblocks_stops_at_the_first_header_without_a_body() {
    use crate::network::protocol::GetBlocksMessage;
    let mut node = wired().await;
    let mut prev = [0u8; 32];
    let mut indexed = Vec::new();
    for height in 0u64..=6 {
        let header = BlockHeader {
            version: 4,
            prev_block_hash: prev,
            merkle_root: [height as u8; 32],
            timestamp: 1_700_000_000 + height,
            bits: 0x207f_ffff,
            nonce: height,
        };
        let hash = blvm_consensus::block::block_header_hash(&header);
        if height != 5 {
            let block = blvm_protocol::Block {
                header: header.clone(),
                transactions: Vec::new().into(),
            };
            node.storage.blocks().store_block(&block).unwrap();
        }
        indexed.push((hash, header, height));
        prev = hash;
    }
    node.storage.blocks().store_headers_batch(&indexed).unwrap();
    node.manager
        .dispatch_protocol_message(
            node.peer,
            &ProtocolMessage::GetBlocks(GetBlocksMessage {
                version: 70015,
                block_locator_hashes: vec![indexed[0].0],
                hash_stop: [0u8; 32],
            }),
            Vec::new(),
        )
        .await
        .unwrap();
    let bytes = node.incoming.recv().await.unwrap();
    let parsed = ProtocolParser::parse_message(&bytes).unwrap();
    let ProtocolMessage::Inv(InvMessage { inventory }) = parsed else {
        panic!("getblocks reply was not an inv");
    };
    let hashes: Vec<[u8; 32]> = inventory.iter().map(|item| item.hash).collect();
    assert!(hashes.contains(&indexed[4].0));
    assert!(!hashes.contains(&indexed[5].0));
    assert!(!hashes.contains(&indexed[6].0));
}

#[tokio::test]
async fn verack_asks_the_peer_for_headers() {
    let mut node = wired().await;
    node.manager
        .dispatch_protocol_message(node.peer, &ProtocolMessage::Verack, Vec::new())
        .await
        .unwrap();
    let mut saw_headers = false;
    for _ in 0..4 {
        let bytes = tokio::time::timeout(std::time::Duration::from_secs(2), node.incoming.recv())
            .await
            .expect("handshake reply")
            .expect("message");
        if matches!(
            ProtocolParser::parse_message(&bytes),
            Ok(ProtocolMessage::SendHeaders)
        ) {
            saw_headers = true;
            break;
        }
    }
    assert!(saw_headers, "verack sends sendheaders");
}

#[tokio::test]
async fn accepted_tx_is_announced_and_a_rejected_tx_is_not() {
    use blvm_protocol::block::calculate_tx_id;

    let mut node = wired().await;
    let mut policy = crate::config::mempool::MempoolPolicyConfig::default();
    policy.require_standard = false;
    policy.min_tx_fee = 0;
    policy.min_relay_fee_rate = 0;
    node.mempool.set_policy_config(Some(policy));
    let prev = OutPoint {
        hash: [7u8; 32],
        index: 0,
    };
    let mut set = UtxoSet::default();
    set.insert(
        prev,
        Arc::new(UTXO {
            value: 50_000,
            script_pubkey: vec![OP_1].into(),
            height: 0,
            is_coinbase: false,
        }),
    );
    node.mempool
        .set_utxo_set_arc(Arc::new(tokio::sync::Mutex::new(set)));
    let tx = spend(prev, 40_000);
    node.manager
        .submit_transaction_with_witness(tx.clone(), None)
        .await
        .unwrap();
    let bytes = tokio::time::timeout(std::time::Duration::from_secs(2), node.incoming.recv())
        .await
        .expect("announcement")
        .expect("inv");
    match ProtocolParser::parse_message(&bytes).unwrap() {
        ProtocolMessage::Inv(InvMessage { inventory }) => {
            assert!(inventory.iter().any(|item| {
                item.inv_type == MSG_WITNESS_TX && item.hash == calculate_tx_id(&tx)
            }));
        }
        other => panic!("expected inv, got {other:?}"),
    }
    let missing = spend(
        OutPoint {
            hash: [8u8; 32],
            index: 0,
        },
        1_000,
    );
    node.manager
        .submit_transaction_with_witness(missing, None)
        .await
        .unwrap();
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(200), node.incoming.recv())
            .await
            .is_err(),
        "a rejected transaction is not announced"
    );
}

#[tokio::test]
async fn sendrawtransaction_announces_an_accepted_transaction() {
    use blvm_protocol::block::calculate_tx_id;

    let dir = tempfile::TempDir::new().unwrap();
    let storage = Arc::new(Storage::new(dir.path()).unwrap());
    let mempool = Arc::new(MempoolManager::new());
    let mut policy = crate::config::mempool::MempoolPolicyConfig::default();
    policy.require_standard = false;
    policy.min_tx_fee = 0;
    policy.min_relay_fee_rate = 0;
    mempool.set_policy_config(Some(policy));
    let protocol = Arc::new(BitcoinProtocolEngine::new(ProtocolVersion::Regtest).unwrap());
    let listen: SocketAddr = "127.0.0.1:0".parse().unwrap();
    let manager = Arc::new(NetworkManager::new(listen).with_dependencies(
        protocol,
        Arc::clone(&storage),
        Arc::clone(&mempool),
    ));
    let peer: SocketAddr = "127.0.0.1:18445".parse().unwrap();
    let (peer_conn, mut incoming) = Peer::pair_for_testing(peer);
    manager
        .peer_manager_mutex()
        .lock()
        .await
        .add_peer(TransportAddr::Tcp(peer), peer_conn)
        .unwrap();
    let mut state = PeerState::new();
    state.version = 70015;
    manager.peer_states().write().await.insert(peer, state);

    let prev = OutPoint {
        hash: [4u8; 32],
        index: 0,
    };
    let utxo = UTXO {
        value: 50_000,
        script_pubkey: vec![OP_1].into(),
        height: 0,
        is_coinbase: false,
    };
    storage.utxos().add_utxo(&prev, &utxo).unwrap();
    let mut set = UtxoSet::default();
    set.insert(prev, Arc::new(utxo));
    mempool.set_utxo_set_arc(Arc::new(tokio::sync::Mutex::new(set)));
    let tx = spend(prev, 40_000);
    let raw = blvm_protocol::serialization::serialize_transaction(&tx);
    let rpc =
        crate::rpc::rawtx::RawTxRpc::with_dependencies(Arc::clone(&storage), mempool, None, None)
            .with_network(Some(manager));
    rpc.sendrawtransaction(&serde_json::json!([hex::encode(raw)]))
        .await
        .unwrap();
    let bytes = tokio::time::timeout(std::time::Duration::from_secs(2), incoming.recv())
        .await
        .expect("announcement")
        .expect("inv");
    match ProtocolParser::parse_message(&bytes).unwrap() {
        ProtocolMessage::Inv(InvMessage { inventory }) => {
            assert!(inventory.iter().any(|item| {
                item.inv_type == MSG_WITNESS_TX && item.hash == calculate_tx_id(&tx)
            }));
        }
        other => panic!("expected inv, got {other:?}"),
    }
}

#[tokio::test]
async fn verack_sends_the_relay_fee_floor() {
    let mut node = wired().await;
    node.manager
        .dispatch_protocol_message(node.peer, &ProtocolMessage::Verack, Vec::new())
        .await
        .unwrap();
    let rate = next_feefilter(&mut node.incoming).await;
    assert_eq!(rate, 100);
    let mut policy = crate::config::mempool::MempoolPolicyConfig::default();
    policy.require_standard = false;
    policy.min_relay_fee_rate = 3_000;
    node.mempool.set_policy_config(Some(policy));
    node.manager
        .dispatch_protocol_message(node.peer, &ProtocolMessage::Verack, Vec::new())
        .await
        .unwrap();
    let rate = next_feefilter(&mut node.incoming).await;
    assert_eq!(rate, 3_000);
}

async fn next_feefilter(incoming: &mut tokio::sync::mpsc::Receiver<Vec<u8>>) -> u64 {
    for _ in 0..4 {
        let bytes = incoming.recv().await.expect("handshake reply");
        if let Ok(ProtocolMessage::FeeFilter(msg)) = ProtocolParser::parse_message(&bytes) {
            return msg.feerate;
        }
    }
    panic!("no feefilter after verack");
}

fn version_message(relay: bool) -> crate::network::protocol::VersionMessage {
    use crate::network::protocol::{NetworkAddress, VersionMessage};
    let addr = NetworkAddress {
        time: 0,
        services: 0,
        ip: [0u8; 16],
        port: 0,
    };
    VersionMessage {
        version: 70016,
        services: 0,
        timestamp: 0,
        addr_recv: addr.clone(),
        addr_from: addr,
        nonce: 9,
        user_agent: String::new(),
        start_height: 0,
        relay,
    }
}

async fn announce_reaches(node: &mut Wired) -> bool {
    while node.incoming.try_recv().is_ok() {}
    node.manager
        .announce_accepted_transaction([6u8; 32], Some((1, 1)))
        .await;
    loop {
        match node.incoming.try_recv() {
            Ok(bytes) => {
                if let Ok(ProtocolMessage::Inv(_)) = ProtocolParser::parse_message(&bytes) {
                    return true;
                }
            }
            Err(_) => return false,
        }
    }
}

#[tokio::test]
async fn version_relay_byte_gates_transaction_announcements() {
    let mut silent = wired().await;
    {
        let mut states = silent.manager.peer_states().write().await;
        states.get_mut(&silent.peer).unwrap().version = 0;
    }
    silent
        .manager
        .dispatch_protocol_message(
            silent.peer,
            &ProtocolMessage::Version(version_message(false)),
            Vec::new(),
        )
        .await
        .unwrap();
    assert!(!announce_reaches(&mut silent).await);

    let mut speaking = wired().await;
    {
        let mut states = speaking.manager.peer_states().write().await;
        states.get_mut(&speaking.peer).unwrap().version = 0;
    }
    speaking
        .manager
        .dispatch_protocol_message(
            speaking.peer,
            &ProtocolMessage::Version(version_message(true)),
            Vec::new(),
        )
        .await
        .unwrap();
    assert!(announce_reaches(&mut speaking).await);

    let mut omitted = wired().await;
    {
        let mut states = omitted.manager.peer_states().write().await;
        states.get_mut(&omitted.peer).unwrap().version = 0;
    }
    let mut raw = blvm_protocol::wire::serialize_version(&blvm_protocol::network::VersionMessage {
        version: 70016,
        services: 0,
        timestamp: 0,
        addr_recv: blvm_protocol::network::NetworkAddress {
            services: 0,
            ip: [0u8; 16],
            port: 0,
            time: 0,
        },
        addr_from: blvm_protocol::network::NetworkAddress {
            services: 0,
            ip: [0u8; 16],
            port: 0,
            time: 0,
        },
        nonce: 4,
        user_agent: String::new(),
        start_height: 0,
        relay: false,
    })
    .unwrap();
    raw.pop();
    let parsed = blvm_protocol::wire::deserialize_version(&raw).unwrap();
    assert!(parsed.relay);
    omitted
        .manager
        .dispatch_protocol_message(
            omitted.peer,
            &ProtocolMessage::Version(version_message(parsed.relay)),
            Vec::new(),
        )
        .await
        .unwrap();
    assert!(announce_reaches(&mut omitted).await);
}

#[tokio::test]
async fn a_block_relay_only_peer_is_not_sent_transaction_inv() {
    use crate::network::peer::OutboundRole;
    let mut node = wired().await;
    {
        let mut pm = node.manager.peer_manager_mutex().lock().await;
        pm.get_peer_mut(&TransportAddr::Tcp(node.peer))
            .unwrap()
            .set_outbound_role(Some(OutboundRole::BlockRelayOnly));
    }
    {
        let mut states = node.manager.peer_states().write().await;
        states.get_mut(&node.peer).unwrap().version = 0;
    }
    node.manager
        .dispatch_protocol_message(
            node.peer,
            &ProtocolMessage::Version(version_message(true)),
            Vec::new(),
        )
        .await
        .unwrap();
    let relay_tx = node
        .manager
        .peer_states()
        .read()
        .await
        .get(&node.peer)
        .unwrap()
        .relay_tx;
    assert!(!relay_tx);
    while node.incoming.try_recv().is_ok() {}
    node.manager
        .dispatch_protocol_message(node.peer, &ProtocolMessage::MemPool, Vec::new())
        .await
        .unwrap();
    assert!(node.incoming.try_recv().is_err());
    assert!(!announce_reaches(&mut node).await);
}

#[tokio::test]
async fn wtxidrelay_selects_type_5_and_a_peer_without_it_stays_on_witness_tx() {
    use crate::network::inventory::{MSG_WITNESS_TX, MSG_WTX, tx_announce_inv_type};
    use crate::network::protocol::cmd;

    assert_eq!(MSG_WTX, 5);
    assert_eq!(tx_announce_inv_type(false), MSG_WITNESS_TX);
    assert_eq!(tx_announce_inv_type(true), MSG_WTX);
    let empty = ProtocolParser::serialize_message(&ProtocolMessage::WtxidRelay).unwrap();
    assert!(matches!(
        ProtocolParser::parse_message(&empty).unwrap(),
        ProtocolMessage::WtxidRelay
    ));
    let nonempty = ProtocolParser::serialize_command_payload(cmd::WTXIDRELAY, &[1]).unwrap();
    let err = ProtocolParser::parse_message(&nonempty).unwrap_err();
    assert!(err.to_string().contains("Unknown command"));

    let mut node = wired().await;
    {
        let mut states = node.manager.peer_states().write().await;
        let state = states.get_mut(&node.peer).unwrap();
        state.version = 0;
        state.handshake_complete = false;
        state.wtxid_relay = false;
    }
    node.manager
        .dispatch_protocol_message(node.peer, &ProtocolMessage::WtxidRelay, Vec::new())
        .await
        .unwrap();
    assert!(!wtxid_flag(&node).await);

    {
        let mut states = node.manager.peer_states().write().await;
        let state = states.get_mut(&node.peer).unwrap();
        state.version = 70016;
        state.handshake_complete = true;
    }
    node.manager
        .dispatch_protocol_message(node.peer, &ProtocolMessage::WtxidRelay, Vec::new())
        .await
        .unwrap();
    assert!(!wtxid_flag(&node).await);

    {
        let mut states = node.manager.peer_states().write().await;
        states.get_mut(&node.peer).unwrap().handshake_complete = false;
    }
    node.manager
        .dispatch_protocol_message(node.peer, &ProtocolMessage::WtxidRelay, Vec::new())
        .await
        .unwrap();
    assert!(wtxid_flag(&node).await);
    node.manager
        .dispatch_protocol_message(node.peer, &ProtocolMessage::WtxidRelay, Vec::new())
        .await
        .unwrap();
    assert!(wtxid_flag(&node).await);

    {
        let mut states = node.manager.peer_states().write().await;
        states.get_mut(&node.peer).unwrap().handshake_complete = true;
    }
    let missing = [9u8; 32];
    node.manager
        .dispatch_protocol_message(
            node.peer,
            &ProtocolMessage::Inv(InvMessage {
                inventory: vec![InventoryVector {
                    inv_type: MSG_TX,
                    hash: missing,
                }],
            }),
            Vec::new(),
        )
        .await
        .unwrap();
    assert_eq!(next_inv_type(&mut node.incoming).await, MSG_WTX);
    while node.incoming.try_recv().is_ok() {}
    node.manager
        .announce_accepted_transaction([4u8; 32], None)
        .await;
    assert_eq!(next_inv_type(&mut node.incoming).await, MSG_WTX);

    let mut plain = wired().await;
    plain
        .manager
        .dispatch_protocol_message(
            plain.peer,
            &ProtocolMessage::Inv(InvMessage {
                inventory: vec![InventoryVector {
                    inv_type: MSG_WITNESS_TX,
                    hash: [8u8; 32],
                }],
            }),
            Vec::new(),
        )
        .await
        .unwrap();
    assert_eq!(next_inv_type(&mut plain.incoming).await, MSG_WITNESS_TX);
    while plain.incoming.try_recv().is_ok() {}
    plain
        .manager
        .announce_accepted_transaction([5u8; 32], None)
        .await;
    assert_eq!(next_inv_type(&mut plain.incoming).await, MSG_WITNESS_TX);
}

async fn wtxid_flag(node: &Wired) -> bool {
    node.manager
        .peer_states()
        .read()
        .await
        .get(&node.peer)
        .unwrap()
        .wtxid_relay
}

async fn next_inv_type(incoming: &mut tokio::sync::mpsc::Receiver<Vec<u8>>) -> u32 {
    let bytes = incoming.recv().await.expect("inventory");
    match ProtocolParser::parse_message(&bytes).unwrap() {
        ProtocolMessage::GetData(GetDataMessage { inventory })
        | ProtocolMessage::Inv(InvMessage { inventory }) => inventory[0].inv_type,
        _ => panic!("reply was not inventory"),
    }
}

#[tokio::test]
async fn sendpackages_is_accepted_only_before_verack() {
    use crate::network::package_messages::{PACKAGE_TX, PACKAGE_VERSION_LOCAL, package_enabled};
    let mut node = wired().await;
    {
        let mut states = node.manager.peer_states().write().await;
        let state = states.get_mut(&node.peer).unwrap();
        state.version = 0;
        state.handshake_complete = false;
        state.package_remote = None;
    }
    node.manager
        .dispatch_protocol_message(
            node.peer,
            &ProtocolMessage::SendPackages(PACKAGE_VERSION_LOCAL),
            Vec::new(),
        )
        .await
        .unwrap();
    assert!(package_remote(&node).await.is_none());
    {
        let mut states = node.manager.peer_states().write().await;
        let state = states.get_mut(&node.peer).unwrap();
        state.version = 70016;
        state.handshake_complete = true;
    }
    node.manager
        .dispatch_protocol_message(
            node.peer,
            &ProtocolMessage::SendPackages(PACKAGE_TX),
            Vec::new(),
        )
        .await
        .unwrap();
    assert!(package_remote(&node).await.is_none());
    {
        let mut states = node.manager.peer_states().write().await;
        states.get_mut(&node.peer).unwrap().handshake_complete = false;
    }
    node.manager
        .dispatch_protocol_message(
            node.peer,
            &ProtocolMessage::SendPackages(PACKAGE_TX),
            Vec::new(),
        )
        .await
        .unwrap();
    assert_eq!(package_remote(&node).await, Some(PACKAGE_TX));
    assert_eq!(package_enabled(PACKAGE_TX), PACKAGE_TX);
    node.manager
        .dispatch_protocol_message(
            node.peer,
            &ProtocolMessage::SendPackages(PACKAGE_VERSION_LOCAL),
            Vec::new(),
        )
        .await
        .unwrap();
    assert_eq!(package_remote(&node).await, Some(PACKAGE_TX));
}

async fn package_remote(node: &Wired) -> Option<u64> {
    node.manager
        .peer_states()
        .read()
        .await
        .get(&node.peer)
        .unwrap()
        .package_remote
}

fn padded_cmd(command: &[u8], payload_len: usize) -> Vec<u8> {
    let mut frame = vec![0u8; 24 + payload_len];
    frame[4..4 + command.len()].copy_from_slice(command);
    frame
}

#[tokio::test(flavor = "multi_thread")]
async fn unversioned_block_is_dropped_before_parse() {
    let node = wired().await;
    {
        let mut states = node.manager.peer_states().write().await;
        let state = states.get_mut(&node.peer).unwrap();
        state.version = 0;
        state.handshake_complete = false;
    }
    let frame = padded_cmd(b"block", 80);
    node.manager
        .handle_incoming_wire_tcp(node.peer, frame)
        .await
        .unwrap();
    let states = node.manager.peer_states().read().await;
    let state = states.get(&node.peer).unwrap();
    assert_eq!(state.version, 0);
    assert!(!state.handshake_complete);
}

#[tokio::test(flavor = "multi_thread")]
async fn oversized_pre_handshake_version_label_disconnects() {
    let node = wired().await;
    {
        let mut states = node.manager.peer_states().write().await;
        let state = states.get_mut(&node.peer).unwrap();
        state.version = 0;
        state.handshake_complete = false;
    }
    let frame = padded_cmd(
        b"version",
        crate::network::parse_offload::PRE_HANDSHAKE_FRAME_CAP,
    );
    node.manager
        .handle_incoming_wire_tcp(node.peer, frame)
        .await
        .unwrap();
    node.manager.process_pending_messages().await.unwrap();
    assert!(
        node.manager
            .peer_manager_mutex()
            .lock()
            .await
            .get_peer(&crate::network::transport::TransportAddr::Tcp(node.peer))
            .is_none()
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn honest_version_then_verack_completes_handshake() {
    use crate::network::protocol::{ProtocolMessage, ProtocolParser, VersionMessage};

    let node = wired().await;
    {
        let mut states = node.manager.peer_states().write().await;
        let state = states.get_mut(&node.peer).unwrap();
        state.version = 0;
        state.handshake_complete = false;
    }
    let version = ProtocolParser::serialize_message(&ProtocolMessage::Version(VersionMessage {
        version: 70016,
        services: 0,
        timestamp: 1,
        addr_recv: crate::network::protocol::NetworkAddress {
            time: 0,
            services: 0,
            ip: [0; 16],
            port: 8333,
        },
        addr_from: crate::network::protocol::NetworkAddress {
            time: 0,
            services: 0,
            ip: [0; 16],
            port: 8333,
        },
        nonce: 99,
        user_agent: "/blvm-test:0.1/".to_string(),
        start_height: 0,
        relay: true,
    }))
    .unwrap();
    node.manager
        .handle_incoming_wire_tcp(node.peer, version)
        .await
        .unwrap();
    let verack = ProtocolParser::serialize_message(&ProtocolMessage::Verack).unwrap();
    node.manager
        .handle_incoming_wire_tcp(node.peer, verack)
        .await
        .unwrap();
    let states = node.manager.peer_states().read().await;
    let state = states.get(&node.peer).unwrap();
    assert!(state.version > 0);
    assert!(state.handshake_complete);
}

async fn reset_unversioned(node: &Wired) {
    let mut states = node.manager.peer_states().write().await;
    let state = states.get_mut(&node.peer).unwrap();
    state.version = 0;
    state.handshake_complete = false;
}

fn honest_version_frame() -> Vec<u8> {
    ProtocolParser::serialize_message(&ProtocolMessage::Version(VersionMessage {
        version: 70016,
        services: 0,
        timestamp: 1,
        addr_recv: crate::network::protocol::NetworkAddress {
            time: 0,
            services: 0,
            ip: [0; 16],
            port: 8333,
        },
        addr_from: crate::network::protocol::NetworkAddress {
            time: 0,
            services: 0,
            ip: [0; 16],
            port: 8333,
        },
        nonce: 99,
        user_agent: "/blvm-test:0.1/".to_string(),
        start_height: 0,
        relay: true,
    }))
    .unwrap()
}

async fn peer_present(node: &Wired) -> bool {
    node.manager
        .peer_manager_mutex()
        .lock()
        .await
        .get_peer(&TransportAddr::Tcp(node.peer))
        .is_some()
}

#[tokio::test(flavor = "multi_thread")]
async fn unversioned_tx_and_headers_are_dropped_before_parse() {
    let node = wired().await;
    reset_unversioned(&node).await;
    for command in [b"tx".as_slice(), b"headers"] {
        node.manager
            .handle_incoming_wire_tcp(node.peer, padded_cmd(command, 80))
            .await
            .unwrap();
    }
    let states = node.manager.peer_states().read().await;
    let state = states.get(&node.peer).unwrap();
    assert_eq!(state.version, 0);
    assert!(!state.handshake_complete);
    assert!(peer_present(&node).await);
}

#[tokio::test(flavor = "multi_thread")]
async fn repeated_pre_handshake_inv_disconnects_after_the_ignore_budget() {
    let node = wired().await;
    reset_unversioned(&node).await;
    for _ in 0..crate::network::parse_offload::PRE_HANDSHAKE_IGNORE_LIMIT {
        node.manager
            .handle_incoming_wire_tcp(node.peer, padded_cmd(b"inv", 1))
            .await
            .unwrap();
        assert!(peer_present(&node).await);
    }
    node.manager
        .handle_incoming_wire_tcp(node.peer, padded_cmd(b"inv", 1))
        .await
        .unwrap();
    node.manager.process_pending_messages().await.unwrap();
    assert!(!peer_present(&node).await);
}

#[tokio::test(flavor = "multi_thread")]
async fn pre_handshake_budget_disconnects_after_the_burst() {
    let node = wired().await;
    reset_unversioned(&node).await;
    let version = padded_cmd(b"version", 86);
    let disconnect = TransportAddr::Tcp(node.peer);
    for _ in 0..crate::network::parse_offload::PRE_HANDSHAKE_BURST {
        assert!(
            node.manager
                .allow_inbound_frame_before_parse(node.peer, &disconnect, &version)
                .await
        );
    }
    assert!(
        !node
            .manager
            .allow_inbound_frame_before_parse(node.peer, &disconnect, &version)
            .await
    );
    node.manager.process_pending_messages().await.unwrap();
    assert!(!peer_present(&node).await);
}

#[tokio::test(flavor = "multi_thread")]
async fn wtxidrelay_between_version_and_verack_is_accepted() {
    let node = wired().await;
    reset_unversioned(&node).await;
    node.manager
        .handle_incoming_wire_tcp(node.peer, honest_version_frame())
        .await
        .unwrap();
    let wtxidrelay = ProtocolParser::serialize_message(&ProtocolMessage::WtxidRelay).unwrap();
    node.manager
        .handle_incoming_wire_tcp(node.peer, wtxidrelay)
        .await
        .unwrap();
    let states = node.manager.peer_states().read().await;
    let state = states.get(&node.peer).unwrap();
    assert!(state.version > 0);
    assert!(state.wtxid_relay);
    assert!(!state.handshake_complete);
}

#[tokio::test(flavor = "multi_thread")]
async fn post_handshake_block_is_not_gated_by_the_pre_handshake_cap() {
    let node = wired().await;
    let frame = padded_cmd(
        b"block",
        crate::network::parse_offload::PRE_HANDSHAKE_FRAME_CAP,
    );
    assert!(
        node.manager
            .allow_inbound_frame_before_parse(node.peer, &TransportAddr::Tcp(node.peer), &frame)
            .await
    );
    assert!(peer_present(&node).await);
}

#[tokio::test(flavor = "multi_thread")]
async fn process_pending_messages_drops_an_unversioned_block_before_parse() {
    let node = wired().await;
    reset_unversioned(&node).await;
    node.manager
        .peer_tx()
        .send(NetworkMessage::RawMessageReceived(
            padded_cmd(b"block", 80),
            crate::network::transport::PeerIdentity::Socket(node.peer),
        ))
        .unwrap();
    node.manager.process_pending_messages().await.unwrap();
    let states = node.manager.peer_states().read().await;
    let state = states.get(&node.peer).unwrap();
    assert_eq!(state.version, 0);
    assert!(peer_present(&node).await);
}

#[tokio::test(flavor = "multi_thread")]
async fn honest_max_user_agent_version_is_accepted() {
    let node = wired().await;
    reset_unversioned(&node).await;
    let mut payload = Vec::new();
    payload.extend_from_slice(&70016i32.to_le_bytes());
    payload.extend_from_slice(&0u64.to_le_bytes());
    payload.extend_from_slice(&1i64.to_le_bytes());
    payload.extend_from_slice(&[0u8; 26]);
    payload.extend_from_slice(&[0u8; 26]);
    payload.extend_from_slice(&7u64.to_le_bytes());
    payload.extend_from_slice(&[0xfd, 0x10, 0x27]);
    payload.extend_from_slice(&vec![b'a'; 10_000]);
    payload.extend_from_slice(&0i32.to_le_bytes());
    payload.push(1);
    let long_ua = ProtocolParser::serialize_command_payload("version", &payload).unwrap();
    assert_eq!(
        long_ua.len(),
        crate::network::parse_offload::PRE_HANDSHAKE_FRAME_CAP
    );
    assert!(
        node.manager
            .allow_inbound_frame_before_parse(node.peer, &TransportAddr::Tcp(node.peer), &long_ua)
            .await
    );

    let version = ProtocolParser::serialize_message(&ProtocolMessage::Version(VersionMessage {
        version: 70016,
        services: 0,
        timestamp: 1,
        addr_recv: crate::network::protocol::NetworkAddress {
            time: 0,
            services: 0,
            ip: [0; 16],
            port: 8333,
        },
        addr_from: crate::network::protocol::NetworkAddress {
            time: 0,
            services: 0,
            ip: [0; 16],
            port: 8333,
        },
        nonce: 7,
        user_agent: "a".repeat(256),
        start_height: 0,
        relay: true,
    }))
    .unwrap();
    node.manager
        .handle_incoming_wire_tcp(node.peer, version)
        .await
        .unwrap();
    let states = node.manager.peer_states().read().await;
    assert!(states.get(&node.peer).unwrap().version > 0);
}

#[cfg(feature = "iroh")]
#[tokio::test(flavor = "multi_thread")]
async fn oversized_pre_handshake_iroh_frame_disconnects_the_iroh_peer() {
    let node = wired().await;
    let endpoint = b"endpoint-pre-handshake".to_vec();
    let iroh = TransportAddr::Iroh(endpoint.clone());
    let (peer_conn, _incoming) = Peer::pair_for_testing("127.0.0.1:18445".parse().unwrap());
    node.manager
        .peer_manager_mutex()
        .lock()
        .await
        .add_peer(iroh.clone(), peer_conn)
        .unwrap();
    let frame = padded_cmd(
        b"version",
        crate::network::parse_offload::PRE_HANDSHAKE_FRAME_CAP,
    );
    node.manager
        .handle_incoming_identity(
            crate::network::transport::PeerIdentity::Iroh(endpoint),
            frame,
        )
        .await
        .unwrap();
    node.manager.process_pending_messages().await.unwrap();
    assert!(
        node.manager
            .peer_manager_mutex()
            .lock()
            .await
            .get_peer(&iroh)
            .is_none()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn inv_of_unknown_hashes_probes_the_pool_once_per_hash() {
    use crate::network::protocol::InvMessage;
    let node = wired().await;
    let mut inventory = Vec::new();
    for i in 0..50_000u32 {
        let mut hash = [0u8; 32];
        hash[..4].copy_from_slice(&i.to_le_bytes());
        inventory.push(InventoryVector {
            inv_type: MSG_TX,
            hash,
        });
    }
    let before = node.mempool.membership_probe_count();
    node.manager
        .dispatch_protocol_message(
            node.peer,
            &ProtocolMessage::Inv(InvMessage { inventory }),
            Vec::new(),
        )
        .await
        .unwrap();
    assert_eq!(node.mempool.membership_probe_count() - before, 50_000);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn inv_that_repeats_one_pooled_txid_probes_once() {
    use crate::network::protocol::InvMessage;
    use blvm_protocol::block::calculate_tx_id;
    let node = wired().await;
    node.mempool
        .set_utxo_set_arc(Arc::new(tokio::sync::Mutex::new(funded_op_true())));
    let mut tx = spend(
        OutPoint {
            hash: [1u8; 32],
            index: 0,
        },
        1000,
    );
    tx.inputs[0].script_sig = vec![OP_1];
    assert!(node.mempool.add_transaction(tx.clone()).unwrap());
    let txid = calculate_tx_id(&tx);
    let inventory = vec![
        InventoryVector {
            inv_type: MSG_TX,
            hash: txid,
        };
        50_000
    ];
    let before = node.mempool.membership_probe_count();
    node.manager
        .dispatch_protocol_message(
            node.peer,
            &ProtocolMessage::Inv(InvMessage { inventory }),
            Vec::new(),
        )
        .await
        .unwrap();
    assert_eq!(node.mempool.membership_probe_count() - before, 1);
}

fn funded_op_true() -> UtxoSet {
    let mut set = UtxoSet::default();
    set.insert(
        OutPoint {
            hash: [1u8; 32],
            index: 0,
        },
        Arc::new(UTXO {
            value: 50_000,
            script_pubkey: vec![OP_1].into(),
            height: 1,
            is_coinbase: false,
        }),
    );
    set
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn getblocks_w5_body_without_a_witness_row_uses_witness_inventory() {
    use crate::network::inventory::{MSG_BLOCK, MSG_WITNESS_BLOCK};
    use crate::network::protocol::GetBlocksMessage;
    let mut node = wired().await;
    let header = BlockHeader {
        version: 4,
        prev_block_hash: [0u8; 32],
        merkle_root: [8u8; 32],
        timestamp: 1_700_000_014,
        bits: 0x207fffff,
        nonce: 7,
    };
    let tx = spend(
        OutPoint {
            hash: [9u8; 32],
            index: 0,
        },
        1000,
    );
    let block = blvm_protocol::Block {
        header: header.clone(),
        transactions: vec![tx].into(),
    };
    let hash = blvm_consensus::block::block_header_hash(&header);
    let witnesses: Vec<Vec<Vec<Vec<u8>>>> = vec![vec![vec![vec![0x01]]]];
    let wire = blvm_protocol::serialization::block::serialize_block_with_witnesses(
        &block, &witnesses, true,
    );
    node.storage
        .blocks()
        .store_block_wire_bytes(&block, 0, &wire)
        .unwrap();
    let before = node.storage.blocks().witness_load_count();
    node.manager
        .dispatch_protocol_message(
            node.peer,
            &ProtocolMessage::GetBlocks(GetBlocksMessage {
                version: 70016,
                block_locator_hashes: vec![],
                hash_stop: hash,
            }),
            Vec::new(),
        )
        .await
        .unwrap();
    assert_eq!(node.storage.blocks().witness_load_count() - before, 0);
    let bytes = node.incoming.recv().await.unwrap();
    match ProtocolParser::parse_message(&bytes).unwrap() {
        ProtocolMessage::Inv(InvMessage { inventory }) => {
            assert!(
                inventory
                    .iter()
                    .any(|item| item.inv_type == MSG_WITNESS_BLOCK && item.hash == hash)
            );
            assert!(inventory.iter().all(|item| item.inv_type != MSG_BLOCK));
        }
        other => panic!("expected inv, got {other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn getblocks_w5_body_with_empty_stacks_stays_msg_block() {
    use crate::network::inventory::{MSG_BLOCK, MSG_WITNESS_BLOCK};
    use crate::network::protocol::GetBlocksMessage;
    let mut node = wired().await;
    let header = BlockHeader {
        version: 4,
        prev_block_hash: [0u8; 32],
        merkle_root: [9u8; 32],
        timestamp: 1_700_000_015,
        bits: 0x207fffff,
        nonce: 8,
    };
    let tx = spend(
        OutPoint {
            hash: [9u8; 32],
            index: 0,
        },
        1000,
    );
    let block = blvm_protocol::Block {
        header: header.clone(),
        transactions: vec![tx].into(),
    };
    let hash = blvm_consensus::block::block_header_hash(&header);
    let witnesses: Vec<Vec<Vec<Vec<u8>>>> = vec![vec![vec![]]];
    let wire = blvm_protocol::serialization::block::serialize_block_with_witnesses(
        &block, &witnesses, true,
    );
    node.storage
        .blocks()
        .store_block_wire_bytes(&block, 0, &wire)
        .unwrap();
    node.manager
        .dispatch_protocol_message(
            node.peer,
            &ProtocolMessage::GetBlocks(GetBlocksMessage {
                version: 70016,
                block_locator_hashes: vec![],
                hash_stop: hash,
            }),
            Vec::new(),
        )
        .await
        .unwrap();
    let bytes = node.incoming.recv().await.unwrap();
    match ProtocolParser::parse_message(&bytes).unwrap() {
        ProtocolMessage::Inv(InvMessage { inventory }) => {
            assert!(
                inventory
                    .iter()
                    .any(|item| item.inv_type == MSG_BLOCK && item.hash == hash)
            );
            assert!(
                inventory
                    .iter()
                    .all(|item| item.inv_type != MSG_WITNESS_BLOCK)
            );
        }
        other => panic!("expected inv, got {other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn getblocktxn_sends_nothing_when_the_block_is_denied() {
    use crate::network::inventory::MSG_WITNESS_BLOCK;
    use blvm_protocol::Block;
    let mut node = wired().await;
    let tx = spend(
        OutPoint {
            hash: [9u8; 32],
            index: 0,
        },
        1000,
    );
    let block = Block {
        header: BlockHeader {
            version: 4,
            prev_block_hash: [0u8; 32],
            merkle_root: [4u8; 32],
            timestamp: 1_700_000_010,
            bits: 0x207fffff,
            nonce: 3,
        },
        transactions: vec![tx].into(),
    };
    let hash = node.storage.blocks().get_block_hash(&block);
    node.storage.blocks().store_block(&block).unwrap();
    node.storage
        .blocks()
        .store_witness(&hash, &[vec![vec![vec![0x09]]]])
        .unwrap();
    node.manager.merge_block_serve_denylist(&[hash]);
    node.manager
        .serve_getdata_request(
            node.peer,
            &GetDataMessage {
                inventory: vec![InventoryVector {
                    inv_type: MSG_WITNESS_BLOCK,
                    hash,
                }],
            },
            ProtocolVersion::Regtest,
        )
        .await
        .unwrap();
    let denied = node.incoming.recv().await.unwrap();
    match ProtocolParser::parse_message(&denied).unwrap() {
        ProtocolMessage::NotFound(_) => {}
        other => panic!("expected notfound, got {other:?}"),
    }
    node.manager
        .handle_getblocktxn(
            node.peer,
            &crate::network::protocol::GetBlockTxnMessage {
                block_hash: hash,
                indices: vec![0],
            },
        )
        .await
        .unwrap();
    assert!(node.incoming.try_recv().is_err());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn getblocktxn_sends_nothing_in_maintenance_mode() {
    use blvm_protocol::Block;
    let mut node = wired().await;
    let tx = spend(
        OutPoint {
            hash: [9u8; 32],
            index: 0,
        },
        1000,
    );
    let block = Block {
        header: BlockHeader {
            version: 4,
            prev_block_hash: [0u8; 32],
            merkle_root: [4u8; 32],
            timestamp: 1_700_000_010,
            bits: 0x207fffff,
            nonce: 3,
        },
        transactions: vec![tx].into(),
    };
    let hash = node.storage.blocks().get_block_hash(&block);
    node.storage.blocks().store_block(&block).unwrap();
    node.storage
        .blocks()
        .store_witness(&hash, &[vec![vec![vec![0x09]]]])
        .unwrap();
    node.manager.set_block_serve_maintenance_mode(true);
    node.manager
        .handle_getblocktxn(
            node.peer,
            &crate::network::protocol::GetBlockTxnMessage {
                block_hash: hash,
                indices: vec![0],
            },
        )
        .await
        .unwrap();
    assert!(node.incoming.try_recv().is_err());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn getblocktxn_w5_load_returns_the_stored_witness() {
    use blvm_protocol::Block;
    let mut node = wired().await;
    let tx = spend(
        OutPoint {
            hash: [9u8; 32],
            index: 0,
        },
        1000,
    );
    let block = Block {
        header: BlockHeader {
            version: 4,
            prev_block_hash: [0u8; 32],
            merkle_root: [4u8; 32],
            timestamp: 1_700_000_010,
            bits: 0x207fffff,
            nonce: 3,
        },
        transactions: vec![tx].into(),
    };
    let hash = node.storage.blocks().get_block_hash(&block);
    let stacks: Vec<Vec<Vec<Vec<u8>>>> = vec![vec![vec![vec![0x09u8, 0x08, 0x07]]]];
    let wire =
        blvm_protocol::serialization::block::serialize_block_with_witnesses(&block, &stacks, true);
    node.storage
        .blocks()
        .store_block_wire_bytes(&block, 0, &wire)
        .unwrap();
    node.manager
        .handle_getblocktxn(
            node.peer,
            &crate::network::protocol::GetBlockTxnMessage {
                block_hash: hash,
                indices: vec![0],
            },
        )
        .await
        .unwrap();
    let bytes = node.incoming.recv().await.unwrap();
    match ProtocolParser::parse_message(&bytes).unwrap() {
        ProtocolMessage::BlockTxn(msg) => {
            assert_eq!(msg.witnesses.as_ref(), Some(&stacks));
        }
        other => panic!("expected blocktxn, got {other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn getblocktxn_sends_nothing_when_the_witness_row_is_short() {
    use blvm_protocol::Block;
    let mut node = wired().await;
    let coinbase = spend(
        OutPoint {
            hash: [0u8; 32],
            index: 0xffff_ffff,
        },
        1000,
    );
    let spend_tx = spend(
        OutPoint {
            hash: [9u8; 32],
            index: 0,
        },
        1000,
    );
    let block = Block {
        header: BlockHeader {
            version: 4,
            prev_block_hash: [0u8; 32],
            merkle_root: [4u8; 32],
            timestamp: 1_700_000_010,
            bits: 0x207fffff,
            nonce: 3,
        },
        transactions: vec![coinbase, spend_tx].into(),
    };
    let hash = node.storage.blocks().get_block_hash(&block);
    node.storage.blocks().store_block(&block).unwrap();
    node.storage.blocks().store_height(1, &hash).unwrap();
    node.storage
        .blocks()
        .store_witness(&hash, &[vec![vec![vec![0x01]]]])
        .unwrap();
    node.manager
        .handle_getblocktxn(
            node.peer,
            &crate::network::protocol::GetBlockTxnMessage {
                block_hash: hash,
                indices: vec![0],
            },
        )
        .await
        .unwrap();
    assert!(node.incoming.try_recv().is_err());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mempool_reply_uses_wtxids_when_the_peer_negotiated_them() {
    use blvm_protocol::block::calculate_tx_id;
    let mut node = wired().await;
    {
        let mut states = node.manager.peer_states().write().await;
        states.get_mut(&node.peer).unwrap().wtxid_relay = true;
    }
    node.mempool
        .set_utxo_set_arc(Arc::new(tokio::sync::Mutex::new(funded_op_true())));
    let mut tx = spend(
        OutPoint {
            hash: [1u8; 32],
            index: 0,
        },
        1000,
    );
    tx.inputs[0].script_sig = vec![OP_1];
    assert!(node.mempool.add_transaction(tx.clone()).unwrap());
    let txid = calculate_tx_id(&tx);
    let wtxid = node.mempool.get_wtxid(&txid).unwrap();
    node.manager
        .dispatch_protocol_message(node.peer, &ProtocolMessage::MemPool, Vec::new())
        .await
        .unwrap();
    let bytes = node.incoming.recv().await.unwrap();
    match ProtocolParser::parse_message(&bytes).unwrap() {
        ProtocolMessage::Inv(InvMessage { inventory }) => {
            assert_eq!(inventory.len(), 1);
            assert_eq!(inventory[0].hash, wtxid);
        }
        other => panic!("expected inv, got {other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn later_mempool_request_sees_a_newly_admitted_tx() {
    use blvm_protocol::block::calculate_tx_id;
    let mut node = wired().await;
    node.mempool
        .set_utxo_set_arc(Arc::new(tokio::sync::Mutex::new(funded_op_true())));
    node.manager
        .dispatch_protocol_message(node.peer, &ProtocolMessage::MemPool, Vec::new())
        .await
        .unwrap();
    let _ = node.incoming.recv().await;
    let mut tx = spend(
        OutPoint {
            hash: [1u8; 32],
            index: 0,
        },
        1000,
    );
    tx.inputs[0].script_sig = vec![OP_1];
    assert!(node.mempool.add_transaction(tx.clone()).unwrap());
    let txid = calculate_tx_id(&tx);
    node.manager
        .dispatch_protocol_message(node.peer, &ProtocolMessage::MemPool, Vec::new())
        .await
        .unwrap();
    let bytes = node.incoming.recv().await.unwrap();
    match ProtocolParser::parse_message(&bytes).unwrap() {
        ProtocolMessage::Inv(InvMessage { inventory }) => {
            assert!(inventory.iter().any(|item| item.hash == txid));
        }
        other => panic!("expected inv, got {other:?}"),
    }
}

/// Admit a P2WSH spend whose wtxid differs from its txid. Returns (txid, wtxid).
fn admit_witness_spend(node: &Wired) -> ([u8; 32], [u8; 32]) {
    use blvm_protocol::block::calculate_tx_id;
    use blvm_protocol::opcodes::{OP_0, PUSH_32_BYTES};
    use sha2::{Digest, Sha256};

    let witness_script = vec![OP_1];
    let mut script_pubkey = vec![OP_0, PUSH_32_BYTES];
    script_pubkey.extend_from_slice(&Sha256::digest(&witness_script));
    let prevout = OutPoint {
        hash: [1u8; 32],
        index: 0,
    };
    let mut set = UtxoSet::default();
    set.insert(
        prevout,
        Arc::new(UTXO {
            value: 100_000,
            script_pubkey: script_pubkey.into(),
            height: 0,
            is_coinbase: false,
        }),
    );
    node.mempool
        .set_utxo_set_arc(Arc::new(tokio::sync::Mutex::new(set)));
    let mut tx = spend(prevout, 50_000);
    let mut output_script = vec![0x00, 0x14];
    output_script.extend_from_slice(&[0u8; 20]);
    tx.outputs[0].script_pubkey = output_script;
    let witness = vec![vec![witness_script]];
    assert!(
        node.mempool
            .add_transaction_with_witness(tx.clone(), Some(witness.clone()))
            .unwrap()
    );
    let txid = calculate_tx_id(&tx);
    let wtxid = crate::network::txhash::calculate_wtxid(&tx, Some(&witness));
    assert_ne!(txid, wtxid);
    (txid, wtxid)
}

async fn enable_wtxid_relay(node: &Wired, min_fee_rate: Option<u64>) {
    let mut states = node.manager.peer_states().write().await;
    let state = states.get_mut(&node.peer).unwrap();
    state.wtxid_relay = true;
    state.min_fee_rate = min_fee_rate;
}

async fn dispatch(node: &Wired, msg: ProtocolMessage) {
    node.manager
        .dispatch_protocol_message(node.peer, &msg, Vec::new())
        .await
        .unwrap();
}

fn next_reply(node: &mut Wired) -> Option<ProtocolMessage> {
    node.incoming
        .try_recv()
        .ok()
        .map(|bytes| ProtocolParser::parse_message(&bytes).unwrap())
}

fn inv_of(inv_type: u32, hashes: &[[u8; 32]]) -> ProtocolMessage {
    ProtocolMessage::Inv(InvMessage {
        inventory: hashes
            .iter()
            .map(|hash| InventoryVector {
                inv_type,
                hash: *hash,
            })
            .collect(),
    })
}

fn requested_hashes(node: &mut Wired) -> Vec<[u8; 32]> {
    match next_reply(node) {
        Some(ProtocolMessage::GetData(GetDataMessage { inventory })) => {
            inventory.into_iter().map(|item| item.hash).collect()
        }
        other => panic!("expected getdata, got {other:?}"),
    }
}

fn announced(node: &mut Wired) -> Vec<(u32, [u8; 32])> {
    match next_reply(node) {
        Some(ProtocolMessage::Inv(InvMessage { inventory })) => inventory
            .into_iter()
            .map(|item| (item.inv_type, item.hash))
            .collect(),
        other => panic!("expected inv, got {other:?}"),
    }
}

#[tokio::test]
async fn inv_requests_only_the_unknown_hash_once() {
    use crate::network::inventory::MSG_WTX;
    let mut node = wired().await;
    enable_wtxid_relay(&node, None).await;
    let (pooled_txid, pooled_wtxid) = admit_witness_spend(&node);

    let confirmed = spend(
        OutPoint {
            hash: [7u8; 32],
            index: 0,
        },
        1000,
    );
    let witness = vec![vec![vec![0xab]]];
    let index = node.storage.transactions();
    index
        .index_transaction(&confirmed, &[8u8; 32], 1, 0)
        .unwrap();
    index.index_wtxid(&confirmed, Some(&witness)).unwrap();
    let confirmed_txid = blvm_protocol::block::calculate_tx_id(&confirmed);
    let confirmed_wtxid = crate::network::txhash::calculate_wtxid(&confirmed, Some(&witness));
    assert_ne!(confirmed_txid, confirmed_wtxid);

    let unknown = [0x77u8; 32];
    dispatch(
        &node,
        inv_of(
            MSG_WTX,
            &[
                pooled_wtxid,
                pooled_txid,
                confirmed_wtxid,
                confirmed_txid,
                unknown,
                unknown,
            ],
        ),
    )
    .await;
    assert_eq!(requested_hashes(&mut node), vec![unknown]);
}

#[tokio::test]
async fn inv_requests_a_wtxid_again_after_it_leaves_the_pool() {
    use crate::network::inventory::MSG_WTX;
    let mut node = wired().await;
    enable_wtxid_relay(&node, None).await;
    let (txid, wtxid) = admit_witness_spend(&node);
    dispatch(&node, inv_of(MSG_WTX, &[wtxid])).await;
    assert!(next_reply(&mut node).is_none());
    assert!(node.mempool.remove_transaction(&txid));
    dispatch(&node, inv_of(MSG_WTX, &[wtxid])).await;
    assert_eq!(requested_hashes(&mut node), vec![wtxid]);
}

fn serve_fixture_block(transactions: Vec<Transaction>) -> blvm_protocol::Block {
    blvm_protocol::Block {
        header: header(),
        transactions: transactions.into(),
    }
}

fn fixture_spend(tag: u8) -> Transaction {
    spend(
        OutPoint {
            hash: [tag; 32],
            index: 0,
        },
        1000,
    )
}

fn coinbase_with_commitment() -> Transaction {
    let mut coinbase = spend(
        OutPoint {
            hash: [0u8; 32],
            index: 0xffff_ffff,
        },
        1000,
    );
    let mut script = vec![0x6a, 0x24, 0xaa, 0x21, 0xa9, 0xed];
    script.extend_from_slice(&[0x55; 32]);
    coinbase.outputs[0].script_pubkey = script;
    coinbase
}

async fn ask_blocktxn(
    node: &mut Wired,
    block_hash: [u8; 32],
    indices: Vec<u16>,
) -> Option<crate::network::protocol::BlockTxnMessage> {
    node.manager
        .handle_getblocktxn(
            node.peer,
            &crate::network::protocol::GetBlockTxnMessage {
                block_hash,
                indices,
            },
        )
        .await
        .unwrap();
    match next_reply(node) {
        None => None,
        Some(ProtocolMessage::BlockTxn(msg)) => Some(msg),
        Some(other) => panic!("expected blocktxn, got {other:?}"),
    }
}

#[tokio::test]
async fn getblocks_reply_follows_the_stored_witnessed_bit() {
    use crate::network::inventory::{MSG_BLOCK, MSG_WITNESS_BLOCK};
    use crate::network::protocol::GetBlocksMessage;
    let mut node = wired().await;
    let block = serve_fixture_block(vec![fixture_spend(9)]);
    let hash = node.storage.blocks().get_block_hash(&block);
    node.storage.blocks().store_block(&block).unwrap();
    node.storage.blocks().store_height(0, &hash).unwrap();
    let ask = || {
        ProtocolMessage::GetBlocks(GetBlocksMessage {
            version: 70016,
            block_locator_hashes: vec![],
            hash_stop: hash,
        })
    };
    dispatch(&node, ask()).await;
    assert_eq!(announced(&mut node), vec![(MSG_BLOCK, hash)]);
    // No witness data exists, so only the stored bit can change the reply.
    node.storage.blocks().write_back_witnessed(&[(hash, true)]);
    dispatch(&node, ask()).await;
    assert_eq!(announced(&mut node), vec![(MSG_WITNESS_BLOCK, hash)]);

    // Without a bit the reply falls back and stores the computed one.
    node.storage.blocks().remove_witness(&hash).unwrap();
    let mut missing = Vec::new();
    node.storage
        .blocks()
        .nonempty_witness_deferred(&hash, &mut missing)
        .unwrap();
    assert_eq!(missing, vec![(hash, false)]);
    dispatch(&node, ask()).await;
    assert_eq!(announced(&mut node), vec![(MSG_BLOCK, hash)]);
    missing.clear();
    node.storage
        .blocks()
        .nonempty_witness_deferred(&hash, &mut missing)
        .unwrap();
    assert!(missing.is_empty());
}

#[tokio::test]
async fn cmpctblock_that_misses_its_target_gets_no_reply() {
    use std::collections::HashSet;
    let (mut node, tip) = wired_at_height_one().await;
    let mut block = compact_child(&tip, 1);
    let honest = block.clone();
    // A valid target whose hash misses it: `check_proof_of_work` returns Ok(false).
    while blvm_protocol::pow::check_proof_of_work(&block.header).unwrap() {
        block.header.nonce += 1;
    }
    for prefilled in [HashSet::from([0]), HashSet::from([0, 1])] {
        let compact = crate::network::compact_blocks::create_compact_block(&block, 7, &prefilled);
        node.manager
            .handle_cmpctblock(node.peer, &compact)
            .await
            .unwrap();
        assert!(next_reply(&mut node).is_none());
    }
    assert!(node.manager.pending_compact.lock().unwrap().is_empty());
    assert_eq!(node.manager.pending_block_queue_len(), 0);

    let compact =
        crate::network::compact_blocks::create_compact_block(&honest, 7, &HashSet::from([0]));
    node.manager
        .handle_cmpctblock(node.peer, &compact)
        .await
        .unwrap();
    assert!(matches!(
        next_reply(&mut node),
        Some(ProtocolMessage::GetBlockTxn(_))
    ));
}

#[tokio::test]
async fn getblocktxn_sends_nothing_when_a_requested_tx_is_denied() {
    let mut node = wired().await;
    let block = serve_fixture_block(vec![fixture_spend(1), fixture_spend(2)]);
    let hash = node.storage.blocks().get_block_hash(&block);
    let rows = vec![vec![vec![vec![0x01]]], vec![vec![vec![0x02]]]];
    node.storage.blocks().store_block(&block).unwrap();
    node.storage.blocks().store_witness(&hash, &rows).unwrap();
    let denied = blvm_protocol::block::calculate_tx_id(&block.transactions[1]);
    node.manager.merge_tx_serve_denylist(&[denied]);

    assert!(ask_blocktxn(&mut node, hash, vec![0, 1]).await.is_none());
    let reply = ask_blocktxn(&mut node, hash, vec![0])
        .await
        .expect("an allowed index is still served");
    assert_eq!(reply.transactions, vec![block.transactions[0].clone()]);
    assert_eq!(reply.witnesses, Some(vec![rows[0].clone()]));
}

#[tokio::test]
async fn getblocktxn_returns_rows_in_request_order_from_one_load() {
    let mut node = wired().await;
    let block = serve_fixture_block(vec![fixture_spend(1), fixture_spend(2), fixture_spend(3)]);
    let hash = node.storage.blocks().get_block_hash(&block);
    let rows: Vec<Vec<Vec<Vec<u8>>>> = (1..=3u8).map(|i| vec![vec![vec![i]]]).collect();
    node.storage.blocks().store_block(&block).unwrap();
    node.storage.blocks().store_witness(&hash, &rows).unwrap();
    let before = node.storage.blocks().witness_load_count();
    let reply = ask_blocktxn(&mut node, hash, vec![2, 0]).await.unwrap();
    assert_eq!(node.storage.blocks().witness_load_count() - before, 1);
    assert_eq!(
        reply.transactions,
        vec![block.transactions[2].clone(), block.transactions[0].clone()]
    );
    assert_eq!(
        reply.witnesses,
        Some(vec![rows[2].clone(), rows[0].clone()])
    );
}

#[tokio::test]
async fn getblocktxn_sends_nothing_for_a_stripped_witness_block() {
    let mut node = wired().await;
    let block = serve_fixture_block(vec![coinbase_with_commitment(), fixture_spend(2)]);
    let hash = node.storage.blocks().get_block_hash(&block);
    node.storage.blocks().store_block(&block).unwrap();

    // Unknown height: the commitment alone marks the block as segwit.
    assert!(ask_blocktxn(&mut node, hash, vec![1]).await.is_none());
    // Known height with segwit active.
    node.storage.blocks().store_height(1, &hash).unwrap();
    assert!(ask_blocktxn(&mut node, hash, vec![1]).await.is_none());
    // Empty stacks are as stripped as a missing row.
    node.storage
        .blocks()
        .store_witness(&hash, &[vec![vec![]], vec![vec![]]])
        .unwrap();
    assert!(ask_blocktxn(&mut node, hash, vec![1]).await.is_none());

    let rows = vec![vec![vec![vec![0u8; 32]]], vec![vec![vec![0x02]]]];
    node.storage.blocks().store_witness(&hash, &rows).unwrap();
    let reply = ask_blocktxn(&mut node, hash, vec![1]).await.unwrap();
    assert_eq!(reply.witnesses, Some(vec![rows[1].clone()]));
}

#[tokio::test]
async fn getblocktxn_reads_segwit_activation_from_the_stored_height() {
    // Mainnet segwit is off at height 1, so empty witnesses are acceptable there.
    let dir = tempfile::TempDir::new().unwrap();
    let storage = Arc::new(Storage::new(dir.path()).unwrap());
    let mempool = Arc::new(MempoolManager::new());
    let protocol = Arc::new(BitcoinProtocolEngine::new(ProtocolVersion::BitcoinV1).unwrap());
    let manager = crate::network::NetworkManager::new("127.0.0.1:0".parse().unwrap())
        .with_dependencies(protocol, Arc::clone(&storage), Arc::clone(&mempool));
    let peer: SocketAddr = "127.0.0.1:18445".parse().unwrap();
    let (peer_conn, incoming) = Peer::pair_for_testing(peer);
    manager
        .peer_manager_mutex()
        .lock()
        .await
        .add_peer(TransportAddr::Tcp(peer), peer_conn)
        .unwrap();
    let mut node = Wired {
        manager,
        peer,
        incoming,
        storage,
        mempool,
        _dir: dir,
    };
    let block = serve_fixture_block(vec![coinbase_with_commitment()]);
    let hash = node.storage.blocks().get_block_hash(&block);
    node.storage.blocks().store_block(&block).unwrap();
    node.storage.blocks().store_height(1, &hash).unwrap();
    let reply = ask_blocktxn(&mut node, hash, vec![0])
        .await
        .expect("pre-segwit height serves without witnesses");
    assert_eq!(reply.transactions.len(), 1);
    assert!(reply.witnesses.is_none());
}

#[tokio::test]
async fn getblocktxn_serves_a_legacy_block_without_witnesses() {
    let mut node = wired().await;
    let block = serve_fixture_block(vec![fixture_spend(1)]);
    let hash = node.storage.blocks().get_block_hash(&block);
    assert!(ask_blocktxn(&mut node, hash, vec![0]).await.is_none());
    node.storage.blocks().store_block(&block).unwrap();
    let reply = ask_blocktxn(&mut node, hash, vec![0]).await.unwrap();
    assert_eq!(reply.transactions, vec![block.transactions[0].clone()]);
    assert!(reply.witnesses.is_none());
}

#[tokio::test]
async fn getblocktxn_index_past_the_end_is_still_an_error() {
    let node = wired().await;
    let block = serve_fixture_block(vec![fixture_spend(1)]);
    let hash = node.storage.blocks().get_block_hash(&block);
    node.storage.blocks().store_block(&block).unwrap();
    let err = node
        .manager
        .handle_getblocktxn(
            node.peer,
            &crate::network::protocol::GetBlockTxnMessage {
                block_hash: hash,
                indices: vec![1],
            },
        )
        .await
        .unwrap_err();
    assert!(err.to_string().contains("past end"), "{err}");
}

#[tokio::test]
async fn mempool_reply_filters_by_txid_fee_and_announces_the_wtxid() {
    use crate::network::inventory::MSG_WTX;
    let mut node = wired().await;
    let (txid, wtxid) = admit_witness_spend(&node);
    let (fee, vsize) = node.mempool.cached_fee_basis(&txid).expect("fee basis");
    let rate = fee * 1000 / vsize;

    enable_wtxid_relay(&node, Some(rate)).await;
    dispatch(&node, ProtocolMessage::MemPool).await;
    assert_eq!(announced(&mut node), vec![(MSG_WTX, wtxid)]);

    enable_wtxid_relay(&node, Some(rate + 1)).await;
    dispatch(&node, ProtocolMessage::MemPool).await;
    assert!(announced(&mut node).is_empty());
}

#[tokio::test]
async fn mempool_request_is_dropped_only_while_that_peers_reply_is_in_flight() {
    let mut node = wired().await;
    let (txid, _) = admit_witness_spend(&node);
    let other: SocketAddr = "127.0.0.1:18999".parse().unwrap();
    node.manager
        .mempool_reply_inflight
        .lock()
        .unwrap()
        .extend([node.peer, other]);

    dispatch(&node, ProtocolMessage::MemPool).await;
    assert!(next_reply(&mut node).is_none());
    // The dropped request must not release the reply that is still running.
    assert!(
        node.manager
            .mempool_reply_inflight
            .lock()
            .unwrap()
            .remove(&node.peer)
    );

    dispatch(&node, ProtocolMessage::MemPool).await;
    assert_eq!(announced(&mut node), vec![(MSG_WITNESS_TX, txid)]);
    let inflight = node.manager.mempool_reply_inflight.lock().unwrap();
    assert!(!inflight.contains(&node.peer));
    assert!(inflight.contains(&other));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn disconnect_clears_the_in_flight_mempool_reply() {
    let node = wired().await;
    let other: SocketAddr = "127.0.0.1:18999".parse().unwrap();
    node.manager
        .mempool_reply_inflight
        .lock()
        .unwrap()
        .extend([node.peer, other]);
    node.manager
        .peer_manager_mutex()
        .lock()
        .await
        .get_peer_mut(&TransportAddr::Tcp(node.peer))
        .unwrap()
        .shutdown_connection();
    crate::network::network_message_dispatch::handle_network_message(
        &node.manager,
        crate::network::NetworkMessage::PeerDisconnected(TransportAddr::Tcp(node.peer)),
    )
    .await
    .unwrap();
    let inflight = node.manager.mempool_reply_inflight.lock().unwrap();
    assert!(!inflight.contains(&node.peer));
    assert!(inflight.contains(&other));
}

fn gossip_addr(last: u8) -> crate::network::protocol::NetworkAddress {
    let mut ip = [0u8; 16];
    ip[10] = 0xff;
    ip[11] = 0xff;
    ip[12..16].copy_from_slice(&[8, 8, 8, last]);
    crate::network::protocol::NetworkAddress {
        services: 1,
        ip,
        port: 8333,
        time: crate::utils::current_timestamp() as u32,
    }
}

async fn set_role(node: &Wired, role: Option<crate::network::peer::OutboundRole>) {
    node.manager
        .peer_manager_mutex()
        .lock()
        .await
        .get_peer_mut(&TransportAddr::Tcp(node.peer))
        .unwrap()
        .set_outbound_role(role);
}

#[tokio::test]
async fn address_gossip_from_a_block_relay_only_peer_is_ignored() {
    use crate::network::peer::OutboundRole;
    use crate::network::protocol::{AddrMessage, AddrV2Message};
    use blvm_protocol::network::{AddressType, NetworkAddressV2};

    let mut node = wired().await;
    set_role(&node, Some(OutboundRole::BlockRelayOnly)).await;
    let too_many = node.manager.protocol_limits().max_addr_to_send + 1;
    let v2 = NetworkAddressV2 {
        time: crate::utils::current_timestamp() as u32,
        services: 1,
        address_type: AddressType::IPv4,
        address: vec![8, 8, 4, 4],
        port: 8333,
    };
    let addr = ProtocolMessage::Addr(AddrMessage {
        addresses: vec![gossip_addr(8)],
    });
    for msg in [
        addr.clone(),
        ProtocolMessage::Addr(AddrMessage {
            addresses: vec![gossip_addr(8); too_many],
        }),
        ProtocolMessage::AddrV2(AddrV2Message {
            addresses: vec![v2.clone()],
        }),
        ProtocolMessage::AddrV2(AddrV2Message {
            addresses: vec![v2; too_many],
        }),
        ProtocolMessage::GetAddr,
    ] {
        node.manager
            .dispatch_protocol_message(node.peer, &msg, Vec::new())
            .await
            .unwrap();
    }
    assert_eq!(node.manager.address_database().read().await.len(), 0);
    assert!(node.incoming.try_recv().is_err());
    assert!(node.manager.ban_list().read().await.is_empty());
    assert!(node.manager.drain_peer_messages_for_test().await.is_empty());

    set_role(&node, Some(OutboundRole::FullRelay)).await;
    for msg in [addr, ProtocolMessage::GetAddr] {
        node.manager
            .dispatch_protocol_message(node.peer, &msg, Vec::new())
            .await
            .unwrap();
    }
    assert_eq!(node.manager.address_database().read().await.len(), 1);
    assert!(node.incoming.try_recv().is_ok());
}

#[tokio::test]
async fn address_relay_skips_block_relay_only_peers_and_feelers() {
    use crate::network::peer::OutboundRole;

    // The wired peer sorts first, so it would be chosen if it were eligible.
    let mut node = wired().await;
    set_role(&node, Some(OutboundRole::BlockRelayOnly)).await;
    let mut receivers = Vec::new();
    for (port, role) in [
        (20001, OutboundRole::Feeler),
        (20002, OutboundRole::FullRelay),
        (20003, OutboundRole::FullRelay),
    ] {
        let addr: SocketAddr = format!("127.0.0.1:{port}").parse().unwrap();
        let (mut peer, rx) = Peer::pair_for_testing(addr);
        peer.set_outbound_role(Some(role));
        node.manager
            .peer_manager_mutex()
            .lock()
            .await
            .add_peer(TransportAddr::Tcp(addr), peer)
            .unwrap();
        receivers.push(rx);
    }
    let mut received = |node: &mut Wired| {
        let mut got = vec![node.incoming.try_recv().is_ok()];
        got.extend(receivers.iter_mut().map(|rx| rx.try_recv().is_ok()));
        got
    };
    node.manager
        .relay_addresses("9.9.9.9:8333".parse().unwrap(), &[gossip_addr(4)])
        .await
        .unwrap();
    assert_eq!(received(&mut node), [false, false, true, true]);
    node.manager
        .advertise_self("8.8.8.8:8333".parse().unwrap(), 1)
        .await
        .unwrap();
    assert_eq!(received(&mut node), [false, false, true, true]);
}

#[tokio::test]
async fn a_connected_block_relay_only_address_is_not_relayed() {
    use crate::network::peer::OutboundRole;
    let mut node = wired().await;
    let hidden: SocketAddr = "8.8.8.8:8333".parse().unwrap();
    let (mut peer, mut hidden_rx) = Peer::pair_for_testing(hidden);
    peer.set_outbound_role(Some(OutboundRole::BlockRelayOnly));
    node.manager
        .peer_manager_mutex()
        .lock()
        .await
        .add_peer(TransportAddr::Tcp(hidden), peer)
        .unwrap();
    assert!(node.manager.outbound_role_is_block_only(hidden).await);
    assert!(!node.manager.outbound_role_is_block_only(node.peer).await);
    let sender: SocketAddr = "9.9.9.9:8333".parse().unwrap();
    node.manager
        .relay_addresses(sender, &[gossip_addr(8)])
        .await
        .unwrap();
    assert!(node.incoming.try_recv().is_err());
    node.manager
        .relay_addresses(sender, &[gossip_addr(4)])
        .await
        .unwrap();
    assert!(node.incoming.try_recv().is_ok());
    assert!(hidden_rx.try_recv().is_err());
}

const COMPACT_FIXTURE_COIN: OutPoint = OutPoint {
    hash: [0x77; 32],
    index: 0,
};

/// A wired node whose tip is one block above genesis.
async fn wired_at_height_one() -> (Wired, BlockHeader) {
    let (node, genesis_hash, genesis) = unsolicited_genesis().await;
    let tip = BlockHeader {
        prev_block_hash: genesis_hash,
        merkle_root: [9u8; 32],
        timestamp: genesis.timestamp + 1,
        ..genesis
    };
    let tip_hash = block_hash_from_header(&tip);
    node.storage
        .blocks()
        .store_headers_batch(&[(tip_hash, tip.clone(), 1)])
        .unwrap();
    node.storage.chain().update_tip(&tip_hash, &tip, 1).unwrap();
    node.storage
        .utxos()
        .add_utxo(
            &COMPACT_FIXTURE_COIN,
            &UTXO {
                value: 50_000,
                script_pubkey: vec![OP_1].into(),
                height: 1,
                is_coinbase: true,
            },
        )
        .unwrap();
    (node, tip)
}

fn compact_child(parent: &BlockHeader, tag: u8) -> blvm_protocol::Block {
    let transactions = vec![fixture_spend(tag), fixture_spend(tag + 100)];
    let mut header = BlockHeader {
        version: 4,
        prev_block_hash: block_hash_from_header(parent),
        merkle_root: blvm_protocol::mining::calculate_merkle_root(&transactions).unwrap(),
        timestamp: parent.timestamp + 1,
        bits: 0x207f_ffff,
        nonce: 0,
    };
    blvm_protocol::pow::meet_regtest_proof_of_work(&mut header);
    blvm_protocol::Block {
        header,
        transactions: transactions.into(),
    }
}

fn compact_of(block: &blvm_protocol::Block, whole: bool) -> blvm_protocol::bip152::CompactBlock {
    let prefilled = if whole {
        std::collections::HashSet::from([0, 1])
    } else {
        std::collections::HashSet::from([0])
    };
    crate::network::compact_blocks::create_compact_block(block, 7, &prefilled)
}

async fn second_peer(node: &Wired) -> (SocketAddr, tokio::sync::mpsc::Receiver<Vec<u8>>) {
    let addr: SocketAddr = "127.0.0.2:18444".parse().unwrap();
    let (conn, rx) = Peer::pair_for_testing(addr);
    node.manager
        .peer_manager_mutex()
        .lock()
        .await
        .add_peer(TransportAddr::Tcp(addr), conn)
        .unwrap();
    (addr, rx)
}

fn requested_block(rx: &mut tokio::sync::mpsc::Receiver<Vec<u8>>) -> Option<[u8; 32]> {
    let bytes = rx.try_recv().ok()?;
    match ProtocolParser::parse_message(&bytes).unwrap() {
        ProtocolMessage::GetData(msg) => Some(msg.inventory[0].hash),
        other => panic!("expected getdata, got {other:?}"),
    }
}

#[tokio::test]
async fn cmpctblock_credits_its_sender_and_is_rebuilt_once() {
    let (mut node, tip) = wired_at_height_one().await;
    let block = compact_child(&tip, 1);
    let hash = block_hash_from_header(&block.header);

    node.manager
        .handle_cmpctblock(node.peer, &compact_of(&block, true))
        .await
        .unwrap();
    assert_eq!(node.manager.pending_block_queue_len(), 1);
    assert_eq!(
        node.storage.blocks().get_hash_by_height(2).unwrap(),
        Some(hash)
    );
    assert_eq!(
        node.manager.peer_states().read().await[&node.peer].known_header_height,
        Some(2)
    );
    assert!(
        node.manager
            .peer_manager_mutex()
            .lock()
            .await
            .get_peer(&TransportAddr::Tcp(node.peer))
            .unwrap()
            .last_block_announcement()
            .is_some()
    );

    // Queued but not stored yet.
    node.manager
        .handle_cmpctblock(node.peer, &compact_of(&block, false))
        .await
        .unwrap();
    assert!(next_reply(&mut node).is_none());

    // Stored, and no longer remembered.
    *node.manager.recent_compact.lock().unwrap() = Default::default();
    node.storage.blocks().store_block(&block).unwrap();
    node.manager
        .handle_cmpctblock(node.peer, &compact_of(&block, false))
        .await
        .unwrap();
    assert!(next_reply(&mut node).is_none());
    assert_eq!(node.manager.pending_block_queue_len(), 1);
}

#[tokio::test]
async fn cmpctblock_off_the_chain_is_ignored() {
    let (mut node, tip) = wired_at_height_one().await;
    let orphan = compact_child(&header(), 1);
    let mut late = compact_child(&tip, 2);
    late.header.timestamp = crate::utils::current_timestamp() + 8000;
    blvm_protocol::pow::meet_regtest_proof_of_work(&mut late.header);
    // The parent header is known, but nobody is fetching its body.
    let parent = compact_child(&tip, 3);
    let parent_hash = block_hash_from_header(&parent.header);
    node.storage
        .blocks()
        .store_headers_batch(&[(parent_hash, parent.header.clone(), 2)])
        .unwrap();
    let early = compact_child(&parent.header, 4);

    for block in [&orphan, &late, &early] {
        node.manager
            .handle_cmpctblock(node.peer, &compact_of(block, false))
            .await
            .unwrap();
        assert!(next_reply(&mut node).is_none());
    }
    assert!(node.manager.pending_compact.lock().unwrap().is_empty());

    for block in [&parent, &early] {
        node.manager
            .handle_cmpctblock(node.peer, &compact_of(block, false))
            .await
            .unwrap();
        assert!(matches!(
            next_reply(&mut node),
            Some(ProtocolMessage::GetBlockTxn(_))
        ));
    }

    // At genesis, initial sync owns block download.
    let (mut fresh, _, genesis) = unsolicited_genesis().await;
    fresh
        .manager
        .handle_cmpctblock(fresh.peer, &compact_of(&compact_child(&genesis, 1), false))
        .await
        .unwrap();
    assert!(next_reply(&mut fresh).is_none());
}

#[tokio::test(start_paused = true)]
async fn a_stalled_cmpctblock_is_fetched_whole_from_another_announcer() {
    let (mut node, tip) = wired_at_height_one().await;
    let (other, mut other_rx) = second_peer(&node).await;
    let block = compact_child(&tip, 1);
    let hash = block_hash_from_header(&block.header);
    let compact = compact_of(&block, false);
    node.manager
        .handle_cmpctblock(node.peer, &compact)
        .await
        .unwrap();
    node.manager
        .handle_cmpctblock(other, &compact)
        .await
        .unwrap();
    assert!(next_reply(&mut node).is_some());
    assert!(other_rx.try_recv().is_err());
    assert!(
        node.manager
            .inventory()
            .lock()
            .unwrap()
            .has_pending_request(&hash)
    );

    tokio::time::sleep(crate::network::compact_relay::COMPACT_FILL_TIMEOUT * 2).await;
    assert_eq!(requested_block(&mut other_rx), Some(hash));
    assert!(next_reply(&mut node).is_none());
    assert!(node.manager.pending_compact.lock().unwrap().is_empty());

    // With no other announcer the owner is asked.
    let lone = compact_child(&tip, 2);
    node.manager
        .handle_cmpctblock(node.peer, &compact_of(&lone, false))
        .await
        .unwrap();
    assert!(next_reply(&mut node).is_some());
    tokio::time::sleep(crate::network::compact_relay::COMPACT_FILL_TIMEOUT * 2).await;
    assert_eq!(
        requested_block(&mut node.incoming),
        Some(block_hash_from_header(&lone.header))
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_departed_cmpctblock_owner_hands_off_to_another_announcer() {
    let (node, tip) = wired_at_height_one().await;
    let (other, mut other_rx) = second_peer(&node).await;
    let block = compact_child(&tip, 1);
    let compact = compact_of(&block, false);
    node.manager
        .handle_cmpctblock(node.peer, &compact)
        .await
        .unwrap();
    node.manager
        .handle_cmpctblock(other, &compact)
        .await
        .unwrap();

    node.manager
        .peer_manager_mutex()
        .lock()
        .await
        .get_peer_mut(&TransportAddr::Tcp(node.peer))
        .unwrap()
        .shutdown_connection();
    crate::network::network_message_dispatch::handle_network_message(
        &node.manager,
        NetworkMessage::PeerDisconnected(TransportAddr::Tcp(node.peer)),
    )
    .await
    .unwrap();
    assert_eq!(
        requested_block(&mut other_rx),
        Some(block_hash_from_header(&block.header))
    );
    assert!(node.manager.pending_compact.lock().unwrap().is_empty());
}

#[tokio::test]
async fn cmpctblock_waits_for_live_utxo_state() {
    let (mut node, tip) = wired_at_height_one().await;
    node.storage
        .utxos()
        .remove_utxo(&COMPACT_FIXTURE_COIN)
        .unwrap();
    node.manager
        .handle_cmpctblock(node.peer, &compact_of(&compact_child(&tip, 1), false))
        .await
        .unwrap();
    assert!(next_reply(&mut node).is_none());
    assert!(node.manager.pending_compact.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_rebuilt_cmpctblock_stays_in_flight_until_processed() {
    let (node, tip) = wired_at_height_one().await;
    let in_flight = |hash| {
        node.manager
            .inventory()
            .lock()
            .unwrap()
            .has_pending_request(&hash)
    };
    let block = compact_child(&tip, 1);
    let hash = block_hash_from_header(&block.header);
    node.manager
        .handle_cmpctblock(node.peer, &compact_of(&block, true))
        .await
        .unwrap();
    assert!(in_flight(hash));
    node.manager.finish_compact(&hash, true).await;
    assert!(!in_flight(hash));

    // A full body that arrives first ends the assembly once it is accepted.
    let other = compact_child(&tip, 2);
    let other_hash = block_hash_from_header(&other.header);
    node.manager
        .handle_cmpctblock(node.peer, &compact_of(&other, false))
        .await
        .unwrap();
    assert!(in_flight(other_hash));
    node.manager
        .enqueue_unsolicited_block_payload(node.peer, other_hash, vec![0; 80])
        .await
        .unwrap();
    assert!(in_flight(other_hash));
    node.manager.finish_compact(&other_hash, false).await;
    assert!(in_flight(other_hash));
    assert_eq!(node.manager.pending_compact.lock().unwrap().len(), 1);
    node.manager.finish_compact(&other_hash, true).await;
    assert!(!in_flight(other_hash));
    assert!(node.manager.pending_compact.lock().unwrap().is_empty());
}

fn in_flight(node: &Wired, hash: &[u8; 32]) -> bool {
    node.manager
        .inventory()
        .lock()
        .unwrap()
        .has_pending_request(hash)
}

fn pending_count(node: &Wired) -> usize {
    node.manager.pending_compact.lock().unwrap().len()
}

fn fill_of(block: &blvm_protocol::Block) -> crate::network::protocol::BlockTxnMessage {
    crate::network::protocol::BlockTxnMessage {
        block_hash: block_hash_from_header(&block.header),
        transactions: vec![block.transactions[1].clone()],
        witnesses: None,
    }
}

async fn offer(node: &Wired, peer: SocketAddr, block: &blvm_protocol::Block, whole: bool) {
    node.manager
        .handle_cmpctblock(peer, &compact_of(block, whole))
        .await
        .unwrap();
}

fn remine(mut block: blvm_protocol::Block) -> blvm_protocol::Block {
    block.header.nonce = 0;
    blvm_protocol::pow::meet_regtest_proof_of_work(&mut block.header);
    block
}

async fn extra_peer(node: &Wired, host: u8) -> (SocketAddr, tokio::sync::mpsc::Receiver<Vec<u8>>) {
    let addr = SocketAddr::from(([127, 0, 1, host], 18444));
    let (conn, rx) = Peer::pair_for_testing(addr);
    node.manager
        .peer_manager_mutex()
        .lock()
        .await
        .add_peer(TransportAddr::Tcp(addr), conn)
        .unwrap();
    let mut state = PeerState::new();
    state.handshake_complete = true;
    node.manager.peer_states().write().await.insert(addr, state);
    (addr, rx)
}

#[tokio::test]
async fn a_filled_cmpctblock_reaches_the_queue_over_the_wire() {
    use crate::network::protocol::CompactBlockMessage;
    let (mut node, tip) = wired_at_height_one().await;
    let block = compact_child(&tip, 1);
    let hash = block_hash_from_header(&block.header);
    let wire = |message: ProtocolMessage| {
        let bytes = ProtocolParser::serialize_message(&message).unwrap();
        (ProtocolParser::parse_message(&bytes).unwrap(), bytes)
    };
    let (message, bytes) = wire(ProtocolMessage::CmpctBlock(CompactBlockMessage {
        compact_block: compact_of(&block, false),
    }));
    node.manager
        .dispatch_protocol_message(node.peer, &message, bytes)
        .await
        .unwrap();
    assert!(matches!(
        next_reply(&mut node),
        Some(ProtocolMessage::GetBlockTxn(_))
    ));
    let best = node
        .manager
        .peer_manager_mutex()
        .lock()
        .await
        .get_peer(&TransportAddr::Tcp(node.peer))
        .unwrap()
        .best_block_height();
    assert_eq!(best, Some(2));

    // An `inv` for the same block does not start a second download.
    let inv =
        ProtocolParser::serialize_message(&inv_of(crate::network::inventory::MSG_BLOCK, &[hash]))
            .unwrap();
    node.manager
        .process_announced_block_inventory(&inv, node.peer)
        .await
        .unwrap();
    assert!(next_reply(&mut node).is_none());

    let (message, bytes) = wire(ProtocolMessage::BlockTxn(fill_of(&block)));
    node.manager
        .dispatch_protocol_message(node.peer, &message, bytes)
        .await
        .unwrap();
    let queued = node.manager.try_recv_block().unwrap();
    let (rebuilt, _) = crate::node::block_processor::parse_block_from_wire(&queued).unwrap();
    assert_eq!(rebuilt, block);
    assert!(in_flight(&node, &hash));
    assert_eq!(pending_count(&node), 0);
}

#[tokio::test]
async fn a_later_announcer_of_a_known_cmpctblock_is_credited() {
    let (node, tip) = wired_at_height_one().await;
    let (other, mut other_rx) = extra_peer(&node, 1).await;
    let block = compact_child(&tip, 1);
    offer(&node, node.peer, &block, true).await;
    offer(&node, other, &block, false).await;
    assert!(other_rx.try_recv().is_err());
    assert_eq!(
        node.manager.peer_states().read().await[&other].known_header_height,
        Some(2)
    );
    assert!(
        node.manager
            .peer_manager_mutex()
            .lock()
            .await
            .get_peer(&TransportAddr::Tcp(other))
            .unwrap()
            .last_block_announcement()
            .is_some()
    );
}

#[tokio::test]
async fn cmpctblock_admission_covers_the_tip_and_sixteen_above() {
    let (mut node, tip) = wired_at_height_one().await;
    let blocks = node.storage.blocks();
    let genesis = blocks.get_header(&tip.prev_block_hash).unwrap().unwrap();
    blocks
        .store_block(&blvm_protocol::Block {
            header: genesis.clone(),
            transactions: Vec::new().into_boxed_slice(),
        })
        .unwrap();

    // A sibling of the tip is rebuilt and leaves the active height alone.
    let sibling = compact_child(&genesis, 1);
    let sibling_hash = block_hash_from_header(&sibling.header);
    offer(&node, node.peer, &sibling, true).await;
    assert_eq!(node.manager.pending_block_queue_len(), 1);
    assert_eq!(
        blocks.get_hash_by_height(1).unwrap(),
        Some(block_hash_from_header(&tip))
    );
    assert_eq!(blocks.get_height_by_hash(&sibling_hash).unwrap(), Some(1));

    // Its child follows while the sibling waits in the queue.
    offer(&node, node.peer, &compact_child(&sibling.header, 2), true).await;
    assert_eq!(node.manager.pending_block_queue_len(), 2);

    // A child of a header-only sibling waits for that sibling's body.
    let bare = compact_child(&genesis, 4);
    let bare_hash = block_hash_from_header(&bare.header);
    blocks
        .store_headers_batch(&[(bare_hash, bare.header.clone(), 1)])
        .unwrap();
    let child = compact_child(&bare.header, 5);
    offer(&node, node.peer, &child, true).await;
    assert_eq!(node.manager.pending_block_queue_len(), 2);
    blocks.store_block(&bare).unwrap();
    offer(&node, node.peer, &child, true).await;
    assert_eq!(node.manager.pending_block_queue_len(), 3);

    let mut parent = tip.clone();
    for step in 1..=17u8 {
        let next = compact_child(&parent, 10 + step);
        let hash = block_hash_from_header(&next.header);
        offer(&node, node.peer, &next, false).await;
        if step <= 16 {
            assert!(next_reply(&mut node).is_some(), "step {step}");
            assert!(in_flight(&node, &hash));
        } else {
            assert!(next_reply(&mut node).is_none());
            assert!(blocks.get_header(&hash).unwrap().is_none());
        }
        parent = next.header.clone();
    }

    // Below the tip nothing is rebuilt.
    let above = compact_child(&tip, 11);
    let above_hash = block_hash_from_header(&above.header);
    node.storage
        .chain()
        .update_tip(&above_hash, &above.header, 2)
        .unwrap();
    let before = node.manager.pending_block_queue_len();
    offer(&node, node.peer, &compact_child(&genesis, 3), true).await;
    assert_eq!(node.manager.pending_block_queue_len(), before);
}

#[tokio::test]
async fn invalid_or_unproven_cmpctblock_headers_are_refused() {
    let (mut node, tip) = wired_at_height_one().await;
    let invalid = compact_child(&tip, 1);
    node.storage
        .chain()
        .mark_invalid(&block_hash_from_header(&invalid.header))
        .unwrap();
    let mut unproven = compact_child(&tip, 2);
    while blvm_protocol::pow::check_proof_of_work(&unproven.header).unwrap_or(false) {
        unproven.header.nonce += 1;
    }
    let mut undated = compact_child(&tip, 3);
    undated.header.timestamp = 0;
    let undated = remine(undated);
    for block in [&invalid, &unproven, &undated] {
        offer(&node, node.peer, block, false).await;
        assert!(next_reply(&mut node).is_none());
        assert!(
            node.storage
                .blocks()
                .get_header(&block_hash_from_header(&block.header))
                .unwrap()
                .is_none()
        );
    }
    assert_eq!(
        node.manager.peer_states().read().await[&node.peer].known_header_height,
        None
    );
}

#[tokio::test]
async fn a_cmpctblock_refused_for_missing_coins_leaves_its_header() {
    let (node, tip) = wired_at_height_one().await;
    node.storage
        .utxos()
        .remove_utxo(&COMPACT_FIXTURE_COIN)
        .unwrap();
    let block = compact_child(&tip, 1);
    let hash = block_hash_from_header(&block.header);
    offer(&node, node.peer, &block, true).await;
    assert_eq!(node.manager.pending_block_queue_len(), 0);
    assert!(!in_flight(&node, &hash));
    assert_eq!(
        node.storage.blocks().get_hash_by_height(2).unwrap(),
        Some(hash)
    );
}

#[tokio::test]
async fn a_bad_cmpctblock_body_falls_back_to_the_full_block() {
    let (mut node, tip) = wired_at_height_one().await;

    let mut wrong_root = compact_child(&tip, 1);
    wrong_root.transactions[1] = fixture_spend(50);
    let hash = block_hash_from_header(&wrong_root.header);
    assert!(
        node.manager
            .handle_cmpctblock(node.peer, &compact_of(&wrong_root, true))
            .await
            .is_err()
    );
    assert_eq!(requested_block(&mut node.incoming), Some(hash));
    assert!(in_flight(&node, &hash));
    assert!(!node.manager.compact_recently_completed(&hash));

    assert!(
        node.manager
            .handle_cmpctblock(node.peer, &compact_of(&wrong_root, false))
            .await
            .is_ok()
    );
    assert!(next_reply(&mut node).is_some());
    assert!(
        node.manager
            .handle_blocktxn_fill(node.peer, &fill_of(&wrong_root))
            .await
            .is_err()
    );
    assert_eq!(requested_block(&mut node.incoming), Some(hash));

    let mut empty_fill = fill_of(&wrong_root);
    empty_fill.transactions.clear();
    offer(&node, node.peer, &wrong_root, false).await;
    assert!(next_reply(&mut node).is_some());
    assert!(
        node.manager
            .handle_blocktxn_fill(node.peer, &empty_fill)
            .await
            .is_err()
    );
    assert_eq!(requested_block(&mut node.incoming), Some(hash));
    assert!(in_flight(&node, &hash));
    assert_eq!(node.manager.pending_block_queue_len(), 0);
}

#[tokio::test]
async fn cmpctblocks_over_budget_are_fetched_whole_or_released() {
    use crate::network::compact_blocks::{MAX_COMPACT_MISSING, MAX_PENDING_COMPACT};
    let (mut node, tip) = wired_at_height_one().await;

    let mut large = compact_child(&tip, 1);
    large.transactions = (0..=MAX_COMPACT_MISSING as u32 + 1)
        .map(|index| {
            spend(
                OutPoint {
                    hash: [0x33; 32],
                    index,
                },
                1000,
            )
        })
        .collect();
    large.header.merkle_root =
        blvm_protocol::mining::calculate_merkle_root(&large.transactions).unwrap();
    let large = remine(large);
    let large_hash = block_hash_from_header(&large.header);
    offer(&node, node.peer, &large, false).await;
    assert_eq!(requested_block(&mut node.incoming), Some(large_hash));
    assert!(in_flight(&node, &large_hash));

    for tag in 0..MAX_PENDING_COMPACT as u8 {
        offer(&node, node.peer, &compact_child(&tip, 10 + tag), false).await;
        assert!(matches!(
            next_reply(&mut node),
            Some(ProtocolMessage::GetBlockTxn(_))
        ));
    }
    let extra = compact_child(&tip, 30);
    offer(&node, node.peer, &extra, false).await;
    assert_eq!(
        requested_block(&mut node.incoming),
        Some(block_hash_from_header(&extra.header))
    );

    // A full queue drops the rebuilt block and leaves it fetchable.
    for _ in 0..UNSOLICITED_BLOCK_QUEUE_CAP {
        node.manager.queue_block(vec![0; 80]);
    }
    let held = compact_child(&tip, 10);
    let held_hash = block_hash_from_header(&held.header);
    node.manager
        .enqueue_unsolicited_block_payload(node.peer, held_hash, vec![0; 80])
        .await
        .unwrap();
    assert_eq!(pending_count(&node), MAX_PENDING_COMPACT);
    node.manager
        .handle_blocktxn_fill(node.peer, &fill_of(&held))
        .await
        .unwrap();
    assert!(!in_flight(&node, &held_hash));
    assert!(!node.manager.compact_recently_completed(&held_hash));
}

#[tokio::test(start_paused = true)]
async fn a_cmpctblock_timer_only_ends_its_own_assembly() {
    use crate::network::compact_relay::COMPACT_FILL_TIMEOUT;
    let (mut node, tip) = wired_at_height_one().await;
    let block = compact_child(&tip, 1);
    let hash = block_hash_from_header(&block.header);
    offer(&node, node.peer, &block, false).await;
    assert!(next_reply(&mut node).is_some());
    tokio::time::sleep(COMPACT_FILL_TIMEOUT / 2).await;

    // The same block starts over under a later deadline.
    node.manager.finish_compact(&hash, true).await;
    offer(&node, node.peer, &block, false).await;
    assert!(next_reply(&mut node).is_some());
    tokio::time::sleep(COMPACT_FILL_TIMEOUT * 3 / 4).await;
    assert!(next_reply(&mut node).is_none());
    assert_eq!(pending_count(&node), 1);
    tokio::time::sleep(COMPACT_FILL_TIMEOUT / 2).await;
    assert_eq!(requested_block(&mut node.incoming), Some(hash));

    // A body stored meanwhile needs no fallback.
    let stored = compact_child(&tip, 2);
    let stored_hash = block_hash_from_header(&stored.header);
    offer(&node, node.peer, &stored, false).await;
    assert!(next_reply(&mut node).is_some());
    node.storage.blocks().store_block(&stored).unwrap();
    tokio::time::sleep(COMPACT_FILL_TIMEOUT * 2).await;
    assert!(next_reply(&mut node).is_none());
    assert!(!in_flight(&node, &stored_hash));
    assert_eq!(pending_count(&node), 0);
}

#[tokio::test(start_paused = true)]
async fn cmpctblock_fallback_skips_unusable_alternates() {
    use crate::network::compact_relay::COMPACT_FILL_TIMEOUT;
    let (mut node, tip) = wired_at_height_one().await;
    let (other, mut other_rx) = extra_peer(&node, 1).await;
    let (third, mut third_rx) = extra_peer(&node, 2).await;
    let block = compact_child(&tip, 1);
    let hash = block_hash_from_header(&block.header);
    for peer in [node.peer, other, third, node.peer] {
        offer(&node, peer, &block, false).await;
    }
    assert!(next_reply(&mut node).is_some());
    assert!(next_reply(&mut node).is_some());
    // The first alternate is kept, also when the owner repeats itself.
    assert_eq!(
        node.manager.pending_compact.lock().unwrap()[&hash].alternate,
        Some(other)
    );

    // The alternate's connection closes without notice.
    node.manager
        .peer_manager_mutex()
        .lock()
        .await
        .get_peer_mut(&TransportAddr::Tcp(other))
        .unwrap()
        .shutdown_connection();
    tokio::time::sleep(COMPACT_FILL_TIMEOUT * 2).await;
    assert_eq!(requested_block(&mut node.incoming), Some(hash));
    assert!(other_rx.try_recv().is_err());
    assert!(third_rx.try_recv().is_err());

    // A departed alternate is forgotten; a departed owner with none releases.
    node.manager.finish_compact(&hash, true).await;
    offer(&node, node.peer, &block, false).await;
    offer(&node, third, &block, false).await;
    assert!(next_reply(&mut node).is_some());
    node.manager.abandon_compact_from(third).await;
    assert_eq!(
        node.manager.pending_compact.lock().unwrap()[&hash].alternate,
        None
    );
    node.manager.abandon_compact_from(node.peer).await;
    assert_eq!(pending_count(&node), 0);
    assert!(!in_flight(&node, &hash));
    assert!(next_reply(&mut node).is_none());
}

#[tokio::test]
async fn cmpctblock_cleanup_spares_other_downloads() {
    use crate::network::inventory::MSG_WITNESS_BLOCK;
    let (mut node, tip) = wired_at_height_one().await;
    let (other, mut other_rx) = extra_peer(&node, 1).await;
    let inventory = std::sync::Arc::clone(node.manager.inventory());
    let charge = |hash: [u8; 32]| {
        inventory
            .lock()
            .unwrap()
            .request_data(hash, MSG_WITNESS_BLOCK, &other.to_string())
            .unwrap();
    };

    // Catch-up moved this download to another peer.
    let block = compact_child(&tip, 1);
    let hash = block_hash_from_header(&block.header);
    offer(&node, node.peer, &block, false).await;
    assert!(next_reply(&mut node).is_some());
    charge(hash);
    node.manager.finish_compact(&hash, false).await;
    assert!(in_flight(&node, &hash), "not a rebuilt block");
    node.manager.abandon_compact_from(node.peer).await;
    assert!(in_flight(&node, &hash));
    assert!(other_rx.try_recv().is_err());

    // An assembly found overdue by the next arrival is handed over.
    let late = compact_child(&tip, 2);
    let late_hash = block_hash_from_header(&late.header);
    offer(&node, node.peer, &late, false).await;
    offer(&node, other, &late, false).await;
    assert!(next_reply(&mut node).is_some());
    {
        let mut pending = node.manager.pending_compact.lock().unwrap();
        let assembly = &mut pending.get_mut(&late_hash).unwrap().assembly;
        let Some(earlier) = assembly
            .started
            .checked_sub(crate::network::compact_relay::COMPACT_FILL_TIMEOUT)
        else {
            return;
        };
        assembly.started = earlier;
    }
    offer(&node, node.peer, &compact_child(&tip, 3), true).await;
    assert_eq!(requested_block(&mut other_rx), Some(late_hash));
    assert!(in_flight(&node, &late_hash));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn disconnecting_a_cmpctblock_owner_on_request_hands_off() {
    let (node, tip) = wired_at_height_one().await;
    let (other, mut other_rx) = extra_peer(&node, 1).await;
    let block = compact_child(&tip, 1);
    offer(&node, node.peer, &block, false).await;
    offer(&node, other, &block, false).await;
    let manager = Arc::new(node.manager);
    assert!(manager.disconnect_peer(node.peer).await);
    assert_eq!(
        requested_block(&mut other_rx),
        Some(block_hash_from_header(&block.header))
    );
}

#[tokio::test]
async fn a_refused_rebuilt_cmpctblock_is_fetched_from_another_announcer() {
    let (mut node, tip) = wired_at_height_one().await;
    let (other, mut other_rx) = extra_peer(&node, 1).await;

    // The other peer announced after the block was rebuilt.
    let block = compact_child(&tip, 1);
    let hash = block_hash_from_header(&block.header);
    offer(&node, node.peer, &block, true).await;
    offer(&node, node.peer, &block, true).await;
    offer(&node, other, &block, true).await;
    node.manager.finish_compact(&hash, false).await;
    assert_eq!(requested_block(&mut other_rx), Some(hash));
    assert!(next_reply(&mut node).is_none());
    assert!(in_flight(&node, &hash));
    // Another refused copy leaves that retry alone.
    node.manager.finish_compact(&hash, false).await;
    assert!(in_flight(&node, &hash));
    assert!(other_rx.try_recv().is_err());
    node.manager.finish_compact(&hash, true).await;
    assert!(!in_flight(&node, &hash));

    // The other peer announced while the fill was outstanding.
    let filled = compact_child(&tip, 2);
    let filled_hash = block_hash_from_header(&filled.header);
    offer(&node, node.peer, &filled, false).await;
    offer(&node, other, &filled, false).await;
    assert!(next_reply(&mut node).is_some());
    node.manager
        .handle_blocktxn_fill(node.peer, &fill_of(&filled))
        .await
        .unwrap();
    node.manager.finish_compact(&filled_hash, false).await;
    assert_eq!(requested_block(&mut other_rx), Some(filled_hash));

    // A peer that announced this height some other way is asked next.
    let lone = compact_child(&tip, 3);
    let lone_hash = block_hash_from_header(&lone.header);
    node.storage.blocks().clear_height_index(2).unwrap();
    offer(&node, node.peer, &lone, true).await;
    node.manager.finish_compact(&lone_hash, false).await;
    assert_eq!(requested_block(&mut other_rx), Some(lone_hash));

    // With nobody else, the block is left to catch-up.
    node.manager
        .peer_states()
        .write()
        .await
        .get_mut(&other)
        .unwrap()
        .known_header_height = Some(1);
    let alone = compact_child(&tip, 5);
    let alone_hash = block_hash_from_header(&alone.header);
    node.storage.blocks().clear_height_index(2).unwrap();
    offer(&node, node.peer, &alone, true).await;
    assert!(in_flight(&node, &alone_hash));
    node.manager.finish_compact(&alone_hash, false).await;
    assert!(!in_flight(&node, &alone_hash));
    assert!(next_reply(&mut node).is_none());
    assert!(other_rx.try_recv().is_err());

    // A body that was stored anyway is not fetched again.
    let kept = compact_child(&tip, 4);
    let kept_hash = block_hash_from_header(&kept.header);
    offer(&node, node.peer, &kept, true).await;
    offer(&node, other, &kept, true).await;
    node.storage.blocks().store_block(&kept).unwrap();
    node.manager.finish_compact(&kept_hash, false).await;
    assert!(other_rx.try_recv().is_err());
    assert!(!in_flight(&node, &kept_hash));
}

#[tokio::test]
async fn a_bad_cmpctblock_fill_is_fetched_from_another_announcer() {
    let (mut node, tip) = wired_at_height_one().await;
    let (other, mut other_rx) = extra_peer(&node, 1).await;
    let block = compact_child(&tip, 1);
    let hash = block_hash_from_header(&block.header);
    offer(&node, node.peer, &block, false).await;
    offer(&node, other, &block, false).await;
    assert!(next_reply(&mut node).is_some());
    let mut empty = fill_of(&block);
    empty.transactions.clear();
    assert!(
        node.manager
            .handle_blocktxn_fill(node.peer, &empty)
            .await
            .is_err()
    );
    assert_eq!(requested_block(&mut other_rx), Some(hash));
    assert!(next_reply(&mut node).is_none());
}

#[test]
fn conflicting_compact_matches_are_requested() {
    let coin = |index| OutPoint {
        hash: [0x44; 32],
        index,
    };
    let two = |a, b, value| {
        let mut tx = spend(coin(a), value);
        tx.inputs.push(spend(coin(b), value).inputs[0].clone());
        tx
    };
    let transactions = vec![
        spend(coin(0), 1),
        two(1, 2, 1),
        two(3, 2, 1),      // conflicts with an earlier match
        two(4, 0, 1),      // conflicts with the prefilled transaction
        spend(coin(3), 2), // the refused match above claimed nothing
    ];
    let block = blvm_protocol::Block {
        header: header(),
        transactions: transactions.clone().into(),
    };
    let compact = compact_of(&block, false);
    let pool: std::collections::HashMap<_, _> = transactions[1..]
        .iter()
        .map(|tx| (blvm_protocol::block::calculate_tx_id(tx), tx.clone()))
        .collect();
    assert_eq!(
        crate::network::compact_blocks::reconstruct_block(&compact, &pool).unwrap(),
        [2, 3]
    );
}
