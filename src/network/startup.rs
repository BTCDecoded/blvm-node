//! Transport initialization and listener startup for NetworkManager.
//!
//! Handles Quinn/Iroh transport init, TCP/Quinn/Iroh listener setup,
//! and connection accept loops with DoS protection.

use crate::network::NetworkMessage;
use crate::network::network_manager::NetworkManager;
use crate::network::peer;
use crate::network::transport::{Transport, TransportAddr, TransportListener};
use crate::utils::current_timestamp;
use anyhow::Result;
use std::net::SocketAddr;
use std::sync::Arc;
use tracing::{error, info, warn};

/// Initialize Quinn transport if enabled and store in NetworkManager
#[cfg(feature = "quinn")]
pub(crate) async fn init_quinn_transport(nm: &NetworkManager) -> Result<()> {
    use crate::network::transport::TransportPreference;

    if !nm.transport_preference().allows_quinn() {
        return Ok(());
    }
    let max_msg_len = nm.protocol_limits().max_protocol_message_length;
    match crate::network::quinn_transport::QuinnTransport::with_max_message_length(max_msg_len) {
        Ok(quinn) => {
            if let Ok(mut guard) = nm.quinn_transport().lock() {
                *guard = Some(Arc::new(quinn));
            }
            info!("Quinn transport initialized");
        }
        Err(e) => {
            warn!("Failed to initialize Quinn transport: {}", e);
            if nm.transport_preference() == TransportPreference::QUINN_ONLY {
                return Err(anyhow::anyhow!("Quinn-only mode requires Quinn transport"));
            }
        }
    }
    Ok(())
}

/// Initialize Iroh transport if enabled and store in NetworkManager
#[cfg(feature = "iroh")]
pub(crate) async fn init_iroh_transport(nm: &NetworkManager) -> Result<()> {
    use crate::network::transport::TransportPreference;

    if !nm.transport_preference().allows_iroh() {
        return Ok(());
    }
    let max_msg_len = nm.protocol_limits().max_protocol_message_length;
    match crate::network::iroh_transport::IrohTransport::with_max_message_length(max_msg_len).await
    {
        Ok(iroh) => {
            if let Ok(mut guard) = nm.iroh_transport().lock() {
                *guard = Some(std::sync::Arc::new(iroh));
            }
            info!("Iroh transport initialized");
        }
        Err(e) => {
            warn!("Failed to initialize Iroh transport: {}", e);
            if nm.transport_preference() == TransportPreference::IROH_ONLY {
                return Err(anyhow::anyhow!("Iroh-only mode requires Iroh transport"));
            }
        }
    }
    Ok(())
}

