//! Network message dispatch for process_messages loop.
//!
//! Handles all NetworkMessage variants received from the peer channel.
//! Extracted from network_manager.rs to reduce file size.

use crate::module::ipc::protocol::EventPayload;
use crate::module::traits::EventType;
use crate::network::NetworkMessage;
use crate::network::network_manager::NetworkManager;
use crate::network::protocol::{NetworkAddress, ProtocolMessage, ProtocolParser};
use crate::network::transport::TransportAddr;
use crate::utils::{current_timestamp, ignore_error};
use anyhow::Result;
use std::net::SocketAddr;
use std::sync::Arc;
use tracing::{debug, info, warn};

/// Publish a network event if an event publisher is configured. Logs at debug on failure.
pub(crate) async fn publish_network_event_if_configured(
    event_publisher: &Arc<
        tokio::sync::Mutex<Option<Arc<crate::node::event_publisher::EventPublisher>>>,
    >,
    event_type: EventType,
    payload: EventPayload,
    log_context: &str,
) {
    let guard = event_publisher.lock().await;
    if let Some(ref ep) = *guard {
        ignore_error(|| ep.publish_event(event_type, payload), log_context).await;
    }
}

async fn publish_peer_payment(
    nm: &NetworkManager,
    command: &str,
    payload: Vec<u8>,
    peer_addr: SocketAddr,
) {
    let event = EventPayload::PeerPayment {
        command: command.to_string(),
        payload,
        peer_addr: peer_addr.to_string(),
    };
    publish_network_event_if_configured(
        nm.event_publisher(),
        EventType::PeerPayment,
        event,
        "Failed to publish PeerPayment",
    )
    .await;
}

