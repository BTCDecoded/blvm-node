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
#[cfg(feature = "quinn")]
use std::time::Duration;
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

                    let Some(inbound_slot) = InboundIpSlot::reserve(&inbound_slots, ip) else {
                        warn!(
                            "Per-IP inbound cap reached for {}, rejecting connection",
                            ip
                        );
                        drop(stream);
                        continue;
                    };
                    let transport_addr_tcp = TransportAddr::Tcp(socket_addr);

                    let (current_connections, inbound_allowed, evicted_victim, peer_slot) = {
                        let mut pm = peer_manager_clone.lock().await;
                        let count = pm.peer_count();
                        let (allowed, victim) = pm.admit_inbound();
                        let slot =
                            allowed.then(|| InboundPeerSlot::hold(Arc::clone(&peer_manager_clone)));
                        (count, allowed, victim, slot)
                    };
                    if let Some(victim) = evicted_victim {
                        info!(
                            "Inbound table full: evicted inbound peer {:?} to accept {}",
                            victim, socket_addr
                        );
                        let _ = peer_tx.send(NetworkMessage::PeerDisconnected(victim));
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
                        drop(peer_slot);
                        drop(stream);
                        continue;
                    }
                    let Some(peer_slot) = peer_slot else {
                        drop(stream);
                        continue;
                    };
                    let _ = peer_tx.send(NetworkMessage::PeerConnected(transport_addr_tcp.clone()));

                    let peer_tx_clone = peer_tx.clone();
                    let peer_manager_for_peer = Arc::clone(&peer_manager_clone);
                    let transport_addr_for_peer = transport_addr_tcp;
                    tokio::spawn(async move {
                        let inbound_slot = inbound_slot;
                        let peer_slot = peer_slot;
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
                                peer.set_inbound_slot(inbound_slot);
                                let mut pm = peer_manager_for_peer.lock().await;
                                if let Err(e) =
                                    pm.add_inbound_peer(transport_addr_for_peer.clone(), peer)
                                {
                                    warn!("Failed to add peer {}: {}", socket_addr, e);
                                    let _ = peer_tx_clone.send(NetworkMessage::PeerDisconnected(
                                        transport_addr_for_peer.clone(),
                                    ));
                                } else {
                                    peer_slot.consume();
                                }
                                return;
                            }
                            Ok(None) => {}
                            Err(e) => {
                                warn!("v2 handshake failed for {}: {}", socket_addr, e);
                                drop(inbound_slot);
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
                        peer.set_inbound_slot(inbound_slot);

                        let mut pm = peer_manager_for_peer.lock().await;
                        if let Err(e) = pm.add_inbound_peer(transport_addr_for_peer.clone(), peer) {
                            warn!("Failed to add peer {}: {}", socket_addr, e);
                            let _ = peer_tx_clone.send(NetworkMessage::PeerDisconnected(
                                transport_addr_for_peer.clone(),
                            ));
                            return;
                        }
                        peer_slot.consume();
                        info!(
                            "Successfully added peer {} (transport: {:?})",
                            socket_addr, transport_addr_for_peer
                        );
                        drop(pm);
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

            tokio::spawn(async move {
                loop {
                    let incoming = match quinn_listener.next_incoming().await {
                        Ok(incoming) => incoming,
                        Err(e) => {
                            warn!("Failed to accept Quinn connection (continuing): {}", e);
                            continue;
                        }
                    };
                    let max_message_length = quinn_listener.max_message_length();
                    let peer_tx = peer_tx.clone();
                    let peer_manager = Arc::clone(&peer_manager);
                    let dos_protection = Arc::clone(&dos_protection);
                    let ban_list = Arc::clone(&ban_list);
                    let inbound_slots = Arc::clone(&inbound_slots);
                    tokio::spawn(async move {
                        let accepted = tokio::time::timeout(
                            Duration::from_secs(10),
                            crate::network::quinn_transport::QuinnListener::finish_handshake(
                                incoming,
                                max_message_length,
                            ),
                        )
                        .await;
                        let (conn, addr) = match accepted {
                            Ok(Ok(pair)) => pair,
                            Ok(Err(e)) => {
                                warn!("Failed to accept Quinn connection (continuing): {}", e);
                                return;
                            }
                            Err(_) => {
                                warn!("Quinn handshake timed out");
                                return;
                            }
                        };
                        info!("New Quinn connection from {:?}", addr);
                        let socket_addr = match addr {
                            TransportAddr::Quinn(addr) => addr,
                            _ => {
                                error!("Invalid transport address for Quinn");
                                return;
                            }
                        };

                        let ip = socket_addr.ip();
                        {
                            let bans = ban_list.read().await;
                            if bans
                                .get(&std::net::SocketAddr::new(ip, 0))
                                .is_some_and(|&until| {
                                    until == u64::MAX || crate::utils::current_timestamp() < until
                                })
                            {
                                warn!(
                                    "Rejecting banned inbound Quinn connection from {}",
                                    socket_addr
                                );
                                return;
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
                            return;
                        }

                        let Some(inbound_slot) = InboundIpSlot::reserve(&inbound_slots, ip) else {
                            warn!(
                                "Per-IP inbound cap reached for {}, rejecting Quinn connection",
                                ip
                            );
                            drop(conn);
                            return;
                        };
                        let quinn_transport_addr = TransportAddr::Quinn(socket_addr);

                        let (current_connections, inbound_allowed, evicted_victim, peer_slot) = {
                            let mut pm = peer_manager.lock().await;
                            let count = pm.peer_count();
                            let (allowed, victim) = pm.admit_inbound();
                            let slot =
                                allowed.then(|| InboundPeerSlot::hold(Arc::clone(&peer_manager)));
                            (count, allowed, victim, slot)
                        };
                        if let Some(victim) = evicted_victim {
                            info!(
                                "Inbound table full: evicted inbound peer {:?} to accept Quinn {}",
                                victim, socket_addr
                            );
                            let _ = peer_tx.send(NetworkMessage::PeerDisconnected(victim));
                        }
                        if !inbound_allowed
                            || !dos_protection
                                .check_active_connections(current_connections)
                                .await
                        {
                            warn!(
                                "Active connection limit exceeded, rejecting Quinn connection from {}",
                                socket_addr
                            );
                            drop(peer_slot);
                            drop(conn);
                            return;
                        }
                        let Some(peer_slot) = peer_slot else {
                            drop(conn);
                            return;
                        };
                        let _ = peer_tx
                            .send(NetworkMessage::PeerConnected(quinn_transport_addr.clone()));

                        let peer_tx_clone = peer_tx.clone();
                        let peer_manager_clone = Arc::clone(&peer_manager);
                        tokio::spawn(async move {
                            let peer_slot = peer_slot;
                            let quinn_addr = TransportAddr::Quinn(socket_addr);
                            let quinn_addr_clone = quinn_addr.clone();
                            let mut peer = peer::Peer::from_transport_connection(
                                conn,
                                socket_addr,
                                quinn_addr,
                                peer_tx_clone.clone(),
                            );
                            peer.set_inbound_slot(inbound_slot);

                            let mut pm = peer_manager_clone.lock().await;
                            if let Err(e) = pm.add_inbound_peer(quinn_addr_clone.clone(), peer) {
                                warn!("Failed to add Quinn peer {}: {}", socket_addr, e);
                                let _ = peer_tx_clone.send(NetworkMessage::PeerDisconnected(
                                    quinn_addr_clone.clone(),
                                ));
                                return;
                            }
                            peer_slot.consume();
                            info!("Successfully added Quinn peer {}", socket_addr);
                            drop(pm);
                        });
                    });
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
    let iroh_global_admit = IrohGlobalAdmit::new();
    let iroh_identity_admit = IrohIdentityAdmit::new();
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

                    let (current_connections, inbound_allowed, evicted_victim, peer_slot) = {
                        let mut pm = peer_manager.lock().await;
                        let count = pm.peer_count();
                        let (allowed, victim) = pm.admit_inbound();
                        let slot =
                            allowed.then(|| InboundPeerSlot::hold(Arc::clone(&peer_manager)));
                        (count, allowed, victim, slot)
                    };
                    if let Some(victim) = evicted_victim {
                        info!(
                            "Inbound table full: evicted inbound peer {:?} to accept Iroh",
                            victim
                        );
                        let _ = peer_tx.send(NetworkMessage::PeerDisconnected(victim));
                    }
                    if !inbound_allowed
                        || !dos_protection
                            .check_active_connections(current_connections)
                            .await
                    {
                        warn!("Active connection limit exceeded, rejecting Iroh connection");
                        drop(peer_slot);
                        drop(conn);
                        continue;
                    }
                    let Some(peer_slot) = peer_slot else {
                        drop(conn);
                        continue;
                    };

                    if !iroh_global_admit.allow() {
                        warn!("Iroh inbound admission rate limit exceeded");
                        drop(peer_slot);
                        drop(conn);
                        continue;
                    }
                    let node_id = match &iroh_addr {
                        TransportAddr::Iroh(key) => key.clone(),
                        _ => Vec::new(),
                    };
                    if !iroh_identity_admit.allow(&node_id) {
                        warn!(
                            "Iroh connection rate limit exceeded for node {:?}",
                            iroh_addr
                        );
                        drop(peer_slot);
                        drop(conn);
                        continue;
                    }
                    let Some(slot) = IrohInboundSlot::reserve(&inbound_slots, node_id) else {
                        warn!(
                            "Per-identity inbound cap reached for {:?}, rejecting Iroh connection",
                            iroh_addr
                        );
                        drop(peer_slot);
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
                        let peer_slot = peer_slot;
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

                        let mut pm = peer_manager_clone.lock().await;
                        if let Err(e) = pm.add_iroh_inbound(iroh_addr_clone.clone(), peer, slot) {
                            warn!("Failed to add Iroh peer: {}", e);
                            let _ = peer_tx_clone
                                .send(NetworkMessage::PeerDisconnected(iroh_addr_clone.clone()));
                            return;
                        }
                        peer_slot.consume();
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
/// Global Iroh inbound accepts allowed in [`IROH_ADMIT_WINDOW`]. Independent of node id.
#[cfg(feature = "iroh")]
const IROH_GLOBAL_INBOUND_PER_WINDOW: usize = 30;
#[cfg(feature = "iroh")]
const IROH_IDENTITY_INBOUND_PER_WINDOW: usize = 10;
#[cfg(feature = "iroh")]
const IROH_ADMIT_WINDOW: std::time::Duration = std::time::Duration::from_secs(60);

/// Reservation held from accept until the inbound peer is inserted or the handshake fails.
struct InboundPeerSlot {
    peer_manager: Arc<tokio::sync::Mutex<crate::network::peer_manager::PeerManager>>,
    held: std::sync::atomic::AtomicBool,
}

impl InboundPeerSlot {
    fn hold(
        peer_manager: Arc<tokio::sync::Mutex<crate::network::peer_manager::PeerManager>>,
    ) -> Self {
        Self {
            peer_manager,
            held: std::sync::atomic::AtomicBool::new(true),
        }
    }

    fn consume(&self) {
        self.held.store(false, std::sync::atomic::Ordering::Release);
    }
}

impl Drop for InboundPeerSlot {
    fn drop(&mut self) {
        if !self.held.load(std::sync::atomic::Ordering::Acquire) {
            return;
        }
        let peer_manager = Arc::clone(&self.peer_manager);
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                peer_manager.lock().await.release_inbound_reservation();
            });
        } else if let Ok(mut guard) = peer_manager.try_lock() {
            guard.release_inbound_reservation();
        }
    }
}

#[cfg(feature = "iroh")]
struct IrohGlobalAdmit {
    stamps: std::sync::Mutex<std::collections::VecDeque<std::time::Instant>>,
}

#[cfg(feature = "iroh")]
impl IrohGlobalAdmit {
    fn new() -> Self {
        Self {
            stamps: std::sync::Mutex::new(std::collections::VecDeque::new()),
        }
    }

    fn allow(&self) -> bool {
        let mut stamps = self.stamps.lock().unwrap_or_else(|e| e.into_inner());
        let now = std::time::Instant::now();
        while stamps
            .front()
            .is_some_and(|stamp| now.duration_since(*stamp) >= IROH_ADMIT_WINDOW)
        {
            stamps.pop_front();
        }
        if stamps.len() >= IROH_GLOBAL_INBOUND_PER_WINDOW {
            return false;
        }
        stamps.push_back(now);
        true
    }
}

#[cfg(feature = "iroh")]
struct IrohIdentityAdmit {
    stamps: std::sync::Mutex<
        std::collections::HashMap<Vec<u8>, std::collections::VecDeque<std::time::Instant>>,
    >,
}

#[cfg(feature = "iroh")]
impl IrohIdentityAdmit {
    fn new() -> Self {
        Self {
            stamps: std::sync::Mutex::new(std::collections::HashMap::new()),
        }
    }

    fn allow(&self, node_id: &[u8]) -> bool {
        let mut stamps = self.stamps.lock().unwrap_or_else(|e| e.into_inner());
        let now = std::time::Instant::now();
        let entry = stamps.entry(node_id.to_vec()).or_default();
        while entry
            .front()
            .is_some_and(|stamp| now.duration_since(*stamp) >= IROH_ADMIT_WINDOW)
        {
            entry.pop_front();
        }
        if entry.len() >= IROH_IDENTITY_INBOUND_PER_WINDOW {
            return false;
        }
        entry.push_back(now);
        true
    }
}

pub(crate) type InboundSlotCounts =
    Arc<std::sync::Mutex<std::collections::HashMap<std::net::IpAddr, usize>>>;

/// One inbound connection's share of its IP cap, returned on drop.
pub(crate) struct InboundIpSlot {
    counts: InboundSlotCounts,
    ip: std::net::IpAddr,
}

impl InboundIpSlot {
    pub(crate) fn reserve(counts: &InboundSlotCounts, ip: std::net::IpAddr) -> Option<Self> {
        let mut held = counts.lock().unwrap_or_else(|e| e.into_inner());
        let count = held.entry(ip).or_insert(0);
        if *count >= INBOUND_CONNECTIONS_PER_IP {
            return None;
        }
        *count += 1;
        Some(Self {
            counts: Arc::clone(counts),
            ip,
        })
    }
}

impl Drop for InboundIpSlot {
    fn drop(&mut self) {
        let mut held = self.counts.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(count) = held.get_mut(&self.ip) {
            *count -= 1;
            if *count == 0 {
                held.remove(&self.ip);
            }
        }
    }
}

#[cfg(feature = "iroh")]
type IrohSlotCounts = Arc<std::sync::Mutex<std::collections::HashMap<Vec<u8>, usize>>>;

/// One inbound Iroh connection's share of its identity's cap, returned on drop.
#[cfg(feature = "iroh")]
pub(crate) struct IrohInboundSlot {
    counts: IrohSlotCounts,
    key: Vec<u8>,
}

#[cfg(feature = "iroh")]
impl IrohInboundSlot {
    fn reserve(counts: &IrohSlotCounts, key: Vec<u8>) -> Option<Self> {
        let mut held = counts.lock().unwrap_or_else(|e| e.into_inner());
        let count = held.entry(key.clone()).or_insert(0);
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
    use super::{INBOUND_CONNECTIONS_PER_IP, InboundIpSlot, InboundSlotCounts};
    use std::collections::HashMap;
    use std::net::{IpAddr, Ipv4Addr};
    use std::sync::{Arc, Mutex};

    #[test]
    fn inbound_slot_caps_per_ip_and_releases_once_on_drop() {
        let counts: InboundSlotCounts = Arc::new(Mutex::new(HashMap::new()));
        let ip = IpAddr::V4(Ipv4Addr::new(198, 51, 100, 10));
        let mut slots = Vec::new();
        for _ in 0..INBOUND_CONNECTIONS_PER_IP {
            slots.push(InboundIpSlot::reserve(&counts, ip).expect("slot under cap"));
        }
        assert!(InboundIpSlot::reserve(&counts, ip).is_none());
        drop(slots.pop());
        assert_eq!(
            counts.lock().unwrap().get(&ip),
            Some(&(INBOUND_CONNECTIONS_PER_IP - 1))
        );
        slots.clear();
        assert!(counts.lock().unwrap().is_empty());
    }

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
            .find("InboundIpSlot::reserve")
            .expect("TCP accept must reserve the per-IP slot");
        let admit = body
            .find("admit_inbound")
            .expect("TCP accept still admits inbound peers, including eviction");
        assert!(
            reserve < admit,
            "per-IP cap must be checked before an inbound peer is admitted or evicted"
        );
    }

    #[cfg(feature = "quinn")]
    #[test]
    fn quinn_accept_reserves_the_ip_slot_before_checking_active_limit() {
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
            .find("InboundIpSlot::reserve")
            .expect("Quinn accept must reserve the per-IP slot");
        let active = body
            .find("check_active_connections")
            .expect("Quinn accept checks active connections");
        assert!(
            reserve < active,
            "per-IP cap must be checked before active connection checks"
        );
    }

    #[cfg(feature = "quinn")]
    #[test]
    fn quinn_listener_takes_incoming_before_handshake() {
        let src = include_str!("startup.rs");
        let body = src
            .split("pub(crate) async fn start_quinn_listener")
            .nth(1)
            .expect("start_quinn_listener");
        let body = body
            .split("pub(crate) async fn start_iroh_listener")
            .next()
            .unwrap_or(body);
        let incoming = body
            .find("next_incoming")
            .expect("Quinn accept loop must take Incoming without waiting");
        let handshake = body
            .find("finish_handshake")
            .expect("Quinn handshake must run after Incoming is taken");
        assert!(
            incoming < handshake,
            "one stalled handshake must not block the next Incoming"
        );
        assert!(
            body.contains("tokio::spawn"),
            "Quinn handshake must run off the accept loop"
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
        let key = vec![1, 2, 3, 4];
        let mut pm = PeerManager::new(10);
        for _ in 0..10 {
            assert!(pm.admit_inbound().0);
            let slot = IrohInboundSlot::reserve(&counts, key.clone()).unwrap();
            pm.add_iroh_inbound(iroh(1), conn(), slot).unwrap();
            pm.remove_peer(&iroh(1));
            assert!(counts.lock().unwrap().is_empty());
        }

        // A replaced connection returns its slot.
        for _ in 0..5 {
            assert!(pm.admit_inbound().0);
            let slot = IrohInboundSlot::reserve(&counts, key.clone()).unwrap();
            pm.add_iroh_inbound(iroh(1), conn(), slot).unwrap();
        }
        assert!(pm.admit_inbound().0);
        let slot = IrohInboundSlot::reserve(&counts, key.clone()).unwrap();
        pm.add_iroh_inbound(iroh(2), conn(), slot).unwrap();
        pm.add_peer(iroh(1), conn()).unwrap();
        // Removing an outbound peer or a second removal frees nothing else.
        pm.remove_peer(&iroh(1));
        pm.remove_peer(&iroh(2));
        pm.remove_peer(&iroh(2));
        assert!(counts.lock().unwrap().is_empty());

        let held: Vec<_> = (0..INBOUND_CONNECTIONS_PER_IP)
            .map(|_| IrohInboundSlot::reserve(&counts, key.clone()).unwrap())
            .collect();
        assert!(IrohInboundSlot::reserve(&counts, key.clone()).is_none());
        assert!(IrohInboundSlot::reserve(&counts, vec![5, 6, 7, 8]).is_some());
        drop(held);

        let mut full = PeerManager::new(0);
        let slot = IrohInboundSlot::reserve(&counts, key).unwrap();
        assert!(full.add_iroh_inbound(iroh(1), conn(), slot).is_err());
        assert!(counts.lock().unwrap().is_empty());
    }
}
