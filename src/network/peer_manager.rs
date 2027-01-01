//! Peer tables, scoring, rate limits, and eviction helpers used by the network manager.

/// Maximum number of outbound peers to protect from eviction/disconnect.
/// Core-style: keep best N peers when rotating outbound connections.
pub const MAX_OUTBOUND_PEERS_TO_PROTECT_FROM_DISCONNECT: usize = 4;

/// Number of outbound slots reserved inside `PeerManager::max_peers` so inbound floods
/// cannot block steady-state outbound dials (8 full-relay + 2 block-relay-only + feeler + extra).
pub(crate) const OUTBOUND_SLOT_RESERVE: usize = 12;

/// True for loopback, RFC1918 private LAN, link-local, or IPv6 ULA addresses.
/// Public routable addresses return `false` and get stricter /16 (IPv4) / /32 (IPv6) diversity.
pub(crate) fn is_local_or_private_ip(ip: std::net::IpAddr) -> bool {
    match ip {
        std::net::IpAddr::V4(v4) => {
            v4.is_loopback()
                || v4.is_private()
                || v4.is_link_local()
                || v4.is_unspecified()
                || v4.is_broadcast()
        }
        std::net::IpAddr::V6(v6) => {
            let seg0 = v6.segments()[0];
            v6.is_loopback()
                || v6.is_unspecified()
                || (seg0 & 0xfe00) == 0xfc00 // fc00::/7 ULA
                || (seg0 & 0xffc0) == 0xfe80 // fe80::/10 link-local
        }
    }
}

/// Netgroup key used for outbound diversity and inbound eviction clustering.
/// - Public IPv4: `/16` (`[0, 4, a, b]`)
/// - Private/loopback IPv4: `/24` (`[1, a, b, c]`)
/// - IPv6: `/32` (`[b0, b1, b2, b3]`)
pub(crate) fn outbound_netgroup_key(ip: std::net::IpAddr) -> [u8; 4] {
    match ip {
        std::net::IpAddr::V4(v4) => {
            let o = v4.octets();
            if is_local_or_private_ip(ip) {
                [1, o[0], o[1], o[2]]
            } else {
                [0, 4, o[0], o[1]]
            }
        }
        std::net::IpAddr::V6(v6) => {
            let o = v6.octets();
            [o[0], o[1], o[2], o[3]]
        }
    }
}

/// Max simultaneous outbound connections allowed in a single netgroup.
/// Public IPv4 `/16` and public IPv6 `/32` allow 1; loopback/private LAN allow 3.
pub(crate) fn outbound_netgroup_limit(ip: std::net::IpAddr) -> usize {
    if is_local_or_private_ip(ip) { 3 } else { 1 }
}

use crate::utils::current_timestamp;
use anyhow::Result;
use std::collections::HashMap;
use std::net::SocketAddr;

use super::peer;
use super::transport::TransportAddr;

/// Peer manager for tracking connected peers
///
/// Uses TransportAddr as key to support all transport types (TCP, Quinn, Iroh).
/// This allows proper peer identification for Iroh (NodeId) while maintaining
/// compatibility with TCP/Quinn (SocketAddr).
pub struct PeerManager {
    peers: HashMap<TransportAddr, peer::Peer>,
    max_peers: usize,
    /// Inbound handshakes that have reserved a slot but are not in `peers` yet.
    pending_inbound: usize,
    /// Inbound Iroh slots, held for as long as their connection is in `peers`.
    #[cfg(feature = "iroh")]
    iroh_slots: HashMap<TransportAddr, super::startup::IrohInboundSlot>,
}

impl PeerManager {
    pub fn new(max_peers: usize) -> Self {
        Self {
            peers: HashMap::new(),
            max_peers,
            pending_inbound: 0,
            #[cfg(feature = "iroh")]
            iroh_slots: HashMap::new(),
        }
    }

