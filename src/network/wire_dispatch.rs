//! Protocol message dispatch for incoming wire messages.
//!
//! Handles special cases and routes messages to the appropriate handlers.

#[cfg(feature = "spec-lock")]
use blvm_spec_lock::spec_locked;

use crate::network::NetworkMessage;
use crate::network::compact_relay::{CompactFallback, CompactRelay, take_expired};
use crate::network::network_manager::NetworkManager;
use crate::network::protocol::{
    BlockMessage, HeadersMessage, ProtocolMessage, ProtocolParser, VersionMessage,
};
use crate::network::transport::TransportAddr;
use anyhow::Result;
use blvm_protocol::BlockHeader;
use blvm_protocol::ProtocolVersion;
use std::net::SocketAddr;
use tracing::{debug, info, warn};

/// Compact-block short ids, `getblocktxn` indexes, and `blocktxn` transactions share this ceiling.
const MAX_COMPACT_RELAY_ITEMS: usize = 50_000;

/// Maximum unsolicited full or completed compact blocks queued for the main loop.
const UNSOLICITED_BLOCK_QUEUE_CAP: usize = 16;

/// Empty `headers` until the active chain meets the network minimum chain work.
///
/// A missing tip withholds the reply. On a network whose floor is zero, a present
/// tip is enough. Missing work on a network with a nonzero floor withholds the
/// reply. This does not use [`crate::node::run_loop::node_is_in_ibd`], so
/// `getblockchaininfo` still reports initial block download when blocks are one
/// behind headers.
pub(crate) fn getheaders_withheld_below_minimum_work(
    tip_present: bool,
    chain_work: Option<blvm_consensus::pow::U256>,
    network_name: &str,
) -> bool {
    if !tip_present {
        return true;
    }
    let floor = crate::config::minimum_chain_work_for_network(network_name);
    if floor == 0 {
        return false;
    }
    match chain_work {
        Some(work) => work < blvm_consensus::pow::U256::from_u128(floor),
        None => true,
    }
}

fn network_name_for_headers(network: blvm_protocol::types::Network) -> &'static str {
    match network {
        blvm_protocol::types::Network::Mainnet => "mainnet",
        blvm_protocol::types::Network::Testnet => "testnet3",
        blvm_protocol::types::Network::Testnet4 => "testnet4",
        blvm_protocol::types::Network::Signet => "signet",
        blvm_protocol::types::Network::Regtest => "regtest",
    }
}

/// `fee_sats / vsize` meets the BIP133 filter. The comparison keeps the remainder below 1 sat/vB.
pub(crate) fn fee_rate_meets_filter(fee_sats: u64, vsize: u64, min_sat_per_kvb: u64) -> bool {
    vsize > 0 && fee_sats.saturating_mul(1000) / vsize >= min_sat_per_kvb
}

/// A mempool inv item is sent when the peer has no filter, or the cached basis meets it.
pub(crate) fn mempool_inv_includes(
    basis: Option<(u64, u64)>,
    min_sat_per_kvb: Option<u64>,
) -> bool {
    match min_sat_per_kvb {
        None => true,
        Some(min) => match basis {
            Some((fee_sats, vsize)) => fee_rate_meets_filter(fee_sats, vsize, min),
            None => false,
        },
    }
}

/// Split an inventory so each message stays within `max_len`.
pub(crate) fn chunk_inventory<T: Clone>(items: Vec<T>, max_len: usize) -> Vec<Vec<T>> {
    let max_len = max_len.max(1);
    if items.is_empty() {
        return vec![Vec::new()];
    }
    items.chunks(max_len).map(|chunk| chunk.to_vec()).collect()
}

fn block_hash_from_header(header: &BlockHeader) -> [u8; 32] {
    crate::storage::hashing::header_double_sha256(header)
}

/// A short block `getdata` is a tip reply. Cooldown and the reputation step apply
/// only when the inventory is a historical range (more than one tip-follow window).
pub(crate) fn block_getdata_is_historical_download(block_count: usize) -> bool {
    block_count > crate::network::block_announced_sync::MAX_BLOCK_REQUESTS_PER_INV
}

/// True when any known requested block sits more than one tip-follow window below `tip_height`.
/// Unknown hashes stay non-historical: the serve path answers those with `notfound`.
pub(crate) fn block_getdata_requests_historical_heights(
    tip_height: u64,
    requested_heights: impl IntoIterator<Item = Option<u64>>,
) -> bool {
    requested_heights.into_iter().flatten().any(|height| {
        tip_height.saturating_sub(height)
            > crate::network::block_announced_sync::MAX_BLOCK_REQUESTS_PER_INV as u64
    })
}

/// Core serves `getblocktxn` only this far below the tip.
pub(crate) const MAX_BLOCKTXN_DEPTH: u64 = 10;

/// Blocks refused by IBD protection, and the other inventory items that are still served.
pub(crate) fn split_ibd_refused_inventory(
    inventory: &[crate::network::protocol::InventoryVector],
) -> (
    Vec<crate::network::protocol::InventoryVector>,
    Vec<crate::network::protocol::InventoryVector>,
) {
    use crate::network::inventory::{MSG_BLOCK, MSG_WITNESS_BLOCK};
    let mut refused = Vec::new();
    let mut serve = Vec::new();
    for item in inventory {
        if item.inv_type == MSG_BLOCK || item.inv_type == MSG_WITNESS_BLOCK {
            refused.push(item.clone());
        } else {
            serve.push(item.clone());
        }
    }
    (refused, serve)
}

enum StagedCompact {
    Fetch {
        current: Option<[u8; 32]>,
        expired: Vec<CompactFallback>,
    },
    Complete {
        pending: crate::network::compact_blocks::PendingCompact,
        expired: Vec<CompactFallback>,
    },
    Holes {
        indices: Vec<u16>,
        /// Start time of an assembly this message created.
        fresh: Option<std::time::Instant>,
        expired: Vec<CompactFallback>,
    },
}

impl NetworkManager {
    /// Handle an incoming `block` wire message (IBD GetData response or relay).
    ///
    /// Moves `block` + `witnesses` into pending IBD requests — no clone after parse.
    /// Unmatched blocks queue raw payload bytes from `data` for the main loop (relay path).
    pub(crate) async fn handle_block_wire_message(
        &self,
        peer_addr: SocketAddr,
        block_msg: BlockMessage,
        data: Vec<u8>,
    ) -> Result<()> {
        let handshake_complete = self
            .peer_states()
            .read()
            .await
            .get(&peer_addr)
            .is_some_and(|state| state.handshake_complete);
        if !handshake_complete {
            debug!("Peer {} sent a block before Verack — ignoring", peer_addr);
            return Ok(());
        }
        debug!(
            "Block message received from {} ({} bytes)",
            peer_addr,
            data.len()
        );
        let block_hash = block_hash_from_header(&block_msg.block.header);
        // Extract P2P payload once — IBD path keeps it for W5 wire-bytes store; relay queues it.
        let payload_len = u32::from_le_bytes([data[16], data[17], data[18], data[19]]) as usize;
        let wire_payload = if data.len() >= 24 + payload_len {
            Some(data[24..24 + payload_len].to_vec())
        } else {
            None
        };
        crate::node::parallel_ibd::body_dup::note_wire_block(data.len() as u64);
        if self.complete_block_request_with_wire(
            peer_addr,
            block_hash,
            block_msg.block,
            block_msg.witnesses,
            wire_payload.clone(),
        ) {
            debug!(
                "Block routed to pending request from {} (hash {})",
                peer_addr,
                hex::encode(block_hash)
            );
            return Ok(());
        }
        // Relay / post-IBD: queue the P2P block payload for the main loop.
        let Some(payload) = wire_payload else {
            warn!(
                "Block from {} truncated (frame {} bytes, payload {} bytes)",
                peer_addr,
                data.len(),
                payload_len
            );
            return Ok(());
        };
        self.enqueue_unsolicited_block_payload(peer_addr, block_hash, payload)
            .await
    }

    pub(crate) async fn enqueue_unsolicited_block_payload(
        &self,
        peer_addr: SocketAddr,
        block_hash: blvm_protocol::Hash,
        payload: Vec<u8>,
    ) -> Result<()> {
        let payload_bytes = payload.len();
        if self.pending_block_queue_len() >= UNSOLICITED_BLOCK_QUEUE_CAP {
            debug!(
                "Dropping unsolicited block from {} (hash {}): {} already queued",
                peer_addr,
                hex::encode(block_hash),
                UNSOLICITED_BLOCK_QUEUE_CAP
            );
            return Ok(());
        }
        self.queue_block(payload);
        self.settle_compact(&block_hash);
        debug!(
            "Block from {} (hash {}) queued for main loop ({} payload bytes)",
            peer_addr,
            hex::encode(block_hash),
            payload_bytes
        );
        Ok(())
    }