/// Start TCP listener and accept loop
pub(crate) async fn start_tcp_listener(nm: &NetworkManager, listen_addr: SocketAddr) -> Result<()> {
    use crate::network::transport::TransportPreference;

    if !nm.transport_preference().allows_tcp() {
        return Ok(());
    }

    let mut tcp_listener = nm.tcp_transport().listen(listen_addr).await?;
    info!("TCP listener started on {}", listen_addr);

    let peer_tx = nm.peer_tx().clone();
    let dos_protection = Arc::clone(nm.dos_protection());
    let peer_manager_clone = Arc::clone(nm.peer_manager_mutex());
    let ban_list = Arc::clone(nm.ban_list());
    let max_message_length = nm.protocol_limits().max_protocol_message_length;
    let ping_timeout_secs = nm.background_task_config().ping_timeout_secs;
    let inbound_slots = Arc::clone(nm.connections_per_ip());
    let inbound_holds = Arc::clone(nm.inbound_ip_holds());

    tokio::spawn(async move {
        loop {
            match tcp_listener.accept_stream().await {
                Ok((stream, socket_addr)) => {
                    info!("New TCP connection from {:?}", socket_addr);

                    let ip = socket_addr.ip();
                    {
                        let bans = ban_list.read().await;
                        if bans
                            .get(&std::net::SocketAddr::new(ip, 0))
                            .is_some_and(|&until| {
                                until == u64::MAX || crate::utils::current_timestamp() < until
                            })
                        {
                            warn!("Rejecting banned inbound connection from {}", socket_addr);
                            drop(stream);
                            continue;
                        }
                    }
                    if !dos_protection.check_connection(ip).await {
                        warn!(
                            "Connection rate limit exceeded for IP {}, rejecting connection",
                            ip
                        );
                        if dos_protection.should_auto_ban(ip).await {
                            warn!(
                                "Auto-banning IP {} for repeated connection rate violations",
                                ip
                            );
                            let ban_duration = dos_protection.ban_duration_seconds();
                            let unban_timestamp = crate::utils::current_timestamp() + ban_duration;
                            let mut ban_list_guard = ban_list.write().await;
                            ban_list_guard.insert(
                                std::net::SocketAddr::new(socket_addr.ip(), 0),
                                unban_timestamp,
                            );
                            dos_protection.forget_connection_violation(ip).await;
                        }
                        drop(stream);
                        continue;
                    }

                    if !reserve_inbound_ip(&inbound_slots, ip).await {
                        warn!(
                            "Per-IP inbound cap reached for {}, rejecting connection",
                            ip
                        );
                        drop(stream);
                        continue;
                    }
                    let transport_addr_tcp = TransportAddr::Tcp(socket_addr);
                    inbound_holds.lock().await.insert(
                        transport_addr_tcp.clone(),
                        crate::network::network_manager::InboundIpHold { ip, peer_id: None },
                    );

                    let (current_connections, inbound_allowed, evicted_victim) = {
                        let mut pm = peer_manager_clone.lock().await;
                        let count = pm.peer_count();
                        if pm.can_accept_inbound() {
                            (count, true, None)
                        } else if let Some(victim) = pm.select_inbound_eviction_candidate() {
                            let victim_id = pm.get_peer(&victim).map(|peer| peer.id());
                            if let Some(peer) = pm.get_peer_mut(&victim) {
                                peer.shutdown_connection();
                            }
                            pm.remove_peer(&victim);
                            (pm.peer_count(), true, Some((victim, victim_id)))
                        } else {
                            (count, false, None)
                        }
                    };
                    if let Some((victim, victim_id)) = evicted_victim {
                        info!(
                            "Inbound table full: evicted inbound peer {:?} to accept {}",
                            victim, socket_addr
                        );
                        let _ = peer_tx.send(peer::disconnect_notice(&victim, victim_id));
                    }
                    if !inbound_allowed
                        || !dos_protection
                            .check_active_connections(current_connections)
                            .await
                    {
                        warn!(
                            "Inbound connection limit reached (active: {}), rejecting connection from {}",
                            current_connections, socket_addr
                        );
                        release_inbound_hold(&inbound_holds, &inbound_slots, &transport_addr_tcp)
                            .await;
                        drop(stream);
                        continue;
                    }
                    let _ = peer_tx.send(NetworkMessage::PeerConnected(transport_addr_tcp.clone()));

                    let peer_tx_clone = peer_tx.clone();
                    let peer_manager_for_peer = Arc::clone(&peer_manager_clone);
                    let inbound_holds_for_peer = Arc::clone(&inbound_holds);
                    let transport_addr_for_peer = transport_addr_tcp;
                    tokio::spawn(async move {
                        #[cfg(feature = "bip324")]
                        let mut stream = stream;
                        #[cfg(feature = "bip324")]
                        match super::v2_negotiation::handshake_if_offered(
                            &mut stream,
                            false,
                            super::protocol::ACTIVE_MAGIC
                                .load(std::sync::atomic::Ordering::Relaxed)
                                .to_le_bytes(),
                            &[],
                            &[],
                        )
                        .await
                        {
                            Ok(Some(session)) => {
                                let mut peer = peer::Peer::from_tcp_stream_v2(
                                    stream,
                                    socket_addr,
                                    peer_tx_clone.clone(),
                                    max_message_length,
                                    session,
                                );
                                peer.set_ping_timeout_seconds(ping_timeout_secs);
                                let peer_id = peer.id();
                                let added = {
                                    let mut pm = peer_manager_for_peer.lock().await;
                                    pm.add_peer(transport_addr_for_peer.clone(), peer)
                                };
                                if let Err(e) = added {
                                    warn!("Failed to add peer {}: {}", socket_addr, e);
                                    let _ = peer_tx_clone.send(peer::disconnect_notice(
                                        &transport_addr_for_peer,
                                        Some(peer_id),
                                    ));
                                } else if let Some(hold) = inbound_holds_for_peer
                                    .lock()
                                    .await
                                    .get_mut(&transport_addr_for_peer)
                                {
                                    hold.peer_id = Some(peer_id);
                                }
                                return;
                            }
                            Ok(None) => {}
                            Err(e) => {
                                warn!("v2 handshake failed for {}: {}", socket_addr, e);
                                let _ = peer_tx_clone.send(NetworkMessage::PeerDisconnected(
                                    transport_addr_for_peer.clone(),
                                ));
                                return;
                            }
                        }
                        let mut peer = peer::Peer::from_tcp_stream_split(
                            stream,
                            socket_addr,
                            peer_tx_clone.clone(),
                            max_message_length,
                        );
                        peer.set_ping_timeout_seconds(ping_timeout_secs);

                        let peer_id = peer.id();
                        let added = {
                            let mut pm = peer_manager_for_peer.lock().await;
                            pm.add_peer(transport_addr_for_peer.clone(), peer)
                        };
                        if let Err(e) = added {
                            warn!("Failed to add peer {}: {}", socket_addr, e);
                            let _ = peer_tx_clone.send(peer::disconnect_notice(
                                &transport_addr_for_peer,
                                Some(peer_id),
                            ));
                            return;
                        }
                        if let Some(hold) = inbound_holds_for_peer
                            .lock()
                            .await
                            .get_mut(&transport_addr_for_peer)
                        {
                            hold.peer_id = Some(peer_id);
                        }
                        info!(
                            "Successfully added peer {} (transport: {:?})",
                            socket_addr, transport_addr_for_peer
                        );
                    });
                }
                Err(e) => {
                    error!("Failed to accept TCP connection: {}", e);
                }
            }
        }
    });

    Ok(())
}

