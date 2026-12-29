//! Bookkeeping around received compact blocks: duplicates, deadlines, and fallback.

use crate::network::compact_blocks::{COMPACT_ASSEMBLY_DEADLINE, PendingCompact};
use crate::network::inventory::{InventoryManager, MSG_WITNESS_BLOCK};
use crate::network::network_manager::NetworkManager;
use crate::network::peer_manager::PeerManager;
use crate::network::protocol::{GetDataMessage, InventoryVector, ProtocolMessage, ProtocolParser};
use crate::network::transport::TransportAddr;
use crate::storage::Storage;
use blvm_protocol::Hash;
use std::collections::{HashMap, VecDeque};
use std::net::SocketAddr;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};
use tracing::debug;

/// Rebuilt blocks remembered while the main loop has yet to store them.
const RECENT_COMPACT_LIMIT: usize = 16;

/// How long a live assembly waits for `blocktxn`. Shorter than catch-up's
/// retry interval, so the alternate announcer is asked first.
pub(crate) const COMPACT_FILL_TIMEOUT: Duration = Duration::from_secs(10);

type PendingTable = HashMap<Hash, PendingCompact>;

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

struct Rebuilt {
    hash: Hash,
    at: Instant,
    /// Who supplied the block, until the main loop has handled it.
    source: Option<(SocketAddr, Option<SocketAddr>)>,
    /// The supplier of a block the main loop refused.
    refused: Option<SocketAddr>,
}

/// Blocks rebuilt from compact form and queued for the main loop.
#[derive(Default)]
pub(crate) struct RecentCompact(VecDeque<Rebuilt>);

impl RecentCompact {
    pub(crate) fn note(&mut self, hash: Hash, now: Instant) {
        self.0.retain(|seen| seen.hash != hash);
        if self.0.len() >= RECENT_COMPACT_LIMIT {
            self.0.pop_front();
        }
        self.0.push_back(Rebuilt {
            hash,
            at: now,
            source: None,
            refused: None,
        });
    }

    /// Entries age out, so a block the main loop refused can be offered again.
    pub(crate) fn contains(&self, hash: &Hash, now: Instant) -> bool {
        self.0.iter().any(|seen| {
            seen.hash == *hash && now.saturating_duration_since(seen.at) < COMPACT_ASSEMBLY_DEADLINE
        })
    }

    fn get_mut(&mut self, hash: &Hash) -> Option<&mut Rebuilt> {
        self.0.iter_mut().find(|seen| seen.hash == *hash)
    }
}

/// An abandoned assembly and the peers to ask for the whole block, in order.
pub(crate) struct CompactFallback {
    hash: Hash,
    owner: SocketAddr,
    peers: Vec<SocketAddr>,
}

impl CompactFallback {
    /// Another announcer is asked before the owner that failed.
    pub(crate) fn of(hash: Hash, held: &PendingCompact) -> Self {
        Self {
            hash,
            owner: held.peer_addr,
            peers: held.alternate.into_iter().chain([held.peer_addr]).collect(),
        }
    }
}

/// Remove assemblies past their deadline.
pub(crate) fn take_expired(pending: &mut PendingTable, now: Instant) -> Vec<CompactFallback> {
    take_overdue(pending, |_, held| {
        now.saturating_duration_since(held.assembly.started) >= COMPACT_FILL_TIMEOUT
    })
}

fn take_overdue(
    pending: &mut PendingTable,
    overdue: impl Fn(&Hash, &PendingCompact) -> bool,
) -> Vec<CompactFallback> {
    let mut expired = Vec::new();
    pending.retain(|hash, held| {
        if !overdue(hash, held) {
            return true;
        }
        expired.push(CompactFallback::of(*hash, held));
        false
    });
    expired
}

/// Remove the assemblies `gone` owned and forget it as anyone's alternate.
fn take_owned_by(pending: &mut PendingTable, gone: SocketAddr) -> Vec<CompactFallback> {
    let mut orphaned = Vec::new();
    pending.retain(|hash, held| {
        if held.alternate == Some(gone) {
            held.alternate = None;
        }
        if held.peer_addr != gone {
            return true;
        }
        orphaned.push(CompactFallback {
            hash: *hash,
            owner: gone,
            peers: held.alternate.into_iter().collect(),
        });
        false
    });
    orphaned
}

/// The shared state a deadline timer needs without the manager itself.
pub(crate) struct CompactRelay {
    pending: Arc<Mutex<PendingTable>>,
    peers: Arc<tokio::sync::Mutex<PeerManager>>,
    inventory: Arc<Mutex<InventoryManager>>,
    storage: Option<Arc<Storage>>,
}

impl CompactRelay {
    pub(crate) fn of(nm: &NetworkManager) -> Self {
        Self {
            pending: Arc::clone(&nm.pending_compact),
            peers: Arc::clone(nm.peer_manager_mutex()),
            inventory: Arc::clone(nm.inventory()),
            storage: nm.storage().clone(),
        }
    }