    /// Handle Version message: update peer state and send VerAck (handshake).
    /// Orange Paper 10.2.1: On Version received, send VerAck. VerAck never sent before Version.
    ///
    /// The ordering invariant (VerAckSent ⟹ VersionReceived) is enforced by the handshake
    /// state machine: verack is only sent inside this handler, which only executes after a
    /// valid version message is received.  The invariant requires integration-level proof;
    /// Z3 body translation is not applicable to async network handlers.
    #[cfg_attr(feature = "spec-lock", spec_locked("10.2.1"))]
    #[cfg_attr(feature = "spec-lock", blvm_spec_lock::ensures(true))]
    pub(crate) async fn handle_version_received(
        &self,
        peer_addr: SocketAddr,
        version_msg: &VersionMessage,
    ) -> Result<()> {
        /// Minimum accepted protocol version (matches Bitcoin Core's MIN_PEER_PROTO_VERSION).
        const MIN_PEER_VERSION: i32 = 31800;

        // P-1: Reject peers running ancient versions.
        if version_msg.version < MIN_PEER_VERSION {
            warn!(
                "Peer {} sent Version {} which is below minimum {} — disconnecting",
                peer_addr, version_msg.version, MIN_PEER_VERSION
            );
            return self
                .disconnect_for_protocol_violation(peer_addr, "version below minimum", false)
                .await;
        }

        // P-2: Self-connection detection.  If the peer's nonce matches one we sent,
        //       we are connected to ourselves.
        if self
            .local_version_nonces
            .lock()
            .unwrap()
            .contains(&version_msg.nonce)
        {
            warn!(
                "Peer {} echoed our own version nonce — self-connection, disconnecting",
                peer_addr
            );
            return self
                .disconnect_for_protocol_violation(peer_addr, "self-connection detected", false)
                .await;
        }

        // P-3: Reject duplicate Version (peer already completed version exchange).
        {
            let peer_states = self.peer_states().read().await;
            if let Some(state) = peer_states.get(&peer_addr)
                && state.version > 0
            {
                warn!("Peer {} sent Version twice — disconnecting", peer_addr);
                drop(peer_states);
                return self
                    .disconnect_for_protocol_violation(
                        peer_addr,
                        "duplicate version message",
                        false,
                    )
                    .await;
            }
        }

        if version_msg.user_agent.len() > crate::network::protocol::MAX_SUBVERSION_LENGTH {
            warn!(
                "Peer {} version user agent is {} bytes",
                peer_addr,
                version_msg.user_agent.len()
            );
            return self
                .disconnect_for_protocol_violation(
                    peer_addr,
                    "version user agent exceeds 256",
                    true,
                )
                .await;
        }

        let mut pm = self.peer_manager_mutex().lock().await;
        let transport_addr = pm.find_transport_addr_by_socket(peer_addr);
        let transport_addr_for_verack = transport_addr.clone();
        let block_relay_only = transport_addr
            .as_ref()
            .and_then(|addr| pm.get_peer(addr))
            .is_some_and(|peer| {
                peer.outbound_role() == Some(crate::network::peer::OutboundRole::BlockRelayOnly)
            });

        if let Some(transport_addr) = transport_addr
            && let Some(peer) = pm.get_peer_mut(&transport_addr)
        {
            peer.set_version(version_msg.version as u32);
            peer.set_services(version_msg.services);
            peer.set_user_agent(version_msg.user_agent.clone());
            peer.set_start_height(version_msg.start_height);
            peer.set_version_time(version_msg.timestamp);
            debug!(
                "Updated peer {} with version={}, services={}, user_agent={}, start_height={}",
                peer_addr,
                version_msg.version,
                version_msg.services,
                version_msg.user_agent,
                version_msg.start_height
            );
        }
        drop(pm);

        // Mirror version into peer_states so dispatch_protocol_message's pre-handshake guard
        // allows subsequent messages (Verack, etc.) from this peer. The guard checks
        // peer_states[peer_addr].version > 0; without this the Verack the remote sends
        // immediately after their Version would always be dropped as "before Version".
        {
            let mut peer_states = self.peer_states().write().await;
            let state = peer_states
                .entry(peer_addr)
                .or_insert_with(blvm_protocol::network::PeerState::new);
            state.version = version_msg.version;
            state.relay_tx = version_msg.relay && !block_relay_only;
        }

        if let Some(ref transport_addr) = transport_addr_for_verack {
            if let Ok(packages) = ProtocolParser::serialize_message(&ProtocolMessage::SendPackages(
                crate::network::package_messages::PACKAGE_VERSION_LOCAL,
            )) {
                let _ = self
                    .send_to_peer_by_transport(transport_addr.clone(), packages)
                    .await;
            }
            match ProtocolParser::serialize_message(&ProtocolMessage::Verack) {
                Ok(verack_msg) => {
                    if let Err(e) = self
                        .send_to_peer_by_transport(transport_addr.clone(), verack_msg)
                        .await
                    {
                        warn!("Failed to send VerAck to {:?}: {}", transport_addr, e);
                    } else {
                        debug!("Sent VerAck to {:?} (handshake completing)", transport_addr);
                    }
                }
                Err(e) => {
                    warn!("Failed to serialize VerAck for {:?}: {}", transport_addr, e);
                }
            }
            self.publish_companion_udp_peer_after_handshake(transport_addr, version_msg)
                .await;
        }
        Ok(())
    }

    fn queue_completed_compact(
        &self,
        held: &crate::network::compact_blocks::PendingCompact,
    ) -> Result<()> {
        use crate::network::compact_blocks::completed_compact_block;
        let assembly = &held.assembly;
        if self.pending_block_queue_len() >= UNSOLICITED_BLOCK_QUEUE_CAP {
            debug!(
                "Dropping completed compact block: {} already queued in pending_blocks",
                UNSOLICITED_BLOCK_QUEUE_CAP
            );
            CompactRelay::of(self).untrack(&block_hash_from_header(&assembly.header));
            return Ok(());
        }
        let (block, witnesses) = completed_compact_block(assembly)?;
        let tx_ids: Vec<_> = block
            .transactions
            .iter()
            .map(blvm_protocol::block::calculate_tx_id)
            .collect();
        let merkle = blvm_protocol::mining::calculate_merkle_root_from_tx_ids(&tx_ids)
            .map_err(|e| anyhow::anyhow!("compact block merkle root: {e}"))?;
        if merkle != assembly.header.merkle_root {
            anyhow::bail!("compact block merkle root does not match the header");
        }
        let bytes =
            blvm_protocol::serialization::serialize_block_with_witnesses(&block, &witnesses, true);
        // Recorded before queueing, so the main loop finds it.
        let hash = block_hash_from_header(&assembly.header);
        self.note_compact_completed(hash);
        self.note_compact_source(&hash, held);
        self.queue_block(bytes);
        Ok(())
    }

    /// Match a compact block against the pool and ask for the holes.
    /// Over the pending cap, the block is requested whole.
    pub(crate) async fn handle_cmpctblock(
        &self,
        peer_addr: SocketAddr,
        compact: &blvm_protocol::bip152::CompactBlock,
    ) -> Result<()> {
        use crate::network::compact_blocks::MAX_COMPACT_BLOCK_TXS;

        if !blvm_protocol::pow::check_proof_of_work(&compact.header).unwrap_or(false) {
            return Ok(());
        }
        let block_hash = block_hash_from_header(&compact.header);
        if !self
            .admit_compact_header(peer_addr, block_hash, &compact.header)
            .await?
        {
            self.note_compact_alternate(&block_hash, peer_addr);
            return Ok(());
        }
        let total = compact
            .short_ids
            .len()
            .saturating_add(compact.prefilled_txs.len());
        if total > MAX_COMPACT_BLOCK_TXS {
            self.send_witness_block_getdata(peer_addr, block_hash).await;
            return Ok(());
        }

        let matches = self
            .mempool_manager()
            .map(|mm| {
                mm.transactions_for_short_ids(&compact.header, compact.nonce, &compact.short_ids)
            })
            .unwrap_or_default();

        let staged = self.stage_compact_block(peer_addr, block_hash, compact, &matches)?;
        match staged {
            StagedCompact::Fetch { current, expired } => {
                self.send_expired_compact_getdata(expired).await;
                if let Some(hash) = current {
                    self.send_witness_block_getdata(peer_addr, hash).await;
                }
            }
            StagedCompact::Complete { pending, expired } => {
                self.send_expired_compact_getdata(expired).await;
                // Held in flight until the main loop has handled it.
                CompactRelay::of(self).track(peer_addr, block_hash);
                if let Err(error) = self.queue_completed_compact(&pending) {
                    CompactRelay::of(self)
                        .fall_back(vec![CompactFallback::of(block_hash, &pending)])
                        .await;
                    return Err(error);
                }
            }
            StagedCompact::Holes {
                indices,
                fresh,
                expired,
            } => {
                self.send_expired_compact_getdata(expired).await;
                let relay = CompactRelay::of(self);
                relay.track(peer_addr, block_hash);
                if let Some(started) = fresh {
                    relay.expire_later(block_hash, started);
                }
                let msg =
                    ProtocolMessage::GetBlockTxn(crate::network::protocol::GetBlockTxnMessage {
                        block_hash,
                        indices,
                    });
                if let Ok(wire) = ProtocolParser::serialize_message(&msg) {
                    let _ = self.send_to_peer(peer_addr, wire).await;
                }
            }
        }
        Ok(())
    }

    async fn send_expired_compact_getdata(&self, expired: Vec<CompactFallback>) {
        if !expired.is_empty() {
            CompactRelay::of(self).fall_back(expired).await;
        }
    }