/// Handle a single network message (full dispatch for process_messages loop)
pub(crate) async fn handle_network_message(
    nm: &NetworkManager,
    message: NetworkMessage,
) -> Result<()> {
    match message {
        NetworkMessage::PeerConnected(addr) => {
            handle_peer_connected(nm, addr).await;
        }
        NetworkMessage::PeerDisconnected(addr) => {
            handle_peer_disconnected(nm, addr, None).await;
        }
        NetworkMessage::PeerDisconnectedConn { addr, peer_id } => {
            handle_peer_disconnected(nm, addr, Some(peer_id)).await;
        }
        NetworkMessage::RawMessageReceived(data, peer) => {
            let peer_label = peer.clone();
            ignore_error(
                || nm.handle_incoming_identity(peer, data),
                &format!("Error processing raw message from {peer_label}"),
            )
            .await;
        }
        NetworkMessage::BlockReceived(data) => {
            nm.queue_block(data);
        }
        NetworkMessage::TransactionReceived(data) => {
            if nm.is_ibd_tx_relay_suppressed() {
                return Ok(());
            }
            if let Ok(ProtocolMessage::Tx(tx_msg)) = ProtocolParser::parse_message(&data) {
                ignore_error(
                    || {
                        nm.submit_transaction_with_witness(
                            tx_msg.transaction,
                            Some(tx_msg.witnesses),
                        )
                    },
                    "Error processing transaction",
                )
                .await;
            }
        }
        NetworkMessage::InventoryReceived(data, peer_addr) => {
            if let Err(e) = nm.handle_inventory_received(&data, peer_addr) {
                debug!("Error processing inventory from {peer_addr}: {e}");
            }
            if let Err(e) = nm.process_announced_block_inventory(&data, peer_addr).await {
                debug!("Block inv follow-up from {peer_addr}: {e}");
            }
        }
        NetworkMessage::GetCfiltersReceived(data, peer_addr) => {
            ignore_error(
                || nm.handle_getcfilters_request(data, peer_addr),
                &format!("Error handling GetCfilters from {peer_addr}"),
            )
            .await;
        }
        NetworkMessage::GetCfheadersReceived(data, peer_addr) => {
            ignore_error(
                || nm.handle_getcfheaders_request(data, peer_addr),
                &format!("Error handling GetCfheaders from {peer_addr}"),
            )
            .await;
        }
        NetworkMessage::GetCfcheckptReceived(data, peer_addr) => {
            ignore_error(
                || nm.handle_getcfcheckpt_request(data, peer_addr),
                &format!("Error handling GetCfcheckpt from {peer_addr}"),
            )
            .await;
        }
        NetworkMessage::PkgTxnReceived(data, peer_addr) => {
            ignore_error(
                || nm.handle_pkgtxn_request(data, peer_addr),
                &format!("Error handling PkgTxn from {peer_addr}"),
            )
            .await;
        }
        NetworkMessage::SendPkgTxnReceived(_data, _peer_addr) => {
            // SendPkgTxn is a notification - no response needed
            debug!("SendPkgTxnReceived");
        }
        NetworkMessage::GetModuleReceived(data, peer_addr) => {
            let protocol_msg = match ProtocolParser::parse_message(&data) {
                Ok(ProtocolMessage::GetModule(msg)) => msg,
                _ => {
                    debug!("Invalid GetModule message from {}", peer_addr);
                    return Ok(());
                }
            };
            ignore_error(
                || nm.handle_get_module(peer_addr, protocol_msg),
                &format!("Error handling GetModule from {peer_addr}"),
            )
            .await;
        }
        NetworkMessage::ModuleReceived(data, peer_addr) => {
            if let Ok(ProtocolMessage::Module(msg)) = ProtocolParser::parse_message(&data) {
                nm.complete_request_from_peer(msg.request_id, peer_addr, data);
            }
        }
        NetworkMessage::GetModuleByHashReceived(data, peer_addr) => {
            let protocol_msg = match ProtocolParser::parse_message(&data) {
                Ok(ProtocolMessage::GetModuleByHash(msg)) => msg,
                _ => {
                    debug!("Invalid GetModuleByHash message from {}", peer_addr);
                    return Ok(());
                }
            };
            ignore_error(
                || nm.handle_get_module_by_hash(peer_addr, protocol_msg),
                &format!("Error handling GetModuleByHash from {peer_addr}"),
            )
            .await;
        }
        NetworkMessage::ModuleByHashReceived(data, peer_addr) => {
            if let Ok(ProtocolMessage::ModuleByHash(msg)) = ProtocolParser::parse_message(&data) {
                nm.complete_request_from_peer(msg.request_id, peer_addr, data);
            }
        }
        NetworkMessage::GetModuleListReceived(data, peer_addr) => {
            let protocol_msg = match ProtocolParser::parse_message(&data) {
                Ok(ProtocolMessage::GetModuleList(msg)) => msg,
                _ => {
                    debug!("Invalid GetModuleList message from {}", peer_addr);
                    return Ok(());
                }
            };
            ignore_error(
                || nm.handle_get_module_list(peer_addr, protocol_msg),
                &format!("Error handling GetModuleList from {peer_addr}"),
            )
            .await;
        }
        NetworkMessage::ModuleListReceived(_data, _peer_addr) => {
            // ModuleList has no request_id; direct response, no completion needed
            debug!("ModuleListReceived (no request matching)");
        }
        NetworkMessage::GetPaymentRequestReceived(data, peer_addr) => {
            publish_peer_payment(nm, "getpayreq", data, peer_addr).await;
        }
        NetworkMessage::PaymentReceived(data, peer_addr) => {
            publish_peer_payment(nm, "payment", data, peer_addr).await;
        }
        NetworkMessage::PaymentRequestReceived(data, peer_addr) => {
            publish_peer_payment(nm, "paymentreq", data, peer_addr).await;
        }
        NetworkMessage::PaymentACKReceived(data, peer_addr) => {
            publish_peer_payment(nm, "paymentack", data, peer_addr).await;
        }
        NetworkMessage::HeadersReceived(_data, _peer_addr) => {
            // Headers are handled in wire_dispatch via complete_headers_request
            debug!("HeadersReceived (unexpected in queue - normally handled in wire_dispatch)");
        }
        NetworkMessage::MeshPacketReceived(data, peer_addr) => {
            let payload = EventPayload::MeshPacketReceived {
                packet_data: data,
                peer_addr: peer_addr.to_string(),
            };
            publish_network_event_if_configured(
                nm.event_publisher(),
                EventType::MeshPacketReceived,
                payload,
                "Failed to publish MeshPacketReceived",
            )
            .await;
        }
        #[cfg(feature = "stratum-v2")]
        NetworkMessage::StratumV2MessageReceived(data, peer_addr) => {
            let payload = EventPayload::StratumV2MessageReceived {
                message_data: data,
                peer_addr: peer_addr.to_string(),
            };
            publish_network_event_if_configured(
                nm.event_publisher(),
                EventType::StratumV2MessageReceived,
                payload,
                "Failed to publish StratumV2MessageReceived",
            )
            .await;
        }
        NetworkMessage::SettlementNotificationReceived(data, peer_addr) => {
            publish_peer_payment(nm, "settlenotify", data, peer_addr).await;
        }
        #[cfg(feature = "ctv")]
        NetworkMessage::PaymentProofReceived(data, peer_addr) => {
            publish_peer_payment(nm, "paymentproof", data, peer_addr).await;
        }
        #[cfg(feature = "ctv")]
        NetworkMessage::SendPaymentProof(data, peer_addr) => {
            ignore_error(
                || nm.send_to_peer(peer_addr, data),
                &format!("Error sending payment proof to {peer_addr}"),
            )
            .await;
        }
        #[cfg(feature = "utxo-commitments")]
        NetworkMessage::UTXOSetReceived(data, peer_addr) => {
            nm.complete_request_for_peer(peer_addr, data);
        }
        #[cfg(feature = "utxo-commitments")]
        NetworkMessage::UtxoChunkReceived(data, peer_addr)
        | NetworkMessage::UtxoTipCheckReceived(data, peer_addr) => {
            nm.complete_request_for_peer(peer_addr, data);
        }
        #[cfg(feature = "utxo-commitments")]
        NetworkMessage::GetUtxoChunkReceived(data, peer_addr) => {
            if !nm.begin_utxo_chunk_serve(peer_addr) {
                nm.bandwidth_protection()
                    .record_utxo_chunk_bandwidth(peer_addr, data.len() as u64)
                    .await;
            } else {
                ignore_error(
                    || nm.handle_get_utxo_chunk_request(data, peer_addr),
                    &format!("Error handling GetUtxoChunk from {peer_addr}"),
                )
                .await;
                nm.end_utxo_chunk_serve(peer_addr);
            }
        }
        #[cfg(feature = "utxo-commitments")]
        NetworkMessage::GetUtxoTipCheckReceived(data, peer_addr) => {
            ignore_error(
                || nm.handle_get_utxo_tip_request(data, peer_addr),
                &format!("Error handling GetUtxoTipCheck from {peer_addr}"),
            )
            .await;
        }
        #[cfg(feature = "utxo-commitments")]
        NetworkMessage::FilteredBlockReceived(data, peer_addr) => {
            if let Ok(ProtocolMessage::FilteredBlock(msg)) = ProtocolParser::parse_message(&data) {
                nm.complete_request_from_peer(msg.request_id, peer_addr, data);
            }
        }
        #[cfg(feature = "utxo-commitments")]
        NetworkMessage::GetUTXOSetReceived(data, peer_addr) => {
            ignore_error(
                || nm.handle_get_utxo_set_request(data, peer_addr),
                &format!("Error handling GetUTXOSet from {peer_addr}"),
            )
            .await;
        }
        #[cfg(feature = "utxo-commitments")]
        NetworkMessage::GetFilteredBlockReceived(data, peer_addr) => {
            if !nm.begin_filtered_block_serve(peer_addr) {
                nm.bandwidth_protection()
                    .record_service_bandwidth(
                        crate::network::bandwidth_protection::ServiceType::FilteredBlocks,
                        peer_addr,
                        data.len() as u64,
                    )
                    .await;
            } else {
                ignore_error(
                    || nm.handle_get_filtered_block_request(data, peer_addr),
                    &format!("Error handling GetFilteredBlock from {peer_addr}"),
                )
                .await;
                nm.end_filtered_block_serve(peer_addr);
            }
        }
    }
    Ok(())
}