/// Start Quinn listener if available
#[cfg(feature = "quinn")]
pub(crate) async fn start_quinn_listener(
    nm: &NetworkManager,
    listen_addr: SocketAddr,
) -> Result<()> {
    let quinn_transport = nm
        .quinn_transport()
        .lock()
        .ok()
        .and_then(|g| g.as_ref().cloned());

    let Some(quinn_transport) = quinn_transport else {
        return Ok(());
    };

    match quinn_transport.listen(listen_addr).await {
        Ok(mut quinn_listener) => {
            info!("Quinn listener started on {}", listen_addr);
            let peer_tx = nm.peer_tx().clone();
            let peer_manager = Arc::clone(nm.peer_manager_mutex());
            let dos_protection = Arc::clone(nm.dos_protection());
            let ban_list = Arc::clone(nm.ban_list());
            let inbound_slots = Arc::clone(nm.connections_per_ip());
            let inbound_holds = Arc::clone(nm.inbound_ip_holds());

            tokio::spawn(async move {
                loop {
                    match quinn_listener.accept().await {
                        Ok((conn, addr)) => {
                            info!("New Quinn connection from {:?}", addr);
                            let socket_addr = match addr {
                                TransportAddr::Quinn(addr) => addr,
                                _ => {
                                    error!("Invalid transport address for Quinn");
                                    continue;
                                }
                            };

                            let ip = socket_addr.ip();
                            {
                                let bans = ban_list.read().await;
                                if bans.get(&std::net::SocketAddr::new(ip, 0)).is_some_and(
                                    |&until| {
                                        until == u64::MAX
                                            || crate::utils::current_timestamp() < until
                                    },
                                ) {
                                    warn!(
                                        "Rejecting banned inbound Quinn connection from {}",
                                        socket_addr
                                    );
                                    continue;
                                }
                            }
                            if !dos_protection.check_connection(ip).await {
                                warn!(
                                    "Connection rate limit exceeded for IP {}, rejecting Quinn connection",
                                    ip
                                );
                                if dos_protection.should_auto_ban(ip).await {
                                    warn!(
                                        "Auto-banning IP {} for repeated connection rate violations",
                                        ip
                                    );
                                    let ban_duration = dos_protection.ban_duration_seconds();
                                    let unban_timestamp = current_timestamp() + ban_duration;
                                    let mut ban_list_guard = ban_list.write().await;
                                    ban_list_guard.insert(
                                        std::net::SocketAddr::new(socket_addr.ip(), 0),
                                        unban_timestamp,
                                    );
                                    dos_protection.forget_connection_violation(ip).await;
                                }
                                drop(conn);
                                continue;
                            }

                            if !reserve_inbound_ip(&inbound_slots, ip).await {
                                warn!(
                                    "Per-IP inbound cap reached for {}, rejecting Quinn connection",
                                    ip
                                );
                                drop(conn);
                                continue;
                            }
                            let quinn_transport_addr = TransportAddr::Quinn(socket_addr);
                            inbound_holds.lock().await.insert(
                                quinn_transport_addr.clone(),
                                crate::network::network_manager::InboundIpHold {
                                    ip,
                                    peer_id: None,
                                },
                            );

                            let current_connections = {
                                let pm = peer_manager.lock().await;
                                pm.peer_count()
                            };
                            if !dos_protection
                                .check_active_connections(current_connections)
                                .await
                            {
                                warn!(
                                    "Active connection limit exceeded, rejecting Quinn connection from {}",
                                    socket_addr
                                );
                                release_inbound_hold(
                                    &inbound_holds,
                                    &inbound_slots,
                                    &quinn_transport_addr,
                                )
                                .await;
                                drop(conn);
                                continue;
                            }
                            let _ = peer_tx
                                .send(NetworkMessage::PeerConnected(quinn_transport_addr.clone()));

                            let peer_tx_clone = peer_tx.clone();
                            let peer_manager_clone = Arc::clone(&peer_manager);
                            let inbound_holds_for_peer = Arc::clone(&inbound_holds);
                            tokio::spawn(async move {
                                let quinn_addr = TransportAddr::Quinn(socket_addr);
                                let quinn_addr_clone = quinn_addr.clone();
                                let peer = peer::Peer::from_transport_connection(
                                    conn,
                                    socket_addr,
                                    quinn_addr,
                                    peer_tx_clone.clone(),
                                );

                                let peer_id = peer.id();
                                let added = {
                                    let mut pm = peer_manager_clone.lock().await;
                                    pm.add_peer(quinn_addr_clone.clone(), peer)
                                };
                                if let Err(e) = added {
                                    warn!("Failed to add Quinn peer {}: {}", socket_addr, e);
                                    let _ = peer_tx_clone.send(peer::disconnect_notice(
                                        &quinn_addr_clone,
                                        Some(peer_id),
                                    ));
                                    return;
                                }
                                if let Some(hold) = inbound_holds_for_peer
                                    .lock()
                                    .await
                                    .get_mut(&quinn_addr_clone)
                                {
                                    hold.peer_id = Some(peer_id);
                                }
                                info!("Successfully added Quinn peer {}", socket_addr);
                            });
                        }
                        Err(e) => {
                            warn!("Failed to accept Quinn connection (continuing): {}", e);
                        }
                    }
                }
            });
        }
        Err(e) => {
            warn!(
                "Failed to start Quinn listener (graceful degradation): {}",
                e
            );
        }
    }

    Ok(())
}