    /// Lock the pending table, expire old assemblies, and record this one.
    /// The lock is released before the caller writes to the peer.
    fn stage_compact_block(
        &self,
        peer_addr: SocketAddr,
        block_hash: [u8; 32],
        compact: &blvm_protocol::bip152::CompactBlock,
        matches: &std::collections::HashMap<
            blvm_protocol::Hash,
            (
                blvm_protocol::Transaction,
                Option<Vec<blvm_protocol::segwit::Witness>>,
            ),
        >,
    ) -> Result<StagedCompact> {
        use crate::network::compact_blocks::{
            CompactBudget, PendingCompactDecision, assembly_retained_bytes, decide_pending_compact,
        };
        use std::time::Instant;

        let mut pending = match self.pending_compact.lock() {
            Ok(pending) => pending,
            Err(_) => {
                return Ok(StagedCompact::Fetch {
                    current: Some(block_hash),
                    expired: Vec::new(),
                });
            }
        };
        let expired = take_expired(&mut pending, Instant::now());
        if let Some(existing) = pending.get_mut(&block_hash)
            && existing.peer_addr != peer_addr
        {
            existing.alternate.get_or_insert(peer_addr);
            return Ok(StagedCompact::Fetch {
                current: None,
                expired,
            });
        }
        let same_hash = pending.contains_key(&block_hash);
        let assemblies = pending.len() - usize::from(same_hash);
        let retained_bytes = pending
            .iter()
            .filter(|(hash, _)| **hash != block_hash)
            .map(|(_, pending_compact)| assembly_retained_bytes(&pending_compact.assembly))
            .sum();
        let staged = match decide_pending_compact(
            compact,
            matches,
            CompactBudget {
                assemblies,
                retained_bytes,
                same_hash,
            },
        )? {
            PendingCompactDecision::FullBlock => {
                pending.remove(&block_hash);
                StagedCompact::Fetch {
                    current: Some(block_hash),
                    expired,
                }
            }
            PendingCompactDecision::KeepCurrent => StagedCompact::Fetch {
                current: None,
                expired,
            },
            PendingCompactDecision::Hold(mut held) if held.assembly.missing.is_empty() => {
                held.peer_addr = peer_addr;
                if same_hash && let Some(previous) = pending.get(&block_hash) {
                    held.assembly.started = previous.assembly.started;
                    held.alternate = previous.alternate;
                }
                pending.remove(&block_hash);
                StagedCompact::Complete {
                    pending: held,
                    expired,
                }
            }
            PendingCompactDecision::Hold(mut held) => {
                held.peer_addr = peer_addr;
                if same_hash && let Some(previous) = pending.get(&block_hash) {
                    held.assembly.started = previous.assembly.started;
                    held.alternate = previous.alternate;
                }
                let indices = held
                    .assembly
                    .missing
                    .iter()
                    .map(|index| {
                        u16::try_from(*index).expect("decide_compact_block rejects a non-u16 index")
                    })
                    .collect::<Vec<_>>();
                let fresh = (!same_hash).then_some(held.assembly.started);
                pending.insert(block_hash, held);
                StagedCompact::Holes {
                    indices,
                    fresh,
                    expired,
                }
            }
        };
        Ok(staged)
    }

    async fn send_witness_block_getdata(&self, peer_addr: SocketAddr, block_hash: [u8; 32]) {
        use crate::network::inventory::MSG_WITNESS_BLOCK;
        use crate::network::protocol::{GetDataMessage, InventoryVector};
        let msg = ProtocolMessage::GetData(GetDataMessage {
            inventory: vec![InventoryVector {
                inv_type: MSG_WITNESS_BLOCK,
                hash: block_hash,
            }],
        });
        let relay = CompactRelay::of(self);
        relay.untrack(&block_hash);
        if let Ok(wire) = ProtocolParser::serialize_message(&msg)
            && self.send_to_peer(peer_addr, wire).await.is_ok()
        {
            relay.track(peer_addr, block_hash);
        }
    }

    /// Fill a pending compact block from `blocktxn`, including witness stacks.
    pub(crate) async fn handle_blocktxn_fill(
        &self,
        peer_addr: SocketAddr,
        msg: &crate::network::protocol::BlockTxnMessage,
    ) -> Result<()> {
        use crate::network::compact_blocks::apply_pending_blocktxn;
        enum Fill {
            Ignore,
            Complete(crate::network::compact_blocks::PendingCompact),
            Fallback {
                fallback: CompactFallback,
                error: anyhow::Error,
            },
        }
        let action = {
            let mut pending = match self.pending_compact.lock() {
                Ok(pending) => pending,
                Err(_) => return Ok(()),
            };
            let Some(existing) = pending.get(&msg.block_hash) else {
                return Ok(());
            };
            if existing.peer_addr != peer_addr {
                Fill::Ignore
            } else {
                let mut held = pending
                    .remove(&msg.block_hash)
                    .expect("pending compact assembly");
                match apply_pending_blocktxn(&mut held, &msg.transactions, msg.witnesses.as_deref())
                {
                    Ok(()) => Fill::Complete(held),
                    Err(error) => Fill::Fallback {
                        fallback: CompactFallback::of(msg.block_hash, &held),
                        error,
                    },
                }
            }
        };
        match action {
            Fill::Ignore => Ok(()),
            Fill::Complete(held) => {
                CompactRelay::of(self).track(peer_addr, msg.block_hash);
                if let Err(error) = self.queue_completed_compact(&held) {
                    CompactRelay::of(self)
                        .fall_back(vec![CompactFallback::of(msg.block_hash, &held)])
                        .await;
                    return Err(error);
                }
                Ok(())
            }
            Fill::Fallback { fallback, error } => {
                CompactRelay::of(self).fall_back(vec![fallback]).await;
                Err(error)
            }
        }
    }

    /// Unsolicited headers may extend a chain that already finished initial sync.
    /// Below that point IBD owns header storage, including on zero-floor networks
    /// while a parallel IBD session is active.
    fn unsolicited_headers_may_persist(&self) -> bool {
        if !crate::node::parallel_ibd::UNSOLICITED_HEADERS_OPEN
            .load(std::sync::atomic::Ordering::Acquire)
            || crate::node::parallel_ibd::PARALLEL_IBD_SESSION_ACTIVE
                .load(std::sync::atomic::Ordering::Acquire)
        {
            return false;
        }
        let Some(storage) = self.storage().as_ref() else {
            return false;
        };
        let network = crate::network::header_work::network_for_header_work(
            self.protocol_engine()
                .map(|engine| engine.get_protocol_version()),
            storage
                .chain()
                .consensus_network()
                .unwrap_or(blvm_protocol::types::Network::Mainnet),
        );
        let network_name = network_name_for_headers(network);
        let floor = crate::config::minimum_chain_work_for_network(network_name);
        if floor == 0 {
            return true;
        }
        let block_tip = storage.chain().get_height().ok().flatten().unwrap_or(0);
        let header_tip = storage
            .blocks()
            .highest_stored_height()
            .ok()
            .flatten()
            .unwrap_or(block_tip);
        crate::node::parallel_ibd::headers::stored_prefix_may_resume(
            storage.blocks().as_ref(),
            Some(storage.as_ref()),
            network_name,
            1,
            header_tip.max(block_tip),
        )
        .unwrap_or(false)
    }

    /// Answer `getblocktxn`. An index past the block is an error and sends nothing.
    pub(crate) async fn handle_getblocktxn(
        &self,
        peer_addr: SocketAddr,
        msg: &crate::network::protocol::GetBlockTxnMessage,
    ) -> Result<()> {
        if msg.indices.is_empty() {
            anyhow::bail!("getblocktxn with no transaction indexes");
        }
        if self.block_serve_maintenance_mode() || self.is_block_serve_denied(&msg.block_hash) {
            return Ok(());
        }
        let Some(storage) = self.storage().as_ref() else {
            return Ok(());
        };
        let blockstore = storage.blocks();
        let hash = msg.block_hash;
        let loaded = tokio::task::spawn_blocking(move || {
            let loaded = blockstore.get_block_and_witnesses(&hash)?;
            let height = blockstore.get_height_by_hash(&hash)?;
            Ok::<_, anyhow::Error>((loaded, height))
        })
        .await
        .map_err(|e| anyhow::anyhow!("getblocktxn join: {e}"))??;
        let Some((block, witnesses)) = loaded.0 else {
            return Ok(());
        };
        let height = loaded.1;
        let tip_height = storage.chain().get_height().ok().flatten().unwrap_or(0);
        if height.is_some_and(|stored| tip_height.saturating_sub(stored) > MAX_BLOCKTXN_DEPTH) {
            // Too deep for compact reconstruction. Fall back to a full block, and
            // apply IBD protection because this is no longer a tip reply.
            match self.ibd_protection().can_serve_ibd(peer_addr).await {
                Ok(true) => {}
                Ok(false) => {
                    debug!("IBD protection: refusing deep getblocktxn from {peer_addr}");
                    return Ok(());
                }
                Err(e) => {
                    warn!("IBD protection check failed for {peer_addr}: {e}");
                    return Ok(());
                }
            }
            let protocol_version = self
                .protocol_engine()
                .map(|e| e.get_protocol_version())
                .unwrap_or(ProtocolVersion::BitcoinV1);
            let fallback = crate::network::protocol::GetDataMessage {
                inventory: vec![crate::network::protocol::InventoryVector {
                    inv_type: crate::network::inventory::MSG_WITNESS_BLOCK,
                    hash: msg.block_hash,
                }],
            };
            return self
                .serve_getdata_request(peer_addr, &fallback, protocol_version)
                .await;
        }
        if msg
            .indices
            .iter()
            .any(|index| *index as usize >= block.transactions.len())
        {
            anyhow::bail!("getblocktxn index past end of block");
        }
        for index in &msg.indices {
            let txid = blvm_protocol::block::calculate_tx_id(&block.transactions[*index as usize]);
            if self.is_tx_serve_denied(&txid) {
                return Ok(());
            }
        }
        let protocol_version = self
            .protocol_engine()
            .map(|e| e.get_protocol_version())
            .unwrap_or(ProtocolVersion::BitcoinV1);
        let registry =
            crate::node::parallel_ibd::local_block::cached_feature_registry(protocol_version);
        let segwit_on = match height {
            Some(n) => registry.is_feature_active("segwit", n, block.header.timestamp),
            None => crate::node::parallel_ibd::local_block::coinbase_has_witness_commitment(&block),
        };
        if crate::node::parallel_ibd::local_block::empty_witness_unacceptable(
            &block, &witnesses, segwit_on,
        ) {
            return Ok(());
        }
        if !witnesses.is_empty() && witnesses.len() != block.transactions.len() {
            return Ok(());
        }
        let transactions: Vec<_> = msg
            .indices
            .iter()
            .map(|index| block.transactions[*index as usize].clone())
            .collect();
        let reply_witnesses = if witnesses.is_empty() {
            None
        } else {
            let mut rows = Vec::with_capacity(msg.indices.len());
            for index in &msg.indices {
                let Some(stack) = witnesses.get(*index as usize) else {
                    return Ok(());
                };
                rows.push(stack.clone());
            }
            Some(rows)
        };
        let reply = ProtocolMessage::BlockTxn(crate::network::protocol::BlockTxnMessage {
            block_hash: msg.block_hash,
            transactions,
            witnesses: reply_witnesses,
        });
        if let Ok(wire) = ProtocolParser::serialize_message(&reply) {
            let _ = self.send_to_peer(peer_addr, wire).await;
        }
        Ok(())
    }