    #[cfg(feature = "iroh")]
    pub(crate) fn add_iroh_inbound(
        &mut self,
        addr: TransportAddr,
        peer: peer::Peer,
        slot: super::startup::IrohInboundSlot,
    ) -> Result<()> {
        self.add_inbound_peer(addr.clone(), peer)?;
        self.iroh_slots.insert(addr, slot);
        Ok(())
    }

    /// Insert an inbound peer that already holds a reservation from [`Self::admit_inbound`].
    pub(crate) fn add_inbound_peer(
        &mut self,
        addr: TransportAddr,
        mut peer: peer::Peer,
    ) -> Result<()> {
        if self.pending_inbound == 0 {
            peer.shutdown_connection();
            return Err(anyhow::anyhow!("Inbound peer slot was not reserved"));
        }
        self.add_peer(addr, peer)?;
        self.pending_inbound -= 1;
        Ok(())
    }

    /// Reserve one inbound slot, evicting an inbound peer when the inbound table is full.
    ///
    /// Pending handshakes count against both `max_peers` and `max_inbound_peers`.
    pub(crate) fn admit_inbound(&mut self) -> (bool, Option<TransportAddr>) {
        if self.try_reserve_inbound() {
            return (true, None);
        }
        let Some(victim) = self.select_inbound_eviction_candidate() else {
            return (false, None);
        };
        if let Some(peer) = self.get_peer_mut(&victim) {
            peer.shutdown_connection();
        }
        self.remove_peer(&victim);
        if self.try_reserve_inbound() {
            (true, Some(victim))
        } else {
            (false, Some(victim))
        }
    }

    fn try_reserve_inbound(&mut self) -> bool {
        if self.peers.len() + self.pending_inbound >= self.max_peers {
            return false;
        }
        if self.inbound_count() + self.pending_inbound >= self.max_inbound_peers() {
            return false;
        }
        self.pending_inbound += 1;
        true
    }

    pub(crate) fn release_inbound_reservation(&mut self) {
        self.pending_inbound = self.pending_inbound.saturating_sub(1);
    }

    pub fn add_peer(&mut self, addr: TransportAddr, mut peer: peer::Peer) -> Result<()> {
        if self.peers.len() >= self.max_peers && !self.peers.contains_key(&addr) {
            peer.shutdown_connection();
            return Err(anyhow::anyhow!("Maximum peer limit reached"));
        }
        #[cfg(feature = "iroh")]
        self.iroh_slots.remove(&addr);
        if let Some(mut old) = self.peers.insert(addr, peer) {
            old.shutdown_connection();
        }
        Ok(())
    }

    pub fn remove_peer(&mut self, addr: &TransportAddr) -> Option<peer::Peer> {
        #[cfg(feature = "iroh")]
        self.iroh_slots.remove(addr);
        self.peers.remove(addr)
    }

    pub fn get_peer(&self, addr: &TransportAddr) -> Option<&peer::Peer> {
        self.peers.get(addr)
    }

    pub fn get_peer_mut(&mut self, addr: &TransportAddr) -> Option<&mut peer::Peer> {
        self.peers.get_mut(addr)
    }

    pub fn peer_count(&self) -> usize {
        self.peers.len()
    }

    pub fn peer_addresses(&self) -> Vec<TransportAddr> {
        self.peers.keys().cloned().collect()
    }

    /// Get peer addresses as SocketAddr (for backward compatibility)
    /// Only returns SocketAddr for TCP/Quinn peers, skips Iroh peers
    pub fn peer_socket_addresses(&self) -> Vec<SocketAddr> {
        self.peers
            .keys()
            .flat_map(|addr| {
                match addr {
                    TransportAddr::Tcp(sock) => Some(*sock),
                    #[cfg(feature = "quinn")]
                    TransportAddr::Quinn(sock) => Some(*sock),
                    #[cfg(feature = "iroh")]
                    TransportAddr::Iroh(_) => None, // Iroh peers don't have SocketAddr
                }
            })
            .collect()
    }