/// Start Iroh listener if available
#[cfg(feature = "iroh")]
pub(crate) async fn start_iroh_listener(
    nm: &NetworkManager,
    listen_addr: SocketAddr,
) -> Result<()> {
    let transport = {
        let guard = match nm.iroh_transport().lock() {
            Ok(g) => g,
            Err(_) => return Ok(()),
        };
        match guard.as_ref() {
            Some(t) => std::sync::Arc::clone(t),
            None => return Ok(()),
        }
    };
    let listen_result = transport.listen(listen_addr).await;

    let mut iroh_listener = match listen_result {
        Ok(l) => l,
        Err(e) => {
            warn!(
                "Failed to start Iroh listener (graceful degradation): {}",
                e
            );
            return Ok(());
        }
    };

    info!("Iroh listener started on {}", listen_addr);
    let peer_tx = nm.peer_tx().clone();
    let peer_manager = Arc::clone(nm.peer_manager_mutex());
    let dos_protection = Arc::clone(nm.dos_protection());
    let address_database = Arc::clone(nm.address_database());
    let socket_to_transport = Arc::clone(nm.socket_to_transport());
    let inbound_slots = IrohSlotCounts::default();
    #[cfg(feature = "iroh")]
    let iroh_bans = Arc::clone(nm.iroh_bans());

    tokio::spawn(async move {
        loop {
            match iroh_listener.accept().await {
                Ok((conn, addr)) => {
                    info!("New Iroh connection from {:?}", addr);
                    let iroh_addr = match &addr {
                        TransportAddr::Iroh(key) => {
                            if key.len() != 32 {
                                warn!("Invalid Iroh public key length {}", key.len());
                                continue;
                            }
                            addr.clone()
                        }
                        _ => {
                            error!("Invalid transport address for Iroh");
                            continue;
                        }
                    };

                    if let TransportAddr::Iroh(key) = &iroh_addr {
                        let bans = iroh_bans.read().await;
                        if bans.contains_key(key) {
                            warn!("Rejecting banned inbound Iroh connection");
                            drop(conn);
                            continue;
                        }
                    }

                    let (current_connections, inbound_allowed) = {
                        let pm = peer_manager.lock().await;
                        (pm.peer_count(), pm.can_accept_inbound())
                    };
                    if !inbound_allowed
                        || !dos_protection
                            .check_active_connections(current_connections)
                            .await
                    {
                        warn!("Active connection limit exceeded, rejecting Iroh connection");
                        drop(conn);
                        continue;
                    }

                    // Per-node-ID rate limit for Iroh (no real IP; derive a synthetic
                    // IP from the leading key bytes — same approach as the placeholder addr).
                    let iroh_synthetic_ip: std::net::IpAddr = match &iroh_addr {
                        TransportAddr::Iroh(key) if key.len() >= 4 => std::net::IpAddr::V4(
                            std::net::Ipv4Addr::new(key[0], key[1], key[2], key[3]),
                        ),
                        _ => std::net::IpAddr::V4(std::net::Ipv4Addr::UNSPECIFIED),
                    };
                    if !dos_protection.check_connection(iroh_synthetic_ip).await {
                        warn!(
                            "Iroh connection rate limit exceeded for node {:?}",
                            iroh_addr
                        );
                        drop(conn);
                        continue;
                    }
                    let Some(slot) = IrohInboundSlot::reserve(&inbound_slots, iroh_synthetic_ip)
                    else {
                        warn!(
                            "Per-identity inbound cap reached for {:?}, rejecting Iroh connection",
                            iroh_addr
                        );
                        drop(conn);
                        continue;
                    };

                    let _ = peer_tx.send(NetworkMessage::PeerConnected(iroh_addr.clone()));

                    let peer_tx_clone = peer_tx.clone();
                    let peer_manager_clone = Arc::clone(&peer_manager);
                    let iroh_addr_clone = iroh_addr.clone();
                    let socket_to_transport_clone = Arc::clone(&socket_to_transport);
                    let address_database_clone = Arc::clone(&address_database);
                    tokio::spawn(async move {
                        let placeholder_socket =
                            if let TransportAddr::Iroh(ref key) = iroh_addr_clone {
                                let ip_bytes = if key.len() >= 4 {
                                    [key[0], key[1], key[2], key[3]]
                                } else {
                                    [0, 0, 0, 0]
                                };
                                let port = if key.len() >= 6 {
                                    u16::from_be_bytes([key[key.len() - 2], key[key.len() - 1]])
                                } else {
                                    0
                                };
                                std::net::SocketAddr::from((ip_bytes, port))
                            } else {
                                std::net::SocketAddr::from(([0, 0, 0, 0], 0))
                            };

                        let peer = peer::Peer::from_transport_connection(
                            conn,
                            placeholder_socket,
                            iroh_addr_clone.clone(),
                            peer_tx_clone.clone(),
                        );

                        let peer_id = peer.id();
                        let mut pm = peer_manager_clone.lock().await;
                        if let Err(e) = pm.add_iroh_inbound(iroh_addr_clone.clone(), peer, slot) {
                            warn!("Failed to add Iroh peer: {}", e);
                            let _ = peer_tx_clone
                                .send(peer::disconnect_notice(&iroh_addr_clone, Some(peer_id)));
                            return;
                        }
                        drop(pm);

                        socket_to_transport_clone
                            .lock()
                            .await
                            .insert(placeholder_socket, iroh_addr_clone.clone());

                        if let TransportAddr::Iroh(ref node_id_bytes) = iroh_addr_clone
                            && node_id_bytes.len() == 32
                        {
                            use iroh::PublicKey;
                            let mut key_array = [0u8; 32];
                            key_array.copy_from_slice(node_id_bytes);
                            if let Ok(public_key) = PublicKey::from_bytes(&key_array) {
                                let address_db_clone = address_database_clone.clone();
                                tokio::spawn(async move {
                                    let mut db = address_db_clone.write().await;
                                    db.add_iroh_address(public_key, 0);
                                });
                            }
                        }

                        info!(
                            "Successfully added Iroh peer (transport: {:?})",
                            iroh_addr_clone
                        );
                    });
                }
                Err(e) => {
                    warn!("Failed to accept Iroh connection (continuing): {}", e);
                }
            }
        }
    });

    Ok(())
}

