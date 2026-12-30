use super::*;
use crate::network::NetworkManager;
use crate::network::inventory::{
    MSG_BLOCK, MSG_TX, MSG_WITNESS_BLOCK, MSG_WITNESS_FLAG, MSG_WITNESS_TX,
};
use crate::node::mempool::MempoolManager;
use crate::storage::Storage;
use blvm_protocol::block::calculate_tx_id;
use blvm_protocol::{BitcoinProtocolEngine, Block, BlockHeader, ProtocolVersion, Transaction};
use std::net::SocketAddr;
use std::sync::Arc;
use tempfile::TempDir;

fn network_with_storage() -> (TempDir, Arc<Storage>, NetworkManager) {
    let temp = TempDir::new().unwrap();
    let storage = Arc::new(Storage::new(temp.path()).unwrap());
    let mempool = Arc::new(MempoolManager::new());
    let protocol = Arc::new(BitcoinProtocolEngine::new(ProtocolVersion::Regtest).unwrap());
    let nm = NetworkManager::new("127.0.0.1:18471".parse().unwrap()).with_dependencies(
        protocol,
        Arc::clone(&storage),
        mempool,
    );
    (temp, storage, nm)
}

#[tokio::test]
async fn serve_getdata_empty_inventory_is_noop() {
    let (_t, _s, nm) = network_with_storage();
    let peer: SocketAddr = "127.0.0.1:9999".parse().unwrap();
    let getdata = GetDataMessage { inventory: vec![] };
    nm.serve_getdata_request(peer, &getdata, ProtocolVersion::Regtest)
        .await
        .unwrap();
}

#[test]
fn build_block_wire_missing_block_returns_none() {
    let temp = TempDir::new().unwrap();
    let storage = Storage::new(temp.path()).unwrap();
    let hash = [0x44u8; 32];
    let out = build_block_wire(
        storage.blocks().as_ref(),
        &hash,
        ProtocolVersion::Regtest,
        true,
    )
    .unwrap();
    assert!(out.is_none());
}

#[test]
fn build_block_wire_returns_serialized_block() {
    let temp = TempDir::new().unwrap();
    let storage = Storage::new(temp.path()).unwrap();
    let block = Block {
        header: BlockHeader {
            version: 1,
            prev_block_hash: [0u8; 32],
            merkle_root: [1u8; 32],
            timestamp: 1_700_000_000,
            bits: 0x0f00ffff,
            nonce: 0,
        },
        transactions: vec![].into(),
    };
    let hash = storage.blocks().get_block_hash(&block);
    storage.blocks().store_block(&block).unwrap();
    storage.blocks().store_height(0, &hash).unwrap();
    let _ = storage.blocks().store_witness(&hash, &[]);
    let wire = build_block_wire(
        storage.blocks().as_ref(),
        &hash,
        ProtocolVersion::Regtest,
        true,
    )
    .unwrap()
    .expect("wire bytes");
    assert!(wire.len() > 80);
}

#[test]
fn build_block_wire_rejects_empty_witness_with_commitment() {
    use blvm_protocol::{OutPoint, TransactionInput, TransactionOutput};
    let temp = TempDir::new().unwrap();
    let storage = Storage::new(temp.path()).unwrap();
    let height = 500_001u64;
    let mut commitment_script = vec![0x6a, 0x24, 0xaa, 0x21, 0xa9, 0xed];
    commitment_script.extend_from_slice(&[0u8; 32]);
    let block = Block {
        header: BlockHeader {
            version: 4,
            prev_block_hash: [0u8; 32],
            merkle_root: [1u8; 32],
            timestamp: 1_600_000_000,
            bits: 0x0f00ffff,
            nonce: 0,
        },
        transactions: vec![Transaction {
            version: 1,
            inputs: blvm_protocol::tx_inputs![TransactionInput {
                prevout: OutPoint {
                    hash: [0u8; 32],
                    index: 0xffff_ffff,
                },
                script_sig: vec![0x01].into(),
                sequence: 0xffff_ffff,
            }],
            outputs: blvm_protocol::tx_outputs![
                TransactionOutput {
                    value: 50_0000_0000,
                    script_pubkey: vec![0x51],
                },
                TransactionOutput {
                    value: 0,
                    script_pubkey: commitment_script.into(),
                }
            ],
            lock_time: 0,
        }]
        .into(),
    };
    let hash = storage.blocks().get_block_hash(&block);
    storage.blocks().store_height(height, &hash).unwrap();
    // Stale MSG_BLOCK persist: body + empty witness stacks.
    storage
        .blocks()
        .store_block_with_witness(&block, &[], height)
        .unwrap();
    let out = build_block_wire(
        storage.blocks().as_ref(),
        &hash,
        ProtocolVersion::BitcoinV1,
        true,
    )
    .unwrap();
    assert!(
        out.is_none(),
        "commitment + empty witnesses must notfound (mirror IBD local load)"
    );
}

#[test]
fn witness_tx_getdata_is_a_transaction_request() {
    assert_eq!(MSG_WITNESS_TX, MSG_TX | MSG_WITNESS_FLAG);
    assert!(inventory_requests_tx(MSG_WITNESS_TX));
    assert!(inventory_requests_tx(MSG_TX));
    assert!(!inventory_requests_tx(MSG_WITNESS_BLOCK));
    assert!(!inventory_requests_tx(MSG_BLOCK));
}