    /// Mark `hash` in flight so `inv` and catch-up do not fetch it again.
    pub(crate) fn track(&self, peer: SocketAddr, hash: Hash) {
        let _ = lock(&self.inventory).request_data(hash, MSG_WITNESS_BLOCK, &peer.to_string());
    }

    pub(crate) fn untrack(&self, hash: &Hash) {
        lock(&self.inventory).mark_fulfilled(hash);
    }

    /// Ask `peer` for the whole block. False when the request could not be sent.
    pub(crate) async fn request_full(&self, peer: SocketAddr, hash: Hash) -> bool {
        let msg = ProtocolMessage::GetData(GetDataMessage {
            inventory: vec![InventoryVector {
                inv_type: MSG_WITNESS_BLOCK,
                hash,
            }],
        });
        let Ok(wire) = ProtocolParser::serialize_message(&msg) else {
            return false;
        };
        let sender = {
            let pm = self.peers.lock().await;
            let transport = pm
                .find_transport_addr_by_socket(peer)
                .unwrap_or(TransportAddr::Tcp(peer));
            pm.get_peer(&transport)
                .filter(|p| p.is_connected())
                .map(|p| p.send_tx.clone())
        };
        let sent = match sender {
            Some(sender) => sender.try_send(wire).is_ok(),
            None => false,
        };
        if sent {
            self.track(peer, hash);
        }
        sent
    }

    pub(crate) async fn fall_back(&self, abandoned: Vec<CompactFallback>) {
        for CompactFallback { hash, owner, peers } in abandoned {
            {
                let mut inv = lock(&self.inventory);
                if inv
                    .pending_request_peer(&hash)
                    .is_some_and(|(peer, _)| peer == owner.to_string())
                {
                    inv.mark_fulfilled(&hash);
                }
            }
            if self
                .storage
                .as_ref()
                .is_some_and(|s| s.blocks().has_block_body(&hash).unwrap_or(false))
            {
                continue;
            }
            for peer in peers {
                if self.request_full(peer, hash).await {
                    debug!(
                        "Compact block {} from {owner} abandoned; fetching it whole from {peer}",
                        hex::encode(hash)
                    );
                    break;
                }
            }
        }
    }

    /// Give up on this assembly if it is still waiting at its deadline.
    pub(crate) fn expire_later(self, hash: Hash, started: Instant) {
        tokio::spawn(async move {
            tokio::time::sleep(COMPACT_FILL_TIMEOUT).await;
            let expired = take_overdue(&mut lock(&self.pending), |held_hash, held| {
                *held_hash == hash && held.assembly.started == started
            });
            self.fall_back(expired).await;
        });
    }
}

impl NetworkManager {
    pub(crate) fn compact_recently_completed(&self, hash: &Hash) -> bool {
        lock(&self.recent_compact).contains(hash, Instant::now())
    }

    pub(crate) fn note_compact_completed(&self, hash: Hash) {
        lock(&self.recent_compact).note(hash, Instant::now());
    }

    pub(crate) fn note_compact_source(&self, hash: &Hash, held: &PendingCompact) {
        if let Some(seen) = lock(&self.recent_compact).get_mut(hash) {
            seen.source = Some((held.peer_addr, held.alternate));
        }
    }

    /// Remember another announcer of a rebuilt block the main loop has not handled.
    pub(crate) fn note_compact_alternate(&self, hash: &Hash, peer: SocketAddr) {
        if let Some(Rebuilt {
            source: Some((owner, alternate)),
            ..
        }) = lock(&self.recent_compact).get_mut(hash)
            && *owner != peer
        {
            alternate.get_or_insert(peer);
        }
    }

    /// Peers other than `owner` that have announced the active chain up to `hash`.
    async fn other_sources_of(&self, hash: &Hash, owner: SocketAddr) -> Vec<SocketAddr> {
        let Some(storage) = self.storage().as_ref() else {
            return Vec::new();
        };
        let blocks = storage.blocks();
        let Ok(Some(height)) = blocks.get_height_by_hash(hash) else {
            return Vec::new();
        };
        if blocks.get_hash_by_height(height).ok().flatten() != Some(*hash) {
            return Vec::new();
        }
        let mut peers: Vec<SocketAddr> = self
            .peer_states()
            .read()
            .await
            .iter()
            .filter(|(peer, state)| {
                **peer != owner
                    && state.handshake_complete
                    && state
                        .known_header_height
                        .is_some_and(|known| known >= height)
            })
            .map(|(peer, _)| *peer)
            .collect();
        peers.sort();
        peers
    }

    pub(crate) fn compact_in_flight(&self, hash: &Hash) -> bool {
        self.compact_recently_completed(hash)
            || lock(&self.pending_compact).contains_key(hash)
            || lock(self.inventory()).has_pending_request(hash)
    }