const INBOUND_CONNECTIONS_PER_IP: usize = 3;

/// Drop an inbound reservation that never became a live peer.
async fn release_inbound_hold(
    holds: &Arc<
        tokio::sync::Mutex<
            std::collections::HashMap<
                TransportAddr,
                crate::network::network_manager::InboundIpHold,
            >,
        >,
    >,
    slots: &Arc<tokio::sync::Mutex<std::collections::HashMap<std::net::IpAddr, usize>>>,
    addr: &TransportAddr,
) {
    let Some(hold) = holds.lock().await.remove(addr) else {
        return;
    };
    let mut per_ip = slots.lock().await;
    if let Some(count) = per_ip.get_mut(&hold.ip) {
        if *count <= 1 {
            per_ip.remove(&hold.ip);
        } else {
            *count -= 1;
        }
    }
}

/// TCP inbound accept reserves a slot for this exact IP. A count of 3 refuses.
async fn reserve_inbound_ip(
    slots: &Arc<tokio::sync::Mutex<std::collections::HashMap<std::net::IpAddr, usize>>>,
    ip: std::net::IpAddr,
) -> bool {
    let mut per_ip = slots.lock().await;
    let count = per_ip.get(&ip).copied().unwrap_or(0);
    if count >= INBOUND_CONNECTIONS_PER_IP {
        return false;
    }
    *per_ip.entry(ip).or_insert(0) += 1;
    true
}

