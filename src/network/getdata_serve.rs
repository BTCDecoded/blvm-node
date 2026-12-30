//! Fulfill incoming [`getdata`](https://en.bitcoin.it/wiki/Protocol_documentation#getdata) requests.
//!
//! Serves full `block` / `tx` wire messages from storage when data is present and complete
//! (including witness data when required after segwit activation). Missing or incomplete objects
//! produce `notfound` entries so peers can query other nodes.
//!
//! Block hashes merged via [`crate::module::traits::NodeAPI::merge_block_serve_denylist`]
//! (e.g. selective-sync or policy modules) are never served as full `block` messages.
//!
//! Mode T tip90:
//! - W5 `BLVW` bodies are framed without deserialize/re-serialize.
//! - Sequential load+send via spawn_blocking per inv (tc284 tip30≈120 BEST rematch).
//!   Sync-on-async (tc285) REVERT tip30≈23 — blocks runtime.
//! - **A4:** under `BLVM_SERVE_ONLY`, bounded load-ahead (`getdata_serve_pipe_depth`,
//!   default K=4) on the blocking pool with **strict inventory-order send**. Full-inventory
//!   fanout / dual-lane write already REVERT’d dens tip30.

use crate::config::getdata_serve_pipe_depth;
use crate::network::inventory::{
    MSG_BLOCK, MSG_TX, MSG_WITNESS_BLOCK, MSG_WITNESS_FLAG, MSG_WITNESS_TX,
};
use crate::network::network_manager::NetworkManager;
use crate::network::protocol::{
    BlockMessage, GetDataMessage, InventoryVector, NotFoundMessage, ProtocolMessage,
    ProtocolParser, TxMessage,
};
use crate::node::parallel_ibd::local_block::{cached_feature_registry, empty_witness_unacceptable};
use crate::storage::blockstore::{decode_wire_body_blob, is_wire_body_blob};
use anyhow::Result;
use blvm_protocol::ProtocolVersion;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use tracing::{info, warn};

/// Unique block bodies one `getdata` may load. IBD clients request 64.
pub(crate) const MAX_GETDATA_BLOCK_BODIES: usize = 64;

/// Drop duplicate inventory rows and omit block bodies past [`MAX_GETDATA_BLOCK_BODIES`].
pub(crate) fn bound_getdata_inventory(inventory: &[InventoryVector]) -> Vec<InventoryVector> {
    let mut seen = std::collections::HashSet::new();
    let mut blocks = 0usize;
    let mut out = Vec::new();
    for item in inventory {
        if !seen.insert((item.inv_type, item.hash)) {
            continue;
        }
        if matches!(item.inv_type, MSG_BLOCK | MSG_WITNESS_BLOCK) {
            if blocks >= MAX_GETDATA_BLOCK_BODIES {
                continue;
            }
            blocks += 1;
        }
        out.push(item.clone());
    }
    out
}

fn inventory_requests_tx(inv_type: u32) -> bool {
    inv_type == MSG_TX
        || inv_type == MSG_WITNESS_TX
        || inv_type == crate::network::inventory::MSG_WTX
}

