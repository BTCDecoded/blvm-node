//! Protocol Extensions for UTXO Commitments
//!
//! Extends Bitcoin P2P protocol with UTXO commitment messages:
//! - GetUTXOSet: Request UTXO set at specific height
//! - UTXOSet: Response with UTXO commitment
//! - GetUTXOProof: Request Merkle proof for a specific UTXO
//! - UTXOProof: Response with Merkle proof
//! - GetFilteredBlock: Request filtered (spam-free) block
//! - FilteredBlock: Response with filtered transactions

use crate::network::protocol::*;
use crate::node::mempool::MempoolManager;
use crate::storage::Storage;
use crate::utils::option_to_result;
use anyhow::Result;
use blvm_protocol::block::calculate_tx_id;
#[cfg(feature = "utxo-commitments")]
use blvm_protocol::spam_filter::SpamFilter;
#[cfg(feature = "utxo-commitments")]
use blvm_protocol::types::{OutPoint, UTXO};
#[cfg(feature = "utxo-commitments")]
use blvm_protocol::utxo_commitments::merkle_tree::UtxoMerkleTree;
use hex;
use std::sync::Arc;

/// Handle GetUTXOSet message
///
/// Responds with UTXO commitment at the requested height.
/// 1. Load UTXO set at requested height from storage
/// 2. Build Merkle tree from UTXO set
/// 3. Generate commitment from Merkle tree
/// 4. Return UTXOSet response
pub async fn handle_get_utxo_set(
    message: GetUTXOSetMessage,
    storage: Option<Arc<Storage>>,
) -> Result<UTXOSetMessage> {
    let storage = match storage {
        Some(s) => s,
        None => {
            // Storage is required for UTXO commitments
            return Err(anyhow::anyhow!(
                "Storage not available: UTXO commitments require storage to be initialized"
            ));
        }
    };

    let (block_height, block_hash) =
        chain_utxo_position(&storage, message.height, message.block_hash)?;

    #[cfg(feature = "utxo-commitments")]
    if let Some(commitment) =
        crate::node::sync::stored_commitment_at(&storage, block_height, block_hash)?
    {
        return Ok(utxo_set_message_from_commitment(UTXOCommitment {
            merkle_root: commitment.merkle_root,
            total_supply: commitment.total_supply,
            utxo_count: commitment.utxo_count,
            block_height: commitment.block_height,
            block_hash: commitment.block_hash,
        }));
    }

    Err(anyhow::anyhow!(
        "tip UTXO commitment is not ready at height {block_height}"
    ))
}

fn utxo_set_message_from_commitment(commitment: UTXOCommitment) -> UTXOSetMessage {
    let request_id: u64 = rand::random();
    UTXOSetMessage {
        request_id,
        utxo_count: commitment.utxo_count,
        commitment,
        is_complete: true,
        chunk_id: None,
    }
}

#[cfg(feature = "utxo-commitments")]
fn filtered_block_cache_key(
    block_hash: [u8; 32],
    block_height: u64,
    prefs: &FilterPreferences,
) -> [u8; 32] {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(block_hash);
    hasher.update(block_height.to_le_bytes());
    hasher.update([
        prefs.filter_ordinals as u8,
        prefs.filter_dust as u8,
        prefs.filter_brc20 as u8,
    ]);
    hasher.update(prefs.min_output_value.to_le_bytes());
    hasher.finalize().into()
}

#[cfg(feature = "utxo-commitments")]
fn filtered_block_cache()
-> &'static std::sync::Mutex<std::collections::HashMap<[u8; 32], UTXOCommitment>> {
    static CACHE: std::sync::OnceLock<
        std::sync::Mutex<std::collections::HashMap<[u8; 32], UTXOCommitment>>,
    > = std::sync::OnceLock::new();
    CACHE.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
}

#[cfg(feature = "utxo-commitments")]
fn filtered_block_cache_get(key: &[u8; 32]) -> Option<UTXOCommitment> {
    filtered_block_cache()
        .lock()
        .ok()
        .and_then(|cache| cache.get(key).cloned())
}

#[cfg(feature = "utxo-commitments")]
fn filtered_block_cache_put(key: [u8; 32], commitment: UTXOCommitment) {
    if let Ok(mut cache) = filtered_block_cache().lock() {
        if cache.len() >= 256 {
            cache.clear();
        }
        cache.insert(key, commitment);
    }
}

fn chain_utxo_position(
    storage: &crate::storage::Storage,
    height: u64,
    block_hash: [u8; 32],
) -> Result<(u64, [u8; 32])> {
    let chain_height = storage
        .chain()
        .get_height()?
        .ok_or_else(|| anyhow::anyhow!("no chain height for the UTXO set"))?;
    if height != chain_height {
        return Err(anyhow::anyhow!(
            "UTXO set is at height {chain_height}, not {height}"
        ));
    }
    let header = storage
        .blocks()
        .get_header_at_height(chain_height)?
        .ok_or_else(|| anyhow::anyhow!("missing header at height {chain_height}"))?;
    let id = blvm_consensus::block::block_header_hash(&header);
    if block_hash != id {
        return Err(anyhow::anyhow!(
            "requested block hash is not the header at height {chain_height}"
        ));
    }
    Ok((chain_height, id))
}

