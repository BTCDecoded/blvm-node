//! Rebuild connect-undo when the tip moved without one.
//!
//! The validation skip path used to advance `chain_info` and drop the undo log.
//! A later reorg then cannot disconnect that block, and pruning has often deleted
//! the block that created the spent output. This walks the active tail, downloads
//! any missing creator bodies from peers, and stores the undo a connect would have.

use crate::network::NetworkManager;
use crate::node::block_processor::verify_block_merkle_root;
use crate::storage::Storage;
use crate::storage::blockstore::BlockStore;
use anyhow::{Context, Result, bail};
use blvm_consensus::block::calculate_tx_id;
use blvm_consensus::reorganization::undo_log_from_connected_block;
use blvm_consensus::transaction::is_coinbase;
use blvm_protocol::{Block, Hash, OutPoint, UTXO};
use std::collections::{HashMap, HashSet};
use std::sync::Mutex;
use tracing::{info, warn};

/// How far behind the tip a skipped flush can have dropped undo.
/// `should_advance_tip_on_skip_path` advances every block in the last 1024.
const REPAIR_TAIL: u64 = 1024;

/// Heights of block bodies to fetch while resolving one tail's prevouts.
const REPAIR_FETCH: u64 = 10_000;

/// What earlier attempts learned from verified bodies fetched from peers.
/// Those bodies are not written to disk, so a retry reuses this.
#[derive(Default)]
struct FetchMemo {
    /// The block below which the scan ran. Its hash fixes every ancestor.
    anchor: Hash,
    wanted: HashSet<Hash>,
    scanned: HashSet<Hash>,
    found: HashMap<OutPoint, UTXO>,
}

static FETCH_MEMO: Mutex<Option<FetchMemo>> = Mutex::new(None);

/// Store undo for active blocks at or below `tip_height` that do not have one.
///
/// Returns how many undo logs were written. Blocks that already have undo stop
/// the walk: the flush path below that point wrote undo with the body.
pub async fn repair_missing_active_undo(
    network: &NetworkManager,
    storage: &Storage,
    tip_height: u64,
    disconnect_from: u64,
) -> Result<usize> {
    let blocks = storage.blocks();
    let missing_blocks = active_blocks_missing_undo(blocks.as_ref(), tip_height, disconnect_from)?;
    if missing_blocks.is_empty() {
        return Ok(0);
    }

    let mut wanted: HashSet<Hash> = HashSet::new();
    for (_, _, block) in &missing_blocks {
        for tx in block.transactions.iter() {
            if is_coinbase(tx) {
                continue;
            }
            for input in tx.inputs.iter() {
                wanted.insert(input.prevout.hash);
            }
        }
    }

    let mut prevouts: HashMap<OutPoint, UTXO> = HashMap::new();
    if !wanted.is_empty() {
        for (height, _, block) in &missing_blocks {
            note_outputs(block, *height, &wanted, &mut prevouts);
        }
        let oldest = missing_blocks
            .last()
            .map(|(h, _, _)| *h)
            .unwrap_or(tip_height);
        remember_local_prevouts(blocks.as_ref(), oldest, &wanted, &mut prevouts)?;
        let anchor = missing_blocks
            .last()
            .map(|(_, hash, _)| *hash)
            .unwrap_or_default();
        let mut memo = FETCH_MEMO
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
            .filter(|memo| memo.anchor == anchor && memo.wanted == wanted)
            .unwrap_or_else(|| FetchMemo {
                anchor,
                wanted: wanted.clone(),
                ..FetchMemo::default()
            });
        let fetched = fetch_prevouts(
            network,
            blocks.as_ref(),
            oldest,
            &wanted,
            &mut prevouts,
            &mut memo,
        )
        .await;
        if fetched.is_err() {
            *FETCH_MEMO.lock().unwrap_or_else(|e| e.into_inner()) = Some(memo);
        }
        fetched?;
    }

    let mut written = 0;
    for (height, hash, block) in &missing_blocks {
        let undo = undo_log_from_connected_block(block, *height, |outpoint| {
            prevouts.get(outpoint).cloned().ok_or_else(|| {
                blvm_consensus::error::ConsensusError::BlockValidation(
                    format!(
                        "undo repair missing prevout {}:{}",
                        hex::encode(outpoint.hash),
                        outpoint.index
                    )
                    .into(),
                )
            })
        })
        .with_context(|| format!("undo repair at height {height}"))?;
        if blocks.store_undo_log_if_absent(hash, &undo)? {
            written += 1;
            info!(
                "[UNDO_REPAIR] stored undo for height {height} prefix {:02x}{:02x}{:02x}{:02x}",
                hash[0], hash[1], hash[2], hash[3]
            );
        }
    }
    Ok(written)
}