async fn handle_peer_connected(nm: &NetworkManager, addr: TransportAddr) {
    info!("Peer connected: {:?}", addr);

    let socket_addr = match &addr {
        TransportAddr::Tcp(sock) => Some(*sock),
        #[cfg(feature = "quinn")]
        TransportAddr::Quinn(sock) => Some(*sock),
        #[cfg(feature = "iroh")]
        TransportAddr::Iroh(_) => None,
    };

    // The accept path already reserved this address in connections_per_ip.

    {
        // Send the Bitcoin P2P Version handshake to ALL transports (including Iroh).
        // Iroh peers that speak Bitcoin-over-Iroh must still perform the version handshake;
        // skipping it allows unauthenticated peers to skip protocol negotiation entirely.
        let start_height = nm
            .storage()
            .as_ref()
            .and_then(|s| s.chain().get_height().ok().flatten())
            .unwrap_or(0) as i32;

        let (addr_recv, addr_from) = if let Some(peer_socket) = socket_addr {
            let peer_ip = match peer_socket.ip() {
                std::net::IpAddr::V4(ip) => {
                    let mut addr_bytes = [0u8; 16];
                    addr_bytes[10] = 0xff;
                    addr_bytes[11] = 0xff;
                    addr_bytes[12..16].copy_from_slice(&ip.octets());
                    addr_bytes
                }
                std::net::IpAddr::V6(ip) => ip.octets(),
            };
            (
                NetworkAddress {
                    time: 0,
                    services: 0,
                    ip: peer_ip,
                    port: peer_socket.port(),
                },
                NetworkAddress {
                    time: 0,
                    services: 0,
                    ip: [0u8; 16],
                    port: 0,
                },
            )
        } else {
            // Non-TCP transport (e.g. Iroh): use zeroed addresses; the version
            // handshake still conveys protocol version and services.
            (
                NetworkAddress {
                    time: 0,
                    services: 0,
                    ip: [0u8; 16],
                    port: 0,
                },
                NetworkAddress {
                    time: 0,
                    services: 0,
                    ip: [0u8; 16],
                    port: 0,
                },
            )
        };

        let version_msg = nm.create_version_message(
            70015,
            0,
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs() as i64,
            addr_recv,
            addr_from,
            rand::random::<u64>(),
            crate::network::protocol::user_agent(),
            start_height,
            true,
        );

        match ProtocolParser::serialize_message(&ProtocolMessage::Version(version_msg)) {
            Ok(wire_msg) => {
                if let Err(e) = nm.send_to_peer_by_transport(addr.clone(), wire_msg).await {
                    warn!("Failed to send Version message to {:?}: {}", addr, e);
                } else {
                    info!("Sent Version message to {:?}", addr);
                }
            }
            Err(e) => {
                warn!("Failed to serialize Version message for {:?}: {}", addr, e);
            }
        }
    }

    let event_publisher_guard = nm.event_publisher().lock().await;
    if let Some(ref event_publisher) = *event_publisher_guard {
        let addr_str = addr.to_string();
        let transport_type = match &addr {
            TransportAddr::Tcp(_) => "tcp",
            #[cfg(feature = "quinn")]
            TransportAddr::Quinn(_) => "quinn",
            #[cfg(feature = "iroh")]
            TransportAddr::Iroh(_) => "iroh",
        };

        let pm = nm.peer_manager_mutex().lock().await;
        let (services, version) = if let Some(peer) = pm.get_peer(&addr) {
            (peer.services(), peer.version())
        } else {
            (0, 0)
        };
        drop(pm);

        let event_pub_clone = Arc::clone(event_publisher);
        tokio::spawn(async move {
            event_pub_clone
                .publish_peer_connected(&addr_str, transport_type, services, version)
                .await;
        });
    }
}

async fn handle_peer_disconnected(nm: &NetworkManager, addr: TransportAddr, peer_id: Option<u64>) {
    clean_up_disconnected_peer(nm, addr, true, peer_id).await;
}

/// Close `addr` at the operator's request and run the full disconnect cleanup.
/// Returns false when no open connection has that address.
pub(crate) async fn disconnect_on_request(nm: &Arc<NetworkManager>, addr: SocketAddr) -> bool {
    let (transport, peer_id) = {
        let mut pm = nm.peer_manager_mutex().lock().await;
        let Some(transport) = pm.find_transport_addr_by_socket(addr) else {
            return false;
        };
        let Some(peer) = pm
            .get_peer_mut(&transport)
            .filter(|peer| peer.is_connected())
        else {
            return false;
        };
        // Closing under the lock claims the connection for this caller.
        let peer_id = peer.id();
        peer.shutdown_connection();
        nm.note_closed_on_request(addr);
        (transport, peer_id)
    };
    // A dropped or timed-out RPC must not stop the cleanup halfway.
    let nm = Arc::clone(nm);
    if let Err(e) = tokio::spawn(async move {
        clean_up_disconnected_peer(&nm, transport, false, Some(peer_id)).await
    })
    .await
    {
        warn!("Cleanup after disconnecting {addr} failed: {e}");
    }
    true
}