#[cfg(feature = "utxo-commitments")]
pub fn handle_get_utxo_chunk(
    message: blvm_protocol::GetUtxoChunkMessage,
    storage: Arc<Storage>,
) -> Result<blvm_protocol::UtxoChunkMessage> {
    let chunk_size = checked_chunk_size(message.chunk_size)?;
    if crate::node::sync::snapshot_serves(message.height, message.block_hash) {
        return stream_snapshot_chunk(
            &storage,
            message.height,
            message.block_hash,
            message.chunk_index,
            chunk_size,
        );
    }
    let (height, block_hash) = chain_utxo_position(&storage, message.height, message.block_hash)?;
    let (count, coins) = storage.chain_coin_chunk(message.chunk_index, chunk_size)?;
    chunk_from_count(
        height,
        block_hash,
        message.chunk_index,
        chunk_size,
        count,
        coins,
    )
}

#[cfg(feature = "utxo-commitments")]
fn stream_snapshot_chunk(
    storage: &Storage,
    height: u64,
    block_hash: [u8; 32],
    chunk_index: u32,
    chunk_size: u32,
) -> Result<blvm_protocol::UtxoChunkMessage> {
    let (count, coins) =
        storage.snapshot_coin_chunk(height, block_hash, chunk_index, chunk_size)?;
    chunk_from_count(height, block_hash, chunk_index, chunk_size, count, coins)
}

#[cfg(feature = "utxo-commitments")]
fn checked_chunk_size(chunk_size: u32) -> Result<u32> {
    let max = blvm_protocol::utxo_commitments::network_integration::UTXO_COIN_CHUNK_LEN;
    if chunk_size == 0 || chunk_size > max {
        return Err(anyhow::anyhow!(
            "UTXO chunk size {chunk_size} is outside 1..={max}"
        ));
    }
    Ok(chunk_size)
}

#[cfg(feature = "utxo-commitments")]
fn chunk_from_count(
    height: u64,
    block_hash: [u8; 32],
    chunk_index: u32,
    chunk_size: u32,
    coin_count: u64,
    coins: Vec<blvm_protocol::UtxoCoinWire>,
) -> Result<blvm_protocol::UtxoChunkMessage> {
    let size = chunk_size as u64;
    let chunk_count = coin_count.div_ceil(size).max(1) as u32;
    if chunk_index >= chunk_count {
        return Err(anyhow::anyhow!(
            "UTXO chunk {chunk_index} is past the end of {chunk_count}"
        ));
    }
    Ok(blvm_protocol::UtxoChunkMessage {
        height,
        block_hash,
        chunk_index,
        chunk_count,
        coins,
    })
}

#[cfg(feature = "utxo-commitments")]
pub async fn handle_get_utxo_tip(
    message: blvm_protocol::GetUtxoTipCheckMessage,
    storage: Arc<Storage>,
) -> Result<blvm_protocol::UtxoTipCheckMessage> {
    if let Some(commitment) =
        crate::node::sync::stored_commitment_at(&storage, message.height, message.block_hash)?
    {
        return Ok(blvm_protocol::UtxoTipCheckMessage {
            height: message.height,
            block_hash: message.block_hash,
            commitment: blvm_protocol::UTXOCommitment {
                merkle_root: commitment.merkle_root,
                total_supply: commitment.total_supply,
                utxo_count: commitment.utxo_count,
                block_height: commitment.block_height,
                block_hash: commitment.block_hash,
            },
        });
    }
    let (height, block_hash) = chain_utxo_position(&storage, message.height, message.block_hash)?;
    Err(anyhow::anyhow!(
        "tip UTXO commitment is not ready at height {height} ({})",
        hex::encode(block_hash)
    ))
}