    /// Peers that take part in address gossip.
    pub(crate) fn addr_relay_socket_addresses(&self) -> Vec<SocketAddr> {
        self.peers
            .iter()
            .filter(|(_, peer)| {
                !matches!(
                    peer.outbound_role(),
                    Some(peer::OutboundRole::BlockRelayOnly | peer::OutboundRole::Feeler)
                )
            })
            .filter_map(|(addr, _)| match addr {
                TransportAddr::Tcp(sock) => Some(*sock),
                #[cfg(feature = "quinn")]
                TransportAddr::Quinn(sock) => Some(*sock),
                #[cfg(feature = "iroh")]
                TransportAddr::Iroh(_) => None,
            })
            .collect()
    }

    /// Get peer addresses suitable for IBD full-history block download.
    ///
    /// Bitcoin Core 25+ sets NODE_NETWORK_LIMITED (0x400) alongside NODE_NETWORK (0x1) even
    /// on non-pruned archive nodes as a BIP159 capability advertisement. Filtering on
    /// NODE_NETWORK_LIMITED alone therefore excludes all modern full-history peers.
    ///
    /// Correct logic: a peer is "full-history" if it explicitly advertises NODE_NETWORK (0x1)
    /// — the flag that means "I have the complete blockchain". NODE_NETWORK_LIMITED without
    /// NODE_NETWORK means a genuinely pruned node (serves only recent blocks).
    /// Peers with services == 0 (version not yet received) are included optimistically.
    /// Falls back to all peers if no full-history peers are known.
    pub fn peer_socket_addresses_for_ibd(&self) -> Vec<SocketAddr> {
        use blvm_protocol::service_flags::standard::{NODE_NETWORK, NODE_NETWORK_LIMITED};
        let full_history: Vec<SocketAddr> = self
            .peers
            .iter()
            .filter_map(|(addr, peer)| {
                let services = peer.services();
                // Unknown services (version not yet received): include optimistically.
                if services != 0 {
                    let has_full_network = (services & NODE_NETWORK) != 0;
                    let has_limited_only =
                        !has_full_network && (services & NODE_NETWORK_LIMITED) != 0;
                    // Exclude only genuinely pruned-only peers (LIMITED without NETWORK).
                    // Nodes advertising both NODE_NETWORK and NODE_NETWORK_LIMITED are treated
                    // as archive: NODE_NETWORK is the authoritative "full blockchain" claim.
                    if has_limited_only {
                        return None;
                    }
                }
                match addr {
                    TransportAddr::Tcp(sock) => Some(*sock),
                    #[cfg(feature = "quinn")]
                    TransportAddr::Quinn(sock) => Some(*sock),
                    #[cfg(feature = "iroh")]
                    TransportAddr::Iroh(_) => None,
                }
            })
            .collect();
        if full_history.is_empty() {
            // No confirmed full-history peers. Fall back to ALL peers so IBD can
            // make progress on networks where archival nodes are hard to reach.
            // The download workers will detect inability to serve old blocks via timeout
            // and eventually evict those peers through MAX_CONSECUTIVE_TIMEOUT_FAILURES.
            tracing::warn!(
                "IBD: no full-history peers found (all {} peer(s) may be pruned); using all peers as fallback",
                self.peers.len()
            );
            self.peer_socket_addresses()
        } else {
            full_history
        }
    }

    /// Get governance-enabled peers (peers with NODE_GOVERNANCE service flag)
    #[cfg(feature = "governance")]
    pub fn get_governance_peers(&self) -> Vec<(TransportAddr, SocketAddr)> {
        use crate::network::protocol::NODE_GOVERNANCE;
        self.peers
            .iter()
            .filter_map(|(transport_addr, peer)| {
                if peer.has_service(NODE_GOVERNANCE) {
                    match transport_addr {
                        TransportAddr::Tcp(sock) => Some((transport_addr.clone(), *sock)),
                        #[cfg(feature = "quinn")]
                        TransportAddr::Quinn(sock) => Some((transport_addr.clone(), *sock)),
                        #[cfg(feature = "iroh")]
                        TransportAddr::Iroh(_) => None, // Iroh peers have no TCP SocketAddr in the peer table
                    }
                } else {
                    None
                }
            })
            .collect()
    }

