//! Peer connection logic: DNS discovery, persistent peers, address database, connect_to_peer.
//!
//! Extracted from network_manager.rs to reduce file size.

use crate::network::NetworkMessage;
use crate::network::network_manager::{NetworkManager, ReconnectBan, reconnect_ban_decision};
use crate::network::peer;
use crate::network::transport::{Transport, TransportAddr, TransportType};
use crate::utils::current_timestamp;
use anyhow::Result;
use std::net::SocketAddr;
use std::sync::Arc;
use tracing::{debug, info, warn};

fn outbound_coin_picks_tried() -> bool {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.subsec_nanos() & 1 == 1)
        .unwrap_or(false)
}

/// Check once at runtime whether global (routable) IPv6 is available.
///
/// Many servers have link-local (fe80::) IPv6 only. Attempting to connect to
/// global IPv6 peers fails immediately with "Network is unreachable" (os error 101),
/// wasting 10s per attempt when connection timeout applies.  Cache the answer with
/// a `std::sync::OnceLock` so we pay the detection cost only once per process.
fn has_global_ipv6() -> bool {
    static CACHE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *CACHE.get_or_init(|| {
        // Probe by attempting to bind a UDP socket to a global IPv6 address.
        // Uses a non-blocking probe so it doesn't require root or interface enumeration.
        use std::net::UdpSocket;
        // Try to connect to a well-known global IPv6 address (Google DNS).
        // `connect` on UDP doesn't send packets — it just routes the socket.
        match UdpSocket::bind("[::]:0") {
            Ok(sock) => {
                let result = sock.connect("[2001:4860:4860::8888]:53").is_ok();
                if !result {
                    debug!("IPv6: no global routing (UDP connect failed) — skipping IPv6 peers");
                }
                result
            }
            Err(_) => {
                debug!("IPv6: cannot bind IPv6 socket — skipping IPv6 peers");
                false
            }
        }
    })
}

/// Full-relay outbound dials. This is not the process peer ceiling.
pub(crate) const FULL_RELAY_OUTBOUND: usize = 8;

/// Block-relay-only outbound dials. They are not full-relay slots.
pub(crate) const BLOCK_RELAY_ONLY_OUTBOUND: usize = 2;

/// Temporary `BlockRelayOnly` helper peers added during IBD when `BLVM_IBD_SCHEDULER=frontier`
/// is enabled (matching Core's 8 helpers above 8 full-relay + 2 steady block-relay = 18 total).
pub(crate) const IBD_FRONTIER_HELPER_OUTBOUND: usize = 8;

/// Concurrent dial fan-out cap for frontier IBD helper peers (non-blocking 4-at-a-time batching).
pub(crate) const IBD_FRONTIER_HELPER_DIAL_CONCURRENCY: usize = 4;

/// Mean feeler interval, in microseconds.
pub(crate) const FEELER_DELAY_MEAN_MICROS: u64 = 120_000_000;

/// Exponential delay whose mean is [`FEELER_DELAY_MEAN_MICROS`].
pub(crate) fn feeler_delay(unit_interval: f64) -> std::time::Duration {
    let unit = unit_interval.clamp(f64::EPSILON, 1.0 - f64::EPSILON);
    let micros = (-unit.ln() * FEELER_DELAY_MEAN_MICROS as f64)
        .round()
        .max(0.0) as u64;
    std::time::Duration::from_micros(micros)
}

/// Time of the next feeler attempt.
#[derive(Debug, Default)]
pub(crate) struct FeelerSchedule {
    next_at: Option<std::time::Instant>,
}

impl FeelerSchedule {
    pub(crate) fn due(&self, now: std::time::Instant) -> bool {
        self.next_at.map(|at| now >= at).unwrap_or(true)
    }

    pub(crate) fn arm(&mut self, now: std::time::Instant, delay: std::time::Duration) {
        self.next_at = Some(now + delay);
    }
}

/// Roles shared by concurrent dials. The first connection to succeed takes the first role.
struct OpenRoles {
    open: std::sync::Mutex<std::collections::VecDeque<peer::OutboundRole>>,
    /// Dials that took a role and have not queued `PeerConnected` yet.
    settling: std::sync::atomic::AtomicUsize,
}

impl OpenRoles {
    fn new(roles: Vec<peer::OutboundRole>) -> Self {
        Self {
            open: std::sync::Mutex::new(roles.into()),
            settling: std::sync::atomic::AtomicUsize::new(0),
        }
    }

    /// Every role is taken and each of those dials has finished.
    fn filled(&self) -> bool {
        self.len() == 0 && self.settling.load(std::sync::atomic::Ordering::SeqCst) == 0
    }

    fn settled(&self) {
        self.settling
            .fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
    }

    fn queue(&self) -> std::sync::MutexGuard<'_, std::collections::VecDeque<peer::OutboundRole>> {
        self.open.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn len(&self) -> usize {
        self.queue().len()
    }

    fn take(&self) -> Option<peer::OutboundRole> {
        let role = self.queue().pop_front()?;
        self.settling
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Some(role)
    }

    fn give_back(&self, role: peer::OutboundRole) {
        self.queue().push_front(role);
        self.settled();
    }
}

/// Next outbound dial. Feelers are not counted as full-relay or block-relay-only.
pub(crate) fn next_outbound_role(
    roles: &[peer::OutboundRole],
    feeler_allowed: bool,
) -> Option<peer::OutboundRole> {
    let mut full = 0usize;
    let mut block = 0usize;
    let mut feelers = 0usize;
    for role in roles {
        match role {
            peer::OutboundRole::FullRelay => full += 1,
            peer::OutboundRole::BlockRelayOnly => block += 1,
            peer::OutboundRole::Feeler => feelers += 1,
        }
    }
    if full < FULL_RELAY_OUTBOUND {
        Some(peer::OutboundRole::FullRelay)
    } else if block < BLOCK_RELAY_ONLY_OUTBOUND {
        Some(peer::OutboundRole::BlockRelayOnly)
    } else if feeler_allowed && feelers == 0 {
        Some(peer::OutboundRole::Feeler)
    } else {
        None
    }
}

/// Outbound slots to fill in `connect_peers_from_database`.
///
/// Steady-state keeps the 8 full-relay + 2 block-relay-only budget. While an IBD
/// session is active, additional `BlockRelayOnly` slots are opened up to
/// `target_count.min(max_peers)` so parallel IBD can build its multi-peer roster.
pub(crate) fn open_outbound_roles(
    existing_roles: &[peer::OutboundRole],
    ibd_active: bool,
    target_count: usize,
    max_peers: usize,
) -> Vec<peer::OutboundRole> {
    let mut filled: Vec<peer::OutboundRole> = existing_roles.to_vec();
    let mut open = Vec::new();
    while let Some(role) = next_outbound_role(&filled, false) {
        filled.push(role);
        open.push(role);
    }
    if ibd_active {
        let non_feeler_count = filled
            .iter()
            .filter(|r| !matches!(r, peer::OutboundRole::Feeler))
            .count();
        let ibd_target = target_count.min(max_peers);
        for _ in non_feeler_count..ibd_target {
            open.push(peer::OutboundRole::BlockRelayOnly);
        }
    }
    open
}

/// Outbound slots to fill when `BLVM_IBD_SCHEDULER=frontier` is active:
///
/// Keeps steady-state `8 FullRelay + 2 BlockRelayOnly` (`10` permanent outbound), and while
/// `ibd_active` is true opens up to `helper_cap` (default `8`) temporary `BlockRelayOnly`
/// helper slots (`18` total outbound, clamped by `max_peers`).
pub(crate) fn open_outbound_roles_for_frontier(
    existing_roles: &[peer::OutboundRole],
    ibd_active: bool,
    helper_cap: usize,
    max_peers: usize,
) -> Vec<peer::OutboundRole> {
    let steady_total = FULL_RELAY_OUTBOUND + BLOCK_RELAY_ONLY_OUTBOUND;
    let frontier_target = steady_total.saturating_add(helper_cap);
    open_outbound_roles(existing_roles, ibd_active, frontier_target, max_peers)
}

fn claim_feeler_attempt(now: std::time::Instant) -> bool {
    static GATE: std::sync::LazyLock<std::sync::Mutex<FeelerSchedule>> =
        std::sync::LazyLock::new(|| std::sync::Mutex::new(FeelerSchedule::default()));
    let mut gate = GATE.lock().unwrap_or_else(|err| err.into_inner());
    if !gate.due(now) {
        return false;
    }
    gate.arm(now, feeler_delay(rand::random()));
    true
}