    fn admit_announced_txs(
        &self,
        peer_addr: SocketAddr,
        hashes: &[blvm_protocol::Hash],
    ) -> Vec<blvm_protocol::Hash> {
        let mut tracker = self
            .tx_requests()
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        tracker.admit(peer_addr, hashes, std::time::Instant::now())
    }

    fn finish_tx_request(
        &self,
        peer_addr: SocketAddr,
        hash: blvm_protocol::Hash,
    ) -> Vec<blvm_protocol::Hash> {
        let mut tracker = self
            .tx_requests()
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        tracker.complete(peer_addr, hash, std::time::Instant::now())
    }

    async fn request_witness_txs(&self, peer_addr: SocketAddr, hashes: &[blvm_protocol::Hash]) {
        if hashes.is_empty() {
            return;
        }
        let inv_type = {
            let states = self.peer_states().read().await;
            crate::network::inventory::tx_announce_inv_type(
                states
                    .get(&peer_addr)
                    .is_some_and(|state| state.wtxid_relay),
            )
        };
        let inventory = hashes
            .iter()
            .map(|hash| {
                let hash = if inv_type == crate::network::inventory::MSG_WTX {
                    self.mempool_manager()
                        .and_then(|pool| pool.get_wtxid(hash))
                        .unwrap_or(*hash)
                } else {
                    *hash
                };
                crate::network::protocol::InventoryVector { inv_type, hash }
            })
            .collect();
        let getdata =
            ProtocolMessage::GetData(crate::network::protocol::GetDataMessage { inventory });
        if let Ok(wire) = ProtocolParser::serialize_message(&getdata) {
            let _ = self.send_to_peer(peer_addr, wire).await;
        }
    }

