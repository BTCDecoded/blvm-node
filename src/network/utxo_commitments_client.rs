//! UTXO Commitments Network Client Implementation
//!
//! Implements UtxoCommitmentsNetworkClient trait for blvm-node's NetworkManager.
//! Works with both TCP and Iroh transports via the transport abstraction layer.
//!
//! This enables UTXO commitments to work seamlessly with:
//! - Traditional TCP Bitcoin P2P (backward compatible)
//! - Modern Iroh QUIC transport (encrypted, NAT-traversing)

#[cfg(feature = "utxo-commitments")]
use crate::network::{
    NetworkManager,
    protocol::{GetFilteredBlockMessage, GetUTXOProofMessage, GetUTXOSetMessage},
    protocol_extensions::{
        deserialize_utxo_proof, serialize_get_filtered_block, serialize_get_utxo_proof,
        serialize_get_utxo_set,
    },
    transport::TransportType,
};
#[cfg(feature = "utxo-commitments")]
use blvm_protocol::types::{BlockHeader, Hash, Natural};
#[cfg(feature = "utxo-commitments")]
use blvm_protocol::utxo_commitments::data_structures::UtxoCommitment;
#[cfg(feature = "utxo-commitments")]
use blvm_protocol::utxo_commitments::data_structures::{UtxoCommitmentError, UtxoCommitmentResult};
#[cfg(feature = "utxo-commitments")]
use blvm_protocol::utxo_commitments::network_integration::{
    FilteredBlock, UtxoCommitmentsNetworkClient,
};
#[cfg(feature = "utxo-commitments")]
use std::sync::Arc;

/// Network client implementation for UTXO commitments
///
/// Works with both TCP and Iroh transports through the transport abstraction layer.
/// Automatically uses the appropriate transport based on peer connection type.
#[cfg(feature = "utxo-commitments")]
pub struct UtxoCommitmentsClient {
    network_manager: Arc<NetworkManager>,
}

/// Async body for [`UtxoCommitmentsClient::get_peer_ids`] (sync trait method).
#[cfg(feature = "utxo-commitments")]
async fn collect_utxo_peer_tcp_ids(nm: Arc<NetworkManager>) -> Vec<String> {
    let network = nm;
    let mut peer_addrs: Vec<String> = network
        .peer_states()
        .read()
        .await
        .keys()
        .map(|addr| format!("tcp:{addr}"))
        .collect();
    use rand::seq::SliceRandom;
    peer_addrs.shuffle(&mut rand::thread_rng());
    peer_addrs
}

/// Parse `tcp:…` / `iroh:…` / bare `SocketAddr` peer IDs for UTXO commitment requests.
#[cfg(feature = "utxo-commitments")]
pub(crate) fn parse_utxo_commitment_peer_id(
    peer_id: &str,
) -> UtxoCommitmentResult<(
    std::net::SocketAddr,
    Option<crate::network::transport::TransportAddr>,
)> {
    use crate::network::transport::TransportAddr;

    if peer_id.starts_with("tcp:") {
        return peer_id
            .strip_prefix("tcp:")
            .and_then(|s| s.parse::<std::net::SocketAddr>().ok())
            .map(|addr| (addr, None))
            .ok_or_else(|| {
                blvm_protocol::utxo_commitments::data_structures::UtxoCommitmentError::SerializationError(
                    format!("Invalid TCP peer address: {peer_id}"),
                )
            });
    }

    if peer_id.starts_with("iroh:") {
        #[cfg(feature = "iroh")]
        {
            let node_id_hex = peer_id.strip_prefix("iroh:").ok_or_else(|| {
                blvm_protocol::utxo_commitments::data_structures::UtxoCommitmentError::SerializationError(
                    format!("Invalid Iroh peer_id format: {peer_id}"),
                )
            })?;
            let node_id_bytes = hex::decode(node_id_hex).map_err(|e| {
                blvm_protocol::utxo_commitments::data_structures::UtxoCommitmentError::SerializationError(
                    format!("Invalid Iroh node ID hex: {e}"),
                )
            })?;
            if node_id_bytes.len() != 32 {
                return Err(blvm_protocol::utxo_commitments::data_structures::UtxoCommitmentError::SerializationError(
                    format!(
                        "Invalid Iroh node ID length: expected 32 bytes, got {}",
                        node_id_bytes.len()
                    ),
                ));
            }
            let ip_bytes = [
                node_id_bytes[0],
                node_id_bytes[1],
                node_id_bytes[2],
                node_id_bytes[3],
            ];
            let port = u16::from_be_bytes([node_id_bytes[30], node_id_bytes[31]]);
            let placeholder_addr = std::net::SocketAddr::from((ip_bytes, port));
            return Ok((placeholder_addr, Some(TransportAddr::Iroh(node_id_bytes))));
        }
        #[cfg(not(feature = "iroh"))]
        {
            return Err(blvm_protocol::utxo_commitments::data_structures::UtxoCommitmentError::SerializationError(
                "Iroh feature not enabled".to_string(),
            ));
        }
    }

    peer_id
        .parse::<std::net::SocketAddr>()
        .map(|addr| (addr, None))
        .map_err(|_| {
            blvm_protocol::utxo_commitments::data_structures::UtxoCommitmentError::SerializationError(
                format!("Invalid peer address format: {peer_id}"),
            )
        })
}

#[cfg(feature = "utxo-commitments")]
struct SnapshotSink {
    storage: std::sync::Arc<crate::storage::Storage>,
    muhash: std::sync::Mutex<blvm_muhash::MuHash3072>,
}

#[cfg(feature = "utxo-commitments")]
static SNAPSHOT_SINK: std::sync::Mutex<Option<SnapshotSink>> = std::sync::Mutex::new(None);