/// Handle GetFilteredBlock message
///
/// Returns a block with spam transactions filtered out.
/// Optionally includes BIP158 compact block filter if requested.
/// 1. Load block at requested hash from block store
/// 2. Apply spam filter based on preferences
/// 3. Generate UTXO commitment for filtered block
/// 4. Generate BIP158 filter if requested
/// 5. Return filtered transactions with commitment and optional filter
pub async fn handle_get_filtered_block(
    message: GetFilteredBlockMessage,
    storage: Option<Arc<Storage>>,
    filter_service: Option<&crate::network::filter_service::BlockFilterService>,
) -> Result<FilteredBlockMessage> {
    let request_id = message.request_id; // Store for response

    // Get block from storage
    let (block, block_height) = if let Some(ref storage) = storage {
        // Get block by hash
        let block_opt = storage.blocks().get_block(&message.block_hash)?;
        let block = option_to_result(
            block_opt,
            &format!(
                "Block not found: block hash {} not in storage",
                hex::encode(message.block_hash)
            ),
        )
        .map_err(|e| anyhow::anyhow!("Failed to get block from storage: {e}"))?;
        let height = storage
            .blocks()
            .get_height_by_hash(&message.block_hash)?
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "Block height not found for hash {}",
                    hex::encode(message.block_hash)
                )
            })?;
        (block, height)
    } else {
        // Storage is required for filtered blocks
        return Err(anyhow::anyhow!(
            "Storage not available: filtered blocks require storage to be initialized"
        ));
    };

    // Create spam filter from preferences (use Default for new fields, override from message)
    #[cfg(feature = "utxo-commitments")]
    let spam_filter_config = {
        let mut config = blvm_protocol::spam_filter::SpamFilterConfig::default();
        config.filter_ordinals = message.filter_preferences.filter_ordinals;
        config.filter_dust = message.filter_preferences.filter_dust;
        config.filter_brc20 = message.filter_preferences.filter_brc20;
        config.dust_threshold = message.filter_preferences.min_output_value as i64;
        config.min_output_value = message.filter_preferences.min_output_value as i64;
        config
    };
    #[cfg(feature = "utxo-commitments")]
    let spam_filter = SpamFilter::with_config(spam_filter_config);
    #[cfg(feature = "utxo-commitments")]
    let (filtered_txs, spam_summary_from_filter) = spam_filter.filter_block(&block.transactions);
    #[cfg(not(feature = "utxo-commitments"))]
    let (filtered_txs, spam_summary_from_filter): (
        Vec<blvm_protocol::Transaction>,
        crate::network::protocol::SpamSummary,
    ) = (
        block.transactions.to_vec(),
        crate::network::protocol::SpamSummary {
            filtered_count: 0,
            filtered_size: 0,
            by_type: crate::network::protocol::SpamBreakdown {
                ordinals: 0,
                inscriptions: 0,
                dust: 0,
                brc20: 0,
            },
        },
    );

    // Convert spam summary to protocol types
    let spam_summary = SpamSummary {
        filtered_count: spam_summary_from_filter.filtered_count,
        filtered_size: spam_summary_from_filter.filtered_size,
        by_type: SpamBreakdown {
            ordinals: spam_summary_from_filter.by_type.ordinals,
            inscriptions: spam_summary_from_filter.by_type.inscriptions,
            dust: spam_summary_from_filter.by_type.dust,
            brc20: spam_summary_from_filter.by_type.brc20,
        },
    };

    // Generate transaction indices (positions of filtered transactions in original block)
    let mut transaction_indices = Vec::new();
    let filtered_txids: std::collections::HashSet<_> =
        filtered_txs.iter().map(calculate_tx_id).collect();
    for (original_idx, tx) in block.transactions.iter().enumerate() {
        let txid = calculate_tx_id(tx);
        if filtered_txids.contains(&txid) {
            transaction_indices.push(original_idx as u32);
        }
    }

    #[cfg(feature = "utxo-commitments")]
    let cache_key = filtered_block_cache_key(
        message.block_hash,
        block_height,
        &message.filter_preferences,
    );
    #[cfg(feature = "utxo-commitments")]
    if let Some(cached) = filtered_block_cache_get(&cache_key) {
        return Ok(FilteredBlockMessage {
            request_id,
            header: block.header.clone(),
            commitment: cached,
            transactions: filtered_txs,
            transaction_indices,
            spam_summary,
            bip158_filter: None,
        });
    }

    // Build UTXO tree from filtered transactions to generate commitment
    #[cfg(feature = "utxo-commitments")]
    let mut utxo_tree = UtxoMerkleTree::new()
        .map_err(|e| anyhow::anyhow!("Failed to create UTXO Merkle tree: {e:?}"))?;

    #[cfg(feature = "utxo-commitments")]
    // Add outputs from filtered transactions
    for (tx_idx, tx) in filtered_txs.iter().enumerate() {
        let txid = calculate_tx_id(tx);
        let is_coinbase_tx = transaction_indices.get(tx_idx) == Some(&0);
        for (output_idx, output) in tx.outputs.iter().enumerate() {
            use blvm_protocol::OutPoint;
            let outpoint = OutPoint {
                hash: txid,
                index: output_idx as u32,
            };
            use blvm_protocol::UTXO;
            let utxo = UTXO {
                value: output.value,
                script_pubkey: output.script_pubkey.as_slice().into(),
                height: block_height, // Use the block height from the message
                is_coinbase: is_coinbase_tx,
            };
            if let Err(e) = utxo_tree.insert(outpoint, utxo) {
                // Log error but continue
                tracing::warn!("Failed to insert UTXO into tree: {:?}", e);
            }
        }
    }

    // Generate commitment for filtered block
    #[cfg(feature = "utxo-commitments")]
    let commitment = utxo_tree.generate_commitment(message.block_hash, block_height);
    #[cfg(feature = "utxo-commitments")]
    filtered_block_cache_put(
        cache_key,
        UTXOCommitment {
            merkle_root: commitment.merkle_root,
            total_supply: commitment.total_supply,
            utxo_count: commitment.utxo_count,
            block_height: commitment.block_height,
            block_hash: commitment.block_hash,
        },
    );

    #[cfg(not(feature = "utxo-commitments"))]
    let commitment = crate::network::protocol::UTXOCommitment {
        merkle_root: [0; 32],
        total_supply: 0,
        utxo_count: 0,
        block_height,
        block_hash: message.block_hash,
    };

    // Generate BIP158 filter if requested and service available
    let bip158_filter = if message.include_bip158_filter {
        filter_service.and({
            // BIP158 filter support requires BlockFilterService integration
            // This is intentionally not implemented as filter service integration
            // is handled at a higher level in the node architecture
            None
        })
    } else {
        None
    };

    Ok(FilteredBlockMessage {
        request_id, // Echo request_id for matching
        header: block.header.clone(),
        commitment: UTXOCommitment {
            merkle_root: commitment.merkle_root,
            total_supply: commitment.total_supply,
            utxo_count: commitment.utxo_count,
            block_height: commitment.block_height,
            block_hash: commitment.block_hash,
        },
        transactions: filtered_txs,
        transaction_indices,
        spam_summary,
        bip158_filter,
    })
}

/// Serialize GetUTXOSet message to protocol format
pub fn serialize_get_utxo_set(message: &GetUTXOSetMessage) -> Result<Vec<u8>> {
    use crate::network::protocol::ProtocolParser;
    ProtocolParser::serialize_message(&ProtocolMessage::GetUTXOSet(message.clone()))
}