#[test]
fn build_tx_wire_prefers_index_then_mempool() {
    let temp = TempDir::new().unwrap();
    let storage = Storage::new(temp.path()).unwrap();
    let tx = Transaction {
        version: 1,
        inputs: vec![].into(),
        outputs: vec![].into(),
        lock_time: 0,
    };
    let hash = calculate_tx_id(&tx);
    storage
        .transactions()
        .index_transaction(&tx, &[0x55; 32], 0, 0)
        .unwrap();
    let from_index = build_tx_wire(
        storage.transactions().as_ref(),
        storage.blocks().as_ref(),
        None,
        &hash,
        true,
    )
    .unwrap();
    assert!(from_index.is_some());
    let mempool = Arc::new(MempoolManager::new());
    let unknown = [0x66u8; 32];
    assert!(
        build_tx_wire(
            storage.transactions().as_ref(),
            storage.blocks().as_ref(),
            Some(&mempool),
            &unknown,
            true,
        )
        .unwrap()
        .is_none()
    );
}

#[test]
fn confirmed_tx_wire_includes_its_block_witness() {
    use blvm_protocol::{OutPoint, TransactionInput, TransactionOutput};
    let temp = TempDir::new().unwrap();
    let storage = Storage::new(temp.path()).unwrap();
    let tx = Transaction {
        version: 2,
        inputs: vec![TransactionInput {
            prevout: OutPoint {
                hash: [4u8; 32],
                index: 0,
            },
            script_sig: Vec::new(),
            sequence: 0xfffffffe,
        }]
        .into(),
        outputs: vec![TransactionOutput {
            value: 1000,
            script_pubkey: Vec::new(),
        }]
        .into(),
        lock_time: 0,
    };
    let hash = calculate_tx_id(&tx);
    let block_hash = [0x55u8; 32];
    storage
        .transactions()
        .index_transaction(&tx, &block_hash, 7, 1)
        .unwrap();
    let spend = vec![vec![vec![1u8, 2, 3]]];
    storage
        .blocks()
        .store_witness(&block_hash, &[Vec::new(), spend.clone()])
        .unwrap();
    let bytes = build_tx_wire(
        storage.transactions().as_ref(),
        storage.blocks().as_ref(),
        None,
        &hash,
        true,
    )
    .unwrap()
    .expect("indexed tx");
    match ProtocolParser::parse_message(&bytes).unwrap() {
        ProtocolMessage::Tx(msg) => assert_eq!(msg.witnesses, spend),
        other => panic!("expected a tx message, got {other:?}"),
    }
}

#[tokio::test]
async fn serve_getdata_honors_block_denylist_without_peer_send() {
    let (_t, storage, nm) = network_with_storage();
    let block = Block {
        header: BlockHeader {
            version: 1,
            prev_block_hash: [0u8; 32],
            merkle_root: [2u8; 32],
            timestamp: 1_700_000_001,
            bits: 0x0f00ffff,
            nonce: 0,
        },
        transactions: vec![].into(),
    };
    let hash = storage.blocks().get_block_hash(&block);
    storage.blocks().store_block(&block).unwrap();
    storage.blocks().store_height(1, &hash).unwrap();
    nm.merge_block_serve_denylist(&[hash]);
    let peer: SocketAddr = "127.0.0.1:9998".parse().unwrap();
    let getdata = GetDataMessage {
        inventory: vec![InventoryVector {
            inv_type: MSG_BLOCK,
            hash,
        }],
    };
    let _ = nm
        .serve_getdata_request(peer, &getdata, ProtocolVersion::Regtest)
        .await;
}

#[tokio::test]
async fn serve_getdata_unknown_inv_type_treated_as_missing() {
    let (_t, _s, nm) = network_with_storage();
    let peer: SocketAddr = "127.0.0.1:9997".parse().unwrap();
    let getdata = GetDataMessage {
        inventory: vec![InventoryVector {
            inv_type: 0xdead,
            hash: [0x77u8; 32],
        }],
    };
    let _ = nm
        .serve_getdata_request(peer, &getdata, ProtocolVersion::Regtest)
        .await;
}

#[tokio::test]
async fn serve_getdata_tx_denied_skips_serve() {
    let (_t, _s, nm) = network_with_storage();
    let tx_hash = [0x88u8; 32];
    nm.merge_tx_serve_denylist(&[tx_hash]);
    let peer: SocketAddr = "127.0.0.1:9996".parse().unwrap();
    let getdata = GetDataMessage {
        inventory: vec![InventoryVector {
            inv_type: MSG_TX,
            hash: tx_hash,
        }],
    };
    let _ = nm
        .serve_getdata_request(peer, &getdata, ProtocolVersion::Regtest)
        .await;
}

/// A4: pipelined path must serve a multi-block getdata without panic (ordered send).
#[tokio::test]
async fn a4_serve_getdata_pipe_serves_multi_block_inventory() {
    let (_t, storage, nm) = network_with_storage();
    let mut inv = Vec::new();
    for i in 0u8..6 {
        let block = Block {
            header: BlockHeader {
                version: 1,
                prev_block_hash: [i; 32],
                merkle_root: [i.wrapping_add(1); 32],
                timestamp: 1_700_000_000 + u64::from(i),
                bits: 0x0f00ffff,
                nonce: u64::from(i),
            },
            transactions: vec![].into(),
        };
        let hash = storage.blocks().get_block_hash(&block);
        storage.blocks().store_block(&block).unwrap();
        storage.blocks().store_height(u64::from(i), &hash).unwrap();
        let _ = storage.blocks().store_witness(&hash, &[]);
        inv.push(InventoryVector {
            inv_type: MSG_BLOCK,
            hash,
        });
    }
    // Force pipe path without requiring process-wide SERVE_ONLY.
    let prev = std::env::var("BLVM_GETDATA_SERVE_PIPE").ok();
    unsafe {
        std::env::set_var("BLVM_GETDATA_SERVE_PIPE", "4");
    }
    let peer: SocketAddr = "127.0.0.1:9995".parse().unwrap();
    let getdata = GetDataMessage { inventory: inv };
    let res = nm
        .serve_getdata_request(peer, &getdata, ProtocolVersion::Regtest)
        .await;
    unsafe {
        match prev {
            Some(v) => std::env::set_var("BLVM_GETDATA_SERVE_PIPE", v),
            None => std::env::remove_var("BLVM_GETDATA_SERVE_PIPE"),
        }
    }
    let err = res.unwrap_err();
    assert!(
        err.to_string().contains("not found"),
        "send failure must stop the serve: {err}"
    );
}