#[cfg(feature = "utxo-commitments")]
pub fn begin_snapshot_capture(
    storage: std::sync::Arc<crate::storage::Storage>,
) -> UtxoCommitmentResult<()> {
    let tree = storage
        .open_tree(crate::node::sync::COMMITMENT_SNAPSHOT_TREE)
        .map_err(|e| {
            UtxoCommitmentError::VerificationFailed(format!(
                "UTXO snapshot tree is not writable: {e}"
            ))
        })?;
    tree.clear().map_err(|e| {
        UtxoCommitmentError::VerificationFailed(format!("UTXO snapshot tree did not clear: {e}"))
    })?;
    *SNAPSHOT_SINK.lock().expect("snapshot sink") = Some(SnapshotSink {
        storage,
        muhash: std::sync::Mutex::new(blvm_muhash::MuHash3072::new()),
    });
    Ok(())
}

#[cfg(feature = "utxo-commitments")]
pub fn finish_snapshot_capture() -> Option<[u8; 32]> {
    let sink = SNAPSHOT_SINK.lock().expect("snapshot sink").take()?;
    Some(
        sink.muhash
            .lock()
            .expect("snapshot muhash")
            .clone()
            .finalize(),
    )
}

#[cfg(feature = "utxo-commitments")]
pub fn cancel_snapshot_capture() -> UtxoCommitmentResult<()> {
    let Some(sink) = SNAPSHOT_SINK.lock().expect("snapshot sink").take() else {
        return Ok(());
    };
    let tree = sink
        .storage
        .open_tree(crate::node::sync::COMMITMENT_SNAPSHOT_TREE)
        .map_err(|e| {
            UtxoCommitmentError::VerificationFailed(format!(
                "UTXO snapshot tree is not writable: {e}"
            ))
        })?;
    tree.clear().map_err(|e| {
        UtxoCommitmentError::VerificationFailed(format!("UTXO snapshot tree did not clear: {e}"))
    })?;
    Ok(())
}

#[cfg(feature = "utxo-commitments")]
fn reset_snapshot_attempt() -> UtxoCommitmentResult<()> {
    let guard = SNAPSHOT_SINK.lock().expect("snapshot sink");
    let Some(sink) = guard.as_ref() else {
        return Ok(());
    };
    let tree = sink
        .storage
        .open_tree(crate::node::sync::COMMITMENT_SNAPSHOT_TREE)
        .map_err(|e| {
            UtxoCommitmentError::VerificationFailed(format!(
                "UTXO snapshot tree is not writable: {e}"
            ))
        })?;
    tree.clear().map_err(|e| {
        UtxoCommitmentError::VerificationFailed(format!("UTXO snapshot tree did not clear: {e}"))
    })?;
    *sink.muhash.lock().expect("snapshot muhash") = blvm_muhash::MuHash3072::new();
    Ok(())
}

#[cfg(feature = "utxo-commitments")]
fn remember_snapshot_coins(
    coins: &[blvm_protocol::utxo_commitments::network_integration::UtxoCoinRecord],
) -> UtxoCommitmentResult<()> {
    let guard = SNAPSHOT_SINK.lock().expect("snapshot sink");
    let Some(sink) = guard.as_ref() else {
        return Ok(());
    };
    let tree = sink
        .storage
        .open_tree(crate::node::sync::COMMITMENT_SNAPSHOT_TREE)
        .map_err(|err| {
            blvm_protocol::utxo_commitments::data_structures::UtxoCommitmentError::VerificationFailed(
                format!("UTXO snapshot tree is not writable: {err}"),
            )
        })?;
    let codec = sink.storage.utxo_value_codec();
    let mut muhash = sink.muhash.lock().expect("snapshot muhash");
    for coin in coins {
        let utxo = blvm_protocol::UTXO {
            value: coin.amount,
            script_pubkey: coin.script.clone().into(),
            height: u64::from(coin.height),
            is_coinbase: coin.coinbase,
        };
        let key = crate::storage::disk_utxo::outpoint_to_key(&blvm_protocol::OutPoint {
            hash: coin.txid,
            index: coin.vout,
        });
        let bytes = crate::storage::utxo_value_codec::encode_utxo_with_codec(codec, &utxo).map_err(
            |err| {
                blvm_protocol::utxo_commitments::data_structures::UtxoCommitmentError::VerificationFailed(
                    format!("UTXO snapshot coin could not be encoded: {err}"),
                )
            },
        )?;
        tree.insert(&key, &bytes).map_err(|err| {
            blvm_protocol::utxo_commitments::data_structures::UtxoCommitmentError::VerificationFailed(
                format!("UTXO snapshot coin could not be stored: {err}"),
            )
        })?;
        let preimage = blvm_muhash::serialize_coin_for_muhash(
            &coin.txid,
            coin.vout,
            coin.height,
            coin.coinbase,
            coin.amount,
            &coin.script,
        );
        muhash.insert_mut(&preimage);
    }
    Ok(())
}

#[cfg(feature = "utxo-commitments")]
async fn exchange(
    network: std::sync::Arc<crate::network::NetworkManager>,
    peer_id: &str,
    message: crate::network::protocol::ProtocolMessage,
) -> UtxoCommitmentResult<Vec<u8>> {
    use crate::network::protocol::ProtocolParser;
    let addr: std::net::SocketAddr = peer_id
        .strip_prefix("tcp:")
        .and_then(|text| text.parse().ok())
        .ok_or_else(|| {
            blvm_protocol::utxo_commitments::data_structures::UtxoCommitmentError::SerializationError(
                format!("UTXO set download uses a tcp peer id, got {peer_id}"),
            )
        })?;
    let (_id, rx) = network.register_request(addr);
    let bytes = ProtocolParser::serialize_message(&message).map_err(|e| {
        blvm_protocol::utxo_commitments::data_structures::UtxoCommitmentError::SerializationError(
            format!("Failed to serialize UTXO request: {e}"),
        )
    })?;
    network.send_to_peer(addr, bytes).await.map_err(|e| {
        blvm_protocol::utxo_commitments::data_structures::UtxoCommitmentError::SerializationError(
            format!("Failed to send UTXO request to {addr}: {e}"),
        )
    })?;
    let timeout_seconds = network
        .request_timeout_config()
        .utxo_commitment_request_timeout_seconds;
    tokio::select! {
        result = rx => result.map_err(|_| {
            blvm_protocol::utxo_commitments::data_structures::UtxoCommitmentError::SerializationError(
                "Response channel closed".to_string(),
            )
        }),
        _ = tokio::time::sleep(std::time::Duration::from_secs(timeout_seconds)) => {
            Err(blvm_protocol::utxo_commitments::data_structures::UtxoCommitmentError::SerializationError(
                format!("Request timeout: no response received within {timeout_seconds} seconds"),
            ))
        }
    }
}