#[allow(irrefutable_let_patterns)] // TransportAddr is TCP-only without quinn/iroh features
pub(crate) async fn clean_up_disconnected_peer(
    nm: &NetworkManager,
    addr: TransportAddr,
    penalize: bool,
    disconnect_id: Option<u64>,
) {
    info!("Peer disconnected: {:?}", addr);

    // A replacement connection already owns this address. Ignore the stale event
    // before it can shut down the live peer or release that peer's slot.
    {
        let hold = nm.inbound_ip_holds().lock().await.get(&addr).cloned();
        let live_peer_id = nm
            .peer_manager_mutex()
            .lock()
            .await
            .get_peer(&addr)
            .map(|peer| peer.id());
        if let Some(disconnect_id) = disconnect_id {
            if live_peer_id.is_some_and(|live| live != disconnect_id) {
                return;
            }
            if hold
                .as_ref()
                .and_then(|hold| hold.peer_id)
                .is_some_and(|bound| bound != disconnect_id)
            {
                return;
            }
        } else if live_peer_id.is_some() {
            // An address-only event cannot name the connection that closed.
            // Leave a live peer in place. Leftover cleanup still runs when
            // that peer is already gone.
            return;
        }
    }

    let sock_opt: Option<std::net::SocketAddr> = match &addr {
        TransportAddr::Tcp(s) => Some(*s),
        #[cfg(feature = "quinn")]
        TransportAddr::Quinn(s) => Some(*s),
        #[cfg(feature = "iroh")]
        TransportAddr::Iroh(_) => None,
    };
    const SHORT_LIVED_OUTBOUND_SECS: u64 = 30;
    let (handshake_done, short_lived_outbound) = {
        let pm = nm.peer_manager_mutex().lock().await;
        pm.get_peer(&addr).map_or((false, false), |peer| {
            let age = crate::utils::current_timestamp().saturating_sub(peer.conntime());
            (
                peer.version() > 0,
                peer.is_outbound() && age < SHORT_LIVED_OUTBOUND_SECS,
            )
        })
    };

    nm.clear_companion_udp_peer_on_disconnect(&addr).await;

    if let Some(sock) = sock_opt {
        nm.revoke_high_bandwidth_peer(sock).await;
    }

    let mut pm = nm.peer_manager_mutex().lock().await;
    let outbound = pm.get_peer(&addr).is_some_and(|peer| peer.is_outbound());
    if let Some(peer) = pm.get_peer_mut(&addr) {
        peer.shutdown_connection();
    }
    pm.remove_peer(&addr);
    drop(pm);
    #[cfg(feature = "iroh")]
    nm.forget_iroh_connection(&addr).await;

    if let Some(sock) = sock_opt
        && penalize
        && (!handshake_done || short_lived_outbound)
    {
        crate::network::peer_connections::note_dial_failure(sock);
        nm.address_database().write().await.note_dial_failure(sock);
    }

    // Clean up per-connection state for this peer.
    let sock_opt: Option<std::net::SocketAddr> = sock_opt;
    if let Some(sock) = sock_opt {
        nm.getaddr_responded
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&sock);
        nm.mempool_reply_inflight
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&sock);

        // Remove per-peer rate limiter entries to prevent unbounded map growth
        // on nodes with many transient peers.
        nm.peer_tx_rate_limiters().lock().await.remove(&sock);
        nm.peer_tx_byte_rate_limiters().lock().await.remove(&sock);
        nm.peer_message_rates().lock().await.remove(&sock);
        nm.pre_handshake_rates().lock().await.remove(&sock);
        nm.pre_handshake_ignores().lock().await.remove(&sock);
        nm.inventory()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove_peer(&sock.to_string());
        nm.tx_requests()
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .forget_peer(sock);
        nm.abandon_compact_from(sock).await;
        nm.peer_states().write().await.remove(&sock);
        nm.fill_high_bandwidth_slots().await;

        // Diversity is counted on outbound connect only.
        if outbound {
            nm.remove_peer_diversity_async(sock.ip()).await;
        }

        // Release the inbound reservation once. A duplicate disconnect finds none.
        let _ = nm.release_inbound_ip_slot(&addr).await;
    }

    // Enqueue TCP persistent peers for automatic reconnect (see `start_peer_reconnection_task`).
    // The periodic task used to bail out when `current_peers >= min_peers`, so a LAN node could
    // stay gone while many WAN peers kept the count high.
    if let TransportAddr::Tcp(sock) = addr {
        // R-243: same cancel as handshake PeerDisconnected. Without this, RST
        // of the covering hero leaves GetData oneshots parked (R-242 @186264).
        nm.cancel_pending_block_requests_for_disconnected_peer(sock)
            .await;
        crate::node::parallel_ibd::ibd_peer_gone(&sock.to_string());
        let persistent = nm.get_persistent_peers().await;
        if persistent.contains(&sock) {
            let mut q = nm.peer_reconnection_queue().lock().await;
            q.entry(sock).or_insert((0, current_timestamp(), 1.0));
            info!(
                "Persistent peer {} queued for automatic TCP reconnection",
                sock
            );
        }
    }

    let event_publisher_guard = nm.event_publisher().lock().await;
    if let Some(ref event_publisher) = *event_publisher_guard {
        let addr_str = addr.to_string();
        let event_pub_clone = Arc::clone(event_publisher);
        tokio::spawn(async move {
            event_pub_clone
                .publish_peer_disconnected(&addr_str, "disconnected")
                .await;
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::network::transport::TransportAddr;
    use std::net::SocketAddr;

    fn manager() -> NetworkManager {
        let addr: SocketAddr = "127.0.0.1:18334".parse().unwrap();
        NetworkManager::new(addr)
    }

    #[tokio::test]
    async fn block_received_queues_block_for_run_loop() {
        let nm = manager();
        let payload = vec![0x01, 0x02, 0x03];
        handle_network_message(&nm, NetworkMessage::BlockReceived(payload.clone()))
            .await
            .unwrap();
        assert_eq!(nm.try_recv_block(), Some(payload));
    }

    #[tokio::test]
    async fn inventory_and_pkgtxn_smoke() {
        let nm = manager();
        let addr: SocketAddr = "127.0.0.1:18334".parse().unwrap();
        let addr: SocketAddr = "127.0.0.1:18334".parse().unwrap();
        handle_network_message(&nm, NetworkMessage::InventoryReceived(vec![], addr))
            .await
            .unwrap();
        handle_network_message(&nm, NetworkMessage::SendPkgTxnReceived(vec![], addr))
            .await
            .unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn peer_connected_and_disconnected_smoke() {
        let nm = manager();
        let addr: SocketAddr = "127.0.0.1:18335".parse().unwrap();
        let transport = TransportAddr::Tcp(addr);
        handle_network_message(&nm, NetworkMessage::PeerConnected(transport.clone()))
            .await
            .unwrap();
        handle_network_message(&nm, NetworkMessage::PeerDisconnected(transport))
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn transaction_received_invalid_wire_is_noop() {
        let nm = manager();
        handle_network_message(&nm, NetworkMessage::TransactionReceived(vec![0xff]))
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn ibd_tx_relay_suppression_toggles_and_drops_p2p_tx() {
        let nm = manager();
        assert!(!nm.is_ibd_tx_relay_suppressed());
        nm.set_ibd_tx_relay_suppressed(true);
        assert!(nm.is_ibd_tx_relay_suppressed());
        handle_network_message(&nm, NetworkMessage::TransactionReceived(vec![0xff]))
            .await
            .unwrap();
        nm.set_ibd_tx_relay_suppressed(false);
        assert!(!nm.is_ibd_tx_relay_suppressed());
    }

    #[tokio::test]
    async fn mesh_packet_received_without_publisher_smoke() {
        let nm = manager();
        let addr: SocketAddr = "127.0.0.1:18334".parse().unwrap();
        handle_network_message(&nm, NetworkMessage::MeshPacketReceived(vec![1, 2, 3], addr))
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn payment_ack_received_smoke() {
        let nm = manager();
        let addr: SocketAddr = "127.0.0.1:18334".parse().unwrap();
        handle_network_message(&nm, NetworkMessage::PaymentACKReceived(vec![], addr))
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn headers_and_settlement_smoke() {
        let nm = manager();
        let addr: SocketAddr = "127.0.0.1:18336".parse().unwrap();
        handle_network_message(&nm, NetworkMessage::HeadersReceived(vec![], addr))
            .await
            .unwrap();
        handle_network_message(
            &nm,
            NetworkMessage::SettlementNotificationReceived(vec![], addr),
        )
        .await
        .unwrap();
    }

    #[cfg(feature = "utxo-commitments")]
    #[tokio::test(flavor = "multi_thread")]
    async fn utxo_commitment_messages_smoke() {
        let nm = manager();
        let addr: SocketAddr = "127.0.0.1:18337".parse().unwrap();
        handle_network_message(&nm, NetworkMessage::UTXOSetReceived(vec![], addr))
            .await
            .unwrap();
        handle_network_message(&nm, NetworkMessage::FilteredBlockReceived(vec![], addr))
            .await
            .unwrap();
        handle_network_message(&nm, NetworkMessage::GetUTXOSetReceived(vec![], addr))
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn payment_request_received_smoke() {
        let nm = manager();
        let addr: SocketAddr = "127.0.0.1:18338".parse().unwrap();
        handle_network_message(&nm, NetworkMessage::PaymentRequestReceived(vec![], addr))
            .await
            .unwrap();
        handle_network_message(&nm, NetworkMessage::ModuleReceived(vec![], addr))
            .await
            .unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn raw_message_received_invalid_wire_is_noop() {
        let nm = manager();
        let addr: SocketAddr = "127.0.0.1:18339".parse().unwrap();
        handle_network_message(
            &nm,
            NetworkMessage::RawMessageReceived(
                vec![0xff],
                crate::network::transport::PeerIdentity::Socket(addr),
            ),
        )
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn get_module_list_invalid_wire_is_noop() {
        let nm = manager();
        let addr: SocketAddr = "127.0.0.1:18341".parse().unwrap();
        handle_network_message(
            &nm,
            NetworkMessage::GetModuleListReceived(vec![0xff, 0xee], addr),
        )
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn get_module_invalid_wire_is_noop() {
        let nm = manager();
        let addr: SocketAddr = "127.0.0.1:18342".parse().unwrap();
        handle_network_message(&nm, NetworkMessage::GetModuleReceived(vec![0xff], addr))
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn get_module_by_hash_invalid_wire_is_noop() {
        let nm = manager();
        let addr: SocketAddr = "127.0.0.1:18343".parse().unwrap();
        handle_network_message(
            &nm,
            NetworkMessage::GetModuleByHashReceived(vec![0xff], addr),
        )
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn module_list_invalid_wire_is_noop() {
        let nm = manager();
        let addr: SocketAddr = "127.0.0.1:18344".parse().unwrap();
        handle_network_message(&nm, NetworkMessage::ModuleListReceived(vec![0xff], addr))
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn bip157_filter_messages_invalid_wire_smoke() {
        let nm = manager();
        let addr: SocketAddr = "127.0.0.1:18345".parse().unwrap();
        handle_network_message(&nm, NetworkMessage::GetCfiltersReceived(vec![0xff], addr))
            .await
            .unwrap();
        handle_network_message(&nm, NetworkMessage::GetCfheadersReceived(vec![0xff], addr))
            .await
            .unwrap();
        handle_network_message(&nm, NetworkMessage::GetCfcheckptReceived(vec![0xff], addr))
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn pkgtxn_and_payment_wire_smoke() {
        let nm = manager();
        let addr: SocketAddr = "127.0.0.1:18346".parse().unwrap();
        handle_network_message(&nm, NetworkMessage::PkgTxnReceived(vec![0xff], addr))
            .await
            .unwrap();
        handle_network_message(
            &nm,
            NetworkMessage::GetPaymentRequestReceived(vec![0xff], addr),
        )
        .await
        .unwrap();
        handle_network_message(&nm, NetworkMessage::PaymentReceived(vec![0xff], addr))
            .await
            .unwrap();
        handle_network_message(&nm, NetworkMessage::ModuleByHashReceived(vec![0xff], addr))
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn module_by_hash_response_smoke() {
        let nm = manager();
        let addr: SocketAddr = "127.0.0.1:18347".parse().unwrap();
        handle_network_message(&nm, NetworkMessage::ModuleByHashReceived(vec![], addr))
            .await
            .unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn requested_disconnect_closes_the_socket_and_cleans_up() {
        use tokio::io::AsyncReadExt;
        let nm = Arc::new(manager());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut remote = tokio::net::TcpStream::connect(listener.local_addr().unwrap())
            .await
            .unwrap();
        let (local, addr) = listener.accept().await.unwrap();
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let peer = crate::network::peer::Peer::from_tcp_stream_split(local, addr, tx, 4_000_000);
        nm.peer_manager_mutex()
            .lock()
            .await
            .add_peer(TransportAddr::Tcp(addr), peer)
            .unwrap();
        nm.connections_per_ip().lock().await.insert(addr.ip(), 1);
        nm.hold_inbound_ip_slot(TransportAddr::Tcp(addr), addr.ip())
            .await;
        nm.peer_states()
            .write()
            .await
            .insert(addr, blvm_protocol::network::PeerState::new());
        nm.add_persistent_peer(addr);

        let rpc = crate::rpc::network::NetworkRpc::with_dependencies(Arc::clone(&nm));
        let params = serde_json::json!([addr.to_string()]);
        rpc.disconnect_node(&params).await.unwrap();

        let read = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            remote.read(&mut [0u8; 1]),
        )
        .await
        .expect("the remote side sees the close");
        assert_eq!(read.unwrap(), 0);
        assert_eq!(nm.peer_manager_mutex().lock().await.peer_count(), 0);
        assert!(nm.connections_per_ip().lock().await.is_empty());
        assert!(nm.peer_states().read().await.is_empty());
        assert!(
            nm.peer_reconnection_queue()
                .lock()
                .await
                .contains_key(&addr)
        );
        assert!(!crate::network::peer_connections::dial_is_cooled(addr));

        let err = rpc.disconnect_node(&params).await.unwrap_err();
        assert!(err.message.contains("is not connected"), "{}", err.message);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn events_left_after_a_requested_disconnect_are_dropped() {
        use crate::network::{peer::Peer, transport::PeerIdentity};
        let nm = Arc::new(manager());
        let addr: SocketAddr = "198.51.100.61:8333".parse().unwrap();
        let transport = TransportAddr::Tcp(addr);
        let (peer, _rx) = Peer::pair_for_testing(addr);
        nm.peer_manager_mutex()
            .lock()
            .await
            .add_peer(transport.clone(), peer)
            .unwrap();
        assert!(nm.disconnect_peer(addr).await);

        // While cleanup is under way the closed entry is still in the table.
        let closing: SocketAddr = "198.51.100.63:8333".parse().unwrap();
        let (mut peer, _closing_rx) = Peer::pair_for_testing(closing);
        peer.shutdown_connection();
        nm.note_closed_on_request(closing);
        nm.peer_manager_mutex()
            .lock()
            .await
            .add_peer(TransportAddr::Tcp(closing), peer)
            .unwrap();
        nm.peer_tx()
            .send(NetworkMessage::PeerDisconnected(TransportAddr::Tcp(
                closing,
            )))
            .unwrap();
        nm.process_pending_messages().await.unwrap();
        assert!(!crate::network::peer_connections::dial_is_cooled(closing));

        let mut oversized = vec![0u8; 64 * 1024];
        oversized[4..9].copy_from_slice(b"block");
        crate::network::parse_offload::note_peer_rx_enqueue();
        let events = [
            NetworkMessage::RawMessageReceived(oversized, PeerIdentity::Socket(addr)),
            NetworkMessage::PeerDisconnected(transport.clone()),
        ];
        for event in events {
            nm.peer_tx().send(event).unwrap();
        }
        nm.process_pending_messages().await.unwrap();
        assert!(!crate::network::peer_connections::dial_is_cooled(addr));

        // A new connection at the same address is handled normally.
        let (peer, _rx) = Peer::pair_for_testing(addr);
        let peer_id = peer.id();
        nm.peer_manager_mutex()
            .lock()
            .await
            .add_peer(transport.clone(), peer)
            .unwrap();
        nm.peer_tx()
            .send(NetworkMessage::PeerDisconnectedConn {
                addr: transport.clone(),
                peer_id,
            })
            .unwrap();
        nm.process_pending_messages().await.unwrap();
        assert!(
            nm.peer_manager_mutex()
                .lock()
                .await
                .get_peer(&transport)
                .is_none()
        );
    }

    #[cfg(feature = "quinn")]
    #[tokio::test(flavor = "multi_thread")]
    async fn requested_disconnect_closes_a_quic_peer() {
        let nm = Arc::new(manager());
        let addr: SocketAddr = "198.51.100.62:8333".parse().unwrap();
        let (peer, _rx) = crate::network::peer::Peer::pair_for_testing(addr);
        nm.peer_manager_mutex()
            .lock()
            .await
            .add_peer(TransportAddr::Quinn(addr), peer)
            .unwrap();
        nm.connections_per_ip().lock().await.insert(addr.ip(), 1);
        nm.hold_inbound_ip_slot(TransportAddr::Quinn(addr), addr.ip())
            .await;
        assert!(nm.disconnect_peer(addr).await);
        assert_eq!(nm.peer_manager_mutex().lock().await.peer_count(), 0);
        assert!(nm.connections_per_ip().lock().await.is_empty());
    }

    async fn add_test_peer(
        nm: &NetworkManager,
        addr: SocketAddr,
    ) -> tokio::sync::mpsc::Receiver<Vec<u8>> {
        let (mut peer, rx) = crate::network::peer::Peer::pair_for_testing(addr);
        peer.set_is_outbound(true);
        nm.peer_manager_mutex()
            .lock()
            .await
            .add_peer(TransportAddr::Tcp(addr), peer)
            .unwrap();
        rx
    }

    async fn until(what: &str, mut done: impl AsyncFnMut() -> bool) {
        let wait = async {
            while !done().await {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        };
        tokio::time::timeout(std::time::Duration::from_secs(10), wait)
            .await
            .unwrap_or_else(|_| panic!("timed out waiting until {what}"));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_message_loop_drops_events_left_after_a_requested_disconnect() {
        use crate::network::peer_connections::dial_is_cooled;
        use crate::network::transport::PeerIdentity;
        let nm = Arc::new(manager());
        let addr: SocketAddr = "198.51.100.64:8333".parse().unwrap();
        let bystander: SocketAddr = "198.51.100.65:8333".parse().unwrap();
        let transport = TransportAddr::Tcp(addr);
        let _rx = add_test_peer(&nm, addr).await;
        assert!(nm.disconnect_peer(addr).await);

        let looping = Arc::clone(&nm);
        let task = tokio::spawn(async move { looping.process_messages().await });
        let send = |message| nm.peer_tx().send(message).unwrap();
        let drain = async || {
            nm.peer_tx()
                .send(NetworkMessage::BlockReceived(vec![1]))
                .unwrap();
            until("the loop drains", async || nm.try_recv_block().is_some()).await;
        };

        let mut oversized = vec![0u8; 64 * 1024];
        oversized[4..9].copy_from_slice(b"block");
        crate::network::parse_offload::note_peer_rx_enqueue();
        send(NetworkMessage::RawMessageReceived(
            oversized,
            PeerIdentity::Socket(addr),
        ));
        send(NetworkMessage::PeerDisconnected(transport.clone()));
        send(NetworkMessage::PeerDisconnected(TransportAddr::Tcp(
            bystander,
        )));
        drain().await;
        drain().await;
        assert!(!dial_is_cooled(addr));
        assert!(dial_is_cooled(bystander), "other addresses are unaffected");

        // A connection announced here ends the suppression even if its entry
        // is already gone when its disconnect is handled.
        send(NetworkMessage::PeerConnected(transport.clone()));
        send(NetworkMessage::PeerDisconnected(transport));
        drain().await;
        assert!(dial_is_cooled(addr));
        task.abort();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_new_connection_event_ends_suppression_in_pending_processing() {
        let nm = Arc::new(manager());
        let addr: SocketAddr = "198.51.100.66:8333".parse().unwrap();
        let _rx = add_test_peer(&nm, addr).await;
        assert!(nm.disconnect_peer(addr).await);
        for event in [
            NetworkMessage::PeerConnected(TransportAddr::Tcp(addr)),
            NetworkMessage::PeerDisconnected(TransportAddr::Tcp(addr)),
        ] {
            nm.peer_tx().send(event).unwrap();
        }
        nm.process_pending_messages().await.unwrap();
        assert!(crate::network::peer_connections::dial_is_cooled(addr));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn cleanup_blocked_midway_finishes_after_the_caller_leaves() {
        let nm = Arc::new(manager());
        let addr: SocketAddr = "198.51.100.68:8333".parse().unwrap();
        let _rx = add_test_peer(&nm, addr).await;
        nm.add_persistent_peer(addr);
        let waiting = nm.register_block_request(addr, [4; 32]);

        let gate = nm.peer_reconnection_queue().lock().await;
        let cancelled = tokio::time::timeout(
            std::time::Duration::from_millis(200),
            nm.disconnect_peer(addr),
        )
        .await;
        assert!(cancelled.is_err());
        assert!(waiting.await.is_err(), "pending fetches are released");
        drop(gate);
        until("cleanup finishes", async || {
            nm.peer_reconnection_queue()
                .lock()
                .await
                .contains_key(&addr)
        })
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn only_one_of_two_disconnect_requests_wins() {
        let nm = Arc::new(manager());
        let addr: SocketAddr = "198.51.100.69:8333".parse().unwrap();
        let other: SocketAddr = "198.51.100.69:8334".parse().unwrap();
        assert!(!nm.disconnect_peer(addr).await);

        let _rx = add_test_peer(&nm, addr).await;
        let _other_rx = add_test_peer(&nm, other).await;
        nm.connections_per_ip().lock().await.insert(addr.ip(), 2);
        nm.hold_inbound_ip_slot(TransportAddr::Tcp(addr), addr.ip())
            .await;
        nm.hold_inbound_ip_slot(TransportAddr::Tcp(other), other.ip())
            .await;
        let (a, b) = tokio::join!(nm.disconnect_peer(addr), nm.disconnect_peer(addr));
        assert!(a != b);
        assert_eq!(
            nm.connections_per_ip().lock().await.get(&addr.ip()),
            Some(&1)
        );
        assert!(nm.is_peer_connected(other).await);
        assert!(nm.peer_reconnection_queue().lock().await.is_empty());
        assert!(!crate::network::peer_connections::dial_is_cooled(addr));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_duplicate_disconnect_does_not_undercount_the_ip() {
        let nm = Arc::new(manager());
        let addr: SocketAddr = "198.51.100.80:8333".parse().unwrap();
        let other: SocketAddr = "198.51.100.80:8334".parse().unwrap();
        let (peer, _rx) = crate::network::peer::Peer::pair_for_testing(addr);
        nm.peer_manager_mutex()
            .lock()
            .await
            .add_peer(TransportAddr::Tcp(addr), peer)
            .unwrap();
        nm.connections_per_ip().lock().await.insert(addr.ip(), 2);
        nm.hold_inbound_ip_slot(TransportAddr::Tcp(addr), addr.ip())
            .await;
        nm.hold_inbound_ip_slot(TransportAddr::Tcp(other), other.ip())
            .await;

        let peer_id = nm
            .peer_manager_mutex()
            .lock()
            .await
            .get_peer(&TransportAddr::Tcp(addr))
            .unwrap()
            .id();
        handle_network_message(
            &nm,
            NetworkMessage::PeerDisconnectedConn {
                addr: TransportAddr::Tcp(addr),
                peer_id,
            },
        )
        .await
        .unwrap();
        handle_network_message(
            &nm,
            NetworkMessage::PeerDisconnectedConn {
                addr: TransportAddr::Tcp(addr),
                peer_id,
            },
        )
        .await
        .unwrap();
        assert_eq!(
            nm.connections_per_ip().lock().await.get(&addr.ip()),
            Some(&1)
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_stale_disconnect_does_not_drop_the_replacement_peer() {
        let nm = Arc::new(manager());
        let addr: SocketAddr = "198.51.100.82:8333".parse().unwrap();
        let transport = TransportAddr::Tcp(addr);
        let (old_peer, _old_rx) = crate::network::peer::Peer::pair_for_testing(addr);
        let old_id = old_peer.id();
        nm.peer_manager_mutex()
            .lock()
            .await
            .add_peer(transport.clone(), old_peer)
            .unwrap();
        nm.connections_per_ip().lock().await.insert(addr.ip(), 1);
        nm.hold_inbound_ip_slot(transport.clone(), addr.ip()).await;

        nm.peer_manager_mutex().lock().await.remove_peer(&transport);
        let (new_peer, _new_rx) = crate::network::peer::Peer::pair_for_testing(addr);
        let new_id = new_peer.id();
        assert_ne!(old_id, new_id);
        nm.peer_manager_mutex()
            .lock()
            .await
            .add_peer(transport.clone(), new_peer)
            .unwrap();
        if let Some(hold) = nm.inbound_ip_holds().lock().await.get_mut(&transport) {
            hold.peer_id = Some(new_id);
        }

        handle_network_message(
            &nm,
            NetworkMessage::PeerDisconnectedConn {
                addr: transport.clone(),
                peer_id: old_id,
            },
        )
        .await
        .unwrap();
        assert_eq!(
            nm.peer_manager_mutex()
                .lock()
                .await
                .get_peer(&transport)
                .map(|peer| peer.id()),
            Some(new_id)
        );
        assert_eq!(
            nm.connections_per_ip().lock().await.get(&addr.ip()),
            Some(&1)
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_stale_address_only_disconnect_does_not_drop_the_replacement_peer() {
        let nm = Arc::new(manager());
        let addr: SocketAddr = "198.51.100.83:8333".parse().unwrap();
        let transport = TransportAddr::Tcp(addr);
        let (old_peer, _old_rx) = crate::network::peer::Peer::pair_for_testing(addr);
        nm.peer_manager_mutex()
            .lock()
            .await
            .add_peer(transport.clone(), old_peer)
            .unwrap();
        nm.connections_per_ip().lock().await.insert(addr.ip(), 1);
        nm.hold_inbound_ip_slot(transport.clone(), addr.ip()).await;

        nm.peer_manager_mutex().lock().await.remove_peer(&transport);
        let (new_peer, _new_rx) = crate::network::peer::Peer::pair_for_testing(addr);
        let new_id = new_peer.id();
        nm.peer_manager_mutex()
            .lock()
            .await
            .add_peer(transport.clone(), new_peer)
            .unwrap();
        if let Some(hold) = nm.inbound_ip_holds().lock().await.get_mut(&transport) {
            hold.peer_id = Some(new_id);
        }

        handle_network_message(&nm, NetworkMessage::PeerDisconnected(transport.clone()))
            .await
            .unwrap();
        assert_eq!(
            nm.peer_manager_mutex()
                .lock()
                .await
                .get_peer(&transport)
                .map(|peer| peer.id()),
            Some(new_id)
        );
        assert_eq!(
            nm.connections_per_ip().lock().await.get(&addr.ip()),
            Some(&1)
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_inbound_disconnect_does_not_decrement_outbound_diversity() {
        let nm = Arc::new(manager());
        let outbound: SocketAddr = "198.51.100.90:8333".parse().unwrap();
        let inbound: SocketAddr = "198.51.100.91:8333".parse().unwrap();
        let _rx = add_test_peer(&nm, outbound).await;
        nm.add_peer_diversity(outbound.ip()).await;
        let (peer, _inbound_rx) = crate::network::peer::Peer::pair_for_testing(inbound);
        nm.peer_manager_mutex()
            .lock()
            .await
            .add_peer(TransportAddr::Tcp(inbound), peer)
            .unwrap();
        nm.connections_per_ip().lock().await.insert(inbound.ip(), 1);
        nm.hold_inbound_ip_slot(TransportAddr::Tcp(inbound), inbound.ip())
            .await;

        let inbound_id = nm
            .peer_manager_mutex()
            .lock()
            .await
            .get_peer(&TransportAddr::Tcp(inbound))
            .unwrap()
            .id();
        handle_network_message(
            &nm,
            NetworkMessage::PeerDisconnectedConn {
                addr: TransportAddr::Tcp(inbound),
                peer_id: inbound_id,
            },
        )
        .await
        .unwrap();
        assert_eq!(
            nm.peer_diversity_for_test()
                .lock()
                .await
                .get(&outbound.ip()),
            Some(&1)
        );
        assert!(
            nm.connections_per_ip()
                .lock()
                .await
                .get(&inbound.ip())
                .is_none()
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn releasing_an_inbound_hold_twice_does_not_undercount() {
        let nm = manager();
        let addr: SocketAddr = "198.51.100.84:8333".parse().unwrap();
        let other: SocketAddr = "198.51.100.84:8334".parse().unwrap();
        nm.connections_per_ip().lock().await.insert(addr.ip(), 2);
        nm.hold_inbound_ip_slot(TransportAddr::Tcp(addr), addr.ip())
            .await;
        nm.hold_inbound_ip_slot(TransportAddr::Tcp(other), other.ip())
            .await;
        assert!(nm.release_inbound_ip_slot(&TransportAddr::Tcp(addr)).await);
        assert!(!nm.release_inbound_ip_slot(&TransportAddr::Tcp(addr)).await);
        assert_eq!(
            nm.connections_per_ip().lock().await.get(&addr.ip()),
            Some(&1)
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_outbound_disconnect_does_not_release_an_inbound_slot() {
        let nm = Arc::new(manager());
        let inbound: SocketAddr = "198.51.100.81:8333".parse().unwrap();
        let outbound: SocketAddr = "198.51.100.81:8334".parse().unwrap();
        nm.connections_per_ip().lock().await.insert(inbound.ip(), 1);
        nm.hold_inbound_ip_slot(TransportAddr::Tcp(inbound), inbound.ip())
            .await;
        let _rx = add_test_peer(&nm, outbound).await;

        assert!(nm.disconnect_peer(outbound).await);
        assert_eq!(
            nm.connections_per_ip().lock().await.get(&inbound.ip()),
            Some(&1)
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn many_requested_disconnects_keep_the_latest_suppressed() {
        let nm = Arc::new(manager());
        for port in 0..300u16 {
            nm.note_closed_on_request(SocketAddr::from(([198, 51, 100, 70], port)));
        }
        let latest = SocketAddr::from(([198, 51, 100, 70], 299));
        nm.peer_tx()
            .send(NetworkMessage::PeerDisconnected(TransportAddr::Tcp(latest)))
            .unwrap();
        nm.process_pending_messages().await.unwrap();
        assert!(!crate::network::peer_connections::dial_is_cooled(latest));
    }

    #[cfg(feature = "iroh")]
    #[tokio::test(flavor = "multi_thread")]
    async fn a_disconnected_iroh_peer_leaves_no_connection_state() {
        use crate::network::transport::PeerIdentity;
        for pending in [false, true] {
            let nm = manager();
            let endpoint = vec![7u8; 32];
            let transport = TransportAddr::Iroh(endpoint.clone());
            let other = TransportAddr::Iroh(vec![8u8; 32]);
            let id = PeerIdentity::Iroh(endpoint.clone());
            let sock = NetworkManager::iroh_dispatch_socket_for_test(&endpoint);
            let mapped: SocketAddr = "0.0.0.0:0".parse().unwrap();
            let kept: SocketAddr = "8.8.8.8:1".parse().unwrap();
            let _rx = {
                let (peer, rx) = crate::network::peer::Peer::pair_for_testing(mapped);
                nm.peer_manager_mutex()
                    .lock()
                    .await
                    .add_peer(transport.clone(), peer)
                    .unwrap();
                rx
            };
            nm.remember_handshake(&id).await;
            nm.note_message_rate(&id).await;
            nm.socket_to_transport()
                .lock()
                .await
                .extend([(mapped, transport.clone()), (kept, other)]);
            nm.peer_states()
                .write()
                .await
                .insert(sock, blvm_protocol::network::PeerState::new());
            nm.getaddr_responded.lock().unwrap().insert(sock);

            let peer_id = nm
                .peer_manager_mutex()
                .lock()
                .await
                .get_peer(&transport)
                .unwrap()
                .id();
            let event = NetworkMessage::PeerDisconnectedConn {
                addr: transport,
                peer_id,
            };
            if pending {
                nm.peer_tx().send(event).unwrap();
                nm.process_pending_messages().await.unwrap();
            } else {
                handle_network_message(&nm, event).await.unwrap();
            }
            assert!(!nm.handshake_known(&id).await);
            assert_eq!(nm.identity_rate_entries(&id, &id).await, 0);
            let map = nm.socket_to_transport().lock().await;
            assert_eq!(map.keys().collect::<Vec<_>>(), [&kept]);
            assert!(!nm.peer_states().read().await.contains_key(&sock));
            assert!(nm.getaddr_responded.lock().unwrap().is_empty());
        }
    }
}