/// Tip-first blocks on the active chain that have a body and no undo.
///
/// A pruned body ends the walk. The reorg only disconnects blocks whose undo
/// we can rebuild, and a missing body further down is not a reason to refuse
/// the tip.
pub(crate) fn active_blocks_missing_undo(
    blocks: &BlockStore,
    tip_height: u64,
    disconnect_from: u64,
) -> Result<Vec<(u64, Hash, Block)>> {
    // Only blocks the heavier chain will disconnect. Rebuilding the whole
    // prune window asks for prevouts that are older than the fetch limit and
    // are not required to leave the fork.
    let floor = disconnect_from
        .min(tip_height)
        .max(tip_height.saturating_sub(REPAIR_TAIL));
    let mut missing_blocks = Vec::new();
    for height in (floor..=tip_height).rev() {
        let Some(hash) = blocks.get_hash_by_height(height)? else {
            break;
        };
        if blocks.get_undo_log(&hash)?.is_some() {
            break;
        }
        let Some(block) = trusted_local_body(blocks, &hash)? else {
            info!("[UNDO_REPAIR] height {height} body is pruned; repairing undo above it");
            break;
        };
        missing_blocks.push((height, hash, block));
    }
    Ok(missing_blocks)
}

/// The stored body at `hash`. Earlier versions of this repair saved fetched
/// bodies unchecked, so a body of that kind is verified and dropped if forged.
fn trusted_local_body(blocks: &BlockStore, hash: &Hash) -> Result<Option<Block>> {
    let Some(block) = blocks.get_block(hash)? else {
        return Ok(None);
    };
    if blocks.has_hash_keyed_origin(hash)? && !verify_block_merkle_root(&block) {
        warn!(
            "[UNDO_REPAIR] dropping stored body {} that does not match its merkle root",
            hex::encode(hash)
        );
        blocks.remove_block_body(hash)?;
        return Ok(None);
    }
    Ok(Some(block))
}

fn remember_local_prevouts(
    blocks: &BlockStore,
    from_height: u64,
    wanted: &HashSet<Hash>,
    found: &mut HashMap<OutPoint, UTXO>,
) -> Result<()> {
    let mut height = from_height;
    let stop = from_height.saturating_sub(REPAIR_FETCH);
    while height > stop {
        height -= 1;
        if wanted
            .iter()
            .all(|txid| found.keys().any(|op| op.hash == *txid))
        {
            break;
        }
        let Some(hash) = blocks.get_hash_by_height(height)? else {
            continue;
        };
        let Some(block) = trusted_local_body(blocks, &hash)? else {
            continue;
        };
        note_outputs(&block, height, wanted, found);
    }
    Ok(())
}

