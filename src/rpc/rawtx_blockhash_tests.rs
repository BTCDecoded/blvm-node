use super::RawTxRpc;
use crate::node::mempool::MempoolManager;
use crate::rpc::errors::RpcErrorCode;
use crate::storage::Storage;
use crate::storage::hashing::hash_to_rpc_hex;
use blvm_protocol::block::calculate_tx_id;
use blvm_protocol::{
    Block, BlockHeader, OutPoint, Transaction, TransactionInput, TransactionOutput,
};
use serde_json::json;
use std::sync::Arc;

fn spend(tag: u8) -> Transaction {
    Transaction {
        version: 2,
        inputs: vec![TransactionInput {
            prevout: OutPoint {
                hash: [tag; 32],
                index: 0,
            },
            script_sig: vec![0x51],
            sequence: 0xffff_ffff,
        }]
        .into(),
        outputs: vec![TransactionOutput {
            value: 1_000,
            script_pubkey: vec![0x51],
        }]
        .into(),
        lock_time: 0,
    }
}

fn block(nonce: u64, transactions: Vec<Transaction>) -> Block {
    Block {
        header: BlockHeader {
            version: 4,
            prev_block_hash: [1u8; 32],
            merkle_root: [2u8; 32],
            timestamp: 1_700_000_000,
            bits: 0x207f_ffff,
            nonce,
        },
        transactions: transactions.into(),
    }
}

fn setup() -> (tempfile::TempDir, Arc<Storage>, RawTxRpc) {
    let temp = tempfile::TempDir::new().unwrap();
    let storage = Arc::new(Storage::new(temp.path()).unwrap());
    let rpc = RawTxRpc::with_dependencies(
        Arc::clone(&storage),
        Arc::new(MempoolManager::new()),
        None,
        None,
    );
    (temp, storage, rpc)
}

#[tokio::test]
async fn blockhash_finds_an_unindexed_transaction_with_its_witness() {
    let (_temp, storage, rpc) = setup();
    let witnesses = vec![vec![vec![vec![0xaa]]], vec![vec![vec![0xbb]]]];
    for (nonce, wire_body) in [(1, false), (2, true)] {
        let block = block(nonce, vec![spend(3), spend(4)]);
        let hash = storage.blocks().get_block_hash(&block);
        if wire_body {
            let wire = blvm_protocol::serialization::block::serialize_block_with_witnesses(
                &block, &witnesses, true,
            );
            storage
                .blocks()
                .store_block_wire_bytes(&block, nonce, &wire)
                .unwrap();
        } else {
            storage.blocks().store_block(&block).unwrap();
            storage.blocks().store_witness(&hash, &witnesses).unwrap();
        }
        let txid = hash_to_rpc_hex(&calculate_tx_id(&spend(4)));
        let hash = hash_to_rpc_hex(&hash);

        assert!(rpc.getrawtransaction(&json!([txid])).await.is_err());
        let verbose = rpc
            .getrawtransaction(&json!([txid, true, hash]))
            .await
            .unwrap();
        assert_eq!(verbose["txid"], json!(txid));
        assert_eq!(verbose["vin"][0]["txinwitness"], json!(["bb"]));
        let raw = rpc
            .getrawtransaction(&json!([txid, false, hash]))
            .await
            .unwrap();
        assert_eq!(raw, verbose["hex"]);
    }
}

#[tokio::test]
async fn blockhash_limits_the_search_to_that_block() {
    let (_temp, storage, rpc) = setup();
    let block = block(1, vec![spend(3)]);
    let hash = hash_to_rpc_hex(&storage.blocks().get_block_hash(&block));
    storage.blocks().store_block(&block).unwrap();

    let elsewhere = spend(5);
    storage
        .transactions()
        .index_transaction(&elsewhere, &[9u8; 32], 7, 0)
        .unwrap();
    let txid = hash_to_rpc_hex(&calculate_tx_id(&elsewhere));

    let code = |params| {
        let rpc = &rpc;
        async move { rpc.getrawtransaction(&params).await.unwrap_err().code }
    };
    assert_eq!(
        code(json!([txid, false, hash])).await,
        RpcErrorCode::TxNotFound
    );
    assert_eq!(
        code(json!([txid, false, hash_to_rpc_hex(&[7u8; 32])])).await,
        RpcErrorCode::BlockNotFound
    );
    assert_eq!(
        code(json!([txid, false, "nothex"])).await,
        RpcErrorCode::InvalidParams
    );
    assert_eq!(
        code(json!([txid, false, 12])).await,
        RpcErrorCode::InvalidParams
    );

    // A null blockhash is the same as leaving it out.
    assert!(
        rpc.getrawtransaction(&json!([txid, false, null]))
            .await
            .is_ok()
    );
}

#[tokio::test]
async fn blockhash_does_not_fall_back_to_the_mempool() {
    let (_temp, storage, rpc) = setup();
    let block = block(1, vec![spend(3)]);
    let hash = hash_to_rpc_hex(&storage.blocks().get_block_hash(&block));
    storage.blocks().store_block(&block).unwrap();

    let mut tx = spend(6);
    let mut script_sig = vec![0x3c];
    script_sig.extend([0x01; 60]);
    tx.inputs[0].script_sig = script_sig;
    let mut script = vec![0x76, 0xa9, 0x14];
    script.extend([0u8; 20]);
    script.extend([0x88, 0xac]);
    tx.outputs[0].value = 100_000;
    tx.outputs[0].script_pubkey = script;
    assert!(
        rpc.mempool
            .as_ref()
            .unwrap()
            .add_transaction(tx.clone())
            .unwrap()
    );
    let txid = hash_to_rpc_hex(&calculate_tx_id(&tx));
    assert!(rpc.getrawtransaction(&json!([txid])).await.is_ok());
    let err = rpc
        .getrawtransaction(&json!([txid, false, hash]))
        .await
        .unwrap_err();
    assert_eq!(err.code, RpcErrorCode::TxNotFound);
}