impl NetworkManager {
    /// Answer a peer `getdata` using chain/mempool storage.
    /// A body send failure stops the rest of this request.
    /// Missing storage sends notfound for the whole inventory.
    pub(crate) async fn serve_getdata_request(
        &self,
        peer_addr: SocketAddr,
        getdata: &GetDataMessage,
        protocol_version: ProtocolVersion,
    ) -> Result<()> {
        if getdata.inventory.is_empty() {
            return Ok(());
        }

        let bounded = GetDataMessage {
            inventory: bound_getdata_inventory(&getdata.inventory),
        };
        let getdata = &bounded;

        let Some(storage) = self.storage().as_ref() else {
            return self
                .send_notfound_for_inventory(peer_addr, getdata.inventory.clone())
                .await;
        };

        let blockstore = storage.blocks();
        let txindex = storage.transactions();
        let mempool_mgr = self.mempool_manager();
        let maint = self.block_serve_maintenance_mode();
        let pipe = getdata_serve_pipe_depth();

        if pipe > 1 {
            return self
                .serve_getdata_pipelined(
                    peer_addr,
                    getdata,
                    protocol_version,
                    Arc::clone(&blockstore),
                    txindex,
                    mempool_mgr,
                    maint,
                    pipe,
                )
                .await;
        }

        let mut missing: Vec<InventoryVector> = Vec::new();
        let tx_state = Arc::new(std::sync::Mutex::new(TxServeState::default()));

        for item in &getdata.inventory {
            match item.inv_type {
                MSG_BLOCK | MSG_WITNESS_BLOCK
                    if !(maint || self.is_block_serve_denied(&item.hash)) =>
                {
                    let bs = Arc::clone(&blockstore);
                    let hash = item.hash;
                    let include_witness = inventory_includes_witness(item.inv_type);
                    let join = tokio::task::spawn_blocking(move || {
                        build_block_wire(&bs, &hash, protocol_version, include_witness)
                    })
                    .await;
                    let res = match join {
                        Ok(inner) => inner,
                        Err(e) => Err(anyhow::anyhow!("getdata block join: {e}")),
                    };
                    match res {
                        Ok(Some(wire)) => {
                            if let Err(e) = self.send_to_peer(peer_addr, wire).await {
                                warn!(
                                    "getdata: failed to send block {} to {}: {}",
                                    hex::encode(item.hash),
                                    peer_addr,
                                    e
                                );
                                return Err(e);
                            }
                        }
                        Ok(None) => missing.push(item.clone()),
                        Err(e) => {
                            warn!(
                                "getdata: error loading block {}: {}",
                                hex::encode(item.hash),
                                e
                            );
                            missing.push(item.clone());
                        }
                    }
                }
                MSG_BLOCK | MSG_WITNESS_BLOCK => missing.push(item.clone()),
                inv_type if inventory_requests_tx(inv_type) => {
                    let res = if self.is_tx_serve_denied(&item.hash) {
                        Ok(None)
                    } else {
                        let txindex = Arc::clone(&txindex);
                        let bs = Arc::clone(&blockstore);
                        let mm = mempool_mgr.cloned();
                        let hash = item.hash;
                        let include_witness = inventory_includes_witness(inv_type);
                        let state = Arc::clone(&tx_state);
                        let join = tokio::task::spawn_blocking(move || {
                            let mut state = state.lock().unwrap_or_else(|e| e.into_inner());
                            build_tx_wire_bounded(
                                txindex.as_ref(),
                                bs.as_ref(),
                                mm.as_ref(),
                                &hash,
                                include_witness,
                                &mut state,
                            )
                        })
                        .await;
                        match join {
                            Ok(inner) => inner,
                            Err(e) => Err(anyhow::anyhow!("getdata tx join: {e}")),
                        }
                    };
                    match res {
                        Ok(Some(wire)) => {
                            if let Err(e) = self.send_to_peer(peer_addr, wire).await {
                                warn!(
                                    "getdata: failed to send tx {} to {}: {}",
                                    hex::encode(item.hash),
                                    peer_addr,
                                    e
                                );
                                return Err(e);
                            }
                        }
                        Ok(None) => missing.push(item.clone()),
                        Err(e) => {
                            warn!(
                                "getdata: error loading tx {}: {}",
                                hex::encode(item.hash),
                                e
                            );
                            missing.push(item.clone());
                        }
                    }
                }
                _ => missing.push(item.clone()),
            }
        }

        if !missing.is_empty() {
            self.send_notfound_for_inventory(peer_addr, missing).await?;
        }
        Ok(())
    }