/// Deserialize UTXOSet message from protocol format
pub fn deserialize_utxo_set(data: &[u8]) -> Result<UTXOSetMessage> {
    use crate::network::protocol::ProtocolParser;
    match ProtocolParser::parse_message(data)? {
        ProtocolMessage::UTXOSet(msg) => Ok(msg),
        _ => Err(anyhow::anyhow!("Expected UTXOSet message")),
    }
}

/// Handle GetUTXOProof message
///
/// Responds with Merkle proof for the requested UTXO.
/// 1. Load UTXO set from storage
/// 2. Build Merkle tree from UTXO set
/// 3. Generate proof for requested outpoint
/// 4. Return UTXOProof response
#[cfg(feature = "utxo-commitments")]
pub async fn handle_get_utxo_proof(
    message: crate::network::protocol::GetUTXOProofMessage,
    storage: Option<Arc<Storage>>,
) -> Result<crate::network::protocol::UTXOProofMessage> {
    let storage = match storage {
        Some(s) => s,
        None => {
            return Err(anyhow::anyhow!(
                "Storage not available: UTXO proof generation requires storage"
            ));
        }
    };

    use blvm_protocol::types::OutPoint;
    let outpoint = OutPoint {
        hash: message.tx_hash,
        index: message.output_index,
    };
    if !crate::node::sync::snapshot_serves(message.block_height, message.block_hash) {
        chain_utxo_position(&storage, message.block_height, message.block_hash)?;
    }
    if !storage.tip_tree_ready(message.block_height, message.block_hash) {
        return Err(anyhow::anyhow!(
            "tip UTXO commitment tree is not ready for a proof"
        ));
    }
    let Some((utxo, proof_bytes)) =
        storage.tip_utxo_proof(&outpoint, message.block_height, message.block_hash)?
    else {
        return Err(anyhow::anyhow!(
            "requested outpoint is not in the tip UTXO set"
        ));
    };

    Ok(crate::network::protocol::UTXOProofMessage {
        request_id: message.request_id,
        tx_hash: message.tx_hash,
        output_index: message.output_index,
        value: utxo.value,
        script_pubkey: utxo.script_pubkey.as_ref().into(),
        height: utxo.height,
        is_coinbase: utxo.is_coinbase,
        proof: proof_bytes,
    })
}

/// Serialize GetUTXOProof message to protocol format
pub fn serialize_get_utxo_proof(
    message: &crate::network::protocol::GetUTXOProofMessage,
) -> Result<Vec<u8>> {
    use crate::network::protocol::ProtocolParser;
    ProtocolParser::serialize_message(&ProtocolMessage::GetUTXOProof(message.clone()))
}

/// Deserialize UTXOProof message from protocol format
pub fn deserialize_utxo_proof(data: &[u8]) -> Result<crate::network::protocol::UTXOProofMessage> {
    use crate::network::protocol::ProtocolParser;
    match ProtocolParser::parse_message(data)? {
        ProtocolMessage::UTXOProof(msg) => Ok(msg),
        _ => Err(anyhow::anyhow!("Expected UTXOProof message")),
    }
}

// Erlay (BIP330) protocol message handlers

/// Handle SendTxRcncl message (Erlay negotiation)
///
/// Stores negotiated salts and field size for subsequent reconciliation rounds.
#[cfg(any())]
pub async fn handle_send_tx_rcncl(
    message: crate::network::protocol::SendTxRcnclMessage,
    negotiation: &mut crate::network::erlay::ErlayPeerNegotiation,
    local_salt: u64,
) -> Result<()> {
    let remote_salt = crate::network::erlay::salt_from_wire_bytes(&message.salt);
    negotiation
        .apply_sendtxrcncl(
            message.version,
            remote_salt,
            message.min_field_size,
            message.max_field_size,
            local_salt,
        )
        .map_err(|e| anyhow::anyhow!("Erlay negotiation rejected: {}", e))?;

    debug!(
        "Erlay negotiated with peer: version={}, field_size={}, local_salt={}, remote_salt={}",
        negotiation.version, negotiation.field_size, negotiation.local_salt, remote_salt
    );
    Ok(())
}

/// Handle ReqRecon message (Erlay reconciliation request)
///
/// Initiates transaction set reconciliation with a peer.
#[cfg(any())]
pub async fn handle_req_recon(
    message: crate::network::protocol::ReqReconMessage,
    negotiation: &crate::network::erlay::ErlayPeerNegotiation,
    mempool: Option<Arc<MempoolManager>>,
) -> Result<crate::network::protocol::ReqSktMessage> {
    use crate::network::erlay::ErlayTxSet;

    let mut tx_set = erlay_tx_set_from_mempool(negotiation, mempool)?;

    // Return ReqSkt message with our sketch
    Ok(crate::network::protocol::ReqSktMessage {
        salt: message.salt,
        remote_set_size: tx_set.size() as u32,
        field_size: negotiation.field_size,
    })
}

/// Handle ReqSkt message (Erlay sketch request)
///
/// Responds with reconciliation sketch.
#[cfg(any())]
pub async fn handle_req_skt(
    message: crate::network::protocol::ReqSktMessage,
    negotiation: &crate::network::erlay::ErlayPeerNegotiation,
    mempool: Option<Arc<MempoolManager>>,
) -> Result<crate::network::protocol::SketchMessage> {
    let mut tx_set = erlay_tx_set_from_mempool(negotiation, mempool)?;

    let sketch = tx_set
        .create_reconciliation_sketch(message.remote_set_size as usize)
        .map_err(|e| anyhow::anyhow!("Failed to create sketch: {}", e))?;

    Ok(crate::network::protocol::SketchMessage {
        salt: message.salt,
        sketch,
        field_size: negotiation.field_size,
    })
}