#[test]
fn plain_getdata_omits_the_witness_marker() {
    use blvm_protocol::{OutPoint, TransactionInput, TransactionOutput};
    let temp = TempDir::new().unwrap();
    let storage = Storage::new(temp.path()).unwrap();
    let tx = Transaction {
        version: 2,
        inputs: vec![TransactionInput {
            prevout: OutPoint {
                hash: [9u8; 32],
                index: 0,
            },
            script_sig: Vec::new(),
            sequence: 0xffff_ffff,
        }]
        .into(),
        outputs: vec![TransactionOutput {
            value: 1000,
            script_pubkey: vec![0x51],
        }]
        .into(),
        lock_time: 0,
    };
    let block = Block {
        header: BlockHeader {
            version: 2,
            prev_block_hash: [0u8; 32],
            merkle_root: [3u8; 32],
            timestamp: 1_700_000_000,
            bits: 0x207f_ffff,
            nonce: 1,
        },
        transactions: vec![tx.clone()].into(),
    };
    let hash = storage.blocks().get_block_hash(&block);
    storage.blocks().store_block(&block).unwrap();
    storage.blocks().store_height(1, &hash).unwrap();
    storage
        .blocks()
        .store_witness(&hash, &[vec![vec![vec![0xab]]]])
        .unwrap();
    let plain = build_block_wire(
        storage.blocks().as_ref(),
        &hash,
        ProtocolVersion::Regtest,
        false,
    )
    .unwrap()
    .expect("plain block");
    let with_witness = build_block_wire(
        storage.blocks().as_ref(),
        &hash,
        ProtocolVersion::Regtest,
        true,
    )
    .unwrap()
    .expect("witness block");
    // Message header, block header, tx-count varint, then the transaction version.
    let marker_at = 24 + 80 + 1 + 4;
    assert_eq!(plain[marker_at], 0x01, "MSG_BLOCK has no witness marker");
    assert_eq!(with_witness[marker_at], 0x00);
    assert_eq!(with_witness[marker_at + 1], 0x01);
    assert!(with_witness.len() > plain.len());

    let txid = calculate_tx_id(&tx);
    storage
        .transactions()
        .index_transaction(&tx, &hash, 1, 0)
        .unwrap();
    let plain_tx = build_tx_wire(
        storage.transactions().as_ref(),
        storage.blocks().as_ref(),
        None,
        &txid,
        false,
    )
    .unwrap()
    .expect("plain tx");
    let witness_tx = build_tx_wire(
        storage.transactions().as_ref(),
        storage.blocks().as_ref(),
        None,
        &txid,
        true,
    )
    .unwrap()
    .expect("witness tx");
    assert_eq!(plain_tx[28], 0x01);
    assert_eq!(witness_tx[28], 0x00);
    assert_eq!(witness_tx[29], 0x01);
}

#[test]
fn getdata_inventory_dedups_and_caps_unique_blocks() {
    let hash = [7u8; 32];
    let dup = InventoryVector {
        inv_type: MSG_BLOCK,
        hash,
    };
    let copies = vec![dup.clone(); 100];
    let unique = bound_getdata_inventory(&copies);
    assert_eq!(unique.len(), 1);

    let mut many = Vec::new();
    for i in 0..65u8 {
        let mut h = [0u8; 32];
        h[0] = i;
        many.push(InventoryVector {
            inv_type: MSG_BLOCK,
            hash: h,
        });
    }
    let capped = bound_getdata_inventory(&many);
    assert_eq!(capped.len(), 64);
    assert_eq!(capped[0].hash[0], 0);
    assert_eq!(capped[63].hash[0], 63);
}

fn store_serve_block(storage: &Storage, nonce: u64) -> [u8; 32] {
    let block = Block {
        header: BlockHeader {
            version: 1,
            prev_block_hash: [nonce as u8; 32],
            merkle_root: [(nonce as u8).wrapping_add(1); 32],
            timestamp: 1_700_000_000 + nonce,
            bits: 0x0f00ffff,
            nonce,
        },
        transactions: vec![].into(),
    };
    let hash = storage.blocks().get_block_hash(&block);
    storage.blocks().store_block(&block).unwrap();
    storage.blocks().store_height(nonce, &hash).unwrap();
    let _ = storage.blocks().store_witness(&hash, &[]);
    hash
}

async fn wired_serve_peer(
    nm: &NetworkManager,
) -> (SocketAddr, tokio::sync::mpsc::Receiver<Vec<u8>>) {
    let peer: SocketAddr = "127.0.0.1:18446".parse().unwrap();
    let (peer_conn, incoming) = crate::network::peer::Peer::pair_for_testing(peer);
    nm.peer_manager_mutex()
        .lock()
        .await
        .add_peer(
            crate::network::transport::TransportAddr::Tcp(peer),
            peer_conn,
        )
        .unwrap();
    (peer, incoming)
}

fn count_block_messages(frames: &[Vec<u8>]) -> usize {
    frames
        .iter()
        .filter(|frame| frame.len() >= 16 && frame[4..16].starts_with(b"block"))
        .count()
}

#[tokio::test]
async fn getdata_serve_loads_one_hundred_copies_once() {
    let (_t, storage, nm) = network_with_storage();
    let hash = store_serve_block(&storage, 1);
    let (peer, mut incoming) = wired_serve_peer(&nm).await;
    let getdata = GetDataMessage {
        inventory: vec![
            InventoryVector {
                inv_type: MSG_BLOCK,
                hash,
            };
            100
        ],
    };
    nm.serve_getdata_request(peer, &getdata, ProtocolVersion::Regtest)
        .await
        .unwrap();
    let mut frames = Vec::new();
    while let Ok(frame) = incoming.try_recv() {
        frames.push(frame);
    }
    assert_eq!(count_block_messages(&frames), 1);
}