    /// A whole body for `hash` was queued. Its contents are unchecked, so a
    /// pending assembly stays until the main loop accepts that body.
    pub(crate) fn settle_compact(&self, hash: &Hash) {
        if !lock(&self.pending_compact).contains_key(hash) {
            lock(self.inventory()).mark_fulfilled(hash);
        }
    }

    /// Release the in-flight mark of a block the main loop has handled.
    /// A refused rebuilt block is fetched from another peer that has it. With
    /// no such peer it is left to catch-up.
    pub(crate) async fn finish_compact(&self, hash: &Hash, accepted: bool) {
        let assembling = lock(&self.pending_compact).contains_key(hash);
        let rebuilt = self.compact_recently_completed(hash);
        if !assembling && !rebuilt {
            return;
        }
        let kept = accepted
            || self
                .storage()
                .as_ref()
                .is_some_and(|s| s.blocks().has_block_body(hash).unwrap_or(false));
        if assembling {
            if kept {
                lock(&self.pending_compact).remove(hash);
                lock(self.inventory()).mark_fulfilled(hash);
            }
            return;
        }
        let source = {
            let mut recent = lock(&self.recent_compact);
            let Some(seen) = recent.get_mut(hash) else {
                return;
            };
            let source = seen.source.take();
            if kept {
                seen.refused = None;
                None
            } else if seen.refused.is_some() {
                // A later copy failed too. The retry in flight is still owed.
                return;
            } else if let Some((owner, alternate)) = source {
                seen.refused = Some(owner);
                Some((owner, alternate))
            } else {
                None
            }
        };
        let relay = CompactRelay::of(self);
        relay.untrack(hash);
        let Some((owner, alternate)) = source else {
            return;
        };
        let mut peers: Vec<SocketAddr> = alternate.into_iter().collect();
        peers.extend(self.other_sources_of(hash, owner).await);
        for peer in peers {
            if relay.request_full(peer, *hash).await {
                break;
            }
        }
    }

    /// Hand the assemblies of a disconnected peer to whoever else announced them.
    pub(crate) async fn abandon_compact_from(&self, gone: SocketAddr) {
        let orphaned = take_owned_by(&mut lock(&self.pending_compact), gone);
        if !orphaned.is_empty() {
            CompactRelay::of(self).fall_back(orphaned).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recent_compact_blocks_are_bounded_and_age_out() {
        let mut recent = RecentCompact::default();
        let now = Instant::now();
        for tag in 0..=RECENT_COMPACT_LIMIT as u8 {
            recent.note([tag; 32], now);
        }
        assert!(!recent.contains(&[0; 32], now));
        assert!(recent.contains(&[1; 32], now));
        assert!(!recent.contains(&[1; 32], now + COMPACT_ASSEMBLY_DEADLINE));
    }

    #[test]
    fn a_repeated_compact_block_takes_one_slot() {
        let mut recent = RecentCompact::default();
        let now = Instant::now();
        recent.note([0; 32], now);
        for _ in 0..RECENT_COMPACT_LIMIT * 2 {
            recent.note([1; 32], now);
        }
        assert!(recent.contains(&[0; 32], now));
        let later = now + COMPACT_ASSEMBLY_DEADLINE / 2;
        recent.note([1; 32], later);
        let after = now + COMPACT_ASSEMBLY_DEADLINE;
        assert!(!recent.contains(&[0; 32], after));
        assert!(recent.contains(&[1; 32], after));
    }

    #[tokio::test]
    async fn a_full_block_request_is_tracked_only_when_sent() {
        let nm = NetworkManager::new("127.0.0.1:0".parse().unwrap());
        let relay = CompactRelay::of(&nm);
        let peer: SocketAddr = "127.0.0.1:18444".parse().unwrap();
        assert!(!relay.request_full(peer, [1; 32]).await);
        assert!(!nm.compact_in_flight(&[1; 32]));

        let (conn, mut rx) = crate::network::peer::Peer::pair_for_testing(peer);
        nm.peer_manager_mutex()
            .lock()
            .await
            .add_peer(TransportAddr::Tcp(peer), conn)
            .unwrap();
        assert!(relay.request_full(peer, [1; 32]).await);
        assert!(nm.compact_in_flight(&[1; 32]));
        let ProtocolMessage::GetData(sent) =
            ProtocolParser::parse_message(&rx.try_recv().unwrap()).unwrap()
        else {
            panic!("expected getdata");
        };
        assert_eq!(sent.inventory[0].inv_type, MSG_WITNESS_BLOCK);
        relay.untrack(&[1; 32]);
        assert!(!nm.compact_in_flight(&[1; 32]));

        drop(rx);
        assert!(!relay.request_full(peer, [2; 32]).await);
        assert!(!nm.compact_in_flight(&[2; 32]));
    }

    #[cfg(feature = "production")]
    #[test]
    fn a_stalled_fill_expires_before_catch_up_retries() {
        assert!(COMPACT_FILL_TIMEOUT.as_secs() < crate::node::RELAY_CATCH_UP_GETDATA_RETRY_SECS);
    }
}