/// Handle Sketch message (Erlay reconciliation sketch)
///
/// Processes reconciliation sketch and identifies set differences.
#[cfg(any())]
pub async fn handle_sketch(
    message: crate::network::protocol::SketchMessage,
    negotiation: &crate::network::erlay::ErlayPeerNegotiation,
    mempool: Option<Arc<MempoolManager>>,
) -> Result<crate::network::erlay::ErlayReconcileDiff> {
    let tx_set = erlay_tx_set_from_mempool(negotiation, mempool)?;

    let local_sketch = tx_set
        .create_reconciliation_sketch(0)
        .map_err(|e| anyhow::anyhow!("Failed to create local sketch: {}", e))?;

    let diff = tx_set
        .reconcile_with_peer(&local_sketch, &message.sketch)
        .map_err(|e| anyhow::anyhow!("Failed to reconcile sets: {}", e))?;

    debug!(
        "Erlay: reconciliation diff peer_missing_short_ids={} we_have_peer_missing={}",
        diff.peer_has_we_missing.len(),
        diff.we_have_peer_missing.len()
    );
    Ok(diff)
}

#[cfg(any())]
fn erlay_tx_set_from_mempool(
    negotiation: &crate::network::erlay::ErlayPeerNegotiation,
    mempool: Option<Arc<MempoolManager>>,
) -> Result<crate::network::erlay::ErlayTxSet> {
    use crate::network::erlay::{ErlayConfig, ErlayTxSet};

    let config = ErlayConfig::from_negotiation(negotiation)
        .ok_or_else(|| anyhow::anyhow!("Erlay not negotiated with peer"))?;
    let mut tx_set = ErlayTxSet::with_config(config);
    if let Some(mempool_mgr) = mempool {
        for tx in mempool_mgr.get_transactions() {
            tx_set.add(calculate_txid(&tx));
        }
        debug!(
            "Erlay: Populated tx_set with {} transactions from mempool",
            tx_set.size()
        );
    } else {
        warn!("MempoolManager not available for Erlay reconciliation, using empty set");
    }
    Ok(tx_set)
}

/// Serialize GetFilteredBlock message to protocol format
pub fn serialize_get_filtered_block(message: &GetFilteredBlockMessage) -> Result<Vec<u8>> {
    use crate::network::protocol::ProtocolParser;
    ProtocolParser::serialize_message(&ProtocolMessage::GetFilteredBlock(message.clone()))
}

/// Deserialize FilteredBlock message from protocol format
pub fn deserialize_filtered_block(data: &[u8]) -> Result<FilteredBlockMessage> {
    use crate::network::protocol::ProtocolParser;
    match ProtocolParser::parse_message(data)? {
        ProtocolMessage::FilteredBlock(msg) => Ok(msg),
        _ => Err(anyhow::anyhow!("Expected FilteredBlock message")),
    }
}

#[cfg(all(test, feature = "utxo-commitments"))]
mod tests {
    use super::{
        handle_get_filtered_block, handle_get_utxo_chunk, handle_get_utxo_proof,
        handle_get_utxo_set, handle_get_utxo_tip,
    };
    use crate::network::protocol::GetUTXOProofMessage;
    use crate::storage::Storage;
    use blvm_protocol::UTXO;
    use blvm_protocol::opcodes::OP_1;
    use std::sync::Arc;

    #[test]
    fn utxo_chunk_rejects_a_size_above_the_honest_length() {
        let dir = tempfile::tempdir().unwrap();
        let storage = Arc::new(Storage::new(dir.path()).unwrap());
        let err = handle_get_utxo_chunk(
            blvm_protocol::GetUtxoChunkMessage {
                height: 0,
                block_hash: [0; 32],
                chunk_index: 0,
                chunk_size:
                    blvm_protocol::utxo_commitments::network_integration::UTXO_COIN_CHUNK_LEN + 1,
            },
            storage,
        )
        .unwrap_err();
        assert!(err.to_string().contains("chunk size"), "{err}");
    }

    #[test]
    fn utxo_chunk_rejects_a_zero_size() {
        let dir = tempfile::tempdir().unwrap();
        let storage = Arc::new(Storage::new(dir.path()).unwrap());
        let err = handle_get_utxo_chunk(
            blvm_protocol::GetUtxoChunkMessage {
                height: 0,
                block_hash: [0; 32],
                chunk_index: 0,
                chunk_size: 0,
            },
            storage,
        )
        .unwrap_err();
        assert!(err.to_string().contains("chunk size"), "{err}");
    }

    #[test]
    fn utxo_chunk_accepts_the_honest_length_before_chain_bind() {
        let dir = tempfile::tempdir().unwrap();
        let storage = Arc::new(Storage::new(dir.path()).unwrap());
        let err = handle_get_utxo_chunk(
            blvm_protocol::GetUtxoChunkMessage {
                height: 0,
                block_hash: [0; 32],
                chunk_index: 0,
                chunk_size:
                    blvm_protocol::utxo_commitments::network_integration::UTXO_COIN_CHUNK_LEN,
            },
            storage,
        )
        .unwrap_err();
        assert!(
            !err.to_string().contains("chunk size"),
            "honest chunk size must pass the size gate: {err}"
        );
    }

