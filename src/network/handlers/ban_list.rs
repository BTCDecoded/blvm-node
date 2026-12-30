//! Ban list sharing handlers (GetBanList, BanList).

use crate::network::ban_list_merging::{
    calculate_ban_list_hash, validate_ban_entry, verify_ban_list_hash,
};
use crate::network::network_manager::NetworkManager;
use crate::network::protocol::{
    BanEntry, BanListMessage, NetworkAddress, ProtocolMessage, ProtocolParser,
};
use crate::utils::current_timestamp;
use anyhow::Result;
use std::collections::HashSet;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use tracing::{debug, warn};

/// `::` and `::1` share their bytes with IPv4 `0.0.0.0` and `0.0.0.1` in this
/// encoding, so neither side shares them.
fn is_ambiguous_ban_ip(bytes: &[u8; 16]) -> bool {
    let ip = Ipv6Addr::from(*bytes);
    ip.is_unspecified() || ip.is_loopback()
}

/// IPv4 sits in the last four bytes after twelve zero bytes.
fn encode_ban_ip(ip: IpAddr) -> Option<[u8; 16]> {
    let bytes = match ip {
        IpAddr::V4(ipv4) => ipv4.to_ipv6_compatible().octets(),
        IpAddr::V6(ipv6) => ipv6.octets(),
    };
    (!is_ambiguous_ban_ip(&bytes)).then_some(bytes)
}

fn decode_ban_ip(bytes: [u8; 16]) -> Option<IpAddr> {
    if is_ambiguous_ban_ip(&bytes) {
        return None;
    }
    Some(if bytes[0..12] == [0u8; 12] {
        IpAddr::V4(Ipv4Addr::new(bytes[12], bytes[13], bytes[14], bytes[15]))
    } else {
        IpAddr::V6(Ipv6Addr::from(bytes))
    })
}

impl NetworkManager {
    /// Handle GetBanList message - respond with ban list or hash
    pub(crate) async fn handle_get_ban_list(
        &self,
        peer_addr: SocketAddr,
        msg: crate::network::protocol::GetBanListMessage,
    ) -> Result<()> {
        debug!(
            "GetBanList request from {}: full={}, min_duration={}",
            peer_addr, msg.request_full, msg.min_ban_duration
        );

        let floor = self
            .ban_list_sharing_config
            .as_ref()
            .map(|cfg| cfg.min_ban_duration_to_share)
            .unwrap_or(0);
        let min_duration = msg.min_ban_duration.max(floor);

        let ban_list = self.ban_list().read().await;
        let now = current_timestamp();

        let mut ban_entries: Vec<BanEntry> = Vec::new();
        for (addr, &unban_timestamp) in ban_list.iter() {
            if unban_timestamp != u64::MAX && now >= unban_timestamp {
                continue;
            }

            if min_duration > 0 {
                let ban_duration = if unban_timestamp == u64::MAX {
                    u64::MAX
                } else {
                    unban_timestamp.saturating_sub(now)
                };
                if ban_duration < min_duration {
                    continue;
                }
            }

            let Some(ip_bytes) = encode_ban_ip(addr.ip()) else {
                continue;
            };

            ban_entries.push(BanEntry {
                addr: NetworkAddress {
                    time: 0,
                    services: 0,
                    ip: ip_bytes,
                    port: addr.port(),
                },
                unban_timestamp,
                reason: Some("DoS protection".to_string()),
            });
        }

        let ban_list_hash = calculate_ban_list_hash(&ban_entries);
        let ban_entries_count = ban_entries.len();

        let response = BanListMessage {
            is_full: msg.request_full,
            ban_list_hash,
            ban_entries: if msg.request_full {
                ban_entries
            } else {
                Vec::new()
            },
            timestamp: now,
        };

        let response_msg = ProtocolMessage::BanList(response);
        let serialized = ProtocolParser::serialize_message(&response_msg)?;
        self.send_to_peer(peer_addr, serialized).await?;

        debug!(
            "Sent BanList response to {}: {} entries",
            peer_addr,
            if msg.request_full {
                ban_entries_count
            } else {
                0
            }
        );

        Ok(())
    }