    pub fn can_accept_peer(&self) -> bool {
        self.peers.len() < self.max_peers
    }

    pub fn max_peers(&self) -> usize {
        self.max_peers
    }

    /// Number of currently connected inbound peers.
    pub(crate) fn inbound_count(&self) -> usize {
        self.peers.values().filter(|p| !p.is_outbound()).count()
    }

    /// Number of currently connected outbound peers.
    pub(crate) fn outbound_count(&self) -> usize {
        self.peers.values().filter(|p| p.is_outbound()).count()
    }

    /// Maximum inbound connections allowed while keeping outbound slots reserved.
    /// Scales smoothly for small `max_peers` (e.g. unit tests with `max_peers = 8`).
    pub(crate) fn max_inbound_peers(&self) -> usize {
        let reserve = OUTBOUND_SLOT_RESERVE.min(self.max_peers / 2);
        self.max_peers.saturating_sub(reserve)
    }

    /// True if a new inbound peer can be accepted without intruding on reserved outbound slots.
    pub(crate) fn can_accept_inbound(&self) -> bool {
        self.peers.len() + self.pending_inbound < self.max_peers
            && self.inbound_count() + self.pending_inbound < self.max_inbound_peers()
    }

    /// Select one inbound peer to evict when the inbound table is full.
    /// Protects up to 4 lowest-ping peers, 4 most-recent block announcers, and the longest-connected
    /// half of remaining candidates; then evicts the newest peer from the largest netgroup.
    pub(crate) fn select_inbound_eviction_candidate(&self) -> Option<TransportAddr> {
        use std::collections::{HashMap, HashSet};

        #[derive(Clone)]
        struct Candidate {
            addr: TransportAddr,
            netgroup: Option<[u8; 4]>,
            ping_secs: f64,
            last_block: u64,
            conntime: u64,
        }

        let mut candidates: Vec<Candidate> = self
            .peers
            .iter()
            .filter(|(_, p)| !p.is_outbound() && !p.is_manual())
            .map(|(addr, p)| {
                let netgroup = match addr {
                    TransportAddr::Tcp(sa) => Some(outbound_netgroup_key(sa.ip())),
                    #[cfg(feature = "quinn")]
                    TransportAddr::Quinn(sa) => Some(outbound_netgroup_key(sa.ip())),
                    #[cfg(feature = "iroh")]
                    TransportAddr::Iroh(_) => None,
                };
                let ping = p.ping_secs();
                Candidate {
                    addr: addr.clone(),
                    netgroup,
                    ping_secs: if ping > 0.0 && ping.is_finite() {
                        ping
                    } else {
                        f64::INFINITY
                    },
                    last_block: p.last_block_announcement().unwrap_or(0),
                    conntime: p.conntime(),
                }
            })
            .collect();

        if candidates.is_empty() {
            return None;
        }

        let mut protected: HashSet<TransportAddr> = HashSet::new();

        // Protect up to 4 peers with the lowest measured ping.
        candidates.sort_by(|a, b| {
            a.ping_secs
                .partial_cmp(&b.ping_secs)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        for c in candidates
            .iter()
            .filter(|c| c.ping_secs.is_finite())
            .take(4)
        {
            protected.insert(c.addr.clone());
        }

        // Protect up to 4 peers with the most recent block announcements.
        candidates.sort_by_key(|c| std::cmp::Reverse(c.last_block));
        for c in candidates.iter().filter(|c| c.last_block > 0).take(4) {
            protected.insert(c.addr.clone());
        }

        let mut remaining: Vec<Candidate> = candidates
            .into_iter()
            .filter(|c| !protected.contains(&c.addr))
            .collect();
        if remaining.is_empty() {
            return None;
        }

        // Protect the longest-connected half of the remaining peers.
        remaining.sort_by_key(|c| c.conntime);
        let protect_oldest = remaining.len() / 2;
        let evictable = &remaining[protect_oldest..];
        if evictable.is_empty() {
            return None;
        }

        // Group by netgroup and evict the most recently connected peer from the largest netgroup.
        let mut counts: HashMap<Option<[u8; 4]>, usize> = HashMap::new();
        for c in evictable {
            *counts.entry(c.netgroup).or_insert(0) += 1;
        }
        evictable
            .iter()
            .max_by(|a, b| {
                let ca = counts.get(&a.netgroup).copied().unwrap_or(0);
                let cb = counts.get(&b.netgroup).copied().unwrap_or(0);
                ca.cmp(&cb).then_with(|| a.conntime.cmp(&b.conntime))
            })
            .map(|c| c.addr.clone())
    }

    /// Internal access for iteration (used by NetworkManager)
    pub(crate) fn peers(&self) -> &HashMap<TransportAddr, peer::Peer> {
        &self.peers
    }

    /// Internal access for mutable iteration (used by NetworkManager)
    pub(crate) fn peers_mut(&mut self) -> &mut HashMap<TransportAddr, peer::Peer> {
        &mut self.peers
    }

    /// Select best peers based on quality score
    ///
    /// Returns peers sorted by quality score (highest first)
    pub fn select_best_peers(&self, count: usize) -> Vec<TransportAddr> {
        let mut peers: Vec<_> = self
            .peers
            .iter()
            .map(|(addr, peer)| (addr.clone(), peer.quality_score()))
            .collect();

        // Sort by quality score (descending)
        peers.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));

        // Return top N addresses
        peers
            .into_iter()
            .take(count)
            .map(|(addr, _)| addr)
            .collect()
    }