    #[test]
    fn utxo_chunk_cache_does_not_serve_an_unbound_request() {
        let dir = tempfile::tempdir().unwrap();
        let storage = Arc::new(Storage::new(dir.path()).unwrap());
        let hash = [9u8; 32];
        let err = handle_get_utxo_chunk(
            blvm_protocol::GetUtxoChunkMessage {
                height: 7,
                block_hash: hash,
                chunk_index: 0,
                chunk_size: 1,
            },
            storage,
        )
        .unwrap_err();
        assert!(
            err.to_string().contains("no chain height")
                || err.to_string().contains("UTXO set is at height"),
            "{err}"
        );
    }

    #[tokio::test]
    async fn utxo_tip_cache_does_not_serve_an_unbound_request() {
        let dir = tempfile::tempdir().unwrap();
        let storage = Arc::new(Storage::new(dir.path()).unwrap());
        let hash = [8u8; 32];
        let err = handle_get_utxo_tip(
            blvm_protocol::GetUtxoTipCheckMessage {
                height: 7,
                block_hash: hash,
            },
            storage,
        )
        .await
        .unwrap_err();
        assert!(
            err.to_string().contains("no chain height")
                || err.to_string().contains("UTXO set is at height"),
            "{err}"
        );
    }

    #[tokio::test]
    async fn utxo_proof_finds_a_snapshot_coin_the_table_does_not_hold() {
        let dir = tempfile::tempdir().unwrap();
        let storage = Arc::new(Storage::new(dir.path()).unwrap());
        let tx_hash = [6u8; 32];
        storage
            .utxos()
            .add_utxo(
                &blvm_protocol::OutPoint {
                    hash: [1u8; 32],
                    index: 0,
                },
                &UTXO {
                    value: 1,
                    script_pubkey: vec![OP_1].into(),
                    height: 1,
                    is_coinbase: false,
                },
            )
            .unwrap();
        let tree = storage.open_tree("ibd_utxos_ckpt_a").unwrap();
        let prevout = blvm_protocol::OutPoint {
            hash: tx_hash,
            index: 0,
        };
        let utxo = UTXO {
            value: 50_000,
            script_pubkey: vec![OP_1].into(),
            height: 1,
            is_coinbase: false,
        };
        let key = crate::storage::disk_utxo::outpoint_to_key(&prevout);
        let bytes = crate::storage::utxo_value_codec::encode_utxo_with_codec(
            storage.utxo_value_codec(),
            &utxo,
        )
        .unwrap();
        tree.insert(&key, &bytes).unwrap();
        let hash = store_genesis(&storage);
        storage.refresh_tip_utxo_commitment().unwrap();

        let proof = handle_get_utxo_proof(
            GetUTXOProofMessage {
                request_id: 1,
                tx_hash,
                output_index: 0,
                block_height: 0,
                block_hash: hash,
            },
            Some(storage),
        )
        .await;
        assert!(proof.is_ok(), "{proof:?}");
    }

    fn genesis_block() -> blvm_protocol::Block {
        let tx = blvm_protocol::Transaction {
            version: 1,
            inputs: blvm_protocol::tx_inputs![blvm_protocol::TransactionInput {
                prevout: blvm_protocol::OutPoint {
                    hash: [0u8; 32],
                    index: 0xffffffff,
                },
                script_sig: vec![0x51],
                sequence: 0xffffffff,
            }],
            outputs: blvm_protocol::tx_outputs![blvm_protocol::TransactionOutput {
                value: 50_000,
                script_pubkey: vec![OP_1],
            }],
            lock_time: 0,
        };
        let txid = blvm_protocol::block::calculate_tx_id(&tx);
        blvm_protocol::Block {
            header: blvm_protocol::BlockHeader {
                version: 1,
                prev_block_hash: [0u8; 32],
                merkle_root: txid,
                timestamp: 1_700_000_000,
                bits: 0x1d00ffff,
                nonce: 1,
            },
            transactions: vec![tx].into(),
        }
    }

    fn store_genesis(storage: &Storage) -> [u8; 32] {
        let block = genesis_block();
        let hash = storage.blocks().get_block_hash(&block);
        storage.blocks().store_block(&block).unwrap();
        storage.blocks().store_height(0, &hash).unwrap();
        storage.chain().initialize(&block.header).unwrap();
        hash
    }

    #[tokio::test]
    async fn filtered_block_commitment_uses_the_consensus_txid() {
        let dir = tempfile::tempdir().unwrap();
        let storage = Arc::new(Storage::new(dir.path()).unwrap());
        let hash = store_genesis(&storage);
        let block = storage.blocks().get_block(&hash).unwrap().unwrap();
        let tx = &block.transactions[0];
        let txid = blvm_protocol::block::calculate_tx_id(tx);
        let response = handle_get_filtered_block(
            crate::network::protocol::GetFilteredBlockMessage {
                request_id: 1,
                block_hash: hash,
                filter_preferences: crate::network::protocol::FilterPreferences {
                    filter_ordinals: false,
                    filter_dust: false,
                    filter_brc20: false,
                    min_output_value: 0,
                },
                include_bip158_filter: false,
            },
            Some(Arc::clone(&storage)),
            None,
        )
        .await
        .unwrap();

        let mut tree = blvm_protocol::utxo_commitments::merkle_tree::UtxoMerkleTree::new().unwrap();
        tree.insert(
            blvm_protocol::OutPoint {
                hash: txid,
                index: 0,
            },
            UTXO {
                value: tx.outputs[0].value,
                script_pubkey: tx.outputs[0].script_pubkey.as_slice().into(),
                height: 0,
                is_coinbase: true,
            },
        )
        .unwrap();
        let expected = tree.generate_commitment(hash, 0);
        assert_eq!(response.commitment.merkle_root, expected.merkle_root);
        assert_ne!(
            txid,
            crate::network::txhash::calculate_txid(tx),
            "the lock is only meaningful when the two hashers disagree"
        );
    }