#[tokio::test]
async fn getdata_serve_sends_sixty_four_bodies_and_omits_the_sixty_fifth() {
    let (_t, storage, nm) = network_with_storage();
    let mut inventory = Vec::new();
    for nonce in 1..=65u64 {
        inventory.push(InventoryVector {
            inv_type: MSG_BLOCK,
            hash: store_serve_block(&storage, nonce),
        });
    }
    let (peer, mut incoming) = wired_serve_peer(&nm).await;
    let drain = tokio::spawn(async move {
        let mut frames = Vec::new();
        while let Some(frame) = incoming.recv().await {
            frames.push(frame);
            if count_block_messages(&frames) >= 64 {
                break;
            }
        }
        frames
    });
    nm.serve_getdata_request(
        peer,
        &GetDataMessage { inventory },
        ProtocolVersion::Regtest,
    )
    .await
    .unwrap();
    let frames = tokio::time::timeout(std::time::Duration::from_secs(5), drain)
        .await
        .expect("serve of 64 bodies timed out")
        .unwrap();
    assert_eq!(count_block_messages(&frames), 64);
    assert_eq!(
        frames
            .iter()
            .filter(|frame| frame.len() >= 16 && frame[4..16].starts_with(b"notfound"))
            .count(),
        0
    );
}

#[tokio::test]
async fn getdata_full_outbound_queue_ends_serve() {
    let (_t, storage, nm) = network_with_storage();
    let mut inventory = Vec::new();
    for nonce in 1..=20u64 {
        inventory.push(InventoryVector {
            inv_type: MSG_BLOCK,
            hash: store_serve_block(&storage, nonce),
        });
    }
    let (peer, _incoming) = wired_serve_peer(&nm).await;
    let err = nm
        .serve_getdata_request(
            peer,
            &GetDataMessage { inventory },
            ProtocolVersion::Regtest,
        )
        .await
        .unwrap_err();
    assert!(err.to_string().contains("Failed to send message"), "{err}");
}

fn spend_tx(tag: u8, index: u32) -> Transaction {
    use blvm_protocol::{OutPoint, TransactionInput, TransactionOutput};
    Transaction {
        version: 2,
        inputs: vec![TransactionInput {
            prevout: OutPoint {
                hash: [tag; 32],
                index,
            },
            script_sig: Vec::new(),
            sequence: 0xffff_ffff,
        }]
        .into(),
        outputs: vec![TransactionOutput {
            value: 1000,
            script_pubkey: vec![0x51],
        }]
        .into(),
        lock_time: 0,
    }
}

fn store_indexed_witness_block(
    storage: &Storage,
    height: u64,
    txs: Vec<Transaction>,
) -> ([u8; 32], Vec<[u8; 32]>) {
    let block = Block {
        header: BlockHeader {
            version: 2,
            prev_block_hash: [height as u8; 32],
            merkle_root: [(height as u8).wrapping_add(3); 32],
            timestamp: 1_700_000_000 + height,
            bits: 0x207f_ffff,
            nonce: height,
        },
        transactions: txs.clone().into(),
    };
    let hash = storage.blocks().get_block_hash(&block);
    storage.blocks().store_block(&block).unwrap();
    storage.blocks().store_height(height, &hash).unwrap();
    let witnesses: Vec<Vec<Vec<Vec<u8>>>> = txs.iter().map(|_| vec![vec![vec![0xab]]]).collect();
    storage.blocks().store_witness(&hash, &witnesses).unwrap();
    let mut txids = Vec::new();
    for (i, tx) in txs.iter().enumerate() {
        storage
            .transactions()
            .index_transaction(tx, &hash, height, i as u32)
            .unwrap();
        txids.push(calculate_tx_id(tx));
    }
    (hash, txids)
}

fn count_cmd(frames: &[Vec<u8>], cmd: &[u8]) -> usize {
    frames
        .iter()
        .filter(|frame| frame.len() >= 16 && frame[4..16].starts_with(cmd))
        .count()
}

#[tokio::test]
async fn indexed_witness_getdata_serves_sixty_four_blocks_and_notfounds_the_sixty_fifth() {
    let (_t, storage, nm) = network_with_storage();
    let mut inventory = Vec::new();
    for height in 1..=65u64 {
        let (_hash, txids) =
            store_indexed_witness_block(&storage, height, vec![spend_tx(height as u8, 0)]);
        inventory.push(InventoryVector {
            inv_type: MSG_WITNESS_TX,
            hash: txids[0],
        });
    }
    let (peer, mut incoming) = wired_serve_peer(&nm).await;
    let drain = tokio::spawn(async move {
        let mut frames = Vec::new();
        while let Some(frame) = incoming.recv().await {
            frames.push(frame);
            if count_cmd(&frames, b"tx") >= 64 && count_cmd(&frames, b"notfound") >= 1 {
                break;
            }
        }
        frames
    });
    nm.serve_getdata_request(
        peer,
        &GetDataMessage { inventory },
        ProtocolVersion::Regtest,
    )
    .await
    .unwrap();
    let frames = tokio::time::timeout(std::time::Duration::from_secs(5), drain)
        .await
        .expect("indexed 64-block serve timed out")
        .unwrap();
    assert_eq!(count_cmd(&frames, b"tx"), 64);
    assert_eq!(count_cmd(&frames, b"notfound"), 1);
}