    /// Select reliable peers only
    ///
    /// Returns peers that meet reliability criteria
    pub fn select_reliable_peers(&self) -> Vec<TransportAddr> {
        self.peers
            .iter()
            .filter(|(_, peer)| peer.quality_score() > 0.5) // Use quality_score as reliability indicator
            .map(|(addr, _)| addr.clone())
            .collect()
    }

    /// Get peer quality statistics
    pub fn get_quality_stats(&self) -> (usize, usize, f64) {
        let total = self.peers.len();
        let reliable = self
            .peers
            .values()
            .filter(|peer| peer.quality_score() > 0.5) // Use quality_score as reliability indicator
            .count();
        let avg_quality = if total > 0 {
            self.peers
                .values()
                .map(|peer| peer.quality_score())
                .sum::<f64>()
                / total as f64
        } else {
            0.0
        };

        (total, reliable, avg_quality)
    }

    /// Find peer by SocketAddr (tries TCP and Quinn variants)
    /// Returns the TransportAddr if found
    pub fn find_transport_addr_by_socket(&self, addr: SocketAddr) -> Option<TransportAddr> {
        // Try TCP first
        let tcp_addr = TransportAddr::Tcp(addr);
        if self.peers.contains_key(&tcp_addr) {
            return Some(tcp_addr);
        }

        // Try Quinn
        #[cfg(feature = "quinn")]
        {
            let quinn_addr = TransportAddr::Quinn(addr);
            if self.peers.contains_key(&quinn_addr) {
                return Some(quinn_addr);
            }
        }

        None
    }
}

/// Token bucket rate limiter for peer message rate limiting
pub struct PeerRateLimiter {
    /// Current number of tokens available
    tokens: u32,
    /// Maximum burst size (initial token count)
    burst_limit: u32,
    /// Tokens per second refill rate
    rate: u32,
    /// Last refill timestamp (Unix seconds)
    last_refill: u64,
}

