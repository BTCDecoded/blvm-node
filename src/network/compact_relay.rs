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
use std::time::Instant;
use tracing::debug;

/// Rebuilt blocks remembered while the main loop has yet to store them.
const RECENT_COMPACT_LIMIT: usize = 16;

type PendingTable = HashMap<Hash, PendingCompact>;

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

/// Blocks rebuilt from compact form and queued for the main loop.
#[derive(Default)]
pub(crate) struct RecentCompact(VecDeque<(Hash, Instant)>);

impl RecentCompact {
    pub(crate) fn note(&mut self, hash: Hash, now: Instant) {
        self.0.retain(|(seen, _)| *seen != hash);
        if self.0.len() >= RECENT_COMPACT_LIMIT {
            self.0.pop_front();
        }
        self.0.push_back((hash, now));
    }

    /// Entries age out, so a block the main loop refused can be offered again.
    pub(crate) fn contains(&self, hash: &Hash, now: Instant) -> bool {
        self.0.iter().any(|(seen, at)| {
            seen == hash && now.saturating_duration_since(*at) < COMPACT_ASSEMBLY_DEADLINE
        })
    }
}

/// An abandoned assembly and the peers to ask for the whole block, in order.
pub(crate) struct CompactFallback {
    hash: Hash,
    owner: SocketAddr,
    peers: Vec<SocketAddr>,
}

/// Remove assemblies past their deadline. Another announcer is asked before the silent owner.
pub(crate) fn take_expired(pending: &mut PendingTable, now: Instant) -> Vec<CompactFallback> {
    take_overdue(pending, |_, held| held.expired_at(now))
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
        expired.push(CompactFallback {
            hash: *hash,
            owner: held.peer_addr,
            peers: held.alternate.into_iter().chain([held.peer_addr]).collect(),
        });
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
            tokio::time::sleep(COMPACT_ASSEMBLY_DEADLINE).await;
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

    pub(crate) fn compact_in_flight(&self, hash: &Hash) -> bool {
        self.compact_recently_completed(hash)
            || lock(&self.pending_compact).contains_key(hash)
            || lock(self.inventory()).has_pending_request(hash)
    }

    /// The whole body arrived, so nothing is still owed for it.
    pub(crate) fn settle_compact(&self, hash: &Hash) {
        lock(&self.pending_compact).remove(hash);
        lock(self.inventory()).mark_fulfilled(hash);
    }

    /// Release the in-flight mark of a rebuilt block the main loop has handled.
    pub(crate) fn finish_compact(&self, hash: &Hash) {
        if self.compact_recently_completed(hash) {
            lock(self.inventory()).mark_fulfilled(hash);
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
}