impl NetworkManager {
    /// Discover peers from DNS seeds and add to address database
    pub async fn discover_peers_from_dns(
        &self,
        network: &str,
        port: u16,
        config: &crate::config::NodeConfig,
    ) -> Result<()> {
        use crate::network::dns_seeds;

        if network == "signet"
            && crate::config::is_shrincsnet_challenge(config.signet_challenge.as_deref())
        {
            info!("SHRINCSnet challenge: skipping public signet DNS seeds");
            return Ok(());
        }

        let seeds = match network {
            "mainnet" => dns_seeds::MAINNET_DNS_SEEDS,
            "testnet" => dns_seeds::TESTNET_DNS_SEEDS,
            "testnet4" => dns_seeds::TESTNET4_DNS_SEEDS,
            "signet" => dns_seeds::SIGNET_DNS_SEEDS,
            _ => {
                warn!("Unknown network: {}, skipping DNS seed discovery", network);
                return Ok(());
            }
        };

        if crate::network::ibd_peers_pinned() {
            info!("IBD: skipping DNS seeds — BLVM_IBD_PIN_PEERS set");
            return Ok(());
        }

        info!("Discovering peers from DNS seeds for {}", network);
        let timing_config_default = crate::config::NetworkTimingConfig::default();
        let timing_config = config
            .network_timing
            .as_ref()
            .unwrap_or(&timing_config_default);
        let max_addresses = timing_config.max_addresses_from_dns;
        let mut addresses = dns_seeds::resolve_dns_seeds(seeds, port, max_addresses).await;
        if addresses.is_empty() && network == "mainnet" {
            info!("DNS seeds returned no addresses; using the fixed mainnet seed list");
            addresses = dns_seeds::fixed_mainnet_addresses();
        }
        let address_count = addresses.len();

        {
            let mut db = self.address_database().write().await;
            for addr in addresses {
                // Use add_address_from_dns_seed: clears any stale NODE_NETWORK_LIMITED flag
                // so peers get a fresh classification on the next version handshake.
                db.add_address_from_dns_seed(addr);
            }
        }

        info!("Discovered {} addresses from DNS seeds", address_count);
        Ok(())
    }

    /// Discover peers that can serve this network's chain.
    ///
    /// Mainnet uses the `x1.` seeds so the answers are full-history nodes.
    /// Testnet4, testnet, and signet use their own seeds and P2P port.
    pub async fn discover_archive_peers_from_dns(&self) -> Result<usize> {
        if crate::network::ibd_peers_pinned() {
            info!("IBD: skipping archive DNS seeds — BLVM_IBD_PIN_PEERS set");
            return Ok(0);
        }
        use crate::network::dns_seeds;
        let (network, _) = crate::network::protocol::ProtocolParser::dns_seed_network();
        let (seeds, port) = dns_seeds::archive_seed_set(network);
        if seeds.is_empty() {
            return Ok(0);
        }
        info!(
            "IBD: seeding full-history peers for {network} from {} DNS seeds on port {port}",
            seeds.len()
        );
        let addresses = dns_seeds::resolve_dns_seeds(seeds, port, 1000).await;
        let count = addresses.len();
        {
            let mut db = self.address_database().write().await;
            for addr in addresses {
                db.add_address_from_archive_dns_seed(addr);
            }
        }
        info!("IBD: discovered {count} peer addresses for {network} on port {port}");
        Ok(count)
    }

    /// Connect to persistent peers from config
    pub async fn connect_persistent_peers(&self, persistent_peers: &[SocketAddr]) -> Result<()> {
        for peer_addr in persistent_peers {
            self.add_persistent_peer(*peer_addr);
            info!("Connecting to persistent peer: {}", peer_addr);
            if let Err(e) = self.connect_to_peer(*peer_addr).await {
                warn!("Failed to connect to persistent peer {}: {}", peer_addr, e);
            }
        }
        Ok(())
    }

    /// Discover Iroh peers and add to address database
    #[cfg(feature = "iroh")]
    pub async fn discover_iroh_peers(&self) -> Result<usize> {
        info!("Iroh peer discovery: relying on DERP servers and incoming connections");
        Ok(0)
    }

    /// Connect to Iroh peers from address database
    #[cfg(feature = "iroh")]
    pub async fn connect_iroh_peers_from_database(&self, target_count: usize) -> Result<usize> {
        let current_iroh_count = {
            let pm = self.peer_manager_mutex().lock().await;
            pm.peer_addresses()
                .iter()
                .filter(|addr| matches!(addr, TransportAddr::Iroh(_)))
                .count()
        };

        if current_iroh_count >= target_count {
            return Ok(0);
        }

        let needed = target_count - current_iroh_count;
        info!(
            "Need {} more Iroh peers (current: {}, target: {})",
            needed, current_iroh_count, target_count
        );

        let node_ids = {
            let db = self.address_database().read().await;
            db.get_fresh_iroh_addresses(needed * 2)
        };

        if node_ids.is_empty() {
            warn!("No fresh Iroh addresses available in database");
            return Ok(0);
        }

        let iroh_transport = {
            let guard = match self.iroh_transport().lock() {
                Ok(g) => g,
                Err(_) => {
                    warn!("Iroh transport lock poisoned");
                    return Ok(0);
                }
            };
            match guard.as_ref() {
                Some(transport) => std::sync::Arc::clone(transport),
                None => {
                    warn!("Iroh transport not initialized, cannot connect to Iroh peers");
                    return Ok(0);
                }
            }
        };

        let mut connected = 0;
        for node_id in node_ids.into_iter().take(needed * 2) {
            let node_id_bytes = node_id.as_bytes().to_vec();
            let transport_addr = TransportAddr::Iroh(node_id_bytes.clone());

            match iroh_transport.connect(transport_addr.clone()).await {
                Ok(conn) => {
                    let placeholder_socket = SocketAddr::from(([0, 0, 0, 0], 0));
                    let mut peer = peer::Peer::from_transport_connection(
                        conn,
                        placeholder_socket,
                        transport_addr.clone(),
                        self.peer_tx().clone(),
                    );
                    peer.set_is_outbound(true);

                    {
                        let mut pm = self.peer_manager_mutex().lock().await;
                        if let Err(e) = pm.add_peer(transport_addr.clone(), peer) {
                            warn!("Failed to add Iroh peer: {}", e);
                            continue;
                        }
                    }

                    {
                        let mut socket_to_transport = self.socket_to_transport().lock().await;
                        socket_to_transport.insert(placeholder_socket, transport_addr.clone());
                    }

                    info!("Successfully connected to Iroh peer: {}", node_id);
                    connected += 1;
                    if connected >= needed {
                        break;
                    }
                }
                Err(e) => {
                    debug!("Failed to connect to Iroh peer {}: {}", node_id, e);
                }
            }
        }

        info!(
            "Connected to {} new Iroh peers from address database",
            connected
        );
        Ok(connected)
    }

    /// Open connections when no outbound peers are connected.
    ///
    /// Catch-up calls this when no peer has reported a start height, so a node
    /// whose outbound peers are gone still dials the address database even if
    /// inbound peers are connected.
    pub(crate) async fn connect_outbound_when_no_peers(&self) -> Result<usize> {
        let has_outbound = {
            let pm = self.peer_manager_mutex().lock().await;
            pm.outbound_count() > 0
        };
        if has_outbound {
            return Ok(0);
        }
        let target = self.network_timing().effective_target_outbound_peers();
        self.connect_peers_from_database(target).await
    }