    /// A4: start up to `pipe` block loads ahead; await+send strictly in inventory order.
    #[allow(clippy::too_many_arguments)]
    async fn serve_getdata_pipelined(
        &self,
        peer_addr: SocketAddr,
        getdata: &GetDataMessage,
        protocol_version: ProtocolVersion,
        blockstore: Arc<crate::storage::blockstore::BlockStore>,
        txindex: Arc<crate::storage::txindex::TxIndex>,
        mempool_mgr: Option<&std::sync::Arc<crate::node::mempool::MempoolManager>>,
        maint: bool,
        pipe: usize,
    ) -> Result<()> {
        static LOGGED: AtomicBool = AtomicBool::new(false);
        if !LOGGED.swap(true, Ordering::Relaxed) {
            info!(
                "[IBD_A4_SERVE_PIPE] depth={} (load-ahead; ordered send; SERVE_ONLY path)",
                pipe
            );
        }

        let n = getdata.inventory.len();
        let mut jobs: Vec<Option<tokio::task::JoinHandle<Result<Option<Vec<u8>>>>>> =
            (0..n).map(|_| None).collect();
        let mut launched = vec![false; n];
        let mut missing: Vec<InventoryVector> = Vec::new();
        let tx_state = Arc::new(std::sync::Mutex::new(TxServeState::default()));

        for send_i in 0..n {
            let prefetch_end = (send_i + pipe).min(n);
            for j in send_i..prefetch_end {
                if launched[j] {
                    continue;
                }
                launched[j] = true;
                let item = &getdata.inventory[j];
                if matches!(item.inv_type, MSG_BLOCK | MSG_WITNESS_BLOCK)
                    && !(maint || self.is_block_serve_denied(&item.hash))
                {
                    let bs = Arc::clone(&blockstore);
                    let hash = item.hash;
                    let include_witness = inventory_includes_witness(item.inv_type);
                    jobs[j] = Some(tokio::task::spawn_blocking(move || {
                        build_block_wire(&bs, &hash, protocol_version, include_witness)
                    }));
                }
            }

            let item = &getdata.inventory[send_i];
            match item.inv_type {
                MSG_BLOCK | MSG_WITNESS_BLOCK
                    if !(maint || self.is_block_serve_denied(&item.hash)) =>
                {
                    let join = jobs[send_i].take().ok_or_else(|| {
                        anyhow::anyhow!("getdata A4: block job missing at inventory index {send_i}")
                    })?;
                    let res = match join.await {
                        Ok(inner) => inner,
                        Err(e) => Err(anyhow::anyhow!("getdata block join: {e}")),
                    };
                    match res {
                        Ok(Some(wire)) => {
                            if let Err(e) = self.send_to_peer(peer_addr, wire).await {
                                warn!(
                                    "getdata: failed to send block {} to {}: {}",
                                    hex::encode(item.hash),
                                    peer_addr,
                                    e
                                );
                                return Err(e);
                            }
                        }
                        Ok(None) => missing.push(item.clone()),
                        Err(e) => {
                            warn!(
                                "getdata: error loading block {}: {}",
                                hex::encode(item.hash),
                                e
                            );
                            missing.push(item.clone());
                        }
                    }
                }
                MSG_BLOCK | MSG_WITNESS_BLOCK => missing.push(item.clone()),
                inv_type if inventory_requests_tx(inv_type) => {
                    let res = if self.is_tx_serve_denied(&item.hash) {
                        Ok(None)
                    } else {
                        let txindex = Arc::clone(&txindex);
                        let bs = Arc::clone(&blockstore);
                        let mm = mempool_mgr.cloned();
                        let hash = item.hash;
                        let include_witness = inventory_includes_witness(inv_type);
                        let state = Arc::clone(&tx_state);
                        let join = tokio::task::spawn_blocking(move || {
                            let mut state = state.lock().unwrap_or_else(|e| e.into_inner());
                            build_tx_wire_bounded(
                                txindex.as_ref(),
                                bs.as_ref(),
                                mm.as_ref(),
                                &hash,
                                include_witness,
                                &mut state,
                            )
                        })
                        .await;
                        match join {
                            Ok(inner) => inner,
                            Err(e) => Err(anyhow::anyhow!("getdata tx join: {e}")),
                        }
                    };
                    match res {
                        Ok(Some(wire)) => {
                            if let Err(e) = self.send_to_peer(peer_addr, wire).await {
                                warn!(
                                    "getdata: failed to send tx {} to {}: {}",
                                    hex::encode(item.hash),
                                    peer_addr,
                                    e
                                );
                                return Err(e);
                            }
                        }
                        Ok(None) => missing.push(item.clone()),
                        Err(e) => {
                            warn!(
                                "getdata: error loading tx {}: {}",
                                hex::encode(item.hash),
                                e
                            );
                            missing.push(item.clone());
                        }
                    }
                }
                _ => missing.push(item.clone()),
            }
        }

        if !missing.is_empty() {
            self.send_notfound_for_inventory(peer_addr, missing).await?;
        }
        Ok(())
    }

    async fn send_notfound_for_inventory(
        &self,
        peer_addr: SocketAddr,
        inventory: Vec<InventoryVector>,
    ) -> Result<()> {
        let msg = ProtocolMessage::NotFound(NotFoundMessage { inventory });
        let wire = ProtocolParser::serialize_message(&msg)?;
        self.send_to_peer(peer_addr, wire).await
    }
}

fn inventory_includes_witness(inv_type: u32) -> bool {
    inv_type & MSG_WITNESS_FLAG != 0 || inv_type == crate::network::inventory::MSG_WTX
}