#[cfg(feature = "utxo-commitments")]
impl UtxoCommitmentsClient {
    /// Create a new UTXO commitments client
    pub fn new(network_manager: Arc<NetworkManager>) -> Self {
        Self { network_manager }
    }

    /// Determine transport type for a peer
    ///
    /// Checks if peer is connected via TCP or Iroh transport.
    /// In hybrid mode, prefers Iroh if available.
    fn get_peer_transport_type(&self, peer_id: &str) -> TransportType {
        // Parse peer_id to determine transport type
        // TCP peers: "tcp:127.0.0.1:8333"
        // Iroh peers: "iroh:<pubkey_hex>"
        if peer_id.starts_with("iroh:") {
            #[cfg(feature = "iroh")]
            {
                return TransportType::Iroh;
            }
        }

        // Default to TCP (works for TCP addresses and fallback)
        TransportType::Tcp
    }
}

#[cfg(feature = "utxo-commitments")]
impl UtxoCommitmentsNetworkClient for UtxoCommitmentsClient {
    /// Request UTXO set from a peer at specific height
    ///
    /// Sends GetUTXOSet message and awaits UTXOSet response.
    /// Works with both TCP and Iroh transports automatically.
    fn request_utxo_set(
        &self,
        peer_id: &str,
        height: Natural,
        block_hash: Hash,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = UtxoCommitmentResult<UtxoCommitment>> + Send + '_>,
    > {
        // Clone Arc before async move to avoid lifetime issues
        let network_manager = self.network_manager.clone();
        let peer_id = peer_id.to_string(); // Clone string for move

        Box::pin(async move {
            // Parse peer_id to get SocketAddr or TransportAddr
            // Format: "tcp:127.0.0.1:8333" or "iroh:<pubkey_hex>"
            let peer_addr_opt: Option<(
                std::net::SocketAddr,
                Option<crate::network::transport::TransportAddr>,
            )> = if peer_id.starts_with("tcp:") {
                peer_id
                    .strip_prefix("tcp:")
                    .and_then(|s| s.parse::<std::net::SocketAddr>().ok())
                    .map(|addr| (addr, None))
            } else if peer_id.starts_with("iroh:") {
                // Parse Iroh node ID from hex
                #[cfg(feature = "iroh")]
                {
                    use crate::network::transport::TransportAddr;
                    use hex;

                    let node_id_hex = peer_id.strip_prefix("iroh:").ok_or_else(|| {
                        blvm_protocol::utxo_commitments::data_structures::UtxoCommitmentError::SerializationError(
                            format!("Invalid Iroh peer_id format: {peer_id}")
                        )
                    })?;

                    let node_id_bytes = hex::decode(node_id_hex).map_err(|e| {
                        blvm_protocol::utxo_commitments::data_structures::UtxoCommitmentError::SerializationError(
                            format!("Invalid Iroh node ID hex: {e}")
                        )
                    })?;

                    // Validate node ID length (Iroh uses 32-byte public keys)
                    if node_id_bytes.len() != 32 {
                        return Err(blvm_protocol::utxo_commitments::data_structures::UtxoCommitmentError::SerializationError(
                            format!("Invalid Iroh node ID length: expected 32 bytes, got {}", node_id_bytes.len())
                        ));
                    }

                    // Create placeholder SocketAddr for Iroh (same approach as mod.rs)
                    // Use first 4 bytes of key for IP, last 2 bytes for port
                    let ip_bytes = [
                        node_id_bytes[0],
                        node_id_bytes[1],
                        node_id_bytes[2],
                        node_id_bytes[3],
                    ];
                    let port = u16::from_be_bytes([node_id_bytes[30], node_id_bytes[31]]);
                    let placeholder_addr = std::net::SocketAddr::from((ip_bytes, port));

                    let transport_addr = TransportAddr::Iroh(node_id_bytes);
                    Some((placeholder_addr, Some(transport_addr)))
                }
                #[cfg(not(feature = "iroh"))]
                {
                    return Err(blvm_protocol::utxo_commitments::data_structures::UtxoCommitmentError::SerializationError(
                        "Iroh feature not enabled".to_string()
                    ));
                }
            } else {
                None
            };

            let (peer_addr, transport_addr_opt) = match peer_addr_opt {
                Some((addr, transport)) => (addr, transport),
                None => {
                    return Err(blvm_protocol::utxo_commitments::data_structures::UtxoCommitmentError::SerializationError(
                        format!("Invalid peer_id format: {peer_id}")
                    ));
                }
            };

            // Store TransportAddr mapping if Iroh - drop RwLock before Mutex lock
            if let Some(transport_addr) = transport_addr_opt {
                let socket_to_transport = {
                    let network = network_manager.clone();
                    // Clone the Arc to avoid holding RwLock while locking Mutex
                    Arc::clone(network.socket_to_transport())
                };
                // Now lock the Mutex without holding the RwLock
                socket_to_transport
                    .lock()
                    .await
                    .insert(peer_addr, transport_addr);
            }

            // Check if peer supports UTXO commitments before sending request
            // Get peer_states Arc first, then drop RwLock before Mutex lock
            let peer_states_arc = {
                let network = network_manager.clone();
                Arc::clone(network.peer_states())
            };

            // Get peer version to check capabilities - now safe to lock RwLock
            let peer_supports_utxo_commitments = {
                let peer_states = peer_states_arc.read().await;
                if let Some(peer_state) = peer_states.get(&peer_addr) {
                    #[cfg(feature = "utxo-commitments")]
                    {
                        use crate::network::protocol::NODE_UTXO_COMMITMENTS;
                        (peer_state.services & NODE_UTXO_COMMITMENTS) != 0
                    }
                    #[cfg(not(feature = "utxo-commitments"))]
                    {
                        false
                    }
                } else {
                    // No peer state yet, assume it doesn't support (will try anyway for backward compatibility)
                    false
                }
            };

            // If we know the peer doesn't support UTXO commitments, return error early
            if !peer_supports_utxo_commitments {
                return Err(blvm_protocol::utxo_commitments::data_structures::UtxoCommitmentError::VerificationFailed(
                    format!("Peer {peer_id} does not support UTXO commitments (missing NODE_UTXO_COMMITMENTS service flag)")
                ));
            }

            // Register pending request before sending - need to get network manager again
            let (request_id, response_rx) = {
                let network = network_manager.clone();
                network.register_request(peer_addr)
            }; // RwLock guard dropped here before async wait

            // Create GetUTXOSet message (request_id is generated by the handler, not stored in the message)
            let get_utxo_set_msg = GetUTXOSetMessage { height, block_hash };

            // Serialize message using protocol adapter (handles TCP vs Iroh format)
            let wire_format = serialize_get_utxo_set(&get_utxo_set_msg)
                .map_err(|e| blvm_protocol::utxo_commitments::data_structures::UtxoCommitmentError::SerializationError(
                    format!("Failed to serialize GetUTXOSet: {e}")
                ))?;

            // Send message to peer via NetworkManager
            {
                let network = network_manager.clone();
                network.send_to_peer(peer_addr, wire_format).await
                    .map_err(|e| blvm_protocol::utxo_commitments::data_structures::UtxoCommitmentError::SerializationError(
                        format!("Failed to send GetUTXOSet to peer {peer_addr}: {e}")
                    ))?;
            }

            // Await response with timeout (from config)
            let timeout_seconds = {
                let network = network_manager.clone();
                network
                    .request_timeout_config()
                    .utxo_commitment_request_timeout_seconds
            };
            tokio::select! {
                result = response_rx => {
                    match result {
                        Ok(response_data) => {
                            // Deserialize UTXOSet response
                            use crate::network::protocol::{ProtocolMessage, ProtocolParser};
                            let parsed = ProtocolParser::parse_message(&response_data)
                                .map_err(|e| blvm_protocol::utxo_commitments::data_structures::UtxoCommitmentError::SerializationError(
                                    format!("Failed to parse UTXOSet response: {e}")
                                ))?;

                            match parsed {
                                ProtocolMessage::UTXOSet(utxo_set_msg) => {
                                    // Convert to UtxoCommitment
                                    let commitment = blvm_protocol::utxo_commitments::data_structures::UtxoCommitment {
                                        merkle_root: utxo_set_msg.commitment.merkle_root,
                                        total_supply: utxo_set_msg.commitment.total_supply,
                                        utxo_count: utxo_set_msg.commitment.utxo_count,
                                        block_height: utxo_set_msg.commitment.block_height,
                                        block_hash: utxo_set_msg.commitment.block_hash,
                                    };
                                    Ok(commitment)
                                }
                                _ => Err(blvm_protocol::utxo_commitments::data_structures::UtxoCommitmentError::SerializationError(
                                    "Unexpected response type: expected UTXOSet".to_string()
                                ))
                            }
                        }
                        Err(_) => Err(blvm_protocol::utxo_commitments::data_structures::UtxoCommitmentError::SerializationError(
                            "Response channel closed".to_string()
                        ))
                    }
                }
                _ = tokio::time::sleep(tokio::time::Duration::from_secs(timeout_seconds)) => {
                    // Timeout - cleanup request - drop RwLock before Mutex lock
                    {
                        let pending_requests_arc = {
                            let network = network_manager.clone();
                            Arc::clone(network.pending_requests())
                        };
                        let mut pending = pending_requests_arc.lock().await;
                        pending.remove(&request_id);
                    }
                    Err(blvm_protocol::utxo_commitments::data_structures::UtxoCommitmentError::SerializationError(
                        format!("Request timeout: no response received within {timeout_seconds} seconds")
                    ))
                }
            }
        })
    }

    fn request_utxo_chunk(
        &self,
        peer_id: &str,
        height: Natural,
        block_hash: Hash,
        chunk_index: u32,
        chunk_size: u32,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<
                    Output = UtxoCommitmentResult<
                        blvm_protocol::utxo_commitments::network_integration::UtxoCoinChunk,
                    >,
                > + Send
                + '_,
        >,
    > {
        let network_manager = self.network_manager.clone();
        let peer_id = peer_id.to_string();
        Box::pin(async move {
            if chunk_index == 0 {
                reset_snapshot_attempt()?;
            }
            let bytes = exchange(
                network_manager,
                &peer_id,
                crate::network::protocol::ProtocolMessage::GetUtxoChunk(
                    blvm_protocol::GetUtxoChunkMessage {
                        height,
                        block_hash,
                        chunk_index,
                        chunk_size,
                    },
                ),
            )
            .await?;
            use crate::network::protocol::{ProtocolMessage, ProtocolParser};
            match ProtocolParser::parse_message(&bytes).map_err(|e| {
                blvm_protocol::utxo_commitments::data_structures::UtxoCommitmentError::SerializationError(
                    format!("Failed to parse UTXO chunk: {e}"),
                )
            })? {
                ProtocolMessage::UtxoChunk(msg) => {
                    let coins = msg
                        .coins
                        .into_iter()
                        .map(|coin| {
                            blvm_protocol::utxo_commitments::network_integration::UtxoCoinRecord {
                                txid: coin.txid,
                                vout: coin.vout,
                                height: coin.height,
                                coinbase: coin.coinbase,
                                amount: coin.amount,
                                script: coin.script,
                            }
                        })
                        .collect::<Vec<_>>();
                    remember_snapshot_coins(&coins)?;
                    Ok(
                        blvm_protocol::utxo_commitments::network_integration::UtxoCoinChunk {
                            chunk_index: msg.chunk_index,
                            chunk_count: msg.chunk_count,
                            coins,
                        },
                    )
                }
                _ => Err(
                    blvm_protocol::utxo_commitments::data_structures::UtxoCommitmentError::SerializationError(
                        "Unexpected response type: expected UtxoChunk".to_string(),
                    ),
                ),
            }
        })
    }

    /// Request filtered block from a peer
    ///
    /// Sends GetFilteredBlock message and awaits FilteredBlock response.
    /// Works with both TCP and Iroh transports automatically.
    fn request_filtered_block(
        &self,
        peer_id: &str,
        block_hash: Hash,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = UtxoCommitmentResult<FilteredBlock>> + Send + '_>,
    > {
        // Clone Arc before async move to avoid lifetime issues
        let network_manager = self.network_manager.clone();
        let peer_id = peer_id.to_string(); // Clone string for move

        Box::pin(async move {
            // Parse peer_id to get SocketAddr or TransportAddr
            // Format: "tcp:127.0.0.1:8333" or "iroh:<pubkey_hex>"
            let peer_addr_opt: Option<(
                std::net::SocketAddr,
                Option<crate::network::transport::TransportAddr>,
            )> = if peer_id.starts_with("tcp:") {
                peer_id
                    .strip_prefix("tcp:")
                    .and_then(|s| s.parse::<std::net::SocketAddr>().ok())
                    .map(|addr| (addr, None))
            } else if peer_id.starts_with("iroh:") {
                // Parse Iroh node ID from hex
                #[cfg(feature = "iroh")]
                {
                    use crate::network::transport::TransportAddr;
                    use hex;

                    let node_id_hex = peer_id.strip_prefix("iroh:").ok_or_else(|| {
                        blvm_protocol::utxo_commitments::data_structures::UtxoCommitmentError::SerializationError(
                            format!("Invalid Iroh peer_id format: {peer_id}")
                        )
                    })?;

                    let node_id_bytes = hex::decode(node_id_hex).map_err(|e| {
                        blvm_protocol::utxo_commitments::data_structures::UtxoCommitmentError::SerializationError(
                            format!("Invalid Iroh node ID hex: {e}")
                        )
                    })?;

                    // Validate node ID length (Iroh uses 32-byte public keys)
                    if node_id_bytes.len() != 32 {
                        return Err(blvm_protocol::utxo_commitments::data_structures::UtxoCommitmentError::SerializationError(
                            format!("Invalid Iroh node ID length: expected 32 bytes, got {}", node_id_bytes.len())
                        ));
                    }

                    // Create placeholder SocketAddr for Iroh (same approach as mod.rs)
                    // Use first 4 bytes of key for IP, last 2 bytes for port
                    let ip_bytes = [
                        node_id_bytes[0],
                        node_id_bytes[1],
                        node_id_bytes[2],
                        node_id_bytes[3],
                    ];
                    let port = u16::from_be_bytes([node_id_bytes[30], node_id_bytes[31]]);
                    let placeholder_addr = std::net::SocketAddr::from((ip_bytes, port));

                    let transport_addr = TransportAddr::Iroh(node_id_bytes);
                    Some((placeholder_addr, Some(transport_addr)))
                }
                #[cfg(not(feature = "iroh"))]
                {
                    return Err(blvm_protocol::utxo_commitments::data_structures::UtxoCommitmentError::SerializationError(
                        "Iroh feature not enabled".to_string()
                    ));
                }
            } else {
                None
            };

            let (peer_addr, transport_addr_opt) = match peer_addr_opt {
                Some((addr, transport)) => (addr, transport),
                None => {
                    return Err(blvm_protocol::utxo_commitments::data_structures::UtxoCommitmentError::SerializationError(
                        format!("Invalid peer_id format: {peer_id}")
                    ));
                }
            };

            // Store TransportAddr mapping if Iroh - drop RwLock before Mutex lock
            if let Some(transport_addr) = transport_addr_opt {
                let socket_to_transport = {
                    let network = network_manager.clone();
                    Arc::clone(network.socket_to_transport())
                };
                socket_to_transport
                    .lock()
                    .await
                    .insert(peer_addr, transport_addr);
            }

            // Register pending request before sending
            let network = network_manager.clone();
            let (request_id, response_rx) = network.register_request(peer_addr);
            drop(network); // Release read lock before async wait

            // Create GetFilteredBlock message with request_id
            use crate::network::protocol::FilterPreferences;
            let get_filtered_block_msg = GetFilteredBlockMessage {
                request_id,
                block_hash,
                filter_preferences: FilterPreferences {
                    filter_ordinals: true,
                    filter_dust: true,
                    filter_brc20: true,
                    min_output_value: 546, // Default dust threshold
                },
                include_bip158_filter: true,
            };

            // Serialize message using protocol adapter (handles TCP vs Iroh format)
            let wire_format = serialize_get_filtered_block(&get_filtered_block_msg)
                .map_err(|e| blvm_protocol::utxo_commitments::data_structures::UtxoCommitmentError::SerializationError(
                    format!("Failed to serialize GetFilteredBlock: {e}")
                ))?;

            // Send message to peer via NetworkManager
            {
                let network = network_manager.clone();
                network.send_to_peer(peer_addr, wire_format).await
                    .map_err(|e| blvm_protocol::utxo_commitments::data_structures::UtxoCommitmentError::SerializationError(
                        format!("Failed to send GetFilteredBlock to peer {peer_addr}: {e}")
                    ))?;
            }

            // Await response with timeout (from config)
            let timeout_seconds = {
                let network = network_manager.clone();
                network
                    .request_timeout_config()
                    .utxo_commitment_request_timeout_seconds
            };
            tokio::select! {
                result = response_rx => {
                    match result {
                        Ok(response_data) => {
                            // Deserialize FilteredBlock response
                            use crate::network::protocol::{ProtocolMessage, ProtocolParser};
                            let parsed = ProtocolParser::parse_message(&response_data)
                                .map_err(|e| blvm_protocol::utxo_commitments::data_structures::UtxoCommitmentError::SerializationError(
                                    format!("Failed to parse FilteredBlock response: {e}")
                                ))?;

                            match parsed {
                                ProtocolMessage::FilteredBlock(filtered_block_msg) => {
                                    // Convert to FilteredBlock
                                    // Use header from message if available, otherwise construct from commitment
                                    let header = if filtered_block_msg.header.version != 0
                                        || filtered_block_msg.header.prev_block_hash != [0; 32] {
                                        // Use provided header
                                        filtered_block_msg.header.clone()
                                    } else {
                                        // Construct minimal header from commitment data
                                        BlockHeader {
                                            version: 1,
                                            prev_block_hash: [0; 32], // Not available in commitment
                                            merkle_root: filtered_block_msg.commitment.merkle_root,
                                            timestamp: 0, // Not available in commitment
                                            bits: 0, // Not available in commitment
                                            nonce: 0, // Not available in commitment
                                        }
                                    };
                                    let filtered_block = FilteredBlock {
                                        header,
                                        commitment: blvm_protocol::utxo_commitments::data_structures::UtxoCommitment {
                                            merkle_root: filtered_block_msg.commitment.merkle_root,
                                            total_supply: filtered_block_msg.commitment.total_supply,
                                            utxo_count: filtered_block_msg.commitment.utxo_count,
                                            block_height: filtered_block_msg.commitment.block_height,
                                            block_hash: filtered_block_msg.commitment.block_hash,
                                        },
                                        transactions: filtered_block_msg.transactions.clone(),
                                        transaction_indices: (0..filtered_block_msg.transactions.len() as u32).collect(),
                                        spam_summary: {
                                            // Convert network::protocol::SpamSummary to blvm_protocol::SpamSummary
                                            let network_summary = &filtered_block_msg.spam_summary;
                                            blvm_protocol::spam_filter::SpamSummary {
                                                filtered_count: network_summary.filtered_count,
                                                filtered_size: network_summary.filtered_size,
                                                by_type: blvm_protocol::spam_filter::SpamBreakdown {
                                                    ordinals: network_summary.by_type.ordinals,
                                                    inscriptions: network_summary.by_type.inscriptions,
                                                    dust: network_summary.by_type.dust,
                                                    brc20: network_summary.by_type.brc20,
                                                },
                                            }
                                        }
                                    };
                                    Ok(filtered_block)
                                }
                                _ => Err(blvm_protocol::utxo_commitments::data_structures::UtxoCommitmentError::SerializationError(
                                    "Unexpected response type: expected FilteredBlock".to_string()
                                ))
                            }
                        }
                        Err(_) => Err(blvm_protocol::utxo_commitments::data_structures::UtxoCommitmentError::SerializationError(
                            "Response channel closed".to_string()
                        ))
                    }
                }
                _ = tokio::time::sleep(tokio::time::Duration::from_secs(timeout_seconds)) => {
                    // Timeout - cleanup request - drop RwLock before Mutex lock
                    {
                        let pending_requests_arc = {
                            let network = network_manager.clone();
                            Arc::clone(network.pending_requests())
                        };
                        let mut pending = pending_requests_arc.lock().await;
                        pending.remove(&request_id);
                    }
                    Err(blvm_protocol::utxo_commitments::data_structures::UtxoCommitmentError::SerializationError(
                        format!("Request timeout: no response received within {timeout_seconds} seconds")
                    ))
                }
            }
        })
    }

    /// Request full block from a peer (with witnesses)
    ///
    /// Uses GetData protocol message to request full block.
    /// Returns block with witnesses for complete validation.
    fn request_full_block(
        &self,
        peer_id: &str,
        block_hash: Hash,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<
                    Output = UtxoCommitmentResult<
                        blvm_protocol::utxo_commitments::network_integration::FullBlock,
                    >,
                > + Send
                + '_,
        >,
    > {
        let network_manager = self.network_manager.clone();
        let peer_id = peer_id.to_string();

        Box::pin(async move {
            use crate::network::protocol::{
                GetDataMessage, InventoryVector, ProtocolMessage, ProtocolParser,
            };
            use blvm_protocol::utxo_commitments::network_integration::FullBlock;

            let (peer_addr, transport_addr_opt) = parse_utxo_commitment_peer_id(&peer_id)?;

            if let Some(transport_addr) = transport_addr_opt {
                let socket_to_transport = {
                    let network = network_manager.clone();
                    Arc::clone(network.socket_to_transport())
                };
                socket_to_transport
                    .lock()
                    .await
                    .insert(peer_addr, transport_addr);
            }

            // Register block request before sending GetData
            let block_rx = {
                let network = network_manager.clone();
                network.register_block_request(peer_addr, block_hash)
            };

            // Create GetData message for block (MSG_BLOCK = 2)
            let get_data_msg = GetDataMessage {
                inventory: vec![InventoryVector {
                    inv_type: 2, // MSG_BLOCK
                    hash: block_hash,
                }],
            };

            // Serialize and send GetData message
            let wire_format = ProtocolParser::serialize_message(&ProtocolMessage::GetData(get_data_msg))
                .map_err(|e| blvm_protocol::utxo_commitments::data_structures::UtxoCommitmentError::SerializationError(
                    format!("Failed to serialize GetData: {e}")
                ))?;

            {
                let network = network_manager.clone();
                network.send_to_peer(peer_addr, wire_format).await
                    .map_err(|e| blvm_protocol::utxo_commitments::data_structures::UtxoCommitmentError::SerializationError(
                        format!("Failed to send GetData to peer {peer_addr}: {e}")
                    ))?;
            }

            // Await block response with timeout
            let timeout_seconds = {
                let network = network_manager.clone();
                network
                    .request_timeout_config()
                    .utxo_commitment_request_timeout_seconds
            };

            tokio::select! {
                result = block_rx => {
                    match result {
                        Ok((block, witnesses, _wire)) => {
                            // Return full block with witnesses
                            // Commitment will be computed after validation
                            Ok(FullBlock {
                                block,
                                witnesses,
                            })
                        }
                        Err(_) => Err(blvm_protocol::utxo_commitments::data_structures::UtxoCommitmentError::SerializationError(
                            "Block response channel closed".to_string()
                        ))
                    }
                }
                _ = tokio::time::sleep(tokio::time::Duration::from_secs(timeout_seconds)) => {
                    // Timeout - cleanup request
                    {
                        let network = network_manager.clone();
                        let mut pending = network.pending_block_requests().lock().await;
                        pending.remove(&(peer_addr.ip(), block_hash));
                    }
                    Err(blvm_protocol::utxo_commitments::data_structures::UtxoCommitmentError::SerializationError(
                        format!("Block request timeout: no response received within {timeout_seconds} seconds")
                    ))
                }
            }
        })
    }

    /// Get list of connected peer IDs
    ///
    /// Returns peer IDs in format "tcp:addr" or "iroh:pubkey" depending on transport.
    ///
    /// Sync bridge over async state: on a **multi-thread** Tokio runtime this uses
    /// [`tokio::task::block_in_place`] + [`Handle::block_on`]. On a **current-thread**
    /// runtime, returns an empty list (callers that need peers should run on a
    /// multi-thread runtime or add an async API). With no runtime, opens a
    /// short-lived multi-thread runtime.
    fn get_peer_ids(&self) -> Vec<String> {
        use tokio::runtime::{Handle, RuntimeFlavor};
        use tokio::task::block_in_place;

        let nm = Arc::clone(&self.network_manager);
        match Handle::try_current() {
            Ok(handle) => match handle.runtime_flavor() {
                RuntimeFlavor::CurrentThread => vec![],
                _ => block_in_place(|| handle.block_on(collect_utxo_peer_tcp_ids(nm))),
            },
            Err(_) => match tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .worker_threads(2)
                .build()
            {
                Ok(rt) => rt.block_on(collect_utxo_peer_tcp_ids(nm)),
                Err(_) => vec![],
            },
        }
    }
}

/// Additional methods on UtxoCommitmentsClient (not part of the trait).
/// request_utxo_proof returns raw proof bytes - deserialize to MerkleProof in verification code.
#[cfg(feature = "utxo-commitments")]
impl UtxoCommitmentsClient {
    pub fn request_tip_commitment(
        &self,
        peer_id: &str,
        height: u64,
        block_hash: Hash,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = UtxoCommitmentResult<UtxoCommitment>> + Send + '_>,
    > {
        let network_manager = self.network_manager.clone();
        let peer_id = peer_id.to_string();
        Box::pin(async move {
            let bytes = exchange(
                network_manager,
                &peer_id,
                crate::network::protocol::ProtocolMessage::GetUtxoTipCheck(
                    blvm_protocol::GetUtxoTipCheckMessage { height, block_hash },
                ),
            )
            .await?;
            use crate::network::protocol::{ProtocolMessage, ProtocolParser};
            match ProtocolParser::parse_message(&bytes).map_err(|e| {
                blvm_protocol::utxo_commitments::data_structures::UtxoCommitmentError::SerializationError(
                    format!("Failed to parse tip check: {e}"),
                )
            })? {
                ProtocolMessage::UtxoTipCheck(msg) => Ok(UtxoCommitment {
                    merkle_root: msg.commitment.merkle_root,
                    total_supply: msg.commitment.total_supply,
                    utxo_count: msg.commitment.utxo_count,
                    block_height: msg.commitment.block_height,
                    block_hash: msg.commitment.block_hash,
                }),
                _ => Err(
                    blvm_protocol::utxo_commitments::data_structures::UtxoCommitmentError::SerializationError(
                        "Unexpected response type: expected UtxoTipCheck".to_string(),
                    ),
                ),
            }
        })
    }

    /// Request UTXO proof from a peer
    ///
    /// Sends GetUTXOProof message and awaits UTXOProof response.
    /// Returns (UTXO, proof_bytes). Proof bytes can be deserialized to sparse_merkle_tree::MerkleProof
    /// by verification code that has the sparse-merkle-tree dependency.
    /// Works with both TCP and Iroh transports automatically.
    pub fn request_utxo_proof(
        &self,
        peer_id: &str,
        tx_hash: Hash,
        output_index: u32,
        block_height: Natural,
        block_hash: Hash,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<
                    Output = Result<(blvm_protocol::types::UTXO, Vec<u8>), anyhow::Error>,
                > + Send
                + '_,
        >,
    > {
        let network_manager = self.network_manager.clone();
        let peer_id = peer_id.to_string();

        Box::pin(async move {
            // Parse peer address (similar to request_utxo_set)
            let peer_addr_opt: Option<(
                std::net::SocketAddr,
                Option<crate::network::transport::TransportAddr>,
            )> = if peer_id.starts_with("tcp:") {
                peer_id
                    .strip_prefix("tcp:")
                    .and_then(|s| s.parse::<std::net::SocketAddr>().ok())
                    .map(|addr| (addr, None))
            } else if peer_id.starts_with("iroh:") {
                #[cfg(feature = "iroh")]
                {
                    peer_id
                        .strip_prefix("iroh:")
                        .and_then(|s| hex::decode(s).ok())
                        .and_then(|bytes| {
                            if bytes.len() == 32 {
                                Some(crate::network::transport::TransportAddr::Iroh(bytes))
                            } else {
                                None
                            }
                        })
                        .map(|addr| (std::net::SocketAddr::from(([0, 0, 0, 0], 0)), Some(addr)))
                }
                #[cfg(not(feature = "iroh"))]
                {
                    None
                }
            } else {
                // Try parsing as direct SocketAddr
                peer_id
                    .parse::<std::net::SocketAddr>()
                    .ok()
                    .map(|addr| (addr, None))
            };

            let peer_addr = peer_addr_opt
                .ok_or_else(|| anyhow::anyhow!("Invalid peer ID: {peer_id}"))?
                .0;

            // Register pending request
            let (request_id, response_rx) = {
                let network = network_manager.clone();
                network.register_request(peer_addr)
            };

            // Create GetUTXOProof message
            let get_proof_msg = GetUTXOProofMessage {
                request_id,
                tx_hash,
                output_index,
                block_height,
                block_hash,
            };

            // Serialize and send
            let wire_format = serialize_get_utxo_proof(&get_proof_msg)
                .map_err(|e| anyhow::anyhow!("Failed to serialize GetUTXOProof: {e}"))?;

            {
                let network = network_manager.clone();
                network
                    .send_to_peer(peer_addr, wire_format)
                    .await
                    .map_err(|e| {
                        anyhow::anyhow!("Failed to send GetUTXOProof to peer {peer_addr}: {e}")
                    })?;
            }

            // Await response
            let timeout_seconds = {
                let network = network_manager.clone();
                network
                    .request_timeout_config()
                    .utxo_commitment_request_timeout_seconds
            };

            tokio::select! {
                result = response_rx => {
                    match result {
                        Ok(response_data) => {
                            let proof_msg = deserialize_utxo_proof(&response_data)
                                .map_err(|e| anyhow::anyhow!("Failed to parse UTXOProof response: {e}"))?;

                            // Reconstruct UTXO; proof bytes passed through for caller to deserialize
                            let utxo = blvm_protocol::types::UTXO {
                                value: proof_msg.value,
                                script_pubkey: proof_msg.script_pubkey.into(),
                                height: proof_msg.height,
                                is_coinbase: proof_msg.is_coinbase,
                            };

                            Ok((utxo, proof_msg.proof))
                        }
                        Err(_) => Err(anyhow::anyhow!("Response channel closed"))
                    }
                }
                _ = tokio::time::sleep(tokio::time::Duration::from_secs(timeout_seconds)) => {
                    // Cleanup on timeout
                    {
                        let pending_requests_arc = {
                            let network = network_manager.clone();
                            Arc::clone(network.pending_requests())
                        };
                        let mut pending = pending_requests_arc.lock().await;
                        pending.remove(&request_id);
                    }
                    Err(anyhow::anyhow!("Request timeout: no response received within {timeout_seconds} seconds"))
                }
            }
        })
    }
}

#[cfg(all(test, feature = "utxo-commitments"))]
mod parse_tests {
    use super::parse_utxo_commitment_peer_id;

    #[test]
    fn iroh_peer_id_parses_for_full_block_requests() {
        let hex_key = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        let peer_id = format!("iroh:{hex_key}");
        #[cfg(feature = "iroh")]
        {
            let (addr, transport) =
                parse_utxo_commitment_peer_id(&peer_id).expect("iroh peer should parse");
            assert!(transport.is_some());
            assert_eq!(addr.port(), u16::from_be_bytes([0xcd, 0xef]));
        }
        #[cfg(not(feature = "iroh"))]
        {
            assert!(parse_utxo_commitment_peer_id(&peer_id).is_err());
        }
    }
}

#[cfg(all(test, feature = "utxo-commitments"))]
mod capture_tests {
    use super::{
        begin_snapshot_capture, finish_snapshot_capture, remember_snapshot_coins,
        reset_snapshot_attempt,
    };
    use blvm_protocol::utxo_commitments::network_integration::UtxoCoinRecord;

    fn coin(txid_byte: u8) -> UtxoCoinRecord {
        UtxoCoinRecord {
            txid: [txid_byte; 32],
            vout: 0,
            height: 1,
            coinbase: true,
            amount: 50_000,
            script: vec![0x51],
        }
    }

    #[test]
    fn the_next_peer_replaces_a_failed_download() {
        let dir = std::env::temp_dir().join(format!(
            "blvm-utxo-snapshot-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock")
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let storage = std::sync::Arc::new(crate::storage::Storage::new(&dir).expect("storage"));
        begin_snapshot_capture(std::sync::Arc::clone(&storage)).expect("capture");
        remember_snapshot_coins(&[coin(1)]).expect("failed peer coin");
        reset_snapshot_attempt().expect("clear");
        remember_snapshot_coins(&[coin(2)]).expect("next peer coin");
        let digest = finish_snapshot_capture().expect("muhash");
        let mut expected = blvm_muhash::MuHash3072::new();
        let good = coin(2);
        let preimage = blvm_muhash::serialize_coin_for_muhash(
            &good.txid,
            good.vout,
            good.height,
            good.coinbase,
            good.amount,
            &good.script,
        );
        expected.insert_mut(&preimage);
        assert_eq!(digest, expected.finalize());
        let tree = storage
            .open_tree(crate::node::sync::COMMITMENT_SNAPSHOT_TREE)
            .expect("tree");
        let bad_key = crate::storage::disk_utxo::outpoint_to_key(&blvm_protocol::OutPoint {
            hash: [1; 32],
            index: 0,
        });
        let good_key = crate::storage::disk_utxo::outpoint_to_key(&blvm_protocol::OutPoint {
            hash: [2; 32],
            index: 0,
        });
        assert!(tree.get(&bad_key).expect("read").is_none());
        assert!(tree.get(&good_key).expect("read").is_some());
    }
}