async fn fetch_prevouts(
    network: &NetworkManager,
    blocks: &BlockStore,
    from_height: u64,
    wanted: &HashSet<Hash>,
    found: &mut HashMap<OutPoint, UTXO>,
    memo: &mut FetchMemo,
) -> Result<()> {
    for (outpoint, utxo) in &memo.found {
        found.entry(*outpoint).or_insert_with(|| utxo.clone());
    }
    let mut height = from_height;
    let stop = from_height.saturating_sub(REPAIR_FETCH);
    let mut fetched = 0u64;
    while height > stop {
        if wanted
            .iter()
            .all(|txid| found.keys().any(|op| op.hash == *txid))
        {
            return Ok(());
        }
        height -= 1;
        let Some(hash) = blocks.get_hash_by_height(height)? else {
            continue;
        };
        if memo.scanned.contains(&hash) {
            continue;
        }
        if blocks.has_block_body(&hash)?
            && let Some(block) = trusted_local_body(blocks, &hash)?
        {
            note_outputs(&block, height, wanted, found);
            continue;
        }
        // `request_block` returns only a body that matches the merkle root.
        let Some((block, _)) = network.request_block(hash).await else {
            continue;
        };
        if blocks.get_block_hash(&block) != hash {
            continue;
        }
        note_outputs(&block, height, wanted, found);
        note_outputs(&block, height, wanted, &mut memo.found);
        memo.scanned.insert(hash);
        fetched += 1;
        if fetched.is_multiple_of(500) {
            info!("[UNDO_REPAIR] fetched {fetched} pruned bodies, still resolving prevouts");
        }
    }
    let unresolved: Vec<String> = wanted
        .iter()
        .filter(|txid| found.keys().all(|op| op.hash != **txid))
        .map(hex::encode)
        .collect();
    if unresolved.is_empty() {
        Ok(())
    } else {
        bail!(
            "undo repair could not find {} prevout transaction(s) within {REPAIR_FETCH} blocks: {}",
            unresolved.len(),
            unresolved.join(", ")
        )
    }
}