#[tokio::test]
async fn indexed_witness_getdata_reuses_one_block_load_for_sixty_five_txs() {
    let (_t, storage, nm) = network_with_storage();
    let txs: Vec<_> = (0..65u32).map(|i| spend_tx(9, i)).collect();
    let (_hash, txids) = store_indexed_witness_block(&storage, 1, txs);
    let inventory = txids
        .iter()
        .map(|hash| InventoryVector {
            inv_type: MSG_WITNESS_TX,
            hash: *hash,
        })
        .collect();
    let before = storage.blocks().witness_load_count();
    let (peer, mut incoming) = wired_serve_peer(&nm).await;
    let drain = tokio::spawn(async move {
        let mut frames = Vec::new();
        while let Some(frame) = incoming.recv().await {
            frames.push(frame);
            if count_cmd(&frames, b"tx") >= 65 {
                break;
            }
        }
        frames
    });
    nm.serve_getdata_request(
        peer,
        &GetDataMessage { inventory },
        ProtocolVersion::Regtest,
    )
    .await
    .unwrap();
    let frames = tokio::time::timeout(std::time::Duration::from_secs(5), drain)
        .await
        .expect("same-block indexed serve timed out")
        .unwrap();
    assert_eq!(count_cmd(&frames, b"tx"), 65);
    assert_eq!(count_cmd(&frames, b"notfound"), 0);
    assert_eq!(storage.blocks().witness_load_count() - before, 1);
}

#[tokio::test]
async fn mempool_witness_getdata_serves_sixty_five_without_the_disk_budget() {
    use blvm_protocol::opcodes::OP_1;
    use std::sync::Arc;

    let (_t, _storage, nm) = network_with_storage();
    let mm = nm.mempool_manager().expect("mempool");
    let mut set = blvm_protocol::UtxoSet::default();
    let mut inventory = Vec::new();
    for i in 1..=65u8 {
        let tx = spend_tx(i, 0);
        set.insert(
            tx.inputs[0].prevout,
            Arc::new(blvm_protocol::UTXO {
                value: 50_000,
                script_pubkey: vec![OP_1].into(),
                height: 1,
                is_coinbase: false,
            }),
        );
        inventory.push((tx, i));
    }
    mm.set_utxo_set_arc(Arc::new(tokio::sync::Mutex::new(set)));
    let mut hashes = Vec::new();
    for (mut tx, _) in inventory {
        tx.inputs[0].script_sig = vec![OP_1];
        assert!(mm.add_transaction(tx.clone()).unwrap());
        hashes.push(calculate_tx_id(&tx));
    }
    let inventory = hashes
        .into_iter()
        .map(|hash| InventoryVector {
            inv_type: MSG_WITNESS_TX,
            hash,
        })
        .collect();
    let (peer, mut incoming) = wired_serve_peer(&nm).await;
    let drain = tokio::spawn(async move {
        let mut frames = Vec::new();
        while let Some(frame) = incoming.recv().await {
            frames.push(frame);
            if count_cmd(&frames, b"tx") >= 65 {
                break;
            }
        }
        frames
    });
    nm.serve_getdata_request(
        peer,
        &GetDataMessage { inventory },
        ProtocolVersion::Regtest,
    )
    .await
    .unwrap();
    let frames = tokio::time::timeout(std::time::Duration::from_secs(5), drain)
        .await
        .expect("mempool serve timed out")
        .unwrap();
    assert_eq!(count_cmd(&frames, b"tx"), 65);
    assert_eq!(count_cmd(&frames, b"notfound"), 0);
}

/// Serve one `getdata` while draining the outbound queue, then collect every frame.
async fn serve_and_collect(
    nm: &NetworkManager,
    inventory: Vec<InventoryVector>,
    pipelined: bool,
) -> Vec<Vec<u8>> {
    let (peer, mut incoming) = wired_serve_peer(nm).await;
    let drain = tokio::spawn(async move {
        let mut frames = Vec::new();
        while let Some(frame) = incoming.recv().await {
            frames.push(frame);
        }
        frames
    });
    let getdata = GetDataMessage { inventory };
    if pipelined {
        let storage = nm.storage().as_ref().expect("storage");
        nm.serve_getdata_pipelined(
            peer,
            &getdata,
            ProtocolVersion::Regtest,
            storage.blocks(),
            storage.transactions(),
            nm.mempool_manager(),
            false,
            4,
        )
        .await
        .unwrap();
    } else {
        nm.serve_getdata_request(peer, &getdata, ProtocolVersion::Regtest)
            .await
            .unwrap();
    }
    // Dropping the peer closes the queue, so the drain ends after the last frame.
    nm.peer_manager_mutex()
        .lock()
        .await
        .remove_peer(&crate::network::transport::TransportAddr::Tcp(peer));
    tokio::time::timeout(std::time::Duration::from_secs(10), drain)
        .await
        .expect("outbound queue did not close")
        .unwrap()
}

fn notfound_hashes(frames: &[Vec<u8>]) -> Vec<[u8; 32]> {
    frames
        .iter()
        .filter_map(
            |frame| match ProtocolParser::parse_message(frame).unwrap() {
                ProtocolMessage::NotFound(msg) => Some(msg.inventory),
                _ => None,
            },
        )
        .flatten()
        .map(|item| item.hash)
        .collect()
}

fn tx_items(inv_type: u32, hashes: &[[u8; 32]]) -> Vec<InventoryVector> {
    hashes
        .iter()
        .map(|hash| InventoryVector {
            inv_type,
            hash: *hash,
        })
        .collect()
}

/// 65 single-transaction blocks. Returns the txids in request order.
fn store_sixty_five_indexed_blocks(storage: &Storage) -> Vec<[u8; 32]> {
    (1..=65u64)
        .map(|height| {
            store_indexed_witness_block(storage, height, vec![spend_tx(height as u8, 0)]).1[0]
        })
        .collect()
}