    /// Dispatch protocol message to handlers or route to message queue.
    /// Returns Ok(()) when message is fully handled; Err when peer should be disconnected.
    pub(crate) async fn dispatch_protocol_message(
        &self,
        peer_addr: SocketAddr,
        parsed: &ProtocolMessage,
        data: Vec<u8>,
    ) -> Result<()> {
        // Pre-handshake guard: reject everything except Version before the peer
        // has identified itself.  Serving data (headers, inv, addr, …) to an
        // unversioned peer leaks information and bypasses per-peer limits.
        let (version_received, handshake_complete) = {
            let peer_states = self.peer_states().read().await;
            match peer_states.get(&peer_addr) {
                Some(state) => (state.version > 0, state.handshake_complete),
                None => (false, false),
            }
        };

        if !version_received {
            match parsed {
                ProtocolMessage::Version(_) => {
                    // Allow — Version is the first required handshake message.
                }
                ProtocolMessage::Verack => {
                    // A Verack before we've received the peer's Version is a
                    // protocol violation; drop it silently.
                    debug!("Peer {} sent Verack before Version — ignoring", peer_addr);
                    return Ok(());
                }
                _ => {
                    // Common during fast reconnects (e.g. Inv sent before our Version
                    // was processed). Not a serious violation — log at debug.
                    debug!(
                        "Peer {} sent {:?} before Version — ignoring",
                        peer_addr,
                        std::mem::discriminant(parsed)
                    );
                    return Ok(());
                }
            }
        }

        if version_received && !handshake_complete {
            match parsed {
                ProtocolMessage::Verack
                | ProtocolMessage::WtxidRelay
                | ProtocolMessage::SendHeaders
                | ProtocolMessage::SendPackages(_) => {}
                _ => {
                    debug!(
                        "Peer {} sent {:?} before Verack — ignoring",
                        peer_addr,
                        std::mem::discriminant(parsed)
                    );
                    return Ok(());
                }
            }
        }

        if version_received && !self.allow_peer_message(peer_addr).await {
            debug!(
                "Peer {} exceeded the configured message rate limit",
                peer_addr
            );
            return Ok(());
        }

        match parsed {
            ProtocolMessage::Version(version_msg) => {
                self.handle_version_received(peer_addr, version_msg).await?;
            }
            ProtocolMessage::Ping(ping_msg) => {
                use crate::network::protocol::PongMessage;
                let pong_msg = ProtocolMessage::Pong(PongMessage {
                    nonce: ping_msg.nonce,
                });
                match ProtocolParser::serialize_message(&pong_msg) {
                    Ok(pong_wire) => {
                        let pm = self.peer_manager_mutex().lock().await;
                        let transport_addr = pm.find_transport_addr_by_socket(peer_addr);
                        drop(pm);
                        if let Some(transport_addr) = transport_addr {
                            if let Err(e) = self
                                .send_to_peer_by_transport(transport_addr.clone(), pong_wire)
                                .await
                            {
                                warn!("Failed to send Pong to {}: {}", peer_addr, e);
                            } else {
                                debug!("Sent Pong to {} (nonce={})", peer_addr, ping_msg.nonce);
                            }
                        }
                    }
                    Err(e) => {
                        warn!("Failed to serialize Pong for {}: {}", peer_addr, e);
                    }
                }
                return Ok(());
            }
            ProtocolMessage::Pong(pong_msg) => {
                let mut pm = self.peer_manager_mutex().lock().await;
                let transport_addr = pm.find_transport_addr_by_socket(peer_addr).or_else(|| {
                    pm.peers()
                        .iter()
                        .find(|(addr, _)| match addr {
                            TransportAddr::Tcp(sock) => sock == &peer_addr,
                            #[cfg(feature = "quinn")]
                            TransportAddr::Quinn(sock) => sock == &peer_addr,
                            #[cfg(feature = "iroh")]
                            TransportAddr::Iroh(_) => false,
                        })
                        .map(|(addr, _)| addr.clone())
                });

                if let Some(addr) = transport_addr
                    && let Some(peer) = pm.get_peer_mut(&addr)
                {
                    if !peer.record_pong_received(pong_msg.nonce) {
                        debug!("Received pong with non-matching nonce from {}", peer_addr);
                    } else {
                        debug!(
                            "Received valid pong from {} (nonce={})",
                            peer_addr, pong_msg.nonce
                        );
                    }
                }
            }
            ProtocolMessage::Tx(tx_msg) => {
                if self.is_ibd_tx_relay_suppressed() {
                    return Ok(());
                }
                let txid = blvm_protocol::block::calculate_tx_id(&tx_msg.transaction);
                let wtxid = crate::network::txhash::calculate_wtxid(
                    &tx_msg.transaction,
                    Some(tx_msg.witnesses.as_slice()),
                );
                let mut follow = self.finish_tx_request(peer_addr, txid);
                follow.extend(self.finish_tx_request(peer_addr, wtxid));
                self.request_witness_txs(peer_addr, &follow).await;
                let _ = self
                    .peer_tx()
                    .send(NetworkMessage::TransactionReceived(data));
                return Ok(());
            }
            ProtocolMessage::FeeFilter(fee_filter) => {
                // BIP133 feerate is satoshis per 1000 virtual bytes.
                let mut states = self.peer_states().write().await;
                if let Some(state) = states.get_mut(&peer_addr) {
                    state.min_fee_rate = Some(fee_filter.feerate);
                }
                return Ok(());
            }
            ProtocolMessage::GetAddr | ProtocolMessage::Addr(_) | ProtocolMessage::AddrV2(_)
                if self.outbound_role_is_block_only(peer_addr).await =>
            {
                debug!("Ignoring address gossip from block-relay-only peer {peer_addr}");
                return Ok(());
            }
            ProtocolMessage::GetAddr => {
                self.handle_get_addr(peer_addr).await?;
                return Ok(());
            }
            ProtocolMessage::Addr(msg) => {
                self.handle_addr(peer_addr, msg.clone()).await?;
                return Ok(());
            }
            ProtocolMessage::AddrV2(addrv2) => {
                self.handle_addr_v2(peer_addr, addrv2.clone()).await?;
                return Ok(());
            }
            ProtocolMessage::GetHeaders(getheaders) => {
                if getheaders.block_locator_hashes.len() > crate::network::protocol::MAX_LOCATOR_SZ
                {
                    return self
                        .disconnect_for_protocol_violation(
                            peer_addr,
                            "getheaders locator exceeds 101",
                            true,
                        )
                        .await;
                }
                if let Some(storage) = self.storage().as_ref() {
                    let max = self.protocol_limits().max_headers_results.max(1);
                    let chain_info = storage.chain().load_chain_info().ok().flatten();
                    let chain_work = chain_info.as_ref().and_then(|info| {
                        storage.chain().get_chainwork(&info.tip_hash).ok().flatten()
                    });
                    let network = crate::network::header_work::network_for_header_work(
                        self.protocol_engine()
                            .map(|engine| engine.get_protocol_version()),
                        storage
                            .chain()
                            .consensus_network()
                            .unwrap_or(blvm_protocol::types::Network::Mainnet),
                    );
                    // Core serves headers once the active chain meets minimum chain work.
                    // A one-block lag behind the header tip is not initial sync, and a
                    // missing block must not keep a synced node silent.
                    let reply = if getheaders_withheld_below_minimum_work(
                        chain_info.is_some(),
                        chain_work,
                        network_name_for_headers(network),
                    ) {
                        Ok(Vec::new())
                    } else {
                        storage.blocks().build_headers_response(
                            &getheaders.block_locator_hashes,
                            &getheaders.hash_stop,
                            max,
                        )
                    };
                    match reply {
                        Ok(headers) => {
                            debug!(
                                "GetHeaders from {}: sending {} header(s) (locator_len={})",
                                peer_addr,
                                headers.len(),
                                getheaders.block_locator_hashes.len()
                            );
                            let msg = ProtocolMessage::Headers(HeadersMessage {
                                headers: headers.clone(),
                            });
                            if let Ok(wire) = ProtocolParser::serialize_message(&msg) {
                                if let Err(e) = self.send_to_peer(peer_addr, wire).await {
                                    warn!("Failed to send Headers to {}: {}", peer_addr, e);
                                } else if let Some(last) = headers.last() {
                                    let last_hash = blvm_consensus::block::block_header_hash(last);
                                    if let Ok(Some(height)) =
                                        storage.blocks().get_height_by_hash(&last_hash)
                                    {
                                        self.note_known_header_height(peer_addr, height).await;
                                    }
                                }
                            } else {
                                warn!("Failed to serialize Headers for {}", peer_addr);
                            }
                        }
                        Err(e) => warn!("GetHeaders: build_headers_response failed: {}", e),
                    }
                } else {
                    debug!("GetHeaders from {}: no storage, not replying", peer_addr);
                }
                return Ok(());
            }
            ProtocolMessage::GetData(getdata) => {
                let max_inv = self.protocol_limits().max_inv_sz;
                if getdata.inventory.len() > max_inv {
                    warn!(
                        "getdata message size = {} exceeds max_inv_sz ({}), disconnecting peer {}",
                        getdata.inventory.len(),
                        max_inv,
                        peer_addr
                    );
                    return self
                        .disconnect_for_protocol_violation(
                            peer_addr,
                            "getdata message size exceeded",
                            true,
                        )
                        .await;
                }

                use crate::network::inventory::{MSG_BLOCK, MSG_WITNESS_BLOCK};
                let block_count = getdata
                    .inventory
                    .iter()
                    .filter(|inv| inv.inv_type == MSG_BLOCK || inv.inv_type == MSG_WITNESS_BLOCK)
                    .count();
                let historical = if let Some(storage) = self.storage().as_ref() {
                    let tip_height = storage.chain().get_height().ok().flatten().unwrap_or(0);
                    let heights = getdata.inventory.iter().filter_map(|inv| {
                        if inv.inv_type == MSG_BLOCK || inv.inv_type == MSG_WITNESS_BLOCK {
                            Some(
                                storage
                                    .blocks()
                                    .get_height_by_hash(&inv.hash)
                                    .ok()
                                    .flatten(),
                            )
                        } else {
                            None
                        }
                    });
                    block_getdata_is_historical_download(block_count)
                        || block_getdata_requests_historical_heights(tip_height, heights)
                } else {
                    block_getdata_is_historical_download(block_count)
                };

                let mut refused_blocks_only = None;
                let mut started_ibd_serving = false;
                if historical {
                    match self.ibd_protection().can_serve_ibd(peer_addr).await {
                        Ok(true) => {
                            self.ibd_protection().start_ibd_serving(peer_addr).await;
                            started_ibd_serving = true;
                            debug!("IBD protection: Allowing block request from {}", peer_addr);
                        }
                        Ok(false) => {
                            warn!(
                                "IBD protection: Rejecting block request from {} (bandwidth limit exceeded or reputation ban)",
                                peer_addr
                            );
                            use crate::network::protocol::{
                                NotFoundMessage, ProtocolMessage, ProtocolParser,
                            };
                            let (refused, serve) = split_ibd_refused_inventory(&getdata.inventory);
                            if !refused.is_empty() {
                                let notfound = NotFoundMessage { inventory: refused };
                                if let Ok(wire_msg) = ProtocolParser::serialize_message(
                                    &ProtocolMessage::NotFound(notfound),
                                ) && let Err(e) = self.send_to_peer(peer_addr, wire_msg).await
                                {
                                    warn!(
                                        "Failed to send NotFound message to {}: {}",
                                        peer_addr, e
                                    );
                                }
                            }
                            if serve.is_empty() {
                                return Ok(());
                            }
                            refused_blocks_only =
                                Some(crate::network::protocol::GetDataMessage { inventory: serve });
                        }
                        Err(e) => {
                            warn!("IBD protection check failed for {}: {}", peer_addr, e);
                        }
                    }
                }

                let protocol_version = self
                    .protocol_engine()
                    .map(|e| e.get_protocol_version())
                    .unwrap_or(ProtocolVersion::BitcoinV1);

                let serve_result = if let Some(message) = refused_blocks_only.as_ref() {
                    self.serve_getdata_request(peer_addr, message, protocol_version)
                        .await
                } else {
                    self.serve_getdata_request(peer_addr, getdata, protocol_version)
                        .await
                };
                if started_ibd_serving {
                    // Pair start_ibd_serving — without this, concurrent count leaks to the cap
                    // and Mode T / archive getdata is rejected mid-soak.
                    self.ibd_protection().stop_ibd_serving(peer_addr).await;
                }
                if let Err(e) = serve_result {
                    warn!("getdata: failed to serve peer {}: {}", peer_addr, e);
                }
                return Ok(());
            }
            ProtocolMessage::SendPkgTxn(_) => {
                let _ = self
                    .peer_tx()
                    .send(NetworkMessage::SendPkgTxnReceived(data, peer_addr));
                return Ok(());
            }
            ProtocolMessage::PkgTxn(_) => {
                let _ = self
                    .peer_tx()
                    .send(NetworkMessage::PkgTxnReceived(data, peer_addr));
                return Ok(());
            }
            ProtocolMessage::GetCfilters(_) => {
                let _ = self
                    .peer_tx()
                    .send(NetworkMessage::GetCfiltersReceived(data, peer_addr));
                return Ok(());
            }
            ProtocolMessage::GetCfheaders(_) => {
                let _ = self
                    .peer_tx()
                    .send(NetworkMessage::GetCfheadersReceived(data, peer_addr));
                return Ok(());
            }
            ProtocolMessage::GetCfcheckpt(_) => {
                let _ = self
                    .peer_tx()
                    .send(NetworkMessage::GetCfcheckptReceived(data, peer_addr));
                return Ok(());
            }
            ProtocolMessage::Inv(inv_msg) => {
                let max_inv = self.protocol_limits().max_inv_sz;
                if inv_msg.inventory.len() > max_inv {
                    warn!(
                        "inv message size = {} exceeds max_inv_sz ({}), disconnecting peer {}",
                        inv_msg.inventory.len(),
                        max_inv,
                        peer_addr
                    );
                    return self
                        .disconnect_for_protocol_violation(
                            peer_addr,
                            "inv message size exceeded",
                            true,
                        )
                        .await;
                }
                if !self.is_ibd_tx_relay_suppressed() {
                    let wtxid_relay = self
                        .peer_states()
                        .read()
                        .await
                        .get(&peer_addr)
                        .is_some_and(|state| state.wtxid_relay);
                    let mut announced = Vec::new();
                    let mut seen = std::collections::HashSet::new();
                    for inv in &inv_msg.inventory {
                        let transaction = inv.inv_type == crate::network::inventory::MSG_TX
                            || inv.inv_type == crate::network::inventory::MSG_WITNESS_TX
                            || (wtxid_relay && inv.inv_type == crate::network::inventory::MSG_WTX);
                        if !transaction {
                            continue;
                        }
                        if !seen.insert(inv.hash) {
                            continue;
                        }
                        let in_pool = self
                            .mempool_manager()
                            .is_some_and(|pool| pool.has_txid_or_wtxid(&inv.hash));
                        let in_chain = self
                            .storage()
                            .as_ref()
                            .and_then(|storage| {
                                storage
                                    .transactions()
                                    .has_transaction_or_wtxid(&inv.hash)
                                    .ok()
                            })
                            .unwrap_or(false);
                        if !in_pool && !in_chain {
                            announced.push(inv.hash);
                        }
                    }
                    let wanted = self.admit_announced_txs(peer_addr, &announced);
                    self.request_witness_txs(peer_addr, &wanted).await;
                }
                let _ = self
                    .peer_tx()
                    .send(NetworkMessage::InventoryReceived(data, peer_addr));
                return Ok(());
            }
            ProtocolMessage::GetModule(_) => {
                let _ = self
                    .peer_tx()
                    .send(NetworkMessage::GetModuleReceived(data, peer_addr));
                return Ok(());
            }
            ProtocolMessage::Module(_) => {
                let _ = self
                    .peer_tx()
                    .send(NetworkMessage::ModuleReceived(data, peer_addr));
                return Ok(());
            }
            ProtocolMessage::GetModuleByHash(_) => {
                let _ = self
                    .peer_tx()
                    .send(NetworkMessage::GetModuleByHashReceived(data, peer_addr));
                return Ok(());
            }
            ProtocolMessage::ModuleByHash(_) => {
                let _ = self
                    .peer_tx()
                    .send(NetworkMessage::ModuleByHashReceived(data, peer_addr));
                return Ok(());
            }
            ProtocolMessage::GetModuleList(_) => {
                let _ = self
                    .peer_tx()
                    .send(NetworkMessage::GetModuleListReceived(data, peer_addr));
                return Ok(());
            }
            ProtocolMessage::ModuleList(_) => {
                let _ = self
                    .peer_tx()
                    .send(NetworkMessage::ModuleListReceived(data, peer_addr));
                return Ok(());
            }
            #[cfg(feature = "ctv")]
            ProtocolMessage::PaymentProof(_) => {
                let _ = self
                    .peer_tx()
                    .send(NetworkMessage::PaymentProofReceived(data, peer_addr));
                return Ok(());
            }
            ProtocolMessage::Headers(headers_msg) => {
                let max_headers = self.protocol_limits().max_headers_results;
                if crate::config::headers_message_exceeds_limit(
                    headers_msg.headers.len(),
                    max_headers,
                ) {
                    warn!(
                        "headers message size = {} exceeds max_headers_results ({}), disconnecting peer {}",
                        headers_msg.headers.len(),
                        max_headers,
                        peer_addr
                    );
                    return self
                        .disconnect_for_protocol_violation(
                            peer_addr,
                            "headers message size exceeded",
                            true,
                        )
                        .await;
                }

                let headers = headers_msg.headers.clone();
                if self.complete_headers_request(peer_addr, headers) {
                    debug!(
                        "Routed Headers response to pending request from {}",
                        peer_addr
                    );
                    return Ok(());
                }
                // Unsolicited headers must not claim height_index until initial
                // header sync has met nMinimumChainWork. PRESYNC owns that walk.
                if !self.unsolicited_headers_may_persist() {
                    debug!(
                        "Ignoring unsolicited headers from {peer_addr}: initial header sync is unfinished"
                    );
                    return Ok(());
                }
                // No outstanding getheaders. A header that connects to the header tip
                // extends the header chain. A gap is left for the next locator request.
                if let Some(storage) = self.storage().as_ref() {
                    let block_tip = storage.chain().get_tip_hash().ok().flatten();
                    let block_height = storage.chain().get_height().ok().flatten().unwrap_or(0);
                    let header_height = storage
                        .blocks()
                        .highest_stored_height()
                        .ok()
                        .flatten()
                        .unwrap_or(block_height);
                    let link_hash = if header_height > block_height {
                        storage
                            .blocks()
                            .get_hash_by_height(header_height)
                            .ok()
                            .flatten()
                    } else {
                        block_tip
                    };
                    if let Some(mut prev) = link_hash {
                        let mut height = header_height.max(block_height);
                        let network = crate::network::header_work::network_for_header_work(
                            self.protocol_engine()
                                .map(|engine| engine.get_protocol_version()),
                            storage.chain().consensus_network()?,
                        );
                        let mut pending: Vec<(u64, u64, u64)> = Vec::new();
                        let mut pending_times: Vec<crate::network::header_time::PendingHeaderTime> =
                            Vec::new();
                        let mut batch = Vec::new();
                        let now = crate::utils::current_timestamp();
                        for header in &headers_msg.headers {
                            let next_height = height.saturating_add(1);
                            let meets = {
                                let stored = |h: u64| {
                                    let hash =
                                        storage.blocks().get_hash_by_height(h).ok().flatten()?;
                                    let found =
                                        storage.blocks().get_header(&hash).ok().flatten()?;
                                    Some((found.bits, found.timestamp))
                                };
                                let ancestor = crate::network::header_work::ancestor_seeing_pending(
                                    &pending, &stored,
                                );
                                crate::network::header_work::header_meets_required_work(
                                    header,
                                    next_height,
                                    network,
                                    &ancestor,
                                    crate::network::header_work::spacing_for(
                                        network,
                                        self.protocol_engine().and_then(|engine| {
                                            engine.get_network_params().signet_challenge.as_deref()
                                        }),
                                    ),
                                )
                            };
                            let version_ok = blvm_consensus::bip_validation::check_bip90_network(
                                header.version,
                                next_height,
                                network,
                            )
                            .unwrap_or(false);
                            if !version_ok
                                || header.timestamp == 0
                                || header.prev_block_hash != prev
                                || !meets
                            {
                                break;
                            }
                            let hash = blvm_consensus::block::block_header_hash(header);
                            if storage.chain().is_invalid(&hash).unwrap_or(false) {
                                break;
                            }
                            if !crate::network::header_time::header_clock_allows(
                                header.timestamp,
                                prev,
                                &pending_times,
                                &|parent| storage.blocks().get_header(parent).ok().flatten(),
                                now,
                            ) {
                                break;
                            }
                            pending.push((next_height, header.bits, header.timestamp));
                            pending_times.push(crate::network::header_time::PendingHeaderTime {
                                hash,
                                prev,
                                timestamp: header.timestamp,
                            });
                            height = next_height;
                            batch.push((hash, header.clone(), height));
                            prev = hash;
                        }
                        if !batch.is_empty() {
                            if let Err(e) = storage.blocks().store_headers_batch(&batch) {
                                warn!("unsolicited headers from {}: {}", peer_addr, e);
                            } else {
                                self.note_known_header_height(peer_addr, height).await;
                                self.note_block_announcement(peer_addr).await;
                            }
                        }
                    }
                }
                return Ok(());
            }
            ProtocolMessage::Block(_) => {
                warn!(
                    "Block message reached generic dispatch from {} — should use handle_block_wire_message",
                    peer_addr
                );
                return Ok(());
            }
            ProtocolMessage::CmpctBlock(cmpct_msg) => {
                if cmpct_msg.compact_block.short_ids.len() > MAX_COMPACT_RELAY_ITEMS {
                    warn!(
                        "Invalid compact block: too many short IDs ({}) from {}",
                        cmpct_msg.compact_block.short_ids.len(),
                        peer_addr
                    );
                    return self
                        .disconnect_for_protocol_violation(
                            peer_addr,
                            "compact block has too many short ids",
                            true,
                        )
                        .await;
                }
                self.handle_cmpctblock(peer_addr, &cmpct_msg.compact_block)
                    .await?;
                return Ok(());
            }
            ProtocolMessage::GetBlockTxn(getblocktxn_msg) => {
                if getblocktxn_msg.indices.is_empty() {
                    warn!("GetBlockTxn with no indices from {}", peer_addr);
                    return self
                        .disconnect_for_protocol_violation(
                            peer_addr,
                            "getblocktxn has no indices",
                            true,
                        )
                        .await;
                }
                if getblocktxn_msg.indices.len() > MAX_COMPACT_RELAY_ITEMS {
                    warn!(
                        "GetBlockTxn with too many indices ({}) from {}",
                        getblocktxn_msg.indices.len(),
                        peer_addr
                    );
                    return self
                        .disconnect_for_protocol_violation(
                            peer_addr,
                            "getblocktxn has too many indices",
                            true,
                        )
                        .await;
                }
                self.handle_getblocktxn(peer_addr, getblocktxn_msg).await?;
                return Ok(());
            }
            ProtocolMessage::BlockTxn(blocktxn_msg) => {
                if blocktxn_msg.transactions.len() > MAX_COMPACT_RELAY_ITEMS {
                    warn!(
                        "BlockTxn with too many transactions ({}) from {}",
                        blocktxn_msg.transactions.len(),
                        peer_addr
                    );
                    self.queue_disconnect(TransportAddr::Tcp(peer_addr)).await;
                    return Err(anyhow::anyhow!("BlockTxn with too many transactions"));
                }
                self.handle_blocktxn_fill(peer_addr, blocktxn_msg).await?;
                return Ok(());
            }
            #[cfg(feature = "utxo-commitments")]
            ProtocolMessage::GetUTXOSet(_) => {
                let _ = self
                    .peer_tx()
                    .send(NetworkMessage::GetUTXOSetReceived(data, peer_addr));
                return Ok(());
            }
            #[cfg(feature = "utxo-commitments")]
            ProtocolMessage::UTXOSet(_) => {
                let _ = self
                    .peer_tx()
                    .send(NetworkMessage::UTXOSetReceived(data, peer_addr));
                return Ok(());
            }
            #[cfg(feature = "utxo-commitments")]
            ProtocolMessage::GetUTXOProof(_) => {
                // Stay on the existing public NetworkMessage set. Handle on this
                // dispatch path, which already runs from the sequential message loop.
                if let Err(e) = self.handle_get_utxo_proof_request(data, peer_addr).await {
                    warn!("Error handling GetUTXOProof from {peer_addr}: {e}");
                }
                return Ok(());
            }
            #[cfg(feature = "utxo-commitments")]
            ProtocolMessage::UTXOProof(_) => {
                if let Ok(ProtocolMessage::UTXOProof(msg)) = ProtocolParser::parse_message(&data) {
                    self.complete_request_from_peer(msg.request_id, peer_addr, data);
                }
                return Ok(());
            }
            #[cfg(feature = "utxo-commitments")]
            ProtocolMessage::GetUtxoTipCheck(_) => {
                let _ = self
                    .peer_tx()
                    .send(NetworkMessage::GetUtxoTipCheckReceived(data, peer_addr));
                return Ok(());
            }
            #[cfg(feature = "utxo-commitments")]
            ProtocolMessage::UtxoTipCheck(_) => {
                let _ = self
                    .peer_tx()
                    .send(NetworkMessage::UtxoTipCheckReceived(data, peer_addr));
                return Ok(());
            }
            #[cfg(feature = "utxo-commitments")]
            ProtocolMessage::GetUtxoChunk(_) => {
                let _ = self
                    .peer_tx()
                    .send(NetworkMessage::GetUtxoChunkReceived(data, peer_addr));
                return Ok(());
            }
            #[cfg(feature = "utxo-commitments")]
            ProtocolMessage::UtxoChunk(_) => {
                let _ = self
                    .peer_tx()
                    .send(NetworkMessage::UtxoChunkReceived(data, peer_addr));
                return Ok(());
            }
            #[cfg(feature = "utxo-commitments")]
            ProtocolMessage::FilteredBlock(_) => {
                let _ = self
                    .peer_tx()
                    .send(NetworkMessage::FilteredBlockReceived(data, peer_addr));
                return Ok(());
            }
            #[cfg(feature = "utxo-commitments")]
            ProtocolMessage::GetFilteredBlock(_) => {
                let _ = self
                    .peer_tx()
                    .send(NetworkMessage::GetFilteredBlockReceived(data, peer_addr));
                return Ok(());
            }
            ProtocolMessage::GetBlocks(getblocks) => {
                if getblocks.block_locator_hashes.len() > crate::network::protocol::MAX_LOCATOR_SZ {
                    return self
                        .disconnect_for_protocol_violation(
                            peer_addr,
                            "getblocks locator exceeds 101",
                            true,
                        )
                        .await;
                }
                if let Some(storage) = self.storage().as_ref() {
                    use crate::network::inventory::{MSG_BLOCK, MSG_WITNESS_BLOCK};
                    use blvm_consensus::block::block_header_hash;

                    const MAX_GETBLOCKS_INV: usize = 500;
                    match storage.blocks().build_headers_response(
                        &getblocks.block_locator_hashes,
                        &getblocks.hash_stop,
                        MAX_GETBLOCKS_INV,
                    ) {
                        Ok(headers) => {
                            let mut inventory = Vec::new();
                            let mut missing_bits = Vec::new();
                            for header in headers {
                                let hash = block_header_hash(&header);
                                if !storage.blocks().has_block_body(&hash).unwrap_or(false) {
                                    break;
                                }
                                let witnessed = storage
                                    .blocks()
                                    .nonempty_witness_deferred(&hash, &mut missing_bits)
                                    .unwrap_or(false);
                                inventory.push(crate::network::protocol::InventoryVector {
                                    inv_type: if witnessed {
                                        MSG_WITNESS_BLOCK
                                    } else {
                                        MSG_BLOCK
                                    },
                                    hash,
                                });
                            }
                            storage.blocks().write_back_witnessed(&missing_bits);
                            let inv_msg =
                                ProtocolMessage::Inv(crate::network::protocol::InvMessage {
                                    inventory,
                                });
                            if let Ok(wire) = ProtocolParser::serialize_message(&inv_msg) {
                                let _ = self.send_to_peer(peer_addr, wire).await;
                            }
                        }
                        Err(e) => {
                            warn!("GetBlocks: build_headers_response failed: {}", e);
                        }
                    }
                }
                return Ok(());
            }
            ProtocolMessage::MemPool => {
                // BIP35: respond with an Inv listing all txids currently in our mempool.
                if self.outbound_role_is_block_only(peer_addr).await {
                    return Ok(());
                }
                {
                    let mut inflight = self
                        .mempool_reply_inflight
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());
                    if !inflight.insert(peer_addr) {
                        return Ok(());
                    }
                }
                let reply = async {
                    if let Some(mm) = self.mempool_manager() {
                        let (min_sat_per_kvb, wtxid_relay) = {
                            let states = self.peer_states().read().await;
                            let state = states.get(&peer_addr);
                            (
                                state.and_then(|state| state.min_fee_rate),
                                state.is_some_and(|state| state.wtxid_relay),
                            )
                        };
                        let inv_type = crate::network::inventory::tx_announce_inv_type(wtxid_relay);
                        let inventory: Vec<crate::network::protocol::InventoryVector> = mm
                            .pooled_inventory(wtxid_relay)
                            .into_iter()
                            .filter_map(|(_txid, announce, basis)| {
                                if !mempool_inv_includes(basis, min_sat_per_kvb) {
                                    return None;
                                }
                                Some(crate::network::protocol::InventoryVector {
                                    inv_type,
                                    hash: announce,
                                })
                            })
                            .collect();
                        let max_inv = self.protocol_limits().max_inv_sz.max(1);
                        for inventory in chunk_inventory(inventory, max_inv) {
                            let inv_msg =
                                ProtocolMessage::Inv(crate::network::protocol::InvMessage {
                                    inventory,
                                });
                            if let Ok(wire) = ProtocolParser::serialize_message(&inv_msg) {
                                let _ = self.send_to_peer(peer_addr, wire).await;
                            }
                        }
                    }
                    Ok(())
                }
                .await;
                self.mempool_reply_inflight
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&peer_addr);
                return reply;
            }
            ProtocolMessage::Verack => {
                // Mark handshake complete on the peer state.
                let mut peer_states = self.peer_states().write().await;
                if let Some(state) = peer_states.get_mut(&peer_addr) {
                    state.handshake_complete = true;
                }
                drop(peer_states);

                // Promote to Tried only after a full Version/Verack handshake succeeds so
                // peers that accept TCP and immediately close do not pollute Tried.
                self.address_database()
                    .write()
                    .await
                    .promote_tried(peer_addr);

                let (peer_role, transport_addr) = {
                    let pm = self.peer_manager_mutex().lock().await;
                    let transport = pm
                        .find_transport_addr_by_socket(peer_addr)
                        .unwrap_or(TransportAddr::Tcp(peer_addr));
                    let role = pm.get_peer(&transport).and_then(|p| p.outbound_role());
                    (role, transport)
                };

                // Feeler connections exist solely to verify reachability and promote the
                // address to Tried; close immediately on Verack without exchanging gossip/tx state.
                if peer_role == Some(crate::network::peer::OutboundRole::Feeler) {
                    {
                        let mut pm = self.peer_manager_mutex().lock().await;
                        if let Some(peer) = pm.get_peer_mut(&transport_addr) {
                            peer.shutdown_connection();
                        }
                    }
                    self.queue_disconnect(transport_addr).await;
                    return Ok(());
                }

                let is_block_relay_only =
                    peer_role == Some(crate::network::peer::OutboundRole::BlockRelayOnly);
                if is_block_relay_only {
                    self.address_database()
                        .write()
                        .await
                        .remember_anchor(peer_addr);
                }

                self.fill_high_bandwidth_slots().await;

                // Block-relay-only peers intentionally do not participate in tx relay or
                // address gossip (`FeeFilter` / `GetAddr`), matching Bitcoin Core's stealth
                // block-relay connections.
                if !is_block_relay_only {
                    let fee_rate = self
                        .mempool_manager()
                        .map(|mm| mm.min_relay_fee_sat_per_kvb())
                        .unwrap_or(100);
                    let fee_msg =
                        ProtocolMessage::FeeFilter(crate::network::protocol::FeeFilterMessage {
                            feerate: fee_rate,
                        });
                    if let Ok(wire) = ProtocolParser::serialize_message(&fee_msg) {
                        let _ = self.send_to_peer(peer_addr, wire).await;
                    }

                    // Send GetAddr immediately after handshake to populate the address DB
                    // with peers known to this node — including potentially full-history
                    // archival nodes that aren't in the DNS seeds.
                    match ProtocolParser::serialize_message(&ProtocolMessage::GetAddr) {
                        Ok(wire) => {
                            if let Err(e) = self.send_to_peer(peer_addr, wire).await {
                                tracing::debug!("GetAddr to {} failed: {}", peer_addr, e);
                            }
                        }
                        Err(e) => {
                            tracing::debug!("Failed to serialize GetAddr: {}", e);
                        }
                    }
                }
                match ProtocolParser::serialize_message(&ProtocolMessage::SendHeaders) {
                    Ok(wire) => {
                        if let Err(e) = self.send_to_peer(peer_addr, wire).await {
                            tracing::debug!("SendHeaders to {} failed: {}", peer_addr, e);
                        }
                    }
                    Err(e) => {
                        tracing::debug!("Failed to serialize SendHeaders: {}", e);
                    }
                }

                return Ok(());
            }
            ProtocolMessage::GetBanList(msg) => {
                if self.ban_sharing_active() {
                    self.handle_get_ban_list(peer_addr, msg.clone()).await?;
                }
                return Ok(());
            }
            ProtocolMessage::BanList(msg) => {
                if self.ban_sharing_active() {
                    self.handle_ban_list(peer_addr, msg.clone()).await?;
                }
                return Ok(());
            }
            ProtocolMessage::NotFound(msg) => {
                // A peer that does not have the block used to be ignored here, so the
                // download oneshot stayed open until the 90–135s chunk deadline.
                use crate::network::inventory::{
                    MSG_BLOCK, MSG_TX, MSG_WITNESS_BLOCK, MSG_WITNESS_TX, MSG_WTX,
                };
                let mut dropped = 0u32;
                let mut follow = Vec::new();
                for inv in &msg.inventory {
                    if inv.inv_type == MSG_BLOCK || inv.inv_type == MSG_WITNESS_BLOCK {
                        self.cancel_block_request_force(peer_addr, inv.hash);
                        dropped = dropped.saturating_add(1);
                    } else if inv.inv_type == MSG_TX
                        || inv.inv_type == MSG_WITNESS_TX
                        || inv.inv_type == MSG_WTX
                    {
                        follow.extend(self.finish_tx_request(peer_addr, inv.hash));
                    }
                }
                self.request_witness_txs(peer_addr, &follow).await;
                if dropped > 0 {
                    warn!(
                        "[IBD_NOTFOUND] peer={} dropped {} block request(s)",
                        peer_addr, dropped
                    );
                }
                return Ok(());
            }
            ProtocolMessage::SendPackages(version) => {
                let mut states = self.peer_states().write().await;
                if let Some(state) = states.get_mut(&peer_addr)
                    && state.version > 0
                    && !state.handshake_complete
                    && state.package_remote.is_none()
                {
                    state.package_remote = Some(*version);
                }
                return Ok(());
            }
            ProtocolMessage::AncPkgInfo(_)
            | ProtocolMessage::GetPkgTxns(_)
            | ProtocolMessage::PkgTxns(_) => {
                return Ok(());
            }
            ProtocolMessage::WtxidRelay => {
                let mut states = self.peer_states().write().await;
                if let Some(state) = states.get_mut(&peer_addr)
                    && state.version > 0
                    && !state.handshake_complete
                    && !state.wtxid_relay
                {
                    state.wtxid_relay = true;
                }
                return Ok(());
            }
            ProtocolMessage::SendHeaders => {
                let mut states = self.peer_states().write().await;
                if let Some(state) = states.get_mut(&peer_addr) {
                    state.prefer_headers = true;
                }
                return Ok(());
            }
            _ => {}
        }

        Ok(())
    }
}