    /// Periodic steady-state outbound maintenance: refills missing `FullRelay` (8)
    /// and `BlockRelayOnly` (2) slots when peers drop, and runs a rate-limited
    /// feeler when all outbound slots are filled.
    ///
    /// Uses an in-flight guard so slow dial attempts never pile up concurrent tasks.
    pub(crate) async fn maintain_outbound_peers(&self) -> Result<usize> {
        use std::sync::atomic::Ordering;

        if crate::config::ibd_serve_only()
            || crate::node::parallel_ibd::PARALLEL_IBD_SESSION_ACTIVE.load(Ordering::Acquire)
        {
            return Ok(0);
        }
        let flag = self.outbound_maintenance_in_flight();
        if flag
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return Ok(0);
        }
        struct ResetOnDrop<'a>(&'a std::sync::atomic::AtomicBool);
        impl Drop for ResetOnDrop<'_> {
            fn drop(&mut self) {
                self.0.store(false, Ordering::Release);
            }
        }
        let _guard = ResetOnDrop(flag);

        let target = self.network_timing().effective_target_outbound_peers();
        self.connect_peers_from_database(target).await
    }

    /// Connect to peers from address database when below target count
    pub async fn connect_peers_from_database(&self, target_count: usize) -> Result<usize> {
        if crate::network::ibd_peers_pinned() {
            let current: std::collections::HashSet<SocketAddr> = {
                let pm = self.peer_manager_mutex().lock().await;
                pm.peer_socket_addresses().into_iter().collect()
            };
            let mut connected = 0usize;
            for addr in crate::network::ibd_pin_peers() {
                if current.contains(&addr) {
                    continue;
                }
                match self.connect_to_peer(addr).await {
                    Ok(()) => connected += 1,
                    Err(e) => debug!("IBD pin reconnect {} failed: {e}", addr),
                }
            }
            return Ok(connected);
        }

        let (network_name, network_port) =
            crate::network::protocol::ProtocolParser::dns_seed_network();
        let connected_peers: Vec<SocketAddr> = {
            let pm = self.peer_manager_mutex().lock().await;
            pm.peer_socket_addresses()
        };
        let ibd_active = crate::node::parallel_ibd::PARALLEL_IBD_SESSION_ACTIVE
            .load(std::sync::atomic::Ordering::Acquire);
        let frontier_active =
            ibd_active && crate::node::parallel_ibd::frontier_driver::frontier_scheduler_enabled();
        let open_roles = {
            let pm = self.peer_manager_mutex().lock().await;
            let filled: Vec<peer::OutboundRole> = pm
                .peers()
                .values()
                .filter_map(|peer| peer.outbound_role())
                .collect();
            if frontier_active {
                open_outbound_roles_for_frontier(
                    &filled,
                    ibd_active,
                    crate::node::parallel_ibd::frontier_driver::frontier_helper_cap(),
                    pm.max_peers(),
                )
            } else {
                open_outbound_roles(&filled, ibd_active, target_count, pm.max_peers())
            }
        };
        let needed = open_roles.len();
        if needed == 0 {
            return self.dial_one_feeler().await;
        }
        info!(
            "Need {needed} more outbound peers on port {network_port} (connected: {}, target: {target_count}, ibd: {ibd_active}, full-relay {FULL_RELAY_OUTBOUND}, block-relay-only {BLOCK_RELAY_ONLY_OUTBOUND})",
            connected_peers.len()
        );

        let ban_list = self.ban_list().read().await.clone();

        // Check how many fresh non-limited addresses exist before pulling the list.
        // If the address DB has been drained of full-history peers (all marked
        // NODE_NETWORK_LIMITED from previous evictions), trigger DNS re-discovery to
        // replenish with fresh, unclassified addresses before attempting to connect.
        {
            let db = self.address_database().read().await;
            if db.count_fresh_non_limited() < needed {
                drop(db);
                // Unit tests construct an empty in-memory DB. Do not hit mainnet archive DNS
                // (`connect_peers_from_database_empty_returns_zero`).
                #[cfg(not(test))]
                {
                    warn!(
                        "IBD: address DB has fewer than {} non-limited addresses — \
                         running DNS seed re-discovery to find full-history peers",
                        needed
                    );
                    // Use archive seeds (x1. prefix = NODE_NETWORK filter) first; they return only
                    // full-history nodes. Fall back to regular seeds only if archive seeds fail or
                    // return nothing — regular seeds return mostly pruned nodes which get immediately
                    // evicted as NODE_NETWORK_LIMITED, draining the DB in a tight loop.
                    let archive_count = self.discover_archive_peers_from_dns().await.unwrap_or(0);
                    if archive_count == 0 {
                        let (net_name, port) =
                            crate::network::protocol::ProtocolParser::dns_seed_network();
                        let _ = self
                            .discover_peers_from_dns(net_name, port, &Default::default())
                            .await;
                    }
                }
            }
        }

        // R-347: during a live IBD session race more candidates per call. R-346 top-up ticks
        // connected 3–10 of the 30–44 needed from `needed × 2` sockets (stale seed
        // addresses); cap concurrency at 24 in-flight dials so a top-up never floods the
        // 4-worker Tokio runtime with 128 simultaneous TCP SYN + handshake tasks.
        let fanout: usize = if ibd_active { 4 } else { 2 };
        let dial_cap: usize = (needed.saturating_mul(fanout)).min(48);
        let select_cap: usize = (needed.saturating_mul(fanout + 2)).clamp(256, 1024);
        let evicted_ips: std::collections::HashSet<std::net::IpAddr> = self
            .ibd_evicted_ips
            .read()
            .map(|g| g.clone())
            .unwrap_or_default();
        let skip_candidate = |sock: SocketAddr| {
            dial_is_cooled(sock) || (ibd_active && evicted_ips.contains(&sock.ip()))
        };
        let addresses: Vec<_> = {
            let db = self.address_database().read().await;
            // IBD-biased ordering: full-history peers first, unknown second, pruned last.
            let pick_tried = outbound_coin_picks_tried();
            select_outbound_with_fallback(
                &db,
                select_cap,
                dial_cap,
                pick_tried,
                &ban_list,
                &connected_peers,
                skip_candidate,
            )
        };

        if addresses.is_empty() {
            warn!("No fresh addresses available in database");
            return Ok(0);
        }

        let sockets: Vec<SocketAddr> = {
            let db = self.address_database().read().await;
            let mapped: Vec<SocketAddr> = addresses
                .iter()
                .map(|addr| db.network_addr_to_socket(addr))
                .filter(|addr| !skip_candidate(*addr))
                .collect();
            prefer_network_port(mapped, network_port)
                .into_iter()
                .take(dial_cap)
                .collect()
        };
        let sockets: Vec<SocketAddr> = if sockets.iter().all(|addr| addr.port() != network_port) {
            drop(sockets);
            info!(
                "IBD: no stored peers on {network_name} port {network_port}; seeding that network"
            );
            #[cfg(not(test))]
            {
                let _ = self.discover_archive_peers_from_dns().await;
            }
            let db = self.address_database().read().await;
            let pick_tried = outbound_coin_picks_tried();
            let filtered = select_outbound_with_fallback(
                &db,
                select_cap,
                dial_cap,
                pick_tried,
                &ban_list,
                &connected_peers,
                skip_candidate,
            );
            let mapped: Vec<SocketAddr> = filtered
                .iter()
                .map(|addr| db.network_addr_to_socket(addr))
                .filter(|addr| !skip_candidate(*addr))
                .collect();
            prefer_network_port(mapped, network_port)
                .into_iter()
                .take(dial_cap)
                .collect()
        } else {
            sockets
        };
        if sockets.is_empty() {
            debug!("IBD: every dial candidate is in cooldown or session-evicted");
            return Ok(0);
        }

        let dial_concurrency = if frontier_active {
            IBD_FRONTIER_HELPER_DIAL_CONCURRENCY
        } else {
            24
        };
        let (mut connected, roles_filled) = self
            .dial_outbound_candidates(sockets, open_roles, dial_concurrency)
            .await;

        info!("Connected to {} new peers from address database", connected);

        #[cfg(feature = "iroh")]
        if self.transport_preference().allows_iroh() {
            let iroh_connected = self.connect_iroh_peers_from_database(target_count).await?;
            connected += iroh_connected;
        }

        if roles_filled {
            connected += self.dial_one_feeler().await?;
        }

        Ok(connected)
    }

    /// Dial candidate sockets concurrently. Each dial takes its role as it inserts the peer.
    ///
    /// CRITICAL: do NOT `.await` any `tokio::sync::Mutex` / `RwLock` (such as `peer_manager`
    /// or `address_database`) inside the `stream.next().await` loop body, and drop `stream`
    /// before acquiring those locks afterward. `FuturesUnordered` polls all sub-futures in
    /// this same task: if another sub-future holds a woken FIFO permit on `peer_manager`
    /// while the loop body awaits `peer_manager`, the task deadlocks on itself because that
    /// sub-future cannot be polled again until the loop body completes.
    async fn dial_outbound_candidates(
        &self,
        sockets: Vec<SocketAddr>,
        open_roles: Vec<peer::OutboundRole>,
        concurrency: usize,
    ) -> (usize, bool) {
        use futures::StreamExt as _;
        let total = open_roles.len();
        let roles = OpenRoles::new(open_roles);
        let mut failed_sockets: Vec<SocketAddr> = Vec::new();
        {
            let roles = &roles;
            let mut stream = futures::stream::iter(sockets)
                .map(|socket| async move {
                    (socket, self.connect_with_roles(socket, Some(roles)).await)
                })
                .buffer_unordered(concurrency.max(1));

            while !roles.filled()
                && let Some((socket, result)) = stream.next().await
            {
                if let Err(e) = result {
                    failed_sockets.push(socket);
                    debug!("Failed to connect to {}: {}", socket, e);
                }
            }
            // Dropping `stream` releases any lock permit an unfinished dial holds.
        }

        if !failed_sockets.is_empty() {
            let mut db = self.address_database().write().await;
            for socket in &failed_sockets {
                db.note_dial_failure(*socket);
            }
        }

        let remaining = roles.len();
        (total - remaining, remaining == 0)
    }

    async fn connect_with_role(&self, addr: SocketAddr, role: peer::OutboundRole) -> Result<()> {
        self.connect_with_roles(addr, Some(&OpenRoles::new(vec![role])))
            .await
    }

    pub(crate) async fn outbound_role_is_block_only(&self, addr: SocketAddr) -> bool {
        let pm = self.peer_manager_mutex().lock().await;
        let transport = pm
            .find_transport_addr_by_socket(addr)
            .unwrap_or(TransportAddr::Tcp(addr));
        pm.get_peer(&transport)
            .is_some_and(|peer| peer.outbound_role() == Some(peer::OutboundRole::BlockRelayOnly))
    }

    /// One feeler, and only when both outbound slots are full.
    async fn dial_one_feeler(&self) -> Result<usize> {
        if crate::network::ibd_peers_pinned() || !self.get_persistent_peers().await.is_empty() {
            return Ok(0);
        }
        let roles: Vec<peer::OutboundRole> = {
            let pm = self.peer_manager_mutex().lock().await;
            pm.peers()
                .values()
                .filter_map(|peer| peer.outbound_role())
                .collect()
        };
        if next_outbound_role(&roles, true) != Some(peer::OutboundRole::Feeler) {
            return Ok(0);
        }
        let now = std::time::Instant::now();
        if !claim_feeler_attempt(now) {
            return Ok(0);
        }
        let connected = {
            let pm = self.peer_manager_mutex().lock().await;
            pm.peer_socket_addresses()
        };
        let ban_list = self.ban_list().read().await.clone();
        let (_network_name, network_port) =
            crate::network::protocol::ProtocolParser::dns_seed_network();
        let addr = {
            let db = self.address_database().read().await;
            let fresh = db.select_outbound(8, outbound_coin_picks_tried());
            let filtered = db.filter_addresses(fresh, &ban_list, &connected);
            let mapped: Vec<SocketAddr> = filtered
                .iter()
                .map(|addr| db.network_addr_to_socket(addr))
                .collect();
            prefer_network_port(mapped, network_port)
                .into_iter()
                .find(|addr| !dial_is_cooled(*addr))
        };
        Ok(self.connect_feeler(addr).await)
    }

    async fn connect_feeler(&self, addr: Option<SocketAddr>) -> usize {
        let Some(addr) = addr else {
            return 0;
        };
        match self
            .connect_with_role(addr, peer::OutboundRole::Feeler)
            .await
        {
            Ok(()) => 1,
            Err(e) => {
                debug!("feeler dial {} failed: {e}", addr);
                0
            }
        }
    }

    /// Reconnect saved block-relay-only anchor peers (up to 2) for restart eclipse resistance.
    async fn connect_startup_anchors(&self) {
        let anchor_addrs = self.address_database().write().await.anchor_sockets();
        for anchor in anchor_addrs.into_iter().take(BLOCK_RELAY_ONLY_OUTBOUND) {
            let already_connected = {
                let pm = self.peer_manager_mutex().lock().await;
                pm.peer_socket_addresses().contains(&anchor)
            };
            if already_connected {
                continue;
            }
            match self
                .connect_with_role(anchor, peer::OutboundRole::BlockRelayOnly)
                .await
            {
                Ok(()) => {}
                Err(e) => {
                    debug!("Startup anchor peer {} dial failed: {}", anchor, e);
                }
            }
        }
    }

    /// Initialize peer connections after startup
    pub async fn initialize_peer_connections(
        &self,
        config: &crate::config::NodeConfig,
        network: &str,
        port: u16,
        target_peer_count: usize,
    ) -> Result<()> {
        use super::lan_discovery;

        if crate::network::ibd_peers_pinned() {
            let pinned = crate::network::ibd_pin_peers();
            info!(
                "[IBD_PINNED_PEERS] n={} — skip DNS/LAN/Iroh, connect exactly this set",
                pinned.len()
            );
            for addr in &pinned {
                self.add_persistent_peer(*addr);
                match self.connect_to_peer(*addr).await {
                    Ok(()) => info!("[IBD_PINNED_PEERS] connected {}", addr),
                    Err(e) => warn!("[IBD_PINNED_PEERS] connect {} failed: {e}", addr),
                }
            }
            return Ok(());
        }

        info!(
            "Peer discovery in progress — IBD block downloads start once peers connect (typically 15–60s on first start)"
        );
        info!("Discovering LAN sibling nodes...");
        let lan_nodes = lan_discovery::discover_lan_bitcoin_nodes_with_port(port).await;
        let mut lan_connected = 0;
        let mut connected_lan: Vec<std::net::SocketAddr> = Vec::new();

        for lan_addr in &lan_nodes {
            info!("Connecting to LAN sibling node: {}", lan_addr);
            match self.connect_to_peer(*lan_addr).await {
                Ok(_) => {
                    lan_connected += 1;
                    connected_lan.push(*lan_addr);
                    self.add_persistent_peer(*lan_addr);
                    info!(
                        "Connected to LAN sibling node: {} (will be prioritized for IBD)",
                        lan_addr
                    );
                }
                Err(e) => {
                    warn!("Failed to connect to LAN node {}: {}", lan_addr, e);
                }
            }
        }

        if lan_connected > 0 {
            info!(
                "Connected to {} LAN sibling node(s) - these will be prioritized for block downloads",
                lan_connected
            );
            let addrs: String = connected_lan
                .iter()
                .map(|a| a.to_string())
                .collect::<Vec<_>>()
                .join(", ");
            let best = connected_lan[0];
            info!(
                "LAN Bitcoin node(s) at {addrs} — IBD auto-prefers LAN (override: BLVM_IBD_PEERS={best})"
            );
        }

        let should_discover_dns = self.transport_preference().allows_tcp() || {
            #[cfg(feature = "quinn")]
            {
                self.transport_preference().allows_quinn()
            }
            #[cfg(not(feature = "quinn"))]
            {
                false
            }
        };
        if should_discover_dns
            && let Err(e) = self.discover_peers_from_dns(network, port, config).await
        {
            warn!("DNS seed discovery failed: {}", e);
        }

        if !config.persistent_peers.is_empty() {
            let persistent_peers = crate::config::persistent_peer_sockets(&config.persistent_peers);
            if let Err(e) = self.connect_persistent_peers(&persistent_peers).await {
                warn!("Failed to connect to some persistent peers: {}", e);
            }
        }

        #[cfg(feature = "iroh")]
        if self.transport_preference().allows_iroh()
            && let Err(e) = self.discover_iroh_peers().await
        {
            warn!("Iroh peer discovery failed: {}", e);
        }

        let timing_config_default = crate::config::NetworkTimingConfig::default();
        let timing_config = config
            .network_timing
            .as_ref()
            .unwrap_or(&timing_config_default);
        let delay_seconds = timing_config.peer_connection_delay_seconds;
        tokio::time::sleep(tokio::time::Duration::from_secs(delay_seconds)).await;

        if !crate::network::ibd_peers_pinned() && config.persistent_peers.is_empty() {
            self.connect_startup_anchors().await;
        }

        if let Err(e) = self.connect_peers_from_database(target_peer_count).await {
            warn!("Failed to connect peers from database: {}", e);
        }

        Ok(())
    }

    /// Connect to a peer at the given address
    pub async fn connect_to_peer(&self, addr: SocketAddr) -> Result<()> {
        self.connect_with_roles(addr, None).await
    }

    /// Connect and give the peer the next open role before its handshake starts.
    async fn connect_with_roles(&self, addr: SocketAddr, roles: Option<&OpenRoles>) -> Result<()> {
        let ban_decision = {
            let ban_list = self.ban_list().read().await;
            let unban = ban_list.get(&SocketAddr::new(addr.ip(), 0)).copied();
            reconnect_ban_decision(unban, current_timestamp())
        };
        if ban_decision != ReconnectBan::Dial {
            return Err(anyhow::anyhow!("peer {addr} is banned"));
        }
        if dial_is_cooled(addr) {
            return Err(anyhow::anyhow!("dial cooled"));
        }
        let ip = addr.ip();

        // Fast-reject global IPv6 peers when this host has no global IPv6 routing.
        // Link-local (fe80::/10) and loopback (::1) are still allowed.
        if ip.is_ipv6() {
            use std::net::IpAddr;
            if let IpAddr::V6(v6) = ip {
                let is_link_local = (v6.segments()[0] & 0xffc0) == 0xfe80;
                let is_loopback = v6.is_loopback();
                if !is_link_local && !is_loopback && !has_global_ipv6() {
                    return Err(anyhow::anyhow!(
                        "Skipping IPv6 peer {addr} — no global IPv6 routing on this host"
                    ));
                }
            }
        }

        // R-357: throttle our own dial rate, never ban the target for it. The old branch
        // auto-banned 11 productive IBD peers for 3600 s in R-356 (remote evicted our fresh
        // inbound every 1–2 s → immediate reconnect → 10 dials / 60 s → ban). Inbound
        // floods still go through `check_connection` + `should_auto_ban` elsewhere.
        if !self.dos_protection().check_outbound_connection(ip).await {
            warn!(
                "Connection rate limit exceeded for IP {}, rejecting outgoing connection",
                ip
            );
            return Err(anyhow::anyhow!(
                "Connection rate limit exceeded for IP {ip}"
            ));
        }

        if !self.check_eclipse_prevention_async(ip).await {
            let prefix = self.get_ip_prefix(ip);
            warn!(
                "Eclipse attack prevention: too many connections from IP range {:?}, rejecting connection from {}",
                prefix, ip
            );
            return Err(anyhow::anyhow!(
                "Eclipse attack prevention: too many connections from IP range"
            ));
        }

        let mut last_error = None;
        let transports_to_try = self.get_transports_for_connection();

        for transport_type in transports_to_try {
            match self.try_connect_with_transport(&transport_type, addr).await {
                Ok((mut peer, transport_addr)) => {
                    if crate::network::ibd_pin_contains(addr) {
                        peer.set_is_manual(true);
                    }
                    let taken = {
                        let mut pm = self.peer_manager_mutex().lock().await;
                        let role = roles.and_then(OpenRoles::take);
                        if role.is_some() {
                            peer.set_outbound_role(role);
                        }
                        if let Err(error) = pm.add_peer(transport_addr.clone(), peer) {
                            if let (Some(roles), Some(role)) = (roles, role) {
                                roles.give_back(role);
                            }
                            return Err(error);
                        }
                        role.and(roles)
                    };
                    // Record this IP in the eclipse-prevention diversity map.
                    self.add_peer_diversity(ip).await;
                    let _ = self
                        .peer_tx()
                        .send(NetworkMessage::PeerConnected(transport_addr.clone()));
                    if let Some(roles) = taken {
                        roles.settled();
                    }
                    info!(
                        "Successfully connected to {} via {:?} (transport: {:?})",
                        addr, transport_type, transport_addr
                    );
                    return Ok(());
                }
                Err(e) => {
                    warn!(
                        "Failed to connect to {} via {:?}: {}",
                        addr, transport_type, e
                    );
                    last_error = Some(e);
                }
            }
        }

        note_dial_failure(addr);
        Err(last_error.unwrap_or_else(|| anyhow::anyhow!("All transport attempts failed")))
    }

    /// Fire-and-forget TCP reconnect when a peer is no longer in the peer map (e.g. IBD GetData).
    /// Uses the full `connect_to_peer` path (stream split, DoS checks, handshake via PeerConnected).
    ///
    /// Will not reconnect to peers whose IP is in `ibd_evicted_ips` — they were evicted because
    /// they proved unable to serve historical IBD blocks (NODE_NETWORK_LIMITED / pruned).
    pub fn spawn_outbound_reconnect_attempt(self: Arc<Self>, addr: SocketAddr) {
        let reconnection_queue = Arc::clone(self.peer_reconnection_queue());
        let nm = self;
        tokio::spawn(async move {
            // Skip reconnect if this IP was evicted from IBD.
            // Use a block to drop the guard before any await.
            let is_evicted = {
                let evicted = nm.ibd_evicted_ips.read().unwrap();
                evicted.contains(&addr.ip())
            };
            if is_evicted {
                debug!(
                    "IBD: skipping reconnect to {} — IP evicted (NODE_NETWORK_LIMITED)",
                    addr
                );
                return;
            }
            let ban_decision = {
                let ban_list = nm.ban_list().read().await;
                let unban = ban_list.get(&SocketAddr::new(addr.ip(), 0)).copied();
                reconnect_ban_decision(unban, current_timestamp())
            };
            if ban_decision != ReconnectBan::Dial {
                debug!("skipping reconnect to {addr} — banned");
                return;
            }
            if dial_is_cooled(addr) {
                // The periodic task retries this entry after the cooldown. Dropping it
                // here loses the peer for the rest of the session.
                let mut q = reconnection_queue.lock().await;
                q.entry(addr).or_insert((0, 0, 0.85));
                return;
            }
            {
                let pm = nm.peer_manager_mutex().lock().await;
                if let Some(p) = pm.get_peer(&TransportAddr::Tcp(addr))
                    && p.is_connected()
                {
                    return;
                }
            }
            {
                let mut q = reconnection_queue.lock().await;
                q.entry(addr).or_insert((0, 0, 0.85));
            }
            info!(
                "Attempting immediate reconnect to {} (IBD / transient disconnect)",
                addr
            );
            match nm.connect_to_peer(addr).await {
                Ok(()) => {
                    let mut q = reconnection_queue.lock().await;
                    q.remove(&addr);
                    info!("Immediate reconnect succeeded for {}", addr);
                }
                Err(e) => {
                    debug!(
                        "Immediate reconnect to {} failed: {} (periodic task may retry)",
                        addr, e
                    );
                }
            }
        });
    }

    fn get_transports_for_connection(&self) -> Vec<TransportType> {
        let mut transports = Vec::new();

        if self.transport_preference().allows_tcp() {
            transports.push(TransportType::Tcp);
        }

        #[cfg(feature = "quinn")]
        if self.transport_preference().allows_quinn() {
            if let Ok(guard) = self.quinn_transport().lock() {
                if guard.is_some() {
                    transports.push(TransportType::Quinn);
                }
            }
        }

        #[cfg(feature = "iroh")]
        if self.transport_preference().allows_iroh()
            && let Ok(guard) = self.iroh_transport().lock()
            && guard.is_some()
        {
            transports.push(TransportType::Iroh);
        }

        // Only fall back to TCP if the transport preference actually allows it.
        // Previously this always appended TCP, breaking IrohOnly / QuinnOnly modes.
        if transports.is_empty() && self.transport_preference().allows_tcp() {
            transports.push(TransportType::Tcp);
        }

        transports
    }

    async fn try_connect_with_transport(
        &self,
        transport_type: &TransportType,
        addr: SocketAddr,
    ) -> Result<(peer::Peer, TransportAddr)> {
        match transport_type {
            TransportType::Tcp => {
                let mut connect_secs = self.request_timeout_config().connect_timeout_secs;
                if crate::node::parallel_ibd::PARALLEL_IBD_SESSION_ACTIVE
                    .load(std::sync::atomic::Ordering::Acquire)
                {
                    connect_secs = connect_secs.min(3);
                }
                let stream = self
                    .tcp_transport()
                    .connect_stream_with_timeout(addr, connect_secs)
                    .await?;
                #[cfg(feature = "bip324")]
                let mut stream = stream;
                let transport_addr = TransportAddr::Tcp(addr);
                #[cfg(feature = "bip324")]
                if let Some(session) = super::v2_negotiation::handshake_if_offered(
                    &mut stream,
                    true,
                    super::protocol::ACTIVE_MAGIC
                        .load(std::sync::atomic::Ordering::Relaxed)
                        .to_le_bytes(),
                    &[],
                    &[],
                )
                .await?
                {
                    let mut peer = peer::Peer::from_tcp_stream_v2(
                        stream,
                        addr,
                        self.peer_tx().clone(),
                        self.protocol_limits().max_protocol_message_length,
                        session,
                    );
                    peer.set_is_outbound(true);
                    peer.set_ping_timeout_seconds(self.background_task_config().ping_timeout_secs);
                    return Ok((peer, transport_addr));
                }
                let mut peer = peer::Peer::from_tcp_stream_split(
                    stream,
                    addr,
                    self.peer_tx().clone(),
                    self.protocol_limits().max_protocol_message_length,
                );
                peer.set_is_outbound(true);
                peer.set_ping_timeout_seconds(self.background_task_config().ping_timeout_secs);
                Ok((peer, transport_addr))
            }
            #[cfg(feature = "quinn")]
            TransportType::Quinn => {
                let quinn = self
                    .quinn_transport()
                    .lock()
                    .ok()
                    .and_then(|g| g.as_ref().cloned());
                if let Some(quinn) = quinn {
                    let quinn_addr = TransportAddr::Quinn(addr);
                    let quinn_addr_clone = quinn_addr.clone();
                    let conn = quinn.connect(quinn_addr_clone.clone()).await?;
                    let mut peer = peer::Peer::from_transport_connection(
                        conn,
                        addr,
                        quinn_addr_clone.clone(),
                        self.peer_tx().clone(),
                    );
                    peer.set_is_outbound(true);
                    Ok((peer, quinn_addr_clone))
                } else {
                    Err(anyhow::anyhow!("Quinn transport not available"))
                }
            }
            #[cfg(feature = "iroh")]
            TransportType::Iroh => Err(anyhow::anyhow!(
                "Iroh transport requires public key, not SocketAddr"
            )),
        }
    }
}