#[tokio::test]
async fn plain_tx_getdata_loads_no_witness_and_ignores_the_disk_budget() {
    let (_t, storage, nm) = network_with_storage();
    let txids = store_sixty_five_indexed_blocks(&storage);
    let before = storage.blocks().witness_load_count();
    let frames = serve_and_collect(&nm, tx_items(MSG_TX, &txids), false).await;
    assert_eq!(count_cmd(&frames, b"tx"), 65);
    assert!(notfound_hashes(&frames).is_empty());
    assert_eq!(storage.blocks().witness_load_count() - before, 0);
}

#[tokio::test]
async fn pipelined_getdata_applies_the_same_disk_budget() {
    let (_t, storage, nm) = network_with_storage();
    let txids = store_sixty_five_indexed_blocks(&storage);
    let before = storage.blocks().witness_load_count();
    let frames = serve_and_collect(&nm, tx_items(MSG_WITNESS_TX, &txids), true).await;
    assert_eq!(count_cmd(&frames, b"tx"), 64);
    assert_eq!(notfound_hashes(&frames), vec![txids[64]]);
    assert_eq!(storage.blocks().witness_load_count() - before, 64);
}

#[tokio::test]
async fn pipelined_getdata_reuses_one_block_load() {
    let (_t, storage, nm) = network_with_storage();
    let txs: Vec<_> = (0..20u32).map(|i| spend_tx(9, i)).collect();
    let (_hash, txids) = store_indexed_witness_block(&storage, 1, txs);
    let before = storage.blocks().witness_load_count();
    let frames = serve_and_collect(&nm, tx_items(MSG_WITNESS_TX, &txids), true).await;
    assert_eq!(count_cmd(&frames, b"tx"), 20);
    assert_eq!(storage.blocks().witness_load_count() - before, 1);
}

#[tokio::test]
async fn wtxid_getdata_shares_the_disk_budget() {
    use crate::network::inventory::MSG_WTX;
    let (_t, storage, nm) = network_with_storage();
    let witness = vec![vec![vec![0xab]]];
    let mut wtxids = Vec::new();
    for height in 1..=65u64 {
        let tx = spend_tx(height as u8, 0);
        let (_hash, txids) = store_indexed_witness_block(&storage, height, vec![tx.clone()]);
        storage
            .transactions()
            .index_wtxid(&tx, Some(&witness))
            .unwrap();
        let wtxid = crate::network::txhash::calculate_wtxid(&tx, Some(&witness));
        assert_ne!(wtxid, txids[0]);
        wtxids.push(wtxid);
    }
    let frames = serve_and_collect(&nm, tx_items(MSG_WTX, &wtxids), false).await;
    assert_eq!(count_cmd(&frames, b"tx"), 64);
    assert_eq!(notfound_hashes(&frames), vec![wtxids[64]]);
}

#[tokio::test]
async fn spent_disk_budget_still_serves_cached_blocks_and_mempool_txs() {
    let (_t, storage, nm) = network_with_storage();
    let (_hash, first) =
        store_indexed_witness_block(&storage, 100, vec![spend_tx(100, 0), spend_tx(100, 1)]);
    let others = store_sixty_five_indexed_blocks(&storage);

    let mm = nm.mempool_manager().expect("mempool");
    let mut pooled = spend_tx(200, 0);
    pooled.inputs[0].script_sig = vec![0x51];
    let mut set = blvm_protocol::UtxoSet::default();
    set.insert(
        pooled.inputs[0].prevout,
        Arc::new(blvm_protocol::UTXO {
            value: 50_000,
            script_pubkey: vec![0x51].into(),
            height: 1,
            is_coinbase: false,
        }),
    );
    mm.set_utxo_set_arc(Arc::new(tokio::sync::Mutex::new(set)));
    assert!(mm.add_transaction(pooled.clone()).unwrap());

    // 64 distinct blocks spend the budget. Then one new block, a second tx
    // from an already loaded block, and a mempool tx.
    let mut order = vec![first[0]];
    order.extend_from_slice(&others[..64]);
    order.push(first[1]);
    order.push(calculate_tx_id(&pooled));
    let frames = serve_and_collect(&nm, tx_items(MSG_WITNESS_TX, &order), false).await;
    assert_eq!(count_cmd(&frames, b"tx"), 66);
    assert_eq!(notfound_hashes(&frames), vec![others[63]]);
}

#[tokio::test]
async fn disk_budget_starts_over_on_the_next_getdata() {
    let (_t, storage, nm) = network_with_storage();
    let txids = store_sixty_five_indexed_blocks(&storage);
    let frames = serve_and_collect(&nm, tx_items(MSG_WITNESS_TX, &txids), false).await;
    assert_eq!(notfound_hashes(&frames), vec![txids[64]]);
    let frames = serve_and_collect(&nm, tx_items(MSG_WITNESS_TX, &txids[64..]), false).await;
    assert_eq!(count_cmd(&frames, b"tx"), 1);
    assert!(notfound_hashes(&frames).is_empty());
}

#[test]
fn cached_witness_rows_follow_each_tx_index() {
    let temp = TempDir::new().unwrap();
    let storage = Storage::new(temp.path()).unwrap();
    let (hash, txids) =
        store_indexed_witness_block(&storage, 1, vec![spend_tx(9, 0), spend_tx(9, 1)]);
    let rows = vec![vec![vec![vec![0x01]]], vec![vec![vec![0x02]]]];
    storage.blocks().store_witness(&hash, &rows).unwrap();
    let mut state = TxServeState::default();
    for (txid, row) in txids.iter().zip(&rows) {
        let bytes = build_tx_wire_bounded(
            storage.transactions().as_ref(),
            storage.blocks().as_ref(),
            None,
            txid,
            true,
            &mut state,
        )
        .unwrap()
        .expect("tx wire");
        match ProtocolParser::parse_message(&bytes).unwrap() {
            ProtocolMessage::Tx(msg) => assert_eq!(&msg.witnesses, row),
            other => panic!("expected tx, got {other:?}"),
        }
    }
}