impl PeerRateLimiter {
    /// Create a new rate limiter
    pub fn new(burst_limit: u32, rate: u32) -> Self {
        let now = current_timestamp();
        Self {
            tokens: burst_limit,
            burst_limit,
            rate,
            last_refill: now,
        }
    }

    /// Check if a message can be consumed and consume a token
    pub fn check_and_consume(&mut self) -> bool {
        self.refill();
        if self.tokens > 0 {
            self.tokens -= 1;
            true
        } else {
            false
        }
    }

    /// Refill tokens based on elapsed time
    fn refill(&mut self) {
        let now = current_timestamp();

        if now > self.last_refill {
            let elapsed = now - self.last_refill;
            let tokens_to_add = (elapsed as u32) * self.rate;
            self.tokens = self
                .tokens
                .saturating_add(tokens_to_add)
                .min(self.burst_limit);
            self.last_refill = now;
        }
    }
}

/// Byte rate limiter for peer transaction byte rate limiting
pub struct PeerByteRateLimiter {
    /// Current number of bytes available
    bytes: u64,
    /// Maximum burst size (initial byte count)
    burst_limit: u64,
    /// Bytes per second refill rate
    rate: u64,
    /// Last refill timestamp (Unix seconds)
    last_refill: u64,
}

impl PeerByteRateLimiter {
    /// Create a new byte rate limiter
    pub fn new(burst_limit: u64, rate: u64) -> Self {
        let now = current_timestamp();
        Self {
            bytes: burst_limit,
            burst_limit,
            rate,
            last_refill: now,
        }
    }

    /// Check if bytes can be consumed and consume them
    pub fn check_and_consume(&mut self, bytes: u64) -> bool {
        self.refill();
        if self.bytes >= bytes {
            self.bytes -= bytes;
            true
        } else {
            false
        }
    }

    /// Refill bytes based on elapsed time
    fn refill(&mut self) {
        let now = current_timestamp();

        if now > self.last_refill {
            let elapsed = now - self.last_refill;
            let bytes_to_add = elapsed * self.rate;
            self.bytes = self
                .bytes
                .saturating_add(bytes_to_add)
                .min(self.burst_limit);
            self.last_refill = now;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::network::peer::Peer;
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

    async fn test_peer(conntime: u64, is_outbound: bool) -> Peer {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let _client = tokio::net::TcpStream::connect(addr).await.unwrap();
        let (server, _) = listener.accept().await.unwrap();
        let mut peer = Peer::from_tcp_stream_split(
            server,
            addr,
            tx,
            crate::network::protocol::MAX_PROTOCOL_MESSAGE_LENGTH,
        );
        peer.set_is_outbound(is_outbound);
        peer.set_conntime(conntime);
        peer
    }

    #[test]
    fn outbound_netgroup_key_and_limit_distinguish_public_and_private() {
        let pub_a = IpAddr::V4(Ipv4Addr::new(203, 0, 1, 10));
        let pub_b = IpAddr::V4(Ipv4Addr::new(203, 0, 99, 20));
        let pub_c = IpAddr::V4(Ipv4Addr::new(203, 1, 1, 10));
        assert_eq!(outbound_netgroup_key(pub_a), outbound_netgroup_key(pub_b));
        assert_ne!(outbound_netgroup_key(pub_a), outbound_netgroup_key(pub_c));
        assert_eq!(outbound_netgroup_limit(pub_a), 1);

        let lan_a = IpAddr::V4(Ipv4Addr::new(192, 168, 1, 10));
        let lan_b = IpAddr::V4(Ipv4Addr::new(192, 168, 2, 10));
        assert_ne!(outbound_netgroup_key(lan_a), outbound_netgroup_key(lan_b));
        assert_eq!(outbound_netgroup_limit(lan_a), 3);
        assert_eq!(outbound_netgroup_limit(IpAddr::V4(Ipv4Addr::LOCALHOST)), 3);

        let v6_a = IpAddr::V6("2001:db8:1::1".parse::<Ipv6Addr>().unwrap());
        let v6_b = IpAddr::V6("2001:db8:2::2".parse::<Ipv6Addr>().unwrap());
        assert_eq!(outbound_netgroup_key(v6_a), outbound_netgroup_key(v6_b));
        assert_eq!(outbound_netgroup_limit(v6_a), 1);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn inbound_reservation_reserves_outbound_slots_and_evicts_largest_netgroup() {
        // max_peers = 100 -> 12 reserved for outbound, 88 max inbound.
        let pm_default = PeerManager::new(100);
        assert_eq!(pm_default.max_inbound_peers(), 88);

        // Small cap (max_peers = 16 -> 8 reserved for outbound, 8 max inbound)
        let mut pm = PeerManager::new(16);
        assert_eq!(pm.max_inbound_peers(), 8);

        // Add 6 inbound peers in 198.51.x.x (largest netgroup) and 2 in distinct /16s.
        for i in 0..6u8 {
            let sa = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(198, 51, i, 1)), 40000 + i as u16);
            let mut peer = test_peer(1_000 + i as u64, false).await;
            if i == 0 {
                peer.record_block_announcement();
            }
            pm.add_peer(TransportAddr::Tcp(sa), peer).unwrap();
        }
        for (idx, first) in [(0u8, 203u8), (1u8, 192u8)] {
            let sa = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(first, 0, 113, 1 + idx)), 41000);
            let peer = test_peer(500 + idx as u64, false).await;
            pm.add_peer(TransportAddr::Tcp(sa), peer).unwrap();
        }