    /// Handle BanList message - merge received ban list
    pub(crate) async fn handle_ban_list(
        &self,
        peer_addr: SocketAddr,
        msg: crate::network::protocol::BanListMessage,
    ) -> Result<()> {
        debug!(
            "BanList received from {}: full={}, {} entries",
            peer_addr,
            msg.is_full,
            msg.ban_entries.len()
        );

        if let Err(e) = crate::network::replay_protection::ReplayProtection::validate_timestamp(
            i64::try_from(msg.timestamp).unwrap_or(i64::MAX),
            86400,
        ) {
            warn!(
                "Replay protection: Invalid timestamp in BanList from {}: {}",
                peer_addr, e
            );
            return Err(anyhow::anyhow!("Replay protection: {e}"));
        }

        if msg.is_full && !verify_ban_list_hash(&msg.ban_entries, &msg.ban_list_hash) {
            warn!("Ban list hash verification failed from {}", peer_addr);
            return self
                .disconnect_for_protocol_violation(peer_addr, "ban list hash mismatch", false)
                .await;
        }

        let sharing = self.ban_list_sharing_config.clone();
        let trusted = sharing
            .as_ref()
            .is_some_and(|cfg| cfg.trusts_peer(&peer_addr));
        if !trusted {
            debug!(
                "Ignoring ban list from untrusted peer {} (trusted_peers is empty or does not include this peer)",
                peer_addr
            );
            return Ok(());
        }
        let max_duration = sharing
            .as_ref()
            .map(|cfg| cfg.max_accepted_ban_seconds)
            .unwrap_or(7 * 24 * 3600);

        if !msg.is_full {
            debug!(
                "Received hash-only ban list from {}, skipping merge",
                peer_addr
            );
            return Ok(());
        }

        let mut ban_list = self.ban_list().write().await;
        let mut merged = HashSet::new();

        let now = crate::utils::current_timestamp();
        for entry in &msg.ban_entries {
            if !validate_ban_entry(entry) {
                continue;
            }
            if entry.unban_timestamp == u64::MAX
                || entry.unban_timestamp.saturating_sub(now) > max_duration
            {
                warn!(
                    "Rejecting ban from {} with unban timestamp {} (permanent or past {}s)",
                    peer_addr, entry.unban_timestamp, max_duration
                );
                continue;
            }

            let Some(ip) = decode_ban_ip(entry.addr.ip) else {
                debug!("Skipping ambiguous ban address from {peer_addr}");
                continue;
            };

            let socket_addr = SocketAddr::new(ip, 0);

            match ban_list.get(&socket_addr) {
                Some(&existing_timestamp) => {
                    if existing_timestamp != u64::MAX && entry.unban_timestamp > existing_timestamp
                    {
                        ban_list.insert(socket_addr, entry.unban_timestamp);
                        merged.insert(ip);
                    }
                }
                None => {
                    ban_list.insert(socket_addr, entry.unban_timestamp);
                    merged.insert(ip);
                }
            }
        }

        drop(ban_list);
        debug!("Merged {} ban entries from {}", merged.len(), peer_addr);
        self.close_connections_from(&merged).await;
        let event = crate::module::ipc::protocol::EventPayload::BanListReceived {
            peer_addr: peer_addr.to_string(),
            ban_count: msg.ban_entries.len(),
        };
        crate::network::network_message_dispatch::publish_network_event_if_configured(
            self.event_publisher(),
            crate::module::traits::EventType::BanListReceived,
            event,
            "Failed to publish BanListReceived",
        )
        .await;
        Ok(())
    }
}