#[test]
fn indexed_tx_without_a_witness_row_is_served_and_cached() {
    let temp = TempDir::new().unwrap();
    let storage = Storage::new(temp.path()).unwrap();
    let (hash, txids) =
        store_indexed_witness_block(&storage, 1, vec![spend_tx(9, 0), spend_tx(9, 1)]);
    storage.blocks().remove_witness(&hash).unwrap();
    let before = storage.blocks().witness_load_count();
    let mut state = TxServeState::default();
    for txid in &txids {
        let served = build_tx_wire_bounded(
            storage.transactions().as_ref(),
            storage.blocks().as_ref(),
            None,
            txid,
            true,
            &mut state,
        )
        .unwrap();
        assert!(served.is_some());
    }
    assert_eq!(storage.blocks().witness_load_count() - before, 1);
}

#[test]
fn a_pruned_witness_is_not_served_stripped() {
    let temp = TempDir::new().unwrap();
    let storage = Storage::new(temp.path()).unwrap();
    let txs: Vec<_> = (0..4).map(|i| spend_tx(9, i)).collect();
    let (block_hash, txids) = store_indexed_witness_block(&storage, 1, txs.clone());
    let witness = vec![vec![vec![0xab]]];
    let index = storage.transactions();
    for i in [0, 1, 3] {
        index.index_wtxid(&txs[i], Some(&witness)).unwrap();
    }
    index.index_wtxid(&txs[2], Some(&[Vec::new()])).unwrap();
    // Reindexing keeps the recorded witness size.
    index.index_transaction(&txs[0], &block_hash, 1, 0).unwrap();
    // Older entries kept the stripped size after the witness hash was stored.
    index.store_stripped_size_for_test(&txs[3]).unwrap();
    let wtxid = |i: usize| crate::network::txhash::calculate_wtxid(&txs[i], Some(&witness));
    let served = |hash: &[u8; 32], with_witness: bool, state: &mut TxServeState| {
        build_tx_wire_bounded(
            index.as_ref(),
            storage.blocks().as_ref(),
            None,
            hash,
            with_witness,
            state,
        )
        .unwrap()
        .is_some()
    };

    assert!(served(&txids[0], true, &mut TxServeState::default()));
    storage.blocks().remove_witness(&block_hash).unwrap();

    let mut state = TxServeState::default();
    assert!(!served(&txids[0], true, &mut state));
    // Answered from the cached block.
    assert!(!served(&txids[1], true, &mut state));
    assert!(!served(&wtxid(0), true, &mut state));
    assert!(!served(&wtxid(3), true, &mut state));
    assert!(!served(&txids[3], true, &mut state));
    assert!(served(&txids[2], true, &mut state));
    assert!(served(&txids[0], false, &mut state));
}

#[tokio::test]
async fn getdata_answers_notfound_for_a_pruned_witness() {
    let (_t, storage, nm) = network_with_storage();
    let tx = spend_tx(9, 0);
    let (block_hash, txids) = store_indexed_witness_block(&storage, 1, vec![tx.clone()]);
    storage
        .transactions()
        .index_wtxid(&tx, Some(&[vec![vec![0xab]]]))
        .unwrap();
    storage.blocks().remove_witness(&block_hash).unwrap();
    for pipelined in [false, true] {
        let frames = serve_and_collect(&nm, tx_items(MSG_WITNESS_TX, &txids), pipelined).await;
        assert_eq!(count_cmd(&frames, b"tx"), 0);
        assert_eq!(notfound_hashes(&frames), txids);
    }
}

#[test]
fn a_mempool_witness_stands_in_for_a_pruned_one() {
    let temp = TempDir::new().unwrap();
    let storage = Storage::new(temp.path()).unwrap();
    let mut tx = spend_tx(9, 0);
    let mut script_sig = vec![0x3c];
    script_sig.extend([0x01; 60]);
    tx.inputs[0].script_sig = script_sig;
    let mut script = vec![0x76, 0xa9, 0x14];
    script.extend([0u8; 20]);
    script.extend([0x88, 0xac]);
    tx.outputs[0].value = 100_000;
    tx.outputs[0].script_pubkey = script;
    let witness = vec![vec![vec![0x01u8]]];
    let mempool = Arc::new(MempoolManager::new());
    assert!(
        mempool
            .add_transaction_with_witness(tx.clone(), Some(witness.clone()))
            .unwrap()
    );
    let (block_hash, txids) = store_indexed_witness_block(&storage, 1, vec![tx.clone()]);
    storage
        .transactions()
        .index_wtxid(&tx, Some(&witness))
        .unwrap();
    storage.blocks().remove_witness(&block_hash).unwrap();

    let bytes = build_tx_wire(
        storage.transactions().as_ref(),
        storage.blocks().as_ref(),
        Some(&mempool),
        &txids[0],
        true,
    )
    .unwrap()
    .expect("tx wire");
    match ProtocolParser::parse_message(&bytes).unwrap() {
        ProtocolMessage::Tx(msg) => assert_eq!(msg.witnesses, witness),
        other => panic!("expected tx, got {other:?}"),
    }
}

fn served_witness(
    storage: &Storage,
    hash: &[u8; 32],
    with_witness: bool,
) -> Option<Vec<Vec<Vec<u8>>>> {
    let bytes = build_tx_wire(
        storage.transactions().as_ref(),
        storage.blocks().as_ref(),
        None,
        hash,
        with_witness,
    )
    .unwrap()?;
    match ProtocolParser::parse_message(&bytes).unwrap() {
        ProtocolMessage::Tx(msg) => Some(msg.witnesses),
        other => panic!("expected tx, got {other:?}"),
    }
}