        assert_eq!(pm.inbound_count(), 8);
        assert!(
            !pm.can_accept_inbound(),
            "inbound must stop at max_inbound_peers to preserve outbound slots"
        );

        let victim = pm
            .select_inbound_eviction_candidate()
            .expect("should select an inbound eviction candidate");
        // Must come from the largest netgroup (198.51.x.x) and must not be the block announcer (i == 0).
        let TransportAddr::Tcp(victim_sa) = victim else {
            panic!("expected TCP addr");
        };
        assert_eq!(
            outbound_netgroup_key(victim_sa.ip()),
            outbound_netgroup_key(IpAddr::V4(Ipv4Addr::new(198, 51, 0, 1))),
            "eviction must target the largest inbound netgroup"
        );
        assert_ne!(
            victim_sa.ip(),
            IpAddr::V4(Ipv4Addr::new(198, 51, 0, 1)),
            "recent block announcer must be protected"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn pending_inbound_reservations_count_against_the_inbound_cap() {
        let mut pm = PeerManager::new(16);
        assert_eq!(pm.max_inbound_peers(), 8);
        for _ in 0..8 {
            assert!(pm.admit_inbound().0);
        }
        assert!(!pm.can_accept_inbound());
        assert!(!pm.admit_inbound().0);

        let outbound = test_peer(1, true).await;
        pm.add_peer(
            TransportAddr::Tcp(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 8333)),
            outbound,
        )
        .expect("outbound insert must not need an inbound reservation");

        pm.release_inbound_reservation();
        assert!(pm.can_accept_inbound());
        assert!(pm.admit_inbound().0);

        let inbound = test_peer(2, false).await;
        pm.add_inbound_peer(
            TransportAddr::Tcp(SocketAddr::new(
                IpAddr::V4(Ipv4Addr::new(203, 0, 113, 9)),
                8334,
            )),
            inbound,
        )
        .unwrap();
        assert_eq!(pm.pending_inbound, 7);

        let mut fresh = PeerManager::new(16);
        let unreserved = test_peer(3, false).await;
        let err = fresh
            .add_inbound_peer(
                TransportAddr::Tcp(SocketAddr::new(
                    IpAddr::V4(Ipv4Addr::new(203, 0, 113, 10)),
                    8335,
                )),
                unreserved,
            )
            .unwrap_err();
        assert!(err.to_string().contains("not reserved"));
    }
}