#[cfg(feature = "iroh")]
type IrohSlotCounts = Arc<std::sync::Mutex<std::collections::HashMap<std::net::IpAddr, usize>>>;

/// One inbound Iroh connection's share of its identity's cap, returned on drop.
#[cfg(feature = "iroh")]
pub(crate) struct IrohInboundSlot {
    counts: IrohSlotCounts,
    key: std::net::IpAddr,
}

#[cfg(feature = "iroh")]
impl IrohInboundSlot {
    fn reserve(counts: &IrohSlotCounts, key: std::net::IpAddr) -> Option<Self> {
        let mut held = counts.lock().unwrap_or_else(|e| e.into_inner());
        let count = held.entry(key).or_insert(0);
        if *count >= INBOUND_CONNECTIONS_PER_IP {
            return None;
        }
        *count += 1;
        Some(Self {
            counts: Arc::clone(counts),
            key,
        })
    }
}

#[cfg(feature = "iroh")]
impl Drop for IrohInboundSlot {
    fn drop(&mut self) {
        let mut held = self.counts.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(count) = held.get_mut(&self.key) {
            *count -= 1;
            if *count == 0 {
                held.remove(&self.key);
            }
        }
    }
}

#[cfg(test)]
mod inbound_accept_order_tests {
    #[test]
    fn tcp_accept_reserves_the_ip_slot_before_evicting() {
        let src = include_str!("startup.rs");
        let body = src
            .split("pub(crate) async fn start_tcp_listener")
            .nth(1)
            .expect("start_tcp_listener");
        let body = body
            .split("pub(crate) async fn start_quinn_listener")
            .next()
            .unwrap();
        let reserve = body
            .find("reserve_inbound_ip")
            .expect("TCP accept must reserve the per-IP slot");
        let evict = body
            .find("select_inbound_eviction_candidate")
            .expect("TCP accept still evicts when the table is full");
        assert!(
            reserve < evict,
            "per-IP cap must be checked before an inbound peer is evicted"
        );
        let hold = body
            .find("peer_id: None")
            .expect("TCP accept must insert an unbound inbound hold");
        let reject = body
            .find("release_inbound_hold")
            .expect("TCP accept must release the hold on a later reject");
        assert!(reserve < hold, "the hold must be inserted at reserve time");
        assert!(hold < evict, "the hold must exist before eviction");
        assert!(
            evict < reject,
            "a later reject must release the reserved hold"
        );
    }