#[test]
fn a_fully_pruned_block_withholds_only_witness_requests() {
    let temp = TempDir::new().unwrap();
    let storage = Storage::new(temp.path()).unwrap();
    let tx = spend_tx(9, 0);
    let witness = vec![vec![vec![0xab]]];
    let (block_hash, txids) = store_indexed_witness_block(&storage, 1, vec![tx.clone()]);
    storage
        .transactions()
        .index_wtxid(&tx, Some(&witness))
        .unwrap();
    let wtxid = crate::network::txhash::calculate_wtxid(&tx, Some(&witness));
    assert_eq!(served_witness(&storage, &wtxid, true), Some(witness));

    storage.blocks().remove_witness(&block_hash).unwrap();
    storage.blocks().remove_block(&block_hash).unwrap();
    assert!(served_witness(&storage, &txids[0], true).is_none());
    assert!(served_witness(&storage, &wtxid, true).is_none());
    assert!(served_witness(&storage, &txids[0], false).is_some());
}

#[test]
fn an_emptied_witness_stack_counts_as_pruned() {
    let temp = TempDir::new().unwrap();
    let storage = Storage::new(temp.path()).unwrap();
    let txs = vec![spend_tx(9, 0), spend_tx(9, 1)];
    let witness = vec![vec![vec![0xab]]];
    let (block_hash, txids) = store_indexed_witness_block(&storage, 1, txs.clone());
    for tx in &txs {
        storage
            .transactions()
            .index_wtxid(tx, Some(&witness))
            .unwrap();
    }
    storage
        .blocks()
        .store_witness(&block_hash, &[vec![vec![]], witness.clone()])
        .unwrap();
    assert!(served_witness(&storage, &txids[0], true).is_none());
    assert_eq!(served_witness(&storage, &txids[1], true), Some(witness));
}

#[test]
fn witnesses_inside_a_wire_body_are_still_served() {
    let temp = TempDir::new().unwrap();
    let storage = Storage::new(temp.path()).unwrap();
    let tx = spend_tx(9, 0);
    let block = Block {
        header: BlockHeader {
            version: 2,
            prev_block_hash: [1; 32],
            merkle_root: [2; 32],
            timestamp: 1_700_000_000,
            bits: 0x207f_ffff,
            nonce: 1,
        },
        transactions: vec![tx.clone()].into(),
    };
    let witness = vec![vec![vec![0xab]]];
    let wire = blvm_protocol::serialization::block::serialize_block_with_witnesses(
        &block,
        std::slice::from_ref(&witness),
        true,
    );
    let hash = storage.blocks().get_block_hash(&block);
    storage
        .blocks()
        .store_block_wire_bytes(&block, 1, &wire)
        .unwrap();
    let index = storage.transactions();
    index.index_transaction(&tx, &hash, 1, 0).unwrap();
    index.index_wtxid(&tx, Some(&witness)).unwrap();
    assert_eq!(
        served_witness(&storage, &calculate_tx_id(&tx), true),
        Some(witness)
    );
}

#[test]
fn only_a_real_witness_is_recorded_as_one() {
    let temp = TempDir::new().unwrap();
    let storage = Storage::new(temp.path()).unwrap();
    let index = storage.transactions();
    let tx = spend_tx(9, 0);
    let txid = calculate_tx_id(&tx);
    assert!(!index.recorded_witness(&txid, &tx));
    index.index_transaction(&tx, &[1; 32], 1, 0).unwrap();
    assert!(!index.recorded_witness(&txid, &tx));
    index.index_wtxid(&tx, None).unwrap();
    assert!(!index.recorded_witness(&txid, &tx));
    index.index_wtxid(&tx, Some(&[vec![]])).unwrap();
    assert!(!index.recorded_witness(&txid, &tx));
    index.index_wtxid(&tx, Some(&[vec![vec![]]])).unwrap();
    assert!(index.recorded_witness(&txid, &tx));
    assert!(index.witness_request_needs_witness(&txid, &tx));

    // A stripped size still needs a witness once the wtxid map is in use and
    // the identity key is gone.
    index.store_stripped_size_for_test(&tx).unwrap();
    assert!(!index.recorded_witness(&txid, &tx));
    assert!(index.witness_request_needs_witness(&txid, &tx));
}

#[test]
fn a_legacy_identity_key_still_allows_a_stripped_witness_request() {
    let temp = TempDir::new().unwrap();
    let storage = Storage::new(temp.path()).unwrap();
    let index = storage.transactions();
    let tx = spend_tx(9, 0);
    let txid = calculate_tx_id(&tx);
    index.index_transaction(&tx, &[1; 32], 1, 0).unwrap();
    index.index_wtxid(&tx, None).unwrap();
    assert!(!index.witness_request_needs_witness(&txid, &tx));
}

#[tokio::test]
async fn wtxid_getdata_answers_notfound_for_a_pruned_witness() {
    let (_t, storage, nm) = network_with_storage();
    let tx = spend_tx(9, 0);
    let witness = vec![vec![vec![0xab]]];
    let (block_hash, _) = store_indexed_witness_block(&storage, 1, vec![tx.clone()]);
    storage
        .transactions()
        .index_wtxid(&tx, Some(&witness))
        .unwrap();
    storage.blocks().remove_witness(&block_hash).unwrap();
    let wtxid = crate::network::txhash::calculate_wtxid(&tx, Some(&witness));
    for pipelined in [false, true] {
        let items = tx_items(crate::network::inventory::MSG_WTX, &[wtxid]);
        let frames = serve_and_collect(&nm, items, pipelined).await;
        assert_eq!(count_cmd(&frames, b"tx"), 0);
        assert_eq!(notfound_hashes(&frames), vec![wtxid]);
    }
}