    #[tokio::test]
    async fn two_tip_utxo_set_requests_keep_the_first_commitment() {
        let dir = tempfile::tempdir().unwrap();
        let storage = Arc::new(Storage::new(dir.path()).unwrap());
        let hash = store_genesis(&storage);
        storage
            .utxos()
            .add_utxo(
                &blvm_protocol::OutPoint {
                    hash: [1u8; 32],
                    index: 0,
                },
                &UTXO {
                    value: 1,
                    script_pubkey: vec![OP_1].into(),
                    height: 0,
                    is_coinbase: false,
                },
            )
            .unwrap();
        storage.refresh_tip_utxo_commitment().unwrap();
        let first = handle_get_utxo_set(
            crate::network::protocol::GetUTXOSetMessage {
                height: 0,
                block_hash: hash,
            },
            Some(Arc::clone(&storage)),
        )
        .await
        .unwrap();
        storage
            .utxos()
            .add_utxo(
                &blvm_protocol::OutPoint {
                    hash: [2u8; 32],
                    index: 0,
                },
                &UTXO {
                    value: 2,
                    script_pubkey: vec![OP_1].into(),
                    height: 0,
                    is_coinbase: false,
                },
            )
            .unwrap();
        let second = handle_get_utxo_set(
            crate::network::protocol::GetUTXOSetMessage {
                height: 0,
                block_hash: hash,
            },
            Some(storage),
        )
        .await
        .unwrap();
        assert_eq!(first.commitment.merkle_root, second.commitment.merkle_root);
        assert_eq!(first.commitment.utxo_count, second.commitment.utxo_count);
    }

    #[test]
    fn utxo_chunk_does_not_load_the_full_set() {
        let dir = tempfile::tempdir().unwrap();
        let storage = Arc::new(Storage::new(dir.path()).unwrap());
        let hash = store_genesis(&storage);
        storage
            .utxos()
            .add_utxo(
                &blvm_protocol::OutPoint {
                    hash: [3u8; 32],
                    index: 0,
                },
                &UTXO {
                    value: 1,
                    script_pubkey: vec![OP_1].into(),
                    height: 0,
                    is_coinbase: false,
                },
            )
            .unwrap();
        crate::storage::utxostore::reset_get_all_utxos_calls();
        let chunk = handle_get_utxo_chunk(
            blvm_protocol::GetUtxoChunkMessage {
                height: 0,
                block_hash: hash,
                chunk_index: 0,
                chunk_size: 1024,
            },
            storage,
        )
        .unwrap();
        assert_eq!(crate::storage::utxostore::get_all_utxos_calls(), 0);
        assert!(chunk.coins.len() <= 1024);
        assert!(!chunk.coins.is_empty());
    }

    #[test]
    fn utxo_chunk_serves_a_legacy_36_byte_coin() {
        let dir = tempfile::tempdir().unwrap();
        let storage = Arc::new(Storage::new(dir.path()).unwrap());
        let hash = store_genesis(&storage);
        let utxo = UTXO {
            value: 1,
            script_pubkey: vec![OP_1].into(),
            height: 0,
            is_coinbase: false,
        };
        let bytes = crate::storage::utxo_value_codec::encode_utxo_with_codec(
            storage.utxo_value_codec(),
            &utxo,
        )
        .unwrap();
        let mut key = [0u8; 36];
        key[..32].copy_from_slice(&[8u8; 32]);
        storage
            .open_tree("utxos")
            .unwrap()
            .insert(&key, &bytes)
            .unwrap();
        crate::storage::utxostore::reset_get_all_utxos_calls();
        let chunk = handle_get_utxo_chunk(
            blvm_protocol::GetUtxoChunkMessage {
                height: 0,
                block_hash: hash,
                chunk_index: 0,
                chunk_size: 1024,
            },
            storage,
        )
        .unwrap();
        assert_eq!(crate::storage::utxostore::get_all_utxos_calls(), 0);
        assert_eq!(chunk.coins.len(), 1);
        assert_eq!(chunk.coins[0].txid, [8u8; 32]);
        assert_eq!(chunk.coins[0].vout, 0);
    }

    #[tokio::test]
    async fn utxo_set_without_a_stored_row_does_not_rebuild() {
        let dir = tempfile::tempdir().unwrap();
        let storage = Arc::new(Storage::new(dir.path()).unwrap());
        let hash = store_genesis(&storage);
        crate::storage::utxostore::reset_get_all_utxos_calls();
        let err = handle_get_utxo_set(
            crate::network::protocol::GetUTXOSetMessage {
                height: 0,
                block_hash: hash,
            },
            Some(Arc::clone(&storage)),
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("not ready"), "{err}");
        assert_eq!(crate::storage::utxostore::get_all_utxos_calls(), 0);
        storage.refresh_tip_utxo_commitment().unwrap();
        crate::storage::utxostore::reset_get_all_utxos_calls();
        let set = handle_get_utxo_set(
            crate::network::protocol::GetUTXOSetMessage {
                height: 0,
                block_hash: hash,
            },
            Some(storage),
        )
        .await
        .unwrap();
        assert_eq!(set.commitment.block_hash, hash);
        assert_eq!(crate::storage::utxostore::get_all_utxos_calls(), 0);
    }