    #[cfg(feature = "quinn")]
    #[test]
    fn quinn_accept_reserves_the_ip_slot_before_a_later_reject() {
        let src = include_str!("startup.rs");
        let body = src
            .split("pub(crate) async fn start_quinn_listener")
            .nth(1)
            .expect("start_quinn_listener");
        let body = body
            .split("pub(crate) async fn start_iroh_listener")
            .next()
            .unwrap_or(body);
        let reserve = body
            .find("reserve_inbound_ip")
            .expect("Quinn accept must reserve the per-IP slot");
        let hold = body
            .find("peer_id: None")
            .expect("Quinn accept must insert an unbound inbound hold");
        let reject = body
            .find("release_inbound_hold")
            .expect("Quinn accept must release the hold on a later reject");
        assert!(reserve < hold, "the hold must be inserted at reserve time");
        assert!(
            hold < reject,
            "a later reject must release the reserved hold"
        );
    }
}

#[cfg(all(test, feature = "iroh"))]
mod tests {
    use super::*;
    use crate::network::peer_manager::PeerManager;

    fn iroh(tag: u8) -> TransportAddr {
        TransportAddr::Iroh(vec![tag; 32])
    }

    fn conn() -> peer::Peer {
        peer::Peer::new_for_testing("0.0.0.0:0".parse().unwrap())
    }

    #[tokio::test]
    async fn an_iroh_slot_is_returned_with_its_connection() {
        let counts = IrohSlotCounts::default();
        let key = std::net::IpAddr::from([1, 2, 3, 4]);
        let mut pm = PeerManager::new(10);
        for _ in 0..10 {
            let slot = IrohInboundSlot::reserve(&counts, key).unwrap();
            pm.add_iroh_inbound(iroh(1), conn(), slot).unwrap();
            pm.remove_peer(&iroh(1));
            assert!(counts.lock().unwrap().is_empty());
        }

        // A replaced connection returns its slot.
        for _ in 0..5 {
            let slot = IrohInboundSlot::reserve(&counts, key).unwrap();
            pm.add_iroh_inbound(iroh(1), conn(), slot).unwrap();
        }
        let slot = IrohInboundSlot::reserve(&counts, key).unwrap();
        pm.add_iroh_inbound(iroh(2), conn(), slot).unwrap();
        pm.add_peer(iroh(1), conn()).unwrap();
        // Removing an outbound peer or a second removal frees nothing else.
        pm.remove_peer(&iroh(1));
        pm.remove_peer(&iroh(2));
        pm.remove_peer(&iroh(2));
        assert!(counts.lock().unwrap().is_empty());

        let held: Vec<_> = (0..INBOUND_CONNECTIONS_PER_IP)
            .map(|_| IrohInboundSlot::reserve(&counts, key).unwrap())
            .collect();
        assert!(IrohInboundSlot::reserve(&counts, key).is_none());
        assert!(IrohInboundSlot::reserve(&counts, [5, 6, 7, 8].into()).is_some());
        drop(held);

        let mut full = PeerManager::new(0);
        let slot = IrohInboundSlot::reserve(&counts, key).unwrap();
        assert!(full.add_iroh_inbound(iroh(1), conn(), slot).is_err());
        assert!(counts.lock().unwrap().is_empty());
    }
}