fn block_payload_has_witness_marker(payload: &[u8]) -> bool {
    if payload.len() < 82 {
        return false;
    }
    let mut i = 80usize;
    let first = payload[i];
    i += 1;
    let tx_count = if first < 0xfd {
        first as usize
    } else if first == 0xfd && payload.len() >= i + 2 {
        let n = u16::from_le_bytes([payload[i], payload[i + 1]]) as usize;
        i += 2;
        n
    } else if first == 0xfe && payload.len() >= i + 4 {
        let n = u32::from_le_bytes(payload[i..i + 4].try_into().unwrap()) as usize;
        i += 4;
        n
    } else {
        return false;
    };
    tx_count > 0 && payload.len() >= i + 6 && payload[i + 4] == 0x00 && payload[i + 5] == 0x01
}

fn build_block_wire(
    blockstore: &crate::storage::blockstore::BlockStore,
    hash: &blvm_protocol::Hash,
    protocol_version: ProtocolVersion,
    include_witness: bool,
) -> Result<Option<Vec<u8>>> {
    let Some(data) = blockstore.load_block_blob(hash)? else {
        return Ok(None);
    };

    if is_wire_body_blob(&data) {
        let Some(payload) = decode_wire_body_blob(&data) else {
            return Ok(None);
        };
        if include_witness || !block_payload_has_witness_marker(payload) {
            return Ok(Some(ProtocolParser::serialize_command_payload(
                "block", payload,
            )?));
        }
        let Ok((block, _)) = blvm_protocol::wire::deserialize_block_with_witnesses_pair(payload)
        else {
            return Ok(None);
        };
        let stripped = blvm_protocol::wire::serialize_block_witnesses(&block, &[])?;
        return Ok(Some(ProtocolParser::serialize_command_payload(
            "block", &stripped,
        )?));
    }

    let block = crate::storage::blockstore::BlockStore::decode_block_blob(&data)?;
    let Some(n) = blockstore.get_height_by_hash(hash)? else {
        return Ok(None);
    };
    let ts = block.header.timestamp;
    let registry = cached_feature_registry(protocol_version);
    let segwit_on = registry.is_feature_active("segwit", n, ts);
    let witnesses = if include_witness {
        match blockstore.get_witness(hash)? {
            Some(w) => w,
            None if !segwit_on => Vec::new(),
            None => return Ok(None),
        }
    } else {
        Vec::new()
    };
    // Mirror IBD local load: commitment + empty stacks is a stale witness block.
    // Serving it forces the peer through EMPTY_WITNESS reject/re-getdata loops.
    if include_witness && empty_witness_unacceptable(&block, &witnesses, segwit_on) {
        return Ok(None);
    }

    let msg = ProtocolMessage::Block(BlockMessage { block, witnesses });
    Ok(Some(ProtocolParser::serialize_message(&msg)?))
}

/// Per-`getdata` witness cache and unique-block budget for indexed TX serves.
#[derive(Default)]
struct TxServeState {
    witness_cache:
        std::collections::HashMap<blvm_protocol::Hash, Vec<Vec<blvm_protocol::segwit::Witness>>>,
    indexed_blocks: std::collections::HashSet<blvm_protocol::Hash>,
    unbounded: bool,
}

#[cfg(test)]
impl TxServeState {
    fn unbounded() -> Self {
        Self {
            unbounded: true,
            ..Self::default()
        }
    }
}

fn witnesses_for_indexed_tx(
    txindex: &crate::storage::txindex::TxIndex,
    blockstore: &crate::storage::blockstore::BlockStore,
    hash: &blvm_protocol::Hash,
    state: &mut TxServeState,
) -> Result<Option<Vec<blvm_protocol::segwit::Witness>>> {
    let Ok(Some(meta)) = txindex.get_metadata(hash) else {
        return Ok(Some(Vec::new()));
    };
    if !state.unbounded && !state.indexed_blocks.contains(&meta.block_hash) {
        if state.indexed_blocks.len() >= MAX_GETDATA_BLOCK_BODIES {
            return Ok(None);
        }
        state.indexed_blocks.insert(meta.block_hash);
    } else if state.unbounded {
        state.indexed_blocks.insert(meta.block_hash);
    }
    if let Some(cached) = state.witness_cache.get(&meta.block_hash) {
        return Ok(Some(
            cached
                .get(meta.tx_index as usize)
                .cloned()
                .unwrap_or_default(),
        ));
    }
    let block_witnesses = blockstore
        .get_witness(&meta.block_hash)?
        .unwrap_or_default();
    let stack = block_witnesses
        .get(meta.tx_index as usize)
        .cloned()
        .unwrap_or_default();
    state.witness_cache.insert(meta.block_hash, block_witnesses);
    Ok(Some(stack))
}