#[cfg(test)]
#[path = "wire_dispatch_plan_wire_locks.rs"]
mod plan_wire_locks;

#[cfg(test)]
mod ibd_refusal_tests {
    use super::split_ibd_refused_inventory;
    use crate::network::inventory::{MSG_WITNESS_BLOCK, MSG_WITNESS_TX};
    use crate::network::protocol::InventoryVector;

    #[test]
    fn ibd_refusal_notfound_lists_blocks_and_keeps_the_transaction() {
        let block = InventoryVector {
            inv_type: MSG_WITNESS_BLOCK,
            hash: [1u8; 32],
        };
        let tx = InventoryVector {
            inv_type: MSG_WITNESS_TX,
            hash: [2u8; 32],
        };
        let (refused, serve) = split_ibd_refused_inventory(&[block.clone(), tx.clone()]);
        assert_eq!(refused, vec![block]);
        assert_eq!(serve, vec![tx]);
    }

    #[test]
    fn seventeen_block_getdata_is_historical() {
        assert!(!super::block_getdata_is_historical_download(1));
        assert!(!super::block_getdata_is_historical_download(16));
        assert!(super::block_getdata_is_historical_download(17));
    }

    #[test]
    fn one_block_more_than_sixteen_below_the_tip_is_historical() {
        assert!(!super::block_getdata_requests_historical_heights(
            100,
            [Some(84)]
        ));
        assert!(super::block_getdata_requests_historical_heights(
            100,
            [Some(83)]
        ));
        assert!(!super::block_getdata_requests_historical_heights(
            100,
            [None]
        ));
    }
}