fn note_outputs(
    block: &Block,
    height: u64,
    wanted: &HashSet<Hash>,
    found: &mut HashMap<OutPoint, UTXO>,
) {
    for (tx_index, tx) in block.transactions.iter().enumerate() {
        let txid = calculate_tx_id(tx);
        if !wanted.contains(&txid) {
            continue;
        }
        let coinbase = tx_index == 0 && is_coinbase(tx);
        for (index, output) in tx.outputs.iter().enumerate() {
            found.insert(
                OutPoint {
                    hash: txid,
                    index: index as u32,
                },
                UTXO {
                    value: output.value,
                    script_pubkey: output.script_pubkey.as_slice().into(),
                    height,
                    is_coinbase: coinbase,
                },
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use blvm_protocol::{BlockHeader, Transaction, TransactionInput, TransactionOutput};

    fn coinbase(value: i64) -> Transaction {
        Transaction {
            version: 1,
            inputs: vec![TransactionInput {
                prevout: OutPoint {
                    hash: [0; 32],
                    index: 0xffff_ffff,
                },
                script_sig: vec![4].into(),
                sequence: 0xffff_ffff,
            }]
            .into(),
            outputs: vec![TransactionOutput {
                value,
                script_pubkey: vec![0x51],
            }]
            .into(),
            lock_time: 0,
        }
    }

    #[test]
    fn a_local_creator_block_supplies_the_spent_output() {
        let dir = tempfile::tempdir().unwrap();
        let storage = Storage::new(dir.path()).unwrap();
        let parent_tx = coinbase(50);
        let parent_id = calculate_tx_id(&parent_tx);
        let mut parent = Block {
            header: BlockHeader {
                version: 1,
                prev_block_hash: [0; 32],
                merkle_root: [1; 32],
                timestamp: 1,
                bits: 0x207f_ffff,
                nonce: 1,
            },
            transactions: vec![parent_tx].into_boxed_slice(),
        };
        parent.header.merkle_root =
            blvm_protocol::mining::calculate_merkle_root(&parent.transactions).unwrap();
        let parent_hash = storage.blocks().get_block_hash(&parent);
        storage.blocks().store_block(&parent).unwrap();
        storage.blocks().store_height(4, &parent_hash).unwrap();

        let spender = Transaction {
            version: 1,
            inputs: vec![TransactionInput {
                prevout: OutPoint {
                    hash: parent_id,
                    index: 0,
                },
                script_sig: vec![].into(),
                sequence: 0xffff_ffff,
            }]
            .into(),
            outputs: vec![TransactionOutput {
                value: 40,
                script_pubkey: vec![0x52],
            }]
            .into(),
            lock_time: 0,
        };
        let child = Block {
            header: BlockHeader {
                version: 1,
                prev_block_hash: parent_hash,
                merkle_root: [2; 32],
                timestamp: 2,
                bits: 0x207f_ffff,
                nonce: 2,
            },
            transactions: vec![coinbase(10), spender].into_boxed_slice(),
        };
        let child_hash = storage.blocks().get_block_hash(&child);
        storage.blocks().store_block(&child).unwrap();
        storage.blocks().store_height(5, &child_hash).unwrap();
        assert!(
            storage
                .blocks()
                .get_undo_log(&child_hash)
                .unwrap()
                .is_none()
        );

        let mut found = HashMap::new();
        let wanted = HashSet::from([parent_id]);
        remember_local_prevouts(storage.blocks().as_ref(), 5, &wanted, &mut found).unwrap();
        let spent = OutPoint {
            hash: parent_id,
            index: 0,
        };
        let utxo = found.get(&spent).expect("prevout from the stored parent");
        assert_eq!(utxo.value, 50);
        assert_eq!(utxo.height, 4);
        assert!(utxo.is_coinbase);

        let undo = undo_log_from_connected_block(&child, 5, |op| {
            found.get(op).cloned().ok_or_else(|| {
                blvm_consensus::error::ConsensusError::BlockValidation("missing".into())
            })
        })
        .unwrap();
        assert!(
            storage
                .blocks()
                .store_undo_log_if_absent(&child_hash, &undo)
                .unwrap()
        );
        assert!(
            storage
                .blocks()
                .get_undo_log(&child_hash)
                .unwrap()
                .is_some()
        );
    }

    #[test]
    fn a_pruned_block_below_the_tip_does_not_drop_the_tip() {
        let dir = tempfile::tempdir().unwrap();
        let storage = Storage::new(dir.path()).unwrap();
        let pruned = [9u8; 32];
        storage.blocks().store_height(4, &pruned).unwrap();
        let mut tip = Block {
            header: BlockHeader {
                version: 1,
                prev_block_hash: pruned,
                merkle_root: [2; 32],
                timestamp: 2,
                bits: 0x207f_ffff,
                nonce: 2,
            },
            transactions: vec![coinbase(10)].into_boxed_slice(),
        };
        tip.header.merkle_root =
            blvm_protocol::mining::calculate_merkle_root(&tip.transactions).unwrap();
        let tip_hash = storage.blocks().get_block_hash(&tip);
        storage.blocks().store_block(&tip).unwrap();
        storage.blocks().store_height(5, &tip_hash).unwrap();

        let missing = active_blocks_missing_undo(storage.blocks().as_ref(), 5, 4).unwrap();
        assert_eq!(missing.len(), 1);
        assert_eq!(missing[0].0, 5);
        assert_eq!(missing[0].1, tip_hash);
        let only_the_fork = active_blocks_missing_undo(storage.blocks().as_ref(), 5, 5).unwrap();
        assert_eq!(only_the_fork.len(), 1);
        assert_eq!(only_the_fork[0].0, 5);
    }

    fn block_with(prev: Hash, transactions: Vec<Transaction>) -> Block {
        Block {
            header: BlockHeader {
                version: 1,
                prev_block_hash: prev,
                merkle_root: blvm_protocol::mining::calculate_merkle_root(&transactions).unwrap(),
                timestamp: 1,
                bits: 0x207f_ffff,
                nonce: 1,
            },
            transactions: transactions.into_boxed_slice(),
        }
    }

    fn spender(parent: Hash) -> Transaction {
        let mut tx = coinbase(40);
        tx.inputs[0].prevout = OutPoint {
            hash: parent,
            index: 0,
        };
        tx
    }

    /// Answer every request to `peer` with `bodies`, keyed by header hash.
    fn serve(
        network: std::sync::Arc<NetworkManager>,
        replies: Vec<(std::net::SocketAddr, Block)>,
    ) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            loop {
                for (peer, body) in &replies {
                    let hash = crate::storage::hashing::header_double_sha256(&body.header);
                    network.complete_block_request(*peer, hash, body.clone(), Vec::new());
                }
                tokio::time::sleep(std::time::Duration::from_millis(2)).await;
            }
        })
    }

    async fn connect(
        network: &NetworkManager,
    ) -> Vec<(std::net::SocketAddr, tokio::sync::mpsc::Receiver<Vec<u8>>)> {
        use crate::network::{peer::Peer, transport::TransportAddr};
        let mut kept = Vec::new();
        for host in [7, 8] {
            let addr = std::net::SocketAddr::from(([203, 0, 113, host], 8333));
            let (peer, rx) = Peer::pair_for_testing(addr);
            network
                .peer_manager_mutex()
                .lock()
                .await
                .add_peer(TransportAddr::Tcp(addr), peer)
                .unwrap();
            kept.push((addr, rx));
        }
        kept
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_forged_creator_body_is_refused_and_the_next_peer_is_asked() {
        let _turn = MEMO_TURN.lock().await;
        let dir = tempfile::tempdir().unwrap();
        let storage = Storage::new(dir.path()).unwrap();
        let blocks = storage.blocks();
        let creator = coinbase(51);
        let real = block_with([0; 32], vec![creator.clone()]);
        let real_hash = blocks.get_block_hash(&real);
        let middle = block_with(real_hash, vec![coinbase(61)]);
        let middle_hash = blocks.get_block_hash(&middle);
        let tip = block_with(
            middle_hash,
            vec![coinbase(11), spender(calculate_tx_id(&creator))],
        );
        let tip_hash = blocks.get_block_hash(&tip);
        blocks.store_height(3, &real_hash).unwrap();
        blocks.store_height(4, &middle_hash).unwrap();
        blocks.store_block(&tip).unwrap();
        blocks.store_height(5, &tip_hash).unwrap();

        let forged = Block {
            header: middle.header.clone(),
            transactions: vec![coinbase(61), creator].into_boxed_slice(),
        };
        // Left behind by an older repair.
        blocks.store_block(&forged).unwrap();

        let network = std::sync::Arc::new(NetworkManager::new("127.0.0.1:0".parse().unwrap()));
        let _kept = connect(&network).await;
        let order = network.peer_addresses();
        let server = serve(
            network.clone(),
            vec![(order[0], forged), (order[1], middle), (order[1], real)],
        );
        let written = repair_missing_active_undo(&network, &storage, 5, 5).await;
        server.abort();
        assert_eq!(written.unwrap(), 1);

        let undo = blocks.get_undo_log(&tip_hash).unwrap().unwrap();
        let utxo = undo
            .entries
            .iter()
            .find_map(|entry| entry.previous_utxo.clone())
            .unwrap();
        assert_eq!(utxo.height, 3);
        assert!(utxo.is_coinbase);
        assert!(!blocks.has_block_body(&middle_hash).unwrap());
        assert!(!blocks.has_block_body(&real_hash).unwrap());
        assert!(!network.is_peer_connected(order[0]).await);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_retry_reuses_what_fetched_bodies_showed() {
        let dir = tempfile::tempdir().unwrap();
        let storage = Storage::new(dir.path()).unwrap();
        let blocks = storage.blocks();
        let creator = coinbase(52);
        let body = block_with([0; 32], vec![creator.clone()]);
        blocks
            .store_height(4, &blocks.get_block_hash(&body))
            .unwrap();
        let wanted = HashSet::from([calculate_tx_id(&creator), [0xee; 32]]);
        let mut memo = FetchMemo::default();

        let network = std::sync::Arc::new(NetworkManager::new("127.0.0.1:0".parse().unwrap()));
        let kept = connect(&network).await;
        let server = serve(
            network.clone(),
            kept.iter().map(|(addr, _)| (*addr, body.clone())).collect(),
        );
        let mut found = HashMap::new();
        assert!(
            fetch_prevouts(&network, &blocks, 5, &wanted, &mut found, &mut memo)
                .await
                .is_err()
        );
        server.abort();
        assert_eq!(found.len(), 1);

        let offline = NetworkManager::new("127.0.0.1:0".parse().unwrap());
        let mut again = HashMap::new();
        assert!(
            fetch_prevouts(&offline, &blocks, 5, &wanted, &mut again, &mut memo)
                .await
                .is_err()
        );
        assert_eq!(again.len(), 1);
    }

    #[test]
    fn a_forged_stored_body_in_the_repaired_range_is_dropped() {
        let dir = tempfile::tempdir().unwrap();
        let storage = Storage::new(dir.path()).unwrap();
        let blocks = storage.blocks();
        let mut forged = block_with([0; 32], vec![coinbase(70)]);
        forged.transactions = vec![coinbase(71)].into_boxed_slice();
        let forged_hash = blocks.get_block_hash(&forged);
        let tip = block_with(forged_hash, vec![coinbase(72)]);
        let tip_hash = blocks.get_block_hash(&tip);
        for (height, hash, block) in [(4, forged_hash, &forged), (5, tip_hash, &tip)] {
            blocks.store_block(block).unwrap();
            blocks.store_height(height, &hash).unwrap();
        }

        let missing = active_blocks_missing_undo(&blocks, 5, 4).unwrap();
        assert_eq!(missing.len(), 1);
        assert_eq!(missing[0].1, tip_hash);
        assert!(!blocks.has_block_body(&forged_hash).unwrap());
    }

    #[test]
    fn a_normally_stored_body_is_not_rechecked() {
        let dir = tempfile::tempdir().unwrap();
        let storage = Storage::new(dir.path()).unwrap();
        let blocks = storage.blocks();
        // Stands in for a body a filter module stripped before storing.
        let mut stripped = block_with([0; 32], vec![coinbase(73), coinbase(74)]);
        stripped.transactions = vec![coinbase(73)].into_boxed_slice();
        let hash = blocks.get_block_hash(&stripped);
        blocks
            .store_block_with_witness(&stripped, &[vec![Vec::new()]], 4)
            .unwrap();
        blocks.store_height(4, &hash).unwrap();
        assert!(trusted_local_body(&blocks, &hash).unwrap().is_some());
    }

    /// Tests that go through the process-wide retry memory take turns.
    static MEMO_TURN: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    fn offline() -> NetworkManager {
        NetworkManager::new("127.0.0.1:0".parse().unwrap())
    }

    fn store_at(blocks: &BlockStore, height: u64, block: &Block) -> Hash {
        let hash = blocks.get_block_hash(block);
        blocks.store_block(block).unwrap();
        blocks.store_height(height, &hash).unwrap();
        hash
    }

    fn memo_anchor() -> Option<Hash> {
        FETCH_MEMO.lock().unwrap().as_ref().map(|memo| memo.anchor)
    }

    #[test]
    fn only_whole_unmutated_bodies_pass_the_merkle_check() {
        let body = block_with([0; 32], vec![coinbase(1), coinbase(2), coinbase(3)]);
        assert!(verify_block_merkle_root(&body));
        let mut empty = body.clone();
        empty.transactions = Vec::new().into_boxed_slice();
        assert!(!verify_block_merkle_root(&empty));
        let mut mutated = body.clone();
        mutated.transactions =
            vec![coinbase(1), coinbase(2), coinbase(3), coinbase(3)].into_boxed_slice();
        assert!(!verify_block_merkle_root(&mutated));
        let mut reordered = body;
        reordered.transactions.swap(1, 2);
        assert!(!verify_block_merkle_root(&reordered));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn request_block_gives_up_when_every_peer_forges() {
        use crate::network::transport::TransportAddr;
        let body = block_with([0; 32], vec![coinbase(80), coinbase(81), coinbase(82)]);
        let hash = crate::storage::hashing::header_double_sha256(&body.header);
        let mut mutated = body.clone();
        mutated.transactions =
            vec![coinbase(80), coinbase(81), coinbase(82), coinbase(82)].into_boxed_slice();
        let mut empty = body.clone();
        empty.transactions = Vec::new().into_boxed_slice();

        let network = std::sync::Arc::new(offline());
        let kept = connect(&network).await;
        let (first, second) = (kept[0].0, kept[1].0);
        network
            .peer_manager_mutex()
            .lock()
            .await
            .get_peer_mut(&TransportAddr::Tcp(second))
            .unwrap()
            .set_is_manual(true);
        let server = serve(network.clone(), vec![(first, mutated), (second, empty)]);
        let got = network.request_block(hash).await;
        server.abort();
        assert!(got.is_none());
        assert!(!network.is_peer_connected(first).await);
        assert!(
            network.is_peer_connected(second).await,
            "a manual peer stays connected but its body is refused"
        );
        assert!(network.ban_list().read().await.is_empty());

        let server = serve(network.clone(), vec![(second, body.clone())]);
        let (got, _) = network.request_block(hash).await.unwrap();
        server.abort();
        assert_eq!(got, body);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_failed_repair_is_remembered_until_it_succeeds() {
        let _turn = MEMO_TURN.lock().await;
        let dir = tempfile::tempdir().unwrap();
        let storage = Storage::new(dir.path()).unwrap();
        let blocks = storage.blocks();
        let (early, late) = (coinbase(90), coinbase(91));
        let low = block_with([0; 32], vec![early.clone()]);
        let low_hash = blocks.get_block_hash(&low);
        let high = block_with(low_hash, vec![late.clone()]);
        let high_hash = blocks.get_block_hash(&high);
        blocks.store_height(3, &low_hash).unwrap();
        blocks.store_height(4, &high_hash).unwrap();
        let tip = block_with(
            high_hash,
            vec![
                coinbase(92),
                spender(calculate_tx_id(&early)),
                spender(calculate_tx_id(&late)),
            ],
        );
        let tip_hash = store_at(&blocks, 5, &tip);

        let network = std::sync::Arc::new(offline());
        let kept = connect(&network).await;
        let serve_only = |body: &Block| {
            serve(
                network.clone(),
                kept.iter().map(|(addr, _)| (*addr, body.clone())).collect(),
            )
        };
        // Answer the unavailable height with a body for another header.
        let refuse = |hash: Hash| {
            let (network, peers, other) = (
                network.clone(),
                kept.iter().map(|(addr, _)| *addr).collect::<Vec<_>>(),
                block_with([7; 32], vec![coinbase(93)]),
            );
            tokio::spawn(async move {
                loop {
                    for peer in &peers {
                        network.complete_block_request(*peer, hash, other.clone(), Vec::new());
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(2)).await;
                }
            })
        };

        let (a, b) = (serve_only(&high), refuse(low_hash));
        let failed = repair_missing_active_undo(&network, &storage, 5, 5).await;
        a.abort();
        b.abort();
        assert!(failed.is_err());
        assert_eq!(memo_anchor(), Some(tip_hash));

        // The body seen before is no longer offered.
        let (a, b) = (serve_only(&low), refuse(high_hash));
        let repaired = repair_missing_active_undo(&network, &storage, 5, 5).await;
        a.abort();
        b.abort();
        assert_eq!(repaired.unwrap(), 1);
        assert_eq!(memo_anchor(), None);
        let mut heights: Vec<u64> = blocks
            .get_undo_log(&tip_hash)
            .unwrap()
            .unwrap()
            .entries
            .iter()
            .filter_map(|entry| entry.previous_utxo.as_ref().map(|utxo| utxo.height))
            .collect();
        heights.sort();
        assert_eq!(heights, [3, 4]);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn retry_memory_is_not_reused_for_another_repair() {
        let _turn = MEMO_TURN.lock().await;
        let dir = tempfile::tempdir().unwrap();
        let storage = Storage::new(dir.path()).unwrap();
        let blocks = storage.blocks();
        let creator = coinbase(94);
        let creator_id = calculate_tx_id(&creator);
        let body = block_with([0; 32], vec![creator]);
        let body_hash = blocks.get_block_hash(&body);
        blocks.store_height(4, &body_hash).unwrap();
        let tip = block_with(body_hash, vec![coinbase(95), spender(creator_id)]);
        let tip_hash = store_at(&blocks, 5, &tip);

        let remembered = |anchor: Hash, wanted: HashSet<Hash>| {
            let mut found = HashMap::new();
            note_outputs(&body, 4, &HashSet::from([creator_id]), &mut found);
            *FETCH_MEMO.lock().unwrap() = Some(FetchMemo {
                anchor,
                wanted,
                scanned: HashSet::from([body_hash]),
                found,
            });
        };
        let network = offline();
        remembered([1; 32], HashSet::from([creator_id]));
        assert!(
            repair_missing_active_undo(&network, &storage, 5, 5)
                .await
                .is_err()
        );
        remembered(tip_hash, HashSet::from([creator_id, [2; 32]]));
        assert!(
            repair_missing_active_undo(&network, &storage, 5, 5)
                .await
                .is_err()
        );
        assert!(!blocks.has_undo_log(&tip_hash).unwrap());
        remembered(tip_hash, HashSet::from([creator_id]));
        assert_eq!(
            repair_missing_active_undo(&network, &storage, 5, 5)
                .await
                .unwrap(),
            1
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_body_forged_during_the_fetch_pass_is_refetched() {
        let dir = tempfile::tempdir().unwrap();
        let storage = Storage::new(dir.path()).unwrap();
        let blocks = storage.blocks();
        let creator = coinbase(96);
        let wanted = HashSet::from([calculate_tx_id(&creator)]);
        let body = block_with([0; 32], vec![creator.clone()]);
        let mut forged = body.clone();
        forged.transactions = vec![coinbase(97), creator].into_boxed_slice();
        let hash = store_at(&blocks, 4, &forged);

        let network = std::sync::Arc::new(offline());
        let kept = connect(&network).await;
        let server = serve(
            network.clone(),
            kept.iter().map(|(addr, _)| (*addr, body.clone())).collect(),
        );
        let mut found = HashMap::new();
        let mut memo = FetchMemo::default();
        fetch_prevouts(&network, &blocks, 5, &wanted, &mut found, &mut memo)
            .await
            .unwrap();
        server.abort();
        assert!(found.values().all(|utxo| utxo.is_coinbase));
        assert_eq!(found.len(), 1);
        assert!(memo.scanned.contains(&hash));
        assert!(!blocks.has_block_body(&hash).unwrap());
    }

    #[test]
    fn stored_bodies_are_judged_by_how_they_were_stored() {
        let dir = tempfile::tempdir().unwrap();
        let storage = Storage::new(dir.path()).unwrap();
        let blocks = storage.blocks();
        assert!(trusted_local_body(&blocks, &[5; 32]).unwrap().is_none());
        assert!(!blocks.has_hash_keyed_origin(&[5; 32]).unwrap());

        let good = block_with([0; 32], vec![coinbase(98)]);
        let good_hash = store_at(&blocks, 4, &good);
        assert!(blocks.has_hash_keyed_origin(&good_hash).unwrap());
        assert_eq!(trusted_local_body(&blocks, &good_hash).unwrap(), Some(good));

        let mut forged = block_with([0; 32], vec![coinbase(99)]);
        forged.transactions = vec![coinbase(100)].into_boxed_slice();
        let hash = blocks.get_block_hash(&forged);
        blocks.store_block(&forged).unwrap();
        assert!(blocks.has_hash_keyed_origin(&hash).unwrap());
        assert!(trusted_local_body(&blocks, &hash).unwrap().is_none());
        assert!(blocks.get_header(&hash).unwrap().is_some());

        let real = block_with([0; 32], vec![coinbase(101)]);
        let mut stale = real.clone();
        stale.transactions = vec![coinbase(102)].into_boxed_slice();
        let real_hash = store_at(&blocks, 6, &stale);
        blocks
            .store_block_with_witness(&real, &[vec![Vec::new()]], 6)
            .unwrap();
        // With flat files the later write inherits the stale bytes.
        let read = trusted_local_body(&blocks, &real_hash).unwrap();
        if crate::storage::flat_block_files::flat_block_files_enabled() {
            assert!(read.is_none());
            assert!(!blocks.has_block_body(&real_hash).unwrap());
        } else {
            assert_eq!(read, Some(real.clone()));
        }

        // Without flat files the height-keyed row is its own body.
        let inline_dir = tempfile::tempdir().unwrap();
        let db = std::sync::Arc::from(
            crate::storage::database::create_database(
                inline_dir.path(),
                crate::storage::database::default_backend(),
                None,
            )
            .unwrap(),
        );
        let inline = BlockStore::new(db).unwrap();
        store_at(&inline, 6, &stale);
        inline
            .store_block_with_witness(&real, &[vec![Vec::new()]], 6)
            .unwrap();
        assert!(!inline.has_hash_keyed_origin(&real_hash).unwrap());
        assert_eq!(trusted_local_body(&inline, &real_hash).unwrap(), Some(real));
    }
}