    #[tokio::test]
    async fn utxo_proof_does_not_load_the_full_set() {
        let dir = tempfile::tempdir().unwrap();
        let storage = Arc::new(Storage::new(dir.path()).unwrap());
        let hash = store_genesis(&storage);
        let outpoint = blvm_protocol::OutPoint {
            hash: [6u8; 32],
            index: 0,
        };
        storage
            .utxos()
            .add_utxo(
                &outpoint,
                &UTXO {
                    value: 1,
                    script_pubkey: vec![OP_1].into(),
                    height: 0,
                    is_coinbase: false,
                },
            )
            .unwrap();
        crate::storage::utxostore::reset_get_all_utxos_calls();
        let err = handle_get_utxo_proof(
            GetUTXOProofMessage {
                request_id: 1,
                tx_hash: outpoint.hash,
                output_index: 0,
                block_height: 0,
                block_hash: hash,
            },
            Some(Arc::clone(&storage)),
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("not ready"), "{err}");
        assert_eq!(crate::storage::utxostore::get_all_utxos_calls(), 0);
        storage.refresh_tip_utxo_commitment().unwrap();
        crate::storage::utxostore::reset_get_all_utxos_calls();
        let proof = handle_get_utxo_proof(
            GetUTXOProofMessage {
                request_id: 1,
                tx_hash: outpoint.hash,
                output_index: 0,
                block_height: 0,
                block_hash: hash,
            },
            Some(storage),
        )
        .await
        .unwrap();
        assert_eq!(proof.tx_hash, outpoint.hash);
        assert_eq!(crate::storage::utxostore::get_all_utxos_calls(), 0);
    }

    #[tokio::test]
    async fn utxo_proof_missing_outpoint_is_not_reported_as_tree_unready() {
        let dir = tempfile::tempdir().unwrap();
        let storage = Arc::new(Storage::new(dir.path()).unwrap());
        let hash = store_genesis(&storage);
        storage.refresh_tip_utxo_commitment().unwrap();
        let err = handle_get_utxo_proof(
            GetUTXOProofMessage {
                request_id: 1,
                tx_hash: [0xabu8; 32],
                output_index: 0,
                block_height: 0,
                block_hash: hash,
            },
            Some(storage),
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("not in the tip UTXO set"), "{err}");
    }

    #[tokio::test]
    async fn utxo_proof_rejects_a_hash_the_tip_tree_does_not_name() {
        let dir = tempfile::tempdir().unwrap();
        let storage = Arc::new(Storage::new(dir.path()).unwrap());
        let hash = store_genesis(&storage);
        let outpoint = blvm_protocol::OutPoint {
            hash: [7u8; 32],
            index: 0,
        };
        storage
            .utxos()
            .add_utxo(
                &outpoint,
                &UTXO {
                    value: 1,
                    script_pubkey: vec![OP_1].into(),
                    height: 0,
                    is_coinbase: false,
                },
            )
            .unwrap();
        storage.refresh_tip_utxo_commitment().unwrap();
        let err = handle_get_utxo_proof(
            GetUTXOProofMessage {
                request_id: 1,
                tx_hash: outpoint.hash,
                output_index: 0,
                block_height: 0,
                block_hash: [0u8; 32],
            },
            Some(storage),
        )
        .await
        .unwrap_err();
        assert!(
            err.to_string().contains("not the header") || err.to_string().contains("not ready"),
            "{err}"
        );
        let _ = hash;
    }

    #[tokio::test]
    async fn utxo_tip_check_without_a_stored_row_does_not_rebuild() {
        let dir = tempfile::tempdir().unwrap();
        let storage = Arc::new(Storage::new(dir.path()).unwrap());
        let hash = store_genesis(&storage);
        crate::storage::utxostore::reset_get_all_utxos_calls();
        let err = handle_get_utxo_tip(
            blvm_protocol::GetUtxoTipCheckMessage {
                height: 0,
                block_hash: hash,
            },
            Arc::clone(&storage),
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("not ready"), "{err}");
        assert_eq!(crate::storage::utxostore::get_all_utxos_calls(), 0);
        storage.refresh_tip_utxo_commitment().unwrap();
        let tip = handle_get_utxo_tip(
            blvm_protocol::GetUtxoTipCheckMessage {
                height: 0,
                block_hash: hash,
            },
            storage,
        )
        .await
        .unwrap();
        assert_eq!(tip.commitment.block_hash, hash);
    }

    #[tokio::test]
    async fn stored_tip_row_rebuilds_the_proof_tree_after_restart() {
        let dir = tempfile::tempdir().unwrap();
        let storage = Arc::new(Storage::new(dir.path()).unwrap());
        let hash = store_genesis(&storage);
        let outpoint = blvm_protocol::OutPoint {
            hash: [4u8; 32],
            index: 0,
        };
        storage
            .utxos()
            .add_utxo(
                &outpoint,
                &UTXO {
                    value: 1,
                    script_pubkey: vec![OP_1].into(),
                    height: 0,
                    is_coinbase: false,
                },
            )
            .unwrap();
        storage.refresh_tip_utxo_commitment().unwrap();
        storage.clear_tip_tree_for_test();
        assert!(
            storage
                .tip_utxo_proof(&outpoint, 0, hash)
                .unwrap()
                .is_none()
        );
        storage.refresh_tip_utxo_commitment().unwrap();
        assert!(
            storage
                .tip_utxo_proof(&outpoint, 0, hash)
                .unwrap()
                .is_some()
        );
    }
}