/// Select filtered outbound candidates from the coin-flipped table (`Tried` or `New`),
/// skipping already-connected, banned, cooled, or session-evicted sockets, and falling back
/// to the opposite table when the first table does not have enough usable peers.
pub(crate) fn select_outbound_with_fallback(
    db: &crate::network::address_db::AddressDatabase,
    select_cap: usize,
    want: usize,
    pick_tried: bool,
    ban_list: &std::collections::HashMap<SocketAddr, u64>,
    connected_peers: &[SocketAddr],
    skip_socket: impl Fn(SocketAddr) -> bool,
) -> Vec<crate::network::protocol::NetworkAddress> {
    let primary = db.select_outbound(select_cap, pick_tried);
    let mut filtered: Vec<_> = db
        .filter_addresses(primary, ban_list, connected_peers)
        .into_iter()
        .filter(|a| !skip_socket(db.network_addr_to_socket(a)))
        .collect();
    if filtered.len() < want {
        let mut seen: std::collections::HashSet<SocketAddr> = filtered
            .iter()
            .map(|a| db.network_addr_to_socket(a))
            .collect();
        let fallback = db.select_outbound(select_cap, !pick_tried);
        for addr in db.filter_addresses(fallback, ban_list, connected_peers) {
            let sock = db.network_addr_to_socket(&addr);
            if skip_socket(sock) {
                continue;
            }
            if seen.insert(sock) {
                filtered.push(addr);
                if filtered.len() >= want {
                    break;
                }
            }
        }
    }
    filtered
}