/// Send the current ban list to every connected peer.
pub(crate) async fn broadcast_ban_list(
    ban_list: &tokio::sync::RwLock<std::collections::HashMap<SocketAddr, u64>>,
    peer_manager: &tokio::sync::Mutex<crate::network::peer_manager::PeerManager>,
    min_duration: u64,
    event_publisher: &std::sync::Arc<
        tokio::sync::Mutex<Option<std::sync::Arc<crate::node::event_publisher::EventPublisher>>>,
    >,
) {
    use crate::network::transport::TransportAddr;

    let now = current_timestamp();
    let entries = {
        let guard = ban_list.read().await;
        let mut ban_entries = Vec::new();
        for (addr, &unban_timestamp) in guard.iter() {
            if unban_timestamp != u64::MAX && now >= unban_timestamp {
                continue;
            }
            if min_duration > 0 {
                let ban_duration = if unban_timestamp == u64::MAX {
                    u64::MAX
                } else {
                    unban_timestamp.saturating_sub(now)
                };
                if ban_duration < min_duration {
                    continue;
                }
            }
            let Some(ip_bytes) = encode_ban_ip(addr.ip()) else {
                continue;
            };
            ban_entries.push(BanEntry {
                addr: NetworkAddress {
                    time: 0,
                    services: 0,
                    ip: ip_bytes,
                    port: addr.port(),
                },
                unban_timestamp,
                reason: Some("DoS protection".to_string()),
            });
        }
        ban_entries
    };
    let ban_count = entries.len();
    let response = BanListMessage {
        is_full: true,
        ban_list_hash: calculate_ban_list_hash(&entries),
        ban_entries: entries,
        timestamp: now,
    };
    let Ok(wire) = ProtocolParser::serialize_message(&ProtocolMessage::BanList(response)) else {
        return;
    };
    let peers = peer_manager.lock().await.peer_socket_addresses();
    for addr in peers {
        let sender = {
            let pm = peer_manager.lock().await;
            let transport = pm
                .find_transport_addr_by_socket(addr)
                .unwrap_or(TransportAddr::Tcp(addr));
            pm.get_peer(&transport)
                .filter(|peer| peer.is_connected())
                .map(|peer| peer.send_tx.clone())
        };
        if let Some(sender) = sender {
            let _ = sender.try_send(wire.clone());
            if let Some(ep) = event_publisher.lock().await.as_ref() {
                let _ = ep
                    .publish_event(
                        crate::module::traits::EventType::BanListShared,
                        crate::module::ipc::protocol::EventPayload::BanListShared {
                            peer_addr: addr.to_string(),
                            ban_count,
                        },
                    )
                    .await;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::network::NetworkManager;
    use crate::network::ban_list_merging::calculate_ban_list_hash;
    use crate::network::protocol::{BanEntry, BanListMessage, NetworkAddress};
    use crate::utils::current_timestamp;
    use std::net::SocketAddr;

    fn legacy_ban_entry(port: u16) -> BanEntry {
        let mut ip = [0u8; 16];
        ip[12..16].copy_from_slice(&[203, 0, 113, 1]);
        BanEntry {
            addr: NetworkAddress {
                time: 0,
                services: 0,
                ip,
                port,
            },
            unban_timestamp: current_timestamp() + 3600,
            reason: Some("test".into()),
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn handle_ban_list_rejects_extreme_timestamps() {
        let nm = NetworkManager::new("127.0.0.1:18420".parse().unwrap());
        let peer: SocketAddr = "127.0.0.1:18422".parse().unwrap();
        for timestamp in [1u64 << 63, u64::MAX] {
            let mut list = full_list(vec![]);
            list.timestamp = timestamp;
            let err = nm.handle_ban_list(peer, list).await.unwrap_err();
            assert!(err.to_string().contains("future"), "{err}");
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn handle_ban_list_still_reports_old_timestamps_as_old() {
        let nm = NetworkManager::new("127.0.0.1:18420".parse().unwrap());
        let peer: SocketAddr = "127.0.0.1:18422".parse().unwrap();
        for is_full in [true, false] {
            let mut list = full_list(vec![]);
            list.is_full = is_full;
            list.timestamp = 0;
            let err = nm.handle_ban_list(peer, list.clone()).await.unwrap_err();
            assert!(err.to_string().contains("old"), "{err}");
            list.timestamp = i64::MAX as u64;
            let err = nm.handle_ban_list(peer, list).await.unwrap_err();
            assert!(err.to_string().contains("future"), "{err}");
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn handle_ban_list_hash_only_skips_merge() {
        let listen: SocketAddr = "127.0.0.1:18420".parse().unwrap();
        let peer: SocketAddr = "127.0.0.1:18422".parse().unwrap();
        let nm = NetworkManager::new(listen);
        nm.handle_ban_list(
            peer,
            BanListMessage {
                is_full: false,
                ban_list_hash: [0u8; 32],
                ban_entries: vec![],
                timestamp: current_timestamp(),
            },
        )
        .await
        .unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn handle_ban_list_merges_valid_entry() {
        let listen: SocketAddr = "127.0.0.1:18423".parse().unwrap();
        let peer: SocketAddr = "127.0.0.1:18425".parse().unwrap();
        let mut nm = NetworkManager::new(listen);
        let entries = vec![legacy_ban_entry(8333)];
        let hash = calculate_ban_list_hash(&entries);
        nm.handle_ban_list(
            peer,
            BanListMessage {
                is_full: true,
                ban_list_hash: hash,
                ban_entries: entries.clone(),
                timestamp: current_timestamp(),
            },
        )
        .await
        .unwrap();
        assert!(
            nm.ban_list().read().await.is_empty(),
            "an untrusted peer must not install a ban"
        );
        nm.ban_list_sharing_config = Some(crate::config::BanListSharingConfig {
            trusted_peers: vec![peer.to_string()],
            ..crate::config::BanListSharingConfig::default()
        });
        nm.handle_ban_list(
            peer,
            BanListMessage {
                is_full: true,
                ban_list_hash: hash,
                ban_entries: entries,
                timestamp: current_timestamp(),
            },
        )
        .await
        .unwrap();
        assert!(
            nm.ban_list()
                .read()
                .await
                .contains_key(&"203.0.113.1:0".parse::<SocketAddr>().unwrap())
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn merged_bans_close_live_connections_and_skip_ambiguous_addresses() {
        use crate::network::{peer::Peer, transport::TransportAddr};
        let peer: SocketAddr = "127.0.0.1:18427".parse().unwrap();
        let mut nm = NetworkManager::new("127.0.0.1:18426".parse().unwrap());
        nm.ban_list_sharing_config = Some(crate::config::BanListSharingConfig {
            trusted_peers: vec![peer.to_string()],
            min_ban_duration_to_share: 0,
            ..crate::config::BanListSharingConfig::default()
        });
        let banned: SocketAddr = "203.0.113.1:40000".parse().unwrap();
        let other: SocketAddr = "203.0.113.2:40000".parse().unwrap();
        let mut kept = Vec::new();
        for addr in [peer, banned, other] {
            let (conn, rx) = Peer::pair_for_testing(addr);
            nm.peer_manager_mutex()
                .lock()
                .await
                .add_peer(TransportAddr::Tcp(addr), conn)
                .unwrap();
            kept.push(rx);
        }

        let mut entries = vec![legacy_ban_entry(0)];
        for ip in [Ipv6Addr::UNSPECIFIED, Ipv6Addr::LOCALHOST] {
            let mut entry = legacy_ban_entry(0);
            entry.addr.ip = ip.octets();
            entries.push(entry);
        }
        nm.handle_ban_list(
            peer,
            BanListMessage {
                is_full: true,
                ban_list_hash: calculate_ban_list_hash(&entries),
                ban_entries: entries,
                timestamp: current_timestamp(),
            },
        )
        .await
        .unwrap();
        assert_eq!(nm.ban_list().read().await.len(), 1);
        assert!(!nm.is_peer_connected(banned).await);
        assert!(nm.is_peer_connected(other).await);

        nm.ban_list()
            .write()
            .await
            .insert("[::1]:0".parse().unwrap(), current_timestamp() + 3600);
        nm.handle_get_ban_list(
            peer,
            crate::network::protocol::GetBanListMessage {
                request_full: true,
                min_ban_duration: 0,
            },
        )
        .await
        .unwrap();
        broadcast_ban_list(
            nm.ban_list(),
            nm.peer_manager_mutex(),
            0,
            nm.event_publisher(),
        )
        .await;
        for _ in 0..2 {
            let frame = kept[0].try_recv().unwrap();
            let ProtocolMessage::BanList(list) = ProtocolParser::parse_message(&frame).unwrap()
            else {
                panic!("expected a ban list");
            };
            assert_eq!(list.ban_entries.len(), 1);
            assert_eq!(list.ban_entries[0].addr.ip, legacy_ban_entry(0).addr.ip);
        }
    }

    fn trusting(peer: SocketAddr) -> NetworkManager {
        let mut nm = NetworkManager::new("127.0.0.1:0".parse().unwrap());
        nm.ban_list_sharing_config = Some(crate::config::BanListSharingConfig {
            trusted_peers: vec![peer.to_string()],
            min_ban_duration_to_share: 0,
            ..crate::config::BanListSharingConfig::default()
        });
        nm
    }

    fn ban_entry(ip: &str, unban_timestamp: u64) -> BanEntry {
        let mut entry = legacy_ban_entry(0);
        entry.addr.ip = encode_ban_ip(ip.parse().unwrap()).unwrap();
        entry.unban_timestamp = unban_timestamp;
        entry
    }

    fn full_list(entries: Vec<BanEntry>) -> BanListMessage {
        BanListMessage {
            is_full: true,
            ban_list_hash: calculate_ban_list_hash(&entries),
            ban_entries: entries,
            timestamp: current_timestamp(),
        }
    }

    async fn connect(
        nm: &NetworkManager,
        addr: SocketAddr,
    ) -> tokio::sync::mpsc::Receiver<Vec<u8>> {
        use crate::network::{peer::Peer, transport::TransportAddr};
        let (conn, rx) = Peer::pair_for_testing(addr);
        nm.peer_manager_mutex()
            .lock()
            .await
            .add_peer(TransportAddr::Tcp(addr), conn)
            .unwrap();
        rx
    }

    fn received(rx: &mut tokio::sync::mpsc::Receiver<Vec<u8>>) -> BanListMessage {
        let frame = rx.try_recv().unwrap();
        let ProtocolMessage::BanList(list) = ProtocolParser::parse_message(&frame).unwrap() else {
            panic!("expected a ban list");
        };
        list
    }

    #[test]
    fn ban_addresses_round_trip_except_the_ambiguous_ones() {
        for ip in ["0.0.0.0", "0.0.0.1", "::", "::1"] {
            assert_eq!(encode_ban_ip(ip.parse().unwrap()), None, "{ip}");
        }
        for ip in [
            "0.0.0.2",
            "0.0.1.0",
            "127.0.0.1",
            "255.255.255.255",
            "::1:0:0",
            "::ffff:203.0.113.1",
            "2001:db8::1",
        ] {
            let ip: IpAddr = ip.parse().unwrap();
            assert_eq!(decode_ban_ip(encode_ban_ip(ip).unwrap()), Some(ip));
        }
        assert_eq!(
            encode_ban_ip("203.0.113.1".parse().unwrap()),
            Some(legacy_ban_entry(0).addr.ip)
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_shared_ban_list_is_accepted_by_another_node() {
        let sender_addr: SocketAddr = "127.0.0.1:18428".parse().unwrap();
        let sender = trusting(sender_addr);
        let mut rx = connect(&sender, sender_addr).await;
        let until = current_timestamp() + 3600;
        let shared: [SocketAddr; 2] = [
            "203.0.113.9:0".parse().unwrap(),
            "[2001:db8::9]:0".parse().unwrap(),
        ];
        {
            let mut bans = sender.ban_list().write().await;
            for addr in shared {
                bans.insert(addr, until);
            }
            for addr in ["0.0.0.0:0", "0.0.0.1:0", "[::]:0", "[::1]:0"] {
                bans.insert(addr.parse().unwrap(), until);
            }
        }

        let mut hashes = Vec::new();
        for request_full in [false, true] {
            sender
                .handle_get_ban_list(
                    sender_addr,
                    crate::network::protocol::GetBanListMessage {
                        request_full,
                        min_ban_duration: 0,
                    },
                )
                .await
                .unwrap();
        }
        broadcast_ban_list(
            sender.ban_list(),
            sender.peer_manager_mutex(),
            0,
            sender.event_publisher(),
        )
        .await;
        let lists = [received(&mut rx), received(&mut rx), received(&mut rx)];
        for list in lists {
            hashes.push(list.ban_list_hash);
            let receiver = trusting(sender_addr);
            let _kept = connect(&receiver, sender_addr).await;
            let full = list.is_full;
            receiver.handle_ban_list(sender_addr, list).await.unwrap();
            assert!(receiver.is_peer_connected(sender_addr).await);
            let bans = receiver.ban_list().read().await;
            if full {
                assert_eq!(bans.len(), 2);
                for addr in shared {
                    assert_eq!(bans.get(&addr), Some(&until));
                }
            } else {
                assert!(bans.is_empty());
            }
        }
        assert!(hashes.iter().all(|hash| *hash == hashes[0]));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn only_accepted_bans_close_connections() {
        let peer: SocketAddr = "127.0.0.1:18429".parse().unwrap();
        let nm = trusting(peer);
        let now = current_timestamp();
        let first: SocketAddr = "[2001:db8::1]:40000".parse().unwrap();
        let second: SocketAddr = "[2001:db8::1]:40001".parse().unwrap();
        let extended: SocketAddr = "203.0.113.20:40000".parse().unwrap();
        let spared: [SocketAddr; 4] = [
            "203.0.113.21:40000".parse().unwrap(),
            "203.0.113.22:40000".parse().unwrap(),
            "203.0.113.23:40000".parse().unwrap(),
            "203.0.113.24:40000".parse().unwrap(),
        ];
        let mut kept = Vec::new();
        for addr in [peer, first, second, extended].into_iter().chain(spared) {
            kept.push(connect(&nm, addr).await);
        }
        {
            let mut bans = nm.ban_list().write().await;
            bans.insert("203.0.113.20:0".parse().unwrap(), now + 600);
            bans.insert("203.0.113.24:0".parse().unwrap(), now + 7200);
        }
        let entries = vec![
            ban_entry("2001:db8::1", now + 3600),
            ban_entry("2001:db8::1", now + 3600),
            ban_entry("203.0.113.20", now + 3600),
            ban_entry("203.0.113.21", now - 10),
            ban_entry("203.0.113.22", u64::MAX),
            ban_entry("203.0.113.23", now + 365 * 24 * 3600),
            ban_entry("203.0.113.24", now + 3600),
        ];

        nm.handle_ban_list(first, full_list(entries.clone()))
            .await
            .unwrap();
        let mut hash_only = full_list(entries.clone());
        hash_only.is_full = false;
        nm.handle_ban_list(peer, hash_only).await.unwrap();
        assert!(nm.is_peer_connected(first).await);
        assert!(nm.is_peer_connected(extended).await);

        nm.handle_ban_list(peer, full_list(entries)).await.unwrap();
        for addr in [first, second, extended] {
            assert!(!nm.is_peer_connected(addr).await, "{addr}");
        }
        for addr in spared.into_iter().chain([peer]) {
            assert!(nm.is_peer_connected(addr).await, "{addr}");
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_sender_that_bans_itself_is_closed() {
        let peer: SocketAddr = "203.0.113.30:18430".parse().unwrap();
        let nm = trusting(peer);
        let _kept = connect(&nm, peer).await;
        let list = full_list(vec![ban_entry("203.0.113.30", current_timestamp() + 3600)]);
        tokio::time::timeout(
            std::time::Duration::from_secs(10),
            nm.handle_ban_list(peer, list),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(!nm.is_peer_connected(peer).await);
        assert_eq!(nm.ban_list().read().await.len(), 1);
    }
}