#[cfg(test)]
mod compact_peer_locks {
    use super::block_hash_from_header;
    use crate::network::compact_blocks::create_compact_block;
    use crate::network::network_manager::NetworkManager;
    use crate::network::protocol::BlockTxnMessage;
    use blvm_protocol::block::calculate_tx_id;
    use blvm_protocol::constants::SEQUENCE_FINAL;
    use blvm_protocol::opcodes::OP_1;
    use blvm_protocol::{
        Block, BlockHeader, OutPoint, Transaction, TransactionInput, TransactionOutput,
    };
    use std::collections::HashSet;
    use std::net::SocketAddr;

    fn tx(prev: u8) -> Transaction {
        Transaction {
            version: 1,
            inputs: vec![TransactionInput {
                prevout: OutPoint {
                    hash: [prev; 32],
                    index: 0,
                },
                script_sig: Vec::new(),
                sequence: SEQUENCE_FINAL as u64,
            }]
            .into(),
            outputs: vec![TransactionOutput {
                value: 50_000,
                script_pubkey: vec![OP_1],
            }]
            .into(),
            lock_time: 0,
        }
    }

    fn header_with_merkle(merkle_root: [u8; 32]) -> BlockHeader {
        let mut header = BlockHeader {
            version: 1,
            prev_block_hash: [0; 32],
            merkle_root,
            timestamp: 0,
            bits: 0x207f_ffff,
            nonce: 0,
        };
        blvm_protocol::pow::meet_regtest_proof_of_work(&mut header);
        header
    }