/// Keep peers on the network P2P port when any are present. A testnet4 node
/// does not fill its outbound slots with mainnet `:8333` once `:48333` is known.
pub(crate) fn prefer_network_port(sockets: Vec<SocketAddr>, network_port: u16) -> Vec<SocketAddr> {
    let on_port: Vec<SocketAddr> = sockets
        .iter()
        .copied()
        .filter(|addr| addr.port() == network_port)
        .collect();
    if on_port.is_empty() { sockets } else { on_port }
}

const DIAL_COOLDOWN: std::time::Duration = std::time::Duration::from_secs(120);

static DIAL_FAILS: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashMap<SocketAddr, std::time::Instant>>,
> = std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::HashMap::new()));

pub(crate) fn note_dial_failure(addr: SocketAddr) {
    let mut fails = DIAL_FAILS.lock().unwrap_or_else(|e| e.into_inner());
    let now = std::time::Instant::now();
    fails.retain(|_, failed_at| now.duration_since(*failed_at) < DIAL_COOLDOWN);
    fails.insert(addr, now);
}

pub(crate) fn dial_is_cooled(addr: SocketAddr) -> bool {
    let mut fails = DIAL_FAILS.lock().unwrap_or_else(|e| e.into_inner());
    let now = std::time::Instant::now();
    fails.retain(|_, failed_at| now.duration_since(*failed_at) < DIAL_COOLDOWN);
    fails.contains_key(&addr)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::NodeConfig;
    use std::net::SocketAddr;

    #[test]
    fn on_port_peers_are_dialed_ahead_of_mainnet() {
        let mainnet: SocketAddr = "1.2.3.4:8333".parse().unwrap();
        let testnet4: SocketAddr = "5.6.7.8:48333".parse().unwrap();
        let chosen = prefer_network_port(vec![mainnet, testnet4], 48333);
        assert_eq!(chosen, vec![testnet4]);
        let only_mainnet = prefer_network_port(vec![mainnet], 48333);
        assert_eq!(only_mainnet, vec![mainnet]);
    }

    #[test]
    fn eight_full_relay_then_two_block_relay_and_a_feeler_is_not_counted() {
        use crate::network::peer::OutboundRole::{BlockRelayOnly, Feeler, FullRelay};
        let mut roles = vec![FullRelay; FULL_RELAY_OUTBOUND];
        assert_eq!(next_outbound_role(&roles, true), Some(BlockRelayOnly));
        roles.push(Feeler);
        assert_eq!(next_outbound_role(&roles, true), Some(BlockRelayOnly));
        roles.push(BlockRelayOnly);
        roles.push(BlockRelayOnly);
        assert_eq!(next_outbound_role(&roles, true), None);
        assert_eq!(next_outbound_role(&roles, false), None);
        let mut with_room = vec![FullRelay; FULL_RELAY_OUTBOUND - 1];
        with_room.push(Feeler);
        assert_eq!(next_outbound_role(&with_room, true), Some(FullRelay));
        let full = vec![FullRelay; FULL_RELAY_OUTBOUND];
        let mut both = full.clone();
        both.extend([BlockRelayOnly, BlockRelayOnly]);
        assert_eq!(next_outbound_role(&both, false), None);
        assert_eq!(next_outbound_role(&both, true), Some(Feeler));
    }

    #[test]
    fn ibd_active_opens_block_relay_slots_up_to_target_and_steady_state_stays_eight_plus_two() {
        use crate::network::peer::OutboundRole::{BlockRelayOnly, Feeler, FullRelay};
        let steady_full = [
            vec![FullRelay; FULL_RELAY_OUTBOUND],
            vec![BlockRelayOnly; BLOCK_RELAY_ONLY_OUTBOUND],
        ]
        .concat();

        // Steady-state ignores target_count above 8+2.
        assert!(open_outbound_roles(&steady_full, false, 96, 100).is_empty());

        // Active IBD opens BlockRelayOnly slots up to target_count.min(max_peers).
        let ibd_extra = open_outbound_roles(&steady_full, true, 96, 100);
        assert_eq!(
            ibd_extra.len(),
            96 - (FULL_RELAY_OUTBOUND + BLOCK_RELAY_ONLY_OUTBOUND)
        );
        assert!(ibd_extra.iter().all(|r| *r == BlockRelayOnly));

        // Capped by max_peers even when target_count is higher.
        let capped = open_outbound_roles(&steady_full, true, 96, 24);
        assert_eq!(
            capped.len(),
            24 - (FULL_RELAY_OUTBOUND + BLOCK_RELAY_ONLY_OUTBOUND)
        );

        // Feelers do not consume IBD roster slots, and missing FullRelay slots fill first.
        let partial = vec![FullRelay, FullRelay, Feeler];
        let opened = open_outbound_roles(&partial, true, 16, 100);
        assert_eq!(opened.len(), 14);
        assert_eq!(
            opened.iter().filter(|r| **r == FullRelay).count(),
            FULL_RELAY_OUTBOUND - 2
        );
        assert_eq!(
            opened.iter().filter(|r| **r == BlockRelayOnly).count(),
            14 - (FULL_RELAY_OUTBOUND - 2)
        );
    }

    #[test]
    fn open_outbound_roles_for_frontier_caps_temporary_helpers_at_8_and_tears_down_after_ibd() {
        use crate::network::peer::OutboundRole::{BlockRelayOnly, FullRelay};

        let steady_full = [
            vec![FullRelay; FULL_RELAY_OUTBOUND],
            vec![BlockRelayOnly; BLOCK_RELAY_ONLY_OUTBOUND],
        ]
        .concat();

        // After IBD ends, no temporary helpers are opened.
        assert!(
            open_outbound_roles_for_frontier(
                &steady_full,
                false,
                IBD_FRONTIER_HELPER_OUTBOUND,
                100
            )
            .is_empty()
        );

        // During IBD, opens exactly 8 temporary BlockRelayOnly helpers (18 total).
        let helpers =
            open_outbound_roles_for_frontier(&steady_full, true, IBD_FRONTIER_HELPER_OUTBOUND, 100);
        assert_eq!(helpers.len(), IBD_FRONTIER_HELPER_OUTBOUND);
        assert!(helpers.iter().all(|r| *r == BlockRelayOnly));

        // Respects max_peers ceiling below 18.
        let capped =
            open_outbound_roles_for_frontier(&steady_full, true, IBD_FRONTIER_HELPER_OUTBOUND, 14);
        assert_eq!(capped.len(), 4);
    }

    #[test]
    fn select_outbound_with_fallback_uses_new_when_tried_only_has_connected_peers() {
        use crate::network::address_db::AddressDatabase;
        use crate::network::protocol::NetworkAddress;
        use blvm_protocol::service_flags::standard::NODE_NETWORK;

        let mut db = AddressDatabase::new(64);
        let make_addr = |last_octet: u8| -> (SocketAddr, NetworkAddress) {
            let sock: SocketAddr = format!("203.0.113.{last_octet}:8333").parse().unwrap();
            let mut ip = [0u8; 16];
            ip[10] = 0xff;
            ip[11] = 0xff;
            ip[12] = 203;
            ip[13] = 0;
            ip[14] = 113;
            ip[15] = last_octet;
            let net_addr = NetworkAddress {
                time: current_timestamp() as u32,
                services: NODE_NETWORK,
                ip,
                port: 8333,
            };
            (sock, net_addr)
        };

        let (tried_sock, tried_net) = make_addr(1);
        let (new_sock, new_net) = make_addr(2);
        db.add_address(tried_net, NODE_NETWORK);
        db.promote_tried(tried_sock);
        db.add_address(new_net, NODE_NETWORK);

        let bans = std::collections::HashMap::new();
        // Tried table has only the already-connected peer; pick_tried=true must fall back to New.
        let picked =
            select_outbound_with_fallback(&db, 16, 4, true, &bans, &[tried_sock], |_| false);
        let picked_socks: Vec<SocketAddr> = picked
            .iter()
            .map(|a| db.network_addr_to_socket(a))
            .collect();
        assert_eq!(picked_socks, vec![new_sock]);

        // When Tried only holds a cooled/evicted peer, skip_socket must skip it and fall back to New.
        let picked_cooled =
            select_outbound_with_fallback(&db, 16, 4, true, &bans, &[], |s| s == tried_sock);
        let picked_cooled_socks: Vec<SocketAddr> = picked_cooled
            .iter()
            .map(|a| db.network_addr_to_socket(a))
            .collect();
        assert_eq!(picked_cooled_socks, vec![new_sock]);
    }

    #[test]
    fn feeler_delay_means_one_hundred_twenty_seconds() {
        use std::time::{Duration, Instant};
        assert_eq!(FEELER_DELAY_MEAN_MICROS, 120_000_000);
        let half = feeler_delay(0.5);
        let expected = (-0.5f64.ln() * 120_000_000.0).round() as u64;
        assert_eq!(half, Duration::from_micros(expected));
        assert!(half > Duration::from_secs(80) && half < Duration::from_secs(90));
        let now = Instant::now();
        let mut schedule = FeelerSchedule::default();
        assert!(schedule.due(now));
        schedule.arm(now, Duration::from_secs(120));
        assert!(!schedule.due(now));
        assert!(schedule.due(now + Duration::from_secs(120)));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn discover_peers_from_dns_unknown_network_is_noop() {
        let listen: SocketAddr = "127.0.0.1:18450".parse().unwrap();
        let nm = NetworkManager::new(listen);
        nm.discover_peers_from_dns("regtest", 8333, &NodeConfig::default())
            .await
            .unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn connect_peers_from_database_empty_returns_zero() {
        let listen: SocketAddr = "127.0.0.1:18451".parse().unwrap();
        let nm = NetworkManager::new(listen);
        let connected = nm.connect_peers_from_database(8).await.unwrap();
        assert_eq!(connected, 0);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn connect_persistent_peers_smoke() {
        let listen: SocketAddr = "127.0.0.1:18452".parse().unwrap();
        let nm = NetworkManager::new(listen);
        let peer: SocketAddr = "127.0.0.1:18453".parse().unwrap();
        nm.connect_persistent_peers(&[peer]).await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn discover_peers_from_dns_mainnet_and_testnet_smoke() {
        let listen: SocketAddr = "127.0.0.1:18454".parse().unwrap();
        let nm = NetworkManager::new(listen);
        let config = NodeConfig::default();
        nm.discover_peers_from_dns("mainnet", 8333, &config)
            .await
            .unwrap();
        nm.discover_peers_from_dns("testnet", 18333, &config)
            .await
            .unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn connect_to_peer_unreachable_returns_error() {
        let listen: SocketAddr = "127.0.0.1:18455".parse().unwrap();
        let nm = NetworkManager::new(listen);
        let dead: SocketAddr = "127.0.0.1:1".parse().unwrap();
        assert!(nm.connect_to_peer(dead).await.is_err());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn ibd_evict_lock_keeps_node_network_and_redials_after_session() {
        use crate::config::RequestTimeoutConfig;
        use crate::network::transport::TransportPreference;
        use blvm_protocol::service_flags::standard::NODE_NETWORK;

        let mut cfg = NodeConfig::default();
        let mut timeouts = RequestTimeoutConfig::default();
        timeouts.connect_timeout_secs = 1;
        cfg.request_timeouts = Some(timeouts);
        let nm = Arc::new(NetworkManager::with_config(
            "127.0.0.1:0".parse().unwrap(),
            8,
            TransportPreference::TCP_ONLY,
            Some(&cfg),
        ));
        let addr: SocketAddr = "203.0.113.5:8333".parse().unwrap();
        let mut ip = [0u8; 16];
        ip[10] = 0xff;
        ip[11] = 0xff;
        ip[12] = 203;
        ip[13] = 0;
        ip[14] = 113;
        ip[15] = 5;
        nm.address_database().write().await.add_address(
            crate::network::protocol::NetworkAddress {
                time: current_timestamp() as u32,
                services: NODE_NETWORK,
                ip,
                port: 8333,
            },
            NODE_NETWORK,
        );
        nm.evict_ibd_peer(addr);
        let services = nm.address_database().read().await.services_for_socket(addr);
        assert_ne!(services & NODE_NETWORK, 0);
        nm.clear_ibd_evicted_ips();
        Arc::clone(&nm).spawn_outbound_reconnect_attempt(addr);
        tokio::time::sleep(std::time::Duration::from_millis(400)).await;
        assert!(
            nm.peer_reconnection_queue()
                .lock()
                .await
                .contains_key(&addr)
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn dial_outbound_candidates_does_not_self_deadlock_on_contended_peer_manager() {
        use crate::config::RequestTimeoutConfig;
        use crate::network::transport::TransportPreference;
        use tokio::net::TcpListener;

        // Both listeners bind loopback; eclipse prevention allows up to 3 peers per /24.
        let l1 = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let l2 = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let a1 = l1.local_addr().unwrap();
        let a2 = l2.local_addr().unwrap();

        let accept1 = tokio::spawn(async move {
            let _ = l1.accept().await;
            tokio::time::sleep(std::time::Duration::from_secs(2)).await;
        });
        let accept2 = tokio::spawn(async move {
            let _ = l2.accept().await;
            tokio::time::sleep(std::time::Duration::from_secs(2)).await;
        });

        let mut cfg = NodeConfig::default();
        let mut timeouts = RequestTimeoutConfig::default();
        timeouts.connect_timeout_secs = 2;
        cfg.request_timeouts = Some(timeouts);
        let nm = Arc::new(NetworkManager::with_config(
            "127.0.0.1:0".parse().unwrap(),
            8,
            TransportPreference::TCP_ONLY,
            Some(&cfg),
        ));

        // Hold `peer_manager` briefly while both `connect_to_peer` sub-futures inside
        // `FuturesUnordered` queue on `peer_manager.lock().await`. When released, the
        // first sub-future completes while the second holds the next FIFO waiter permit;
        // `dial_outbound_candidates` must drop the stream before locking `peer_manager`
        // to stamp roles so it cannot self-deadlock.
        let nm_hold = Arc::clone(&nm);
        let holder = tokio::spawn(async move {
            let _guard = nm_hold.peer_manager_mutex().lock().await;
            tokio::time::sleep(std::time::Duration::from_millis(80)).await;
        });
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;

        let res = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            nm.dial_outbound_candidates(
                vec![a1, a2],
                vec![
                    peer::OutboundRole::FullRelay,
                    peer::OutboundRole::BlockRelayOnly,
                ],
                24,
            ),
        )
        .await;
        assert!(
            res.is_ok(),
            "dial_outbound_candidates deadlocked under peer_manager contention"
        );
        let (connected, roles_filled) = res.unwrap();
        assert_eq!(connected, 2);
        assert!(roles_filled);
        let _ = holder.await;
        accept1.abort();
        accept2.abort();
    }

    #[tokio::test]
    async fn a_dialed_peer_has_its_role_before_peer_connected() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let nm = Arc::new(NetworkManager::new("127.0.0.1:0".parse().unwrap()));

        // Hold the dial between inserting the peer and queueing `PeerConnected`.
        let held = nm.peer_diversity_for_test().lock().await;
        let dialer = Arc::clone(&nm);
        let dial = tokio::spawn(async move {
            dialer
                .dial_outbound_candidates(vec![addr], vec![peer::OutboundRole::BlockRelayOnly], 1)
                .await
        });
        let role = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                let inserted = nm
                    .peer_manager_mutex()
                    .lock()
                    .await
                    .get_peer(&TransportAddr::Tcp(addr))
                    .map(|p| p.outbound_role());
                if let Some(role) = inserted {
                    break role;
                }
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(role, Some(peer::OutboundRole::BlockRelayOnly));
        assert!(nm.drain_peer_messages_for_test().await.is_empty());
        drop(held);

        assert_eq!(dial.await.unwrap(), (1, true));
        assert!(matches!(
            nm.drain_peer_messages_for_test().await.as_slice(),
            [NetworkMessage::PeerConnected(TransportAddr::Tcp(a))] if *a == addr
        ));
    }

    #[tokio::test]
    async fn a_refused_peer_gives_its_role_back() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let nm = NetworkManager::with_config(
            "127.0.0.1:0".parse().unwrap(),
            0,
            crate::network::transport::TransportPreference::TCP_ONLY,
            None,
        );
        let roles = OpenRoles::new(vec![peer::OutboundRole::Feeler]);
        assert!(nm.connect_with_roles(addr, Some(&roles)).await.is_err());
        assert_eq!(roles.take(), Some(peer::OutboundRole::Feeler));
    }

    async fn role_of(nm: &NetworkManager, addr: SocketAddr) -> Option<peer::OutboundRole> {
        nm.peer_manager_mutex()
            .lock()
            .await
            .get_peer(&TransportAddr::Tcp(addr))
            .and_then(|p| p.outbound_role())
    }

    #[test]
    fn roles_are_filled_only_once_their_dials_settle() {
        use peer::OutboundRole::{BlockRelayOnly, FullRelay};
        let roles = OpenRoles::new(vec![FullRelay, BlockRelayOnly]);
        assert_eq!(roles.take(), Some(FullRelay));
        roles.settled();
        assert!(!roles.filled());
        assert_eq!(roles.take(), Some(BlockRelayOnly));
        assert_eq!(roles.take(), None);
        assert!(!roles.filled());
        roles.give_back(BlockRelayOnly);
        assert!(!roles.filled());
        assert_eq!(roles.take(), Some(BlockRelayOnly));
        roles.settled();
        assert!(roles.filled());
    }

    #[tokio::test]
    async fn batch_dials_fill_roles_in_order_and_skip_failures() {
        use peer::OutboundRole::{BlockRelayOnly, FullRelay};
        let mut listeners = Vec::new();
        let mut addrs = Vec::new();
        for _ in 0..3 {
            let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            addrs.push(l.local_addr().unwrap());
            listeners.push(l);
        }
        let dead: SocketAddr = "198.51.100.201:8333".parse().unwrap();
        note_dial_failure(dead);
        let nm = NetworkManager::new("127.0.0.1:0".parse().unwrap());
        let result = nm
            .dial_outbound_candidates(
                vec![dead, addrs[0], addrs[1], addrs[2]],
                vec![FullRelay, BlockRelayOnly],
                1,
            )
            .await;
        assert_eq!(result, (2, true));
        assert_eq!(role_of(&nm, addrs[0]).await, Some(FullRelay));
        assert_eq!(role_of(&nm, addrs[1]).await, Some(BlockRelayOnly));
        assert_eq!(nm.peer_manager_mutex().lock().await.peer_count(), 2);

        let nm = NetworkManager::new("127.0.0.1:0".parse().unwrap());
        let result = nm
            .dial_outbound_candidates(vec![addrs[2], dead], vec![FullRelay, BlockRelayOnly], 1)
            .await;
        assert_eq!(result, (1, false));
        assert_eq!(role_of(&nm, addrs[2]).await, Some(FullRelay));
    }

    #[tokio::test]
    async fn single_dials_carry_the_requested_role() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        for role in [
            peer::OutboundRole::Feeler,
            peer::OutboundRole::BlockRelayOnly,
        ] {
            let nm = NetworkManager::new("127.0.0.1:0".parse().unwrap());
            nm.connect_with_role(addr, role).await.unwrap();
            assert_eq!(role_of(&nm, addr).await, Some(role));
        }
        let nm = NetworkManager::new("127.0.0.1:0".parse().unwrap());
        nm.connect_to_peer(addr).await.unwrap();
        assert_eq!(role_of(&nm, addr).await, None);
    }

    #[tokio::test]
    async fn startup_anchors_connect_as_block_relay_only() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let dead: SocketAddr = "198.51.100.202:8333".parse().unwrap();
        note_dial_failure(dead);
        let nm = NetworkManager::new("127.0.0.1:0".parse().unwrap());
        {
            let mut db = nm.address_database().write().await;
            db.remember_anchor(addr);
            db.remember_anchor(dead);
        }
        nm.connect_startup_anchors().await;
        assert_eq!(
            role_of(&nm, addr).await,
            Some(peer::OutboundRole::BlockRelayOnly)
        );
        assert_eq!(nm.drain_peer_messages_for_test().await.len(), 1);
        // An anchor that is already connected is left alone.
        nm.connect_startup_anchors().await;
        assert!(nm.drain_peer_messages_for_test().await.is_empty());
        assert_eq!(nm.peer_manager_mutex().lock().await.peer_count(), 1);
    }

    #[tokio::test]
    async fn a_feeler_dial_connects_with_the_feeler_role() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let dead: SocketAddr = "198.51.100.203:8333".parse().unwrap();
        note_dial_failure(dead);
        let nm = NetworkManager::new("127.0.0.1:0".parse().unwrap());
        // Slots are open, so no feeler is due.
        assert_eq!(nm.dial_one_feeler().await.unwrap(), 0);
        assert_eq!(nm.connect_feeler(None).await, 0);
        assert_eq!(nm.connect_feeler(Some(dead)).await, 0);
        assert_eq!(nm.connect_feeler(Some(addr)).await, 1);
        assert_eq!(role_of(&nm, addr).await, Some(peer::OutboundRole::Feeler));
    }

    async fn make_role_peer(
        role: Option<peer::OutboundRole>,
        announced_block: bool,
    ) -> (peer::Peer, tokio::net::TcpStream) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let client = tokio::net::TcpStream::connect(addr).await.unwrap();
        let (server, _) = listener.accept().await.unwrap();
        let mut p = peer::Peer::from_tcp_stream_split(
            server,
            addr,
            tx,
            crate::network::protocol::MAX_PROTOCOL_MESSAGE_LENGTH,
        );
        p.set_is_outbound(true);
        p.set_outbound_role(role);
        if announced_block {
            p.record_block_announcement();
        }
        (p, client)
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn feeler_verack_promotes_tried_and_disconnects_without_gossip() {
        use crate::network::protocol::ProtocolMessage;
        use tokio::io::AsyncReadExt;

        let nm = NetworkManager::new("127.0.0.1:0".parse().unwrap());
        let feeler_addr: SocketAddr = "198.51.100.77:8333".parse().unwrap();
        let (p, mut client) = make_role_peer(Some(peer::OutboundRole::Feeler), false).await;
        {
            let mut pm = nm.peer_manager_mutex().lock().await;
            pm.add_peer(TransportAddr::Tcp(feeler_addr), p).unwrap();
        }
        {
            let mut states = nm.peer_states().write().await;
            let mut state = blvm_protocol::network::PeerState::new();
            state.version = 70016;
            states.insert(feeler_addr, state);
        }

        nm.dispatch_protocol_message(feeler_addr, &ProtocolMessage::Verack, Vec::new())
            .await
            .unwrap();

        // Anchor table must not be polluted by a feeler.
        assert!(
            nm.address_database()
                .write()
                .await
                .anchor_sockets()
                .is_empty(),
            "feeler Verack must not overwrite block-relay anchors"
        );

        // Connection must be closed without sending FeeFilter, GetAddr, or SendHeaders.
        let mut buf = [0u8; 64];
        let read_res =
            tokio::time::timeout(std::time::Duration::from_millis(500), client.read(&mut buf))
                .await
                .expect("feeler peer socket should close promptly on Verack")
                .unwrap();
        assert_eq!(
            read_res, 0,
            "feeler must not send FeeFilter/GetAddr/SendHeaders before closing"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn block_relay_only_verack_remembers_anchor_and_skips_tx_gossip() {
        use crate::network::protocol::ProtocolMessage;
        use tokio::io::AsyncReadExt;

        let nm = NetworkManager::new("127.0.0.1:0".parse().unwrap());
        let peer_addr: SocketAddr = "203.0.113.42:8333".parse().unwrap();
        let (p, mut client) = make_role_peer(Some(peer::OutboundRole::BlockRelayOnly), false).await;
        {
            let mut pm = nm.peer_manager_mutex().lock().await;
            pm.add_peer(TransportAddr::Tcp(peer_addr), p).unwrap();
        }
        {
            let mut states = nm.peer_states().write().await;
            let mut state = blvm_protocol::network::PeerState::new();
            state.version = 70016;
            states.insert(peer_addr, state);
        }

        nm.dispatch_protocol_message(peer_addr, &ProtocolMessage::Verack, Vec::new())
            .await
            .unwrap();

        assert_eq!(
            nm.address_database().write().await.anchor_sockets(),
            vec![peer_addr],
            "BlockRelayOnly Verack must record peer as startup anchor"
        );

        // Read wire bytes sent on Verack: should contain sendheaders, not feefilter or getaddr.
        let mut received = Vec::new();
        let mut tmp = [0u8; 512];
        while let Ok(Ok(n)) =
            tokio::time::timeout(std::time::Duration::from_millis(150), client.read(&mut tmp)).await
        {
            if n == 0 {
                break;
            }
            received.extend_from_slice(&tmp[..n]);
        }
        assert!(
            received.windows(11).any(|w| w == b"sendheaders"),
            "BlockRelayOnly Verack must still send SendHeaders"
        );
        assert!(
            !received.windows(9).any(|w| w == b"feefilter"),
            "BlockRelayOnly Verack must NOT send FeeFilter"
        );
        assert!(
            !received.windows(7).any(|w| w == b"getaddr"),
            "BlockRelayOnly Verack must NOT send GetAddr"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn close_temporary_ibd_helpers_keeps_best_distinct_netgroups_and_records_anchors() {
        let nm = NetworkManager::new("127.0.0.1:0".parse().unwrap());
        let a_good: SocketAddr = "203.0.10.1:8333".parse().unwrap();
        let a_same_netgroup: SocketAddr = "203.0.20.2:8333".parse().unwrap();
        let b_good: SocketAddr = "198.51.30.3:8333".parse().unwrap();
        let c_silent: SocketAddr = "192.0.2.4:8333".parse().unwrap();

        let (p1, _c1) = make_role_peer(Some(peer::OutboundRole::BlockRelayOnly), true).await;
        let (p2, _c2) = make_role_peer(Some(peer::OutboundRole::BlockRelayOnly), true).await;
        let (p3, _c3) = make_role_peer(Some(peer::OutboundRole::BlockRelayOnly), true).await;
        let (p4, _c4) = make_role_peer(Some(peer::OutboundRole::BlockRelayOnly), false).await;

        {
            let mut pm = nm.peer_manager_mutex().lock().await;
            pm.add_peer(TransportAddr::Tcp(a_good), p1).unwrap();
            pm.add_peer(TransportAddr::Tcp(a_same_netgroup), p2)
                .unwrap();
            pm.add_peer(TransportAddr::Tcp(b_good), p3).unwrap();
            pm.add_peer(TransportAddr::Tcp(c_silent), p4).unwrap();
        }

        let closed = nm.close_temporary_ibd_helpers().await;
        assert_eq!(closed, 2, "must close 2 excess BlockRelayOnly IBD helpers");

        let anchors = nm.address_database().write().await.anchor_sockets();
        assert_eq!(anchors.len(), 2);
        assert!(
            anchors.contains(&b_good),
            "distinct-netgroup announcer 198.51.30.3 must be kept as anchor"
        );
        assert!(
            anchors.contains(&a_good) || anchors.contains(&a_same_netgroup),
            "one announcer from 203.0/16 must be kept as anchor"
        );
        assert!(
            !(anchors.contains(&a_good) && anchors.contains(&a_same_netgroup)),
            "must prefer distinct /16 netgroups over keeping two from 203.0/16"
        );
        assert!(
            !anchors.contains(&c_silent),
            "silent peer must not beat block announcers"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn public_ipv4_eclipse_diversity_caps_same_slash16_at_one() {
        let nm = NetworkManager::new("127.0.0.1:0".parse().unwrap());
        let pub1: std::net::IpAddr = "203.0.1.1".parse().unwrap();
        let pub2: std::net::IpAddr = "203.0.2.2".parse().unwrap();
        let pub3: std::net::IpAddr = "203.1.1.1".parse().unwrap();

        assert!(nm.check_eclipse_prevention_async(pub1).await);
        nm.add_peer_diversity(pub1).await;
        assert!(
            !nm.check_eclipse_prevention_async(pub2).await,
            "second public IP in same /16 must be rejected"
        );
        assert!(
            nm.check_eclipse_prevention_async(pub3).await,
            "public IP in a different /16 must be allowed"
        );
        nm.remove_peer_diversity_async(pub1).await;
        assert!(nm.check_eclipse_prevention_async(pub2).await);

        let local: std::net::IpAddr = "127.0.0.1".parse().unwrap();
        for _ in 0..3 {
            assert!(nm.check_eclipse_prevention_async(local).await);
            nm.add_peer_diversity(local).await;
        }
        assert!(
            !nm.check_eclipse_prevention_async(local).await,
            "loopback allows 3 peers then caps"
        );
    }
}