#[cfg(test)]
fn build_tx_wire(
    txindex: &crate::storage::txindex::TxIndex,
    blockstore: &crate::storage::blockstore::BlockStore,
    mempool_mgr: Option<&std::sync::Arc<crate::node::mempool::MempoolManager>>,
    hash: &blvm_protocol::Hash,
    include_witness: bool,
) -> Result<Option<Vec<u8>>> {
    let mut state = TxServeState::unbounded();
    build_tx_wire_bounded(
        txindex,
        blockstore,
        mempool_mgr,
        hash,
        include_witness,
        &mut state,
    )
}

fn build_tx_wire_bounded(
    txindex: &crate::storage::txindex::TxIndex,
    blockstore: &crate::storage::blockstore::BlockStore,
    mempool_mgr: Option<&std::sync::Arc<crate::node::mempool::MempoolManager>>,
    hash: &blvm_protocol::Hash,
    include_witness: bool,
    state: &mut TxServeState,
) -> Result<Option<Vec<u8>>> {
    if let Ok(Some((indexed_txid, tx))) = txindex.get_transaction_by_wtxid(hash) {
        let txid = blvm_protocol::block::calculate_tx_id(&tx);
        let mut witnesses = if include_witness {
            match witnesses_for_indexed_tx(txindex, blockstore, &txid, state)? {
                Some(w) => w,
                None => return Ok(None),
            }
        } else {
            Vec::new()
        };
        if include_witness
            && witnesses.iter().all(|stack| stack.is_empty())
            && let Some(from_pool) = mempool_mgr.and_then(|mm| mm.get_transaction_witnesses(&txid))
            && from_pool.iter().any(|stack| !stack.is_empty())
        {
            witnesses = from_pool;
        } else if include_witness
            && witnesses.iter().all(|stack| stack.is_empty())
            && (indexed_txid != *hash || txindex.witness_request_needs_witness(&txid, &tx))
        {
            // The witness was pruned. A stripped copy would be invalid.
            return Ok(None);
        }
        let msg = ProtocolMessage::Tx(TxMessage {
            transaction: tx,
            witnesses,
        });
        return Ok(Some(ProtocolParser::serialize_message(&msg)?));
    }
    if let Ok(Some(tx)) = txindex.get_transaction(hash) {
        let mut witnesses = if include_witness {
            match witnesses_for_indexed_tx(txindex, blockstore, hash, state)? {
                Some(w) => w,
                None => return Ok(None),
            }
        } else {
            Vec::new()
        };
        if include_witness
            && witnesses.iter().all(|stack| stack.is_empty())
            && let Some(from_pool) = mempool_mgr.and_then(|mm| mm.get_transaction_witnesses(hash))
            && from_pool.iter().any(|stack| !stack.is_empty())
        {
            witnesses = from_pool;
        } else if include_witness
            && witnesses.iter().all(|stack| stack.is_empty())
            && txindex.witness_request_needs_witness(hash, &tx)
        {
            // The witness was pruned. A stripped copy would be invalid.
            return Ok(None);
        }
        let msg = ProtocolMessage::Tx(TxMessage {
            transaction: tx,
            witnesses,
        });
        return Ok(Some(ProtocolParser::serialize_message(&msg)?));
    }
    if let Some(mm) = mempool_mgr
        && let Some((_txid, tx, pool_witnesses)) = mm.get_transaction_by_wtxid(hash)
    {
        let witnesses = if include_witness {
            pool_witnesses.unwrap_or_default()
        } else {
            Vec::new()
        };
        let msg = ProtocolMessage::Tx(TxMessage {
            transaction: tx,
            witnesses,
        });
        return Ok(Some(ProtocolParser::serialize_message(&msg)?));
    }
    if let Some(mm) = mempool_mgr
        && let Some(tx) = mm.get_transaction(hash)
    {
        let witnesses = if include_witness {
            mm.get_transaction_witnesses(hash).unwrap_or_default()
        } else {
            Vec::new()
        };
        let msg = ProtocolMessage::Tx(TxMessage {
            transaction: tx,
            witnesses,
        });
        return Ok(Some(ProtocolParser::serialize_message(&msg)?));
    }
    Ok(None)
}

#[cfg(test)]
#[path = "getdata_serve_tests.rs"]
mod tests;