    fn two_tx_block(merkle_root: [u8; 32]) -> Block {
        Block {
            header: header_with_merkle(merkle_root),
            transactions: vec![tx(1), tx(2)].into_boxed_slice(),
        }
    }

    fn merkle_of(block: &Block) -> [u8; 32] {
        let ids: Vec<_> = block.transactions.iter().map(calculate_tx_id).collect();
        blvm_protocol::mining::calculate_merkle_root_from_tx_ids(&ids).unwrap()
    }

    fn manager() -> NetworkManager {
        NetworkManager::new("127.0.0.1:18471".parse().unwrap())
    }

    #[tokio::test]
    async fn foreign_blocktxn_leaves_the_owners_assembly() {
        let nm = manager();
        let owner: SocketAddr = "127.0.0.1:8333".parse().unwrap();
        let other: SocketAddr = "127.0.0.1:8334".parse().unwrap();
        let mut block = two_tx_block([0; 32]);
        blvm_protocol::pow::meet_regtest_proof_of_work(&mut block.header);
        let compact = create_compact_block(&block, 7, &HashSet::from([0]));
        let hash = block_hash_from_header(&compact.header);

        nm.handle_cmpctblock(owner, &compact).await.unwrap();
        assert_eq!(
            nm.pending_compact
                .lock()
                .unwrap()
                .get(&hash)
                .unwrap()
                .peer_addr,
            owner
        );

        nm.handle_blocktxn_fill(
            other,
            &BlockTxnMessage {
                block_hash: hash,
                transactions: Vec::new(),
                witnesses: None,
            },
        )
        .await
        .unwrap();

        let pending = nm.pending_compact.lock().unwrap();
        let held = pending.get(&hash).expect("owner assembly stays");
        assert_eq!(held.peer_addr, owner);
        assert_eq!(held.assembly.missing, vec![1]);
    }

    #[tokio::test]
    async fn foreign_cmpctblock_does_not_replace_the_owners_assembly() {
        let nm = manager();
        let owner: SocketAddr = "127.0.0.1:8333".parse().unwrap();
        let other: SocketAddr = "127.0.0.1:8334".parse().unwrap();
        let mut block = two_tx_block([0; 32]);
        blvm_protocol::pow::meet_regtest_proof_of_work(&mut block.header);
        let compact = create_compact_block(&block, 7, &HashSet::from([0]));
        let hash = block_hash_from_header(&compact.header);

        nm.handle_cmpctblock(owner, &compact).await.unwrap();
        let started = nm
            .pending_compact
            .lock()
            .unwrap()
            .get(&hash)
            .unwrap()
            .assembly
            .started;

        nm.handle_cmpctblock(other, &compact).await.unwrap();

        let pending = nm.pending_compact.lock().unwrap();
        let held = pending.get(&hash).expect("owner assembly stays");
        assert_eq!(held.peer_addr, owner);
        assert_eq!(held.assembly.started, started);
    }

    #[tokio::test]
    async fn owner_blocktxn_with_a_wrong_short_id_clears_pending() {
        let nm = manager();
        let owner: SocketAddr = "127.0.0.1:8333".parse().unwrap();
        let mut block = two_tx_block([0; 32]);
        blvm_protocol::pow::meet_regtest_proof_of_work(&mut block.header);
        let compact = create_compact_block(&block, 7, &HashSet::from([0]));
        let hash = block_hash_from_header(&compact.header);

        nm.handle_cmpctblock(owner, &compact).await.unwrap();
        let err = nm
            .handle_blocktxn_fill(
                owner,
                &BlockTxnMessage {
                    block_hash: hash,
                    transactions: vec![tx(9)],
                    witnesses: None,
                },
            )
            .await
            .unwrap_err();
        assert!(err.to_string().contains("short id mismatch"), "{err}");
        assert!(!nm.pending_compact.lock().unwrap().contains_key(&hash));
    }

    #[tokio::test]
    async fn completed_compact_rejects_a_merkle_mismatch() {
        let nm = manager();
        let owner: SocketAddr = "127.0.0.1:8333".parse().unwrap();
        let mut block = two_tx_block([0; 32]);
        blvm_protocol::pow::meet_regtest_proof_of_work(&mut block.header);
        let compact = create_compact_block(&block, 7, &HashSet::from([0, 1]));

        let err = nm.handle_cmpctblock(owner, &compact).await.unwrap_err();
        assert!(err.to_string().contains("merkle root"), "{err}");
        assert_eq!(nm.pending_block_queue_len(), 0);
    }

    #[tokio::test]
    async fn completed_compact_queues_when_the_merkle_root_matches() {
        let nm = manager();
        let owner: SocketAddr = "127.0.0.1:8333".parse().unwrap();
        let mut block = two_tx_block([0; 32]);
        block.header.merkle_root = merkle_of(&block);
        blvm_protocol::pow::meet_regtest_proof_of_work(&mut block.header);
        let compact = create_compact_block(&block, 7, &HashSet::from([0, 1]));

        nm.handle_cmpctblock(owner, &compact).await.unwrap();
        assert_eq!(nm.pending_block_queue_len(), 1);
        assert!(nm.pending_compact.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn zero_pow_cmpctblock_does_not_stage_or_request_holes() {
        let nm = manager();
        let owner: SocketAddr = "127.0.0.1:8333".parse().unwrap();
        let mut block = two_tx_block([0; 32]);
        block.header.bits = 0;
        block.header.nonce = 0;
        let compact = create_compact_block(&block, 7, &HashSet::from([0]));
        nm.handle_cmpctblock(owner, &compact).await.unwrap();
        assert!(nm.pending_compact.lock().unwrap().is_empty());
        assert_eq!(nm.pending_block_queue_len(), 0);
    }

    #[tokio::test]
    async fn four_zero_pow_cmpctblocks_leave_a_slot_for_an_honest_header() {
        let nm = manager();
        let owner: SocketAddr = "127.0.0.1:8333".parse().unwrap();
        for tag in 1..=4u8 {
            let mut block = two_tx_block([tag; 32]);
            block.header.bits = 0;
            let compact = create_compact_block(&block, 7, &HashSet::from([0]));
            nm.handle_cmpctblock(owner, &compact).await.unwrap();
        }
        assert!(nm.pending_compact.lock().unwrap().is_empty());

        let mut honest = two_tx_block([0; 32]);
        blvm_protocol::pow::meet_regtest_proof_of_work(&mut honest.header);
        let compact = create_compact_block(&honest, 7, &HashSet::from([0]));
        let hash = block_hash_from_header(&compact.header);
        nm.handle_cmpctblock(owner, &compact).await.unwrap();
        assert!(nm.pending_compact.lock().unwrap().contains_key(&hash));
    }
}
