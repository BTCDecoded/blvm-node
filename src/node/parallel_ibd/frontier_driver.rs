//! Event-driven Tokio driver for [`FrontierScheduler`] (P8 Step 2).
//!
//! Activated via `BLVM_IBD_SCHEDULER=frontier` (default remains `ChunkAssigner` until
//! mainnet A/B measurement completes).
//!
//! Design:
//! - Runs as a single dedicated Tokio task owning [`FrontierScheduler`] exclusively
//!   (**zero mutexes**, eliminating `[IBD_ASSIGNER_LOCK]` contention).
//! - Multiplexes all pending per-block oneshot receivers via `FuturesUnordered` alongside
//!   a `50 ms` scheduler tick inside one `tokio::select!` loop.
//! - Feeds the existing `block_tx` → coordinator → `OrderedReadyBridge` → `FeederBuffer` →
//!   validation pipeline without changing downstream consensus/storage code.
//! - Manages temporary `BlockRelayOnly` helper peers (default cap `8` above steady-state
//!   `8 FullRelay + 2 BlockRelayOnly`), rotating the slowest helper every `60 s` while
//!   never disconnecting permanent full-relay or pinned peers for speed.

use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use anyhow::Result;
use blvm_protocol::types::ARC_BLOCK_CREATED;
use blvm_protocol::{Block, Hash, ProtocolVersion, segwit::Witness};
use futures::stream::{FuturesUnordered, StreamExt};
use tokio::sync::oneshot;
use tracing::{debug, info, warn};

use crate::network::NetworkManager;
use crate::network::inventory::{MSG_BLOCK, MSG_WITNESS_BLOCK};
use crate::network::peer::OutboundRole;
use crate::network::peer_connections::{
    BLOCK_RELAY_ONLY_OUTBOUND, FULL_RELAY_OUTBOUND, IBD_FRONTIER_HELPER_OUTBOUND,
};
use crate::network::peer_scoring::{PeerScorer, is_lan_peer};
use crate::network::protocol::{GetDataMessage, InventoryVector, ProtocolMessage, ProtocolParser};
use crate::storage::blockstore::BlockStore;

use super::IBD_SHUTDOWN_REQUESTED;
use super::body_dup::{DiscardReason, note_body_rx, note_discard};
use super::download::is_local_disk_peer;
use super::frontier_scheduler::{
    BlockReceiptOutcome, DEFAULT_AHEAD_BYTES_CAP, FrontierConfig, FrontierScheduler,
    MIN_GLOBAL_INFLIGHT_FLOOR, PeerId, PeerRole, RING_CAP, SchedulerAction, SlotState,
};
use super::local_block::{
    cached_feature_registry, empty_witness_unacceptable_flat, gap_persist_write_one_flat,
    try_load_local_ibd_flat_block,
};
use super::memory::{PressureLevel, ibd_pressure_level_snapshot};
use super::persist_lane::{PersistJob, PersistSubmitOutcome};
use super::types::{SharedBlock, estimate_flat_block_bytes};
use super::wire_hash_gate;

const TICK_INTERVAL_MS: u64 = 50;
const PEER_REFRESH_INTERVAL_MS: u64 = 1_000;
const TELEMETRY_INTERVAL_MS: u64 = 10_000;
const LOCAL_SCAN_BATCH_MAX: usize = 64;

/// True when the per-height frontier IBD scheduler is active.
///
/// Default is `true` (unset or empty `BLVM_IBD_SCHEDULER`). Operators can opt out back
/// to the legacy `ChunkAssigner` with `BLVM_IBD_SCHEDULER=chunk` (also accepts
/// `chunk_assigner`, `legacy`, `0`, `false`, `off`).
pub(crate) fn frontier_scheduler_enabled_from_spec(spec: Option<&str>) -> bool {
    match spec.map(str::trim) {
        None | Some("") => true,
        Some(v) => {
            !(v.eq_ignore_ascii_case("chunk")
                || v.eq_ignore_ascii_case("chunk_assigner")
                || v.eq_ignore_ascii_case("legacy")
                || v == "0"
                || v.eq_ignore_ascii_case("false")
                || v.eq_ignore_ascii_case("off"))
        }
    }
}

/// True when the per-height frontier IBD scheduler is selected (`BLVM_IBD_SCHEDULER`, default on).
pub(crate) fn frontier_scheduler_enabled() -> bool {
    frontier_scheduler_enabled_from_spec(std::env::var("BLVM_IBD_SCHEDULER").ok().as_deref())
}

/// Cap on temporary `BlockRelayOnly` helper peers during frontier IBD.
/// Default `8` (matches Core's 8 helpers above 8 full-relay + 2 block-relay-only = 18 total).
/// Override with `BLVM_IBD_FRONTIER_HELPERS` (clamped `0..=16`).
pub(crate) fn frontier_helper_cap() -> usize {
    std::env::var("BLVM_IBD_FRONTIER_HELPERS")
        .ok()
        .and_then(|s| s.trim().parse::<usize>().ok())
        .unwrap_or(IBD_FRONTIER_HELPER_OUTBOUND)
        .min(16)
}

/// Outbound peer target for frontier IBD roster top-up (`8 FullRelay + 2 BlockRelayOnly + helpers`).
pub(crate) fn frontier_outbound_target() -> usize {
    FULL_RELAY_OUTBOUND + BLOCK_RELAY_ONLY_OUTBOUND + frontier_helper_cap()
}

/// Minimum/maximum base ahead-byte ceiling when scaling from `rss_budget_mb`.
const MIN_SCALED_AHEAD_BYTES: u64 = 128 * 1024 * 1024;
const MAX_SCALED_AHEAD_BYTES: u64 = 1024 * 1024 * 1024;

/// Scale the baseline frontier ahead-byte ceiling from the process `rss_budget_mb`
/// (`rss_budget / 32`, clamped to `[128 MiB, 1024 MiB]`).
///
/// Mirrors Bitcoin Core's 1/32 RAM scaling so 4-8 GiB hosts keep tighter download queues
/// than the old fixed 256 MiB while 18-64+ GiB hosts scale up to 512 MiB global in-flight
/// and 1 GiB ahead without adding a new operator knob.
pub(crate) fn base_ahead_bytes_for_rss_budget_mb(rss_budget_mb: u64) -> u64 {
    if rss_budget_mb == 0 {
        return DEFAULT_AHEAD_BYTES_CAP;
    }
    let scaled = rss_budget_mb.saturating_mul(1024 * 1024) / 32;
    scaled.clamp(MIN_SCALED_AHEAD_BYTES, MAX_SCALED_AHEAD_BYTES)
}

/// Translate `MemoryGuard` pressure level, `base_ahead_bytes`, and `max_ahead_live` into
/// `(ahead_bytes_cap, global_inflight_cap, active_window)` for
/// [`FrontierScheduler::set_memory_budgets`].
pub(crate) fn memory_caps_for_pressure_with_base(
    base_ahead_bytes: u64,
    pressure: PressureLevel,
    max_ahead_live: u64,
) -> (u64, u64, usize) {
    let base = base_ahead_bytes.max(MIN_GLOBAL_INFLIGHT_FLOOR);
    let (bytes_cap, pressure_window) = match pressure {
        PressureLevel::None => (base, RING_CAP),
        PressureLevel::Elevated => ((base / 2).max(MIN_GLOBAL_INFLIGHT_FLOOR), RING_CAP / 2),
        PressureLevel::Critical => ((base / 4).max(MIN_GLOBAL_INFLIGHT_FLOOR), RING_CAP / 4),
        PressureLevel::Emergency => (MIN_GLOBAL_INFLIGHT_FLOOR, 128),
    };
    let global_inflight_cap = (bytes_cap / 2)
        .max(MIN_GLOBAL_INFLIGHT_FLOOR)
        .min(bytes_cap);
    let live_w = (max_ahead_live as usize).clamp(64, RING_CAP);
    (bytes_cap, global_inflight_cap, pressure_window.min(live_w))
}

/// Translate `MemoryGuard` pressure level and `max_ahead_live` into `(ahead_bytes_cap, active_window)`
/// using the default 256 MiB ahead baseline.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn memory_caps_for_pressure(
    pressure: PressureLevel,
    max_ahead_live: u64,
) -> (u64, usize) {
    let (bytes_cap, _global, window) =
        memory_caps_for_pressure_with_base(DEFAULT_AHEAD_BYTES_CAP, pressure, max_ahead_live);
    (bytes_cap, window)
}

/// Classify a connected peer into [`PeerRole::Permanent`] vs [`PeerRole::TemporaryHelper`].
///
/// Permanent peers (never rotated for speed):
/// - Pinned peers (`BLVM_IBD_PEERS` / `BLVM_IBD_PIN_PEERS`)
/// - LAN peers
/// - `FullRelay` outbound peers and inbound peers (`outbound_role == None`)
/// - The first `BLOCK_RELAY_ONLY_OUTBOUND` (`2`) steady-state `BlockRelayOnly` peers
///
/// Additional `BlockRelayOnly` peers above `2` (up to `helper_cap`) are `TemporaryHelper`.
pub(crate) fn classify_peer_role(
    addr: SocketAddr,
    outbound_role: Option<OutboundRole>,
    pinned_addrs: &HashSet<SocketAddr>,
    steady_block_relay_assigned: usize,
    helper_count: usize,
    helper_cap: usize,
) -> PeerRole {
    if pinned_addrs.contains(&addr) || is_lan_peer(&addr) {
        return PeerRole::Permanent;
    }
    match outbound_role {
        Some(OutboundRole::BlockRelayOnly) => {
            if steady_block_relay_assigned < BLOCK_RELAY_ONLY_OUTBOUND || helper_count >= helper_cap
            {
                PeerRole::Permanent
            } else {
                PeerRole::TemporaryHelper
            }
        }
        _ => PeerRole::Permanent,
    }
}

/// Context passed from `sync_parallel` to [`run_frontier_download_driver`].
pub(crate) struct FrontierDriverCtx {
    pub start_height: u64,
    pub initial_target_height: u64,
    pub initial_peers: Vec<String>,
    pub pinned_peers: Vec<SocketAddr>,
    pub blockstore: Arc<BlockStore>,
    pub network: Option<Arc<NetworkManager>>,
    pub peer_scorer: Arc<PeerScorer>,
    pub block_tx: tokio::sync::mpsc::Sender<(u64, SharedBlock)>,
    pub validation_height: Arc<AtomicU64>,
    pub effective_end_live: Arc<AtomicU64>,
    pub max_ahead_live: Arc<AtomicU64>,
    pub protocol_version: ProtocolVersion,
    pub confirmed_body_height: u64,
    pub rss_budget_mb: u64,
}

#[derive(Debug, Clone)]
struct PeerEndpoint {
    addr: SocketAddr,
    role: PeerRole,
}

struct PeerRegistry {
    next_id: u64,
    by_addr: HashMap<SocketAddr, PeerId>,
    by_id: HashMap<PeerId, PeerEndpoint>,
}

impl PeerRegistry {
    fn new() -> Self {
        Self {
            next_id: 1,
            by_addr: HashMap::new(),
            by_id: HashMap::new(),
        }
    }

    fn insert(&mut self, addr: SocketAddr, role: PeerRole) -> PeerId {
        if let Some(&id) = self.by_addr.get(&addr) {
            return id;
        }
        let id = PeerId(self.next_id);
        self.next_id += 1;
        self.by_addr.insert(addr, id);
        self.by_id.insert(id, PeerEndpoint { addr, role });
        id
    }

    fn remove_by_id(&mut self, id: PeerId) -> Option<PeerEndpoint> {
        let ep = self.by_id.remove(&id)?;
        self.by_addr.remove(&ep.addr);
        Some(ep)
    }

    fn remove_by_addr(&mut self, addr: &SocketAddr) -> Option<(PeerId, PeerEndpoint)> {
        let id = self.by_addr.remove(addr)?;
        let ep = self.by_id.remove(&id)?;
        Some((id, ep))
    }

    fn get(&self, id: PeerId) -> Option<&PeerEndpoint> {
        self.by_id.get(&id)
    }

    fn id_for_addr(&self, addr: &SocketAddr) -> Option<PeerId> {
        self.by_addr.get(addr).copied()
    }

    fn counts(&self) -> (usize, usize) {
        let mut perm = 0usize;
        let mut helper = 0usize;
        for ep in self.by_id.values() {
            match ep.role {
                PeerRole::Permanent => perm += 1,
                PeerRole::TemporaryHelper => helper += 1,
            }
        }
        (perm, helper)
    }

    fn connected_addrs(&self) -> Vec<(SocketAddr, PeerId)> {
        self.by_addr.iter().map(|(&a, &id)| (a, id)).collect()
    }
}

type PendingReceipt = (
    PeerId,
    SocketAddr,
    u64,
    Hash,
    Result<SharedBlock, oneshot::error::RecvError>,
);

type PendingReceiptFuture = Pin<Box<dyn std::future::Future<Output = PendingReceipt> + Send>>;

fn ibd_getdata_inv_type(blockstore: &BlockStore, height: u64, block_hash: Hash) -> u32 {
    let merkle_root = blockstore
        .get_header(&block_hash)
        .ok()
        .flatten()
        .map(|h| h.merkle_root)
        .unwrap_or([0u8; 32]);
    if crate::module::pipeline::try_filter_block_download_policy(height, block_hash, merkle_root) {
        MSG_BLOCK
    } else {
        MSG_WITNESS_BLOCK
    }
}

/// Run the single-task event-driven frontier IBD download actor.
pub(crate) async fn run_frontier_download_driver(ctx: FrontierDriverCtx) -> Result<()> {
    let start_instant = Instant::now();
    let now_ms = || start_instant.elapsed().as_millis() as u64;

    let helper_cap = frontier_helper_cap();
    let base_ahead_bytes = base_ahead_bytes_for_rss_budget_mb(ctx.rss_budget_mb);
    let initial_global_inflight_cap = (base_ahead_bytes / 2)
        .max(MIN_GLOBAL_INFLIGHT_FLOOR)
        .min(base_ahead_bytes);
    let config = FrontierConfig {
        ahead_bytes_cap: base_ahead_bytes,
        global_inflight_cap: initial_global_inflight_cap,
        max_temporary_helpers: helper_cap,
        ..Default::default()
    };
    let mut sched = FrontierScheduler::new(
        ctx.start_height,
        ctx.initial_target_height,
        config,
        now_ms(),
    );

    let pinned_set: HashSet<SocketAddr> = ctx.pinned_peers.iter().copied().collect();
    let local_disk_only = ctx.network.is_none()
        || (!ctx.initial_peers.is_empty()
            && ctx.initial_peers.iter().all(|p| is_local_disk_peer(p)));

    let mut registry = PeerRegistry::new();
    let mut in_flight: FuturesUnordered<PendingReceiptFuture> = FuturesUnordered::new();

    // Local-disk / resume probe cursor: heights `< local_probe_cursor` have already been checked
    // against `BlockStore` so we do not re-hit LMDB on every 50 ms tick.
    let mut local_probe_cursor = ctx.start_height;
    let feature_registry = cached_feature_registry(ctx.protocol_version);

    // Seed initial peers when network is available.
    if let Some(ref net) = ctx.network
        && !local_disk_only
    {
        sync_peers_from_network(
            net,
            &ctx.peer_scorer,
            &pinned_set,
            helper_cap,
            &mut registry,
            &mut sched,
            now_ms(),
        )
        .await;
    }

    let (perm_n, helper_n) = registry.counts();
    info!(
        "[IBD_FRONTIER] started: range={}..={} local_disk_only={} peers_perm={} peers_helper={} helper_cap={}",
        ctx.start_height, ctx.initial_target_height, local_disk_only, perm_n, helper_n, helper_cap,
    );

    let mut tick = tokio::time::interval(Duration::from_millis(TICK_INTERVAL_MS));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    let mut last_peer_refresh_ms = now_ms();
    let mut last_telemetry_ms = now_ms();
    let mut last_val_h = ctx.validation_height.load(Ordering::Relaxed);
    let mut last_val_sample_ms = now_ms();
    let mut smoothed_val_bps = 100.0_f64;

    loop {
        if IBD_SHUTDOWN_REQUESTED.load(Ordering::Relaxed) || ctx.block_tx.is_closed() {
            info!("[IBD_FRONTIER] exiting on shutdown/closed block_tx");
            break;
        }
        if sched.is_complete() {
            let live_end = ctx.effective_end_live.load(Ordering::Relaxed);
            if live_end > sched.target_height() {
                sched.set_target_height(live_end);
            } else {
                let s = sched.stats();
                info!(
                    "[IBD_FRONTIER] complete at tip={} target={} valid_mb={:.1} dup_mb={:.2} hedges={} wins={} rotations={} tail_probes={}",
                    sched.tip(),
                    sched.target_height(),
                    s.valid_bytes_received as f64 / (1024.0 * 1024.0),
                    s.duplicate_bytes_received as f64 / (1024.0 * 1024.0),
                    s.hedged_requests_issued,
                    s.hedge_wins,
                    s.helper_rotations,
                    s.tail_probes_issued,
                );
                break;
            }
        }

        tokio::select! {
            biased;

            Some((peer_id, peer_addr, height, block_hash, recv_res)) = in_flight.next(), if !in_flight.is_empty() => {
                let t_now = now_ms();
                match recv_res {
                    Ok(flat_block) => {
                        let segwit_on = feature_registry.is_feature_active(
                            "segwit",
                            height,
                            flat_block.header().timestamp,
                        );
                        let block_size = flat_block.raw_bytes().len();
                        if empty_witness_unacceptable_flat(flat_block.as_ref(), segwit_on) {
                            note_discard(
                                DiscardReason::EmptyWitness,
                                Some(height),
                                block_size as u64,
                            );
                            warn!(
                                "[IBD_FRONTIER] height={} peer={}: rejecting empty-witness payload, rescheduling",
                                height, peer_addr
                            );
                            sched.on_request_cancelled(peer_id, height);
                            continue;
                        }
                        if flat_block.tx_count() == 0 {
                            sched.on_request_cancelled(peer_id, height);
                            continue;
                        }
                        let tx_ids = flat_block.compute_tx_ids();
                        let merkle_ok = matches!(
                            blvm_protocol::mining::calculate_merkle_root_from_tx_ids(&tx_ids),
                            Ok(root) if root == flat_block.header().merkle_root
                        );
                        if !merkle_ok {
                            warn!(
                                "[IBD_FRONTIER] height={} peer={}: merkle root mismatch, rescheduling",
                                height, peer_addr
                            );
                            sched.on_request_cancelled(peer_id, height);
                            continue;
                        }
                        super::wire_txids::stash_wire_tx_ids(
                            height,
                            flat_block.header().merkle_root,
                            tx_ids,
                        );

                        let actual_bytes = block_size.clamp(1, u32::MAX as usize) as u32;
                        note_body_rx(height, block_size as u64);

                        let losing_peer = sched
                            .slot_owner_peers(height)
                            .into_iter()
                            .flatten()
                            .find(|&p| p != peer_id);

                        match sched.on_block_received(peer_id, height, actual_bytes, t_now) {
                            BlockReceiptOutcome::DeliverToFeeder { height: h, was_hedged, .. } => {
                                if was_hedged
                                    && let Some(loser_id) = losing_peer
                                    && let Some(loser_ep) = registry.get(loser_id)
                                    && let Some(ref net) = ctx.network
                                {
                                    net.cancel_flat_block_request(loser_ep.addr, block_hash);
                                }

                                // Submit WAN block to RAM-bounded persist lane (same durability path as ChunkAssigner).
                                let submit_outcome = super::persist_lane::submit(PersistJob {
                                    height: h,
                                    hash: block_hash,
                                    block: Arc::clone(&flat_block),
                                    bytes: block_size as u64,
                                });
                                if matches!(submit_outcome, PersistSubmitOutcome::FallbackInline)
                                    && let Err(e) = gap_persist_write_one_flat(
                                        &ctx.blockstore,
                                        h,
                                        block_hash,
                                        flat_block.as_ref(),
                                    )
                                {
                                    warn!("[IBD_FRONTIER] height={} inline persist failed: {e}", h);
                                }

                                if ctx.block_tx.send((h, flat_block)).await.is_err() {
                                    info!("[IBD_FRONTIER] block_tx closed while sending height={h}");
                                    break;
                                }
                            }
                            BlockReceiptOutcome::DropDuplicate { height: h, bytes } => {
                                note_discard(DiscardReason::RequeueLoser, Some(h), u64::from(bytes));
                            }
                            BlockReceiptOutcome::OutOfWindow { height: h, bytes } => {
                                note_discard(DiscardReason::AlreadyValidated, Some(h), u64::from(bytes));
                            }
                        }

                        // Immediate reschedule on block receipt so peer pipes stay full without waiting 50 ms.
                        if let Some(ref net) = ctx.network {
                            let actions = sched.on_tick(now_ms());
                            dispatch_actions(
                                actions,
                                net,
                                &ctx.blockstore,
                                &mut registry,
                                &mut sched,
                                &mut in_flight,
                                now_ms(),
                            )
                            .await;
                        }
                    }
                    Err(_) => {
                        // Oneshot closed (peer disconnected or request cancelled).
                        let still_connected = match ctx.network {
                            Some(ref net) => net.is_peer_connected(peer_addr).await,
                            None => false,
                        };
                        if !still_connected {
                            debug!("[IBD_FRONTIER] peer {} disconnected (oneshot closed)", peer_addr);
                            registry.remove_by_id(peer_id);
                            sched.on_peer_disconnected(peer_id, t_now);
                        } else {
                            sched.on_request_cancelled(peer_id, height);
                        }
                    }
                }
            }

            _ = tick.tick() => {
                let t_now = now_ms();

                // 1. Sync validation tip & smooth validation consumption rate.
                let val_h = ctx.validation_height.load(Ordering::Relaxed);
                let next_tip = val_h.saturating_add(1).max(ctx.start_height);
                if next_tip > sched.tip() {
                    sched.on_tip_advanced(next_tip, t_now);
                }
                let dt_ms = t_now.saturating_sub(last_val_sample_ms);
                if dt_ms >= 500 {
                    let dh = val_h.saturating_sub(last_val_h);
                    if dh > 0 {
                        let inst_bps = (dh as f64) / (dt_ms as f64 / 1000.0);
                        smoothed_val_bps = 0.75 * smoothed_val_bps + 0.25 * inst_bps;
                        sched.set_validation_bps(smoothed_val_bps);
                    }
                    last_val_h = val_h;
                    last_val_sample_ms = t_now;
                }

                // 2. Sync growing header target (follow_tip) & MemoryGuard pressure caps.
                let live_end = ctx.effective_end_live.load(Ordering::Relaxed);
                if live_end > sched.target_height() {
                    sched.set_target_height(live_end);
                }
                let pressure = ibd_pressure_level_snapshot();
                let max_ahead_live = ctx.max_ahead_live.load(Ordering::Relaxed);
                let (ahead_bytes_cap, global_inflight_cap, active_window) =
                    memory_caps_for_pressure_with_base(base_ahead_bytes, pressure, max_ahead_live);
                sched.set_memory_budgets(active_window, ahead_bytes_cap, global_inflight_cap);

                // 3. Serve any local-disk / resume blocks already present in BlockStore.
                let window_end = sched.active_window_end_exclusive();
                let should_probe_local = local_disk_only
                    || (ctx.confirmed_body_height > 0 && local_probe_cursor <= ctx.confirmed_body_height);
                if should_probe_local && local_probe_cursor < window_end {
                    let mut probed = 0usize;
                    while local_probe_cursor < window_end && probed < LOCAL_SCAN_BATCH_MAX {
                        let h = local_probe_cursor;
                        if sched.slot_state(h) != SlotState::Needed {
                            local_probe_cursor += 1;
                            continue;
                        }
                        let hash_opt = ctx.blockstore.get_hash_by_height(h).ok().flatten();
                        let Some(expected_hash) = hash_opt else {
                            break;
                        };
                        match try_load_local_ibd_flat_block(
                            &ctx.blockstore,
                            h,
                            expected_hash,
                            ctx.protocol_version,
                        ) {
                            Ok(Some(flat)) => {
                                let est = estimate_flat_block_bytes(flat.as_ref())
                                    .clamp(1, u32::MAX as usize) as u32;
                                sched.mark_stored(h, est);
                                if ctx.block_tx.send((h, flat)).await.is_err() {
                                    return Ok(());
                                }
                                local_probe_cursor += 1;
                                probed += 1;
                            }
                            Ok(None) => {
                                // Not on disk — stop advancing local cursor if local-disk-only,
                                // otherwise advance cursor so network fetches it cleanly.
                                if local_disk_only {
                                    break;
                                }
                                local_probe_cursor += 1;
                                probed += 1;
                            }
                            Err(e) => {
                                debug!("[IBD_FRONTIER] local block probe h={h} err: {e}");
                                if local_disk_only {
                                    break;
                                }
                                local_probe_cursor += 1;
                                probed += 1;
                            }
                        }
                    }
                    // When local-disk-only, advance tip once all heights up to target are stored.
                    if local_disk_only
                        && sched.frontier_height().is_none()
                        && sched.active_window_end_exclusive() > sched.target_height()
                    {
                        info!(
                            "[IBD_FRONTIER] local-disk replay delivered all blocks through target={}",
                            sched.target_height()
                        );
                        break;
                    }
                }

                // 4. Refresh connected peers from NetworkManager every 1 s.
                if !local_disk_only
                    && let Some(ref net) = ctx.network
                {
                    if t_now.saturating_sub(last_peer_refresh_ms) >= PEER_REFRESH_INTERVAL_MS {
                        last_peer_refresh_ms = t_now;
                        sync_peers_from_network(
                            net,
                            &ctx.peer_scorer,
                            &pinned_set,
                            helper_cap,
                            &mut registry,
                            &mut sched,
                            t_now,
                        )
                        .await;
                    }

                    // 5. Run FrontierScheduler tick and dispatch actions.
                    let actions = sched.on_tick(t_now);
                    dispatch_actions(
                        actions,
                        net,
                        &ctx.blockstore,
                        &mut registry,
                        &mut sched,
                        &mut in_flight,
                        t_now,
                    )
                    .await;
                }

                // 6. Periodic `[IBD_FRONTIER]` telemetry every 10 s.
                if t_now.saturating_sub(last_telemetry_ms) >= TELEMETRY_INTERVAL_MS {
                    last_telemetry_ms = t_now;
                    let (perm, helper) = registry.counts();
                    let s = sched.stats();
                    let dup_pct = if s.valid_bytes_received > 0 {
                        (s.duplicate_bytes_received as f64 / s.valid_bytes_received as f64) * 100.0
                    } else {
                        0.0
                    };
                    info!(
                        "[IBD_FRONTIER] tip={} frontier={:?} target={} inflight_mb={:.1} ahead_mb={:.1} peers_perm={} peers_helper={} in_flight_futs={} hedges={} wins={} dup_pct={:.2}% rotations={} tail_probes={} pressure={:?}",
                        sched.tip(),
                        sched.frontier_height(),
                        sched.target_height(),
                        sched.global_inflight_bytes() as f64 / (1024.0 * 1024.0),
                        sched.received_ahead_bytes() as f64 / (1024.0 * 1024.0),
                        perm,
                        helper,
                        in_flight.len(),
                        s.hedged_requests_issued,
                        s.hedge_wins,
                        dup_pct,
                        s.helper_rotations,
                        s.tail_probes_issued,
                        pressure,
                    );
                }
            }
        }
    }

    Ok(())
}

async fn sync_peers_from_network(
    net: &Arc<NetworkManager>,
    peer_scorer: &Arc<PeerScorer>,
    pinned_set: &HashSet<SocketAddr>,
    helper_cap: usize,
    registry: &mut PeerRegistry,
    sched: &mut FrontierScheduler,
    now_ms: u64,
) {
    let snapshot = net.get_ibd_peers_with_roles().await;
    let persistent_peers = net.get_persistent_peers().await;
    let manual_peers = net.get_manual_peer_addrs().await;
    let mut effective_pinned = pinned_set.clone();
    effective_pinned.extend(persistent_peers);
    effective_pinned.extend(manual_peers);
    let live_ready: HashMap<SocketAddr, Option<OutboundRole>> = snapshot
        .into_iter()
        .filter(|(_, _, ready)| *ready)
        .map(|(sa, role, _)| (sa, role))
        .collect();

    // Remove peers that disconnected.
    for (addr, pid) in registry.connected_addrs() {
        if !live_ready.contains_key(&addr) {
            registry.remove_by_addr(&addr);
            sched.on_peer_disconnected(pid, now_ms);
        }
    }

    // Count currently registered steady BlockRelayOnly & TemporaryHelper peers.
    let mut steady_block_relay_assigned = 0usize;
    let mut helper_count = 0usize;
    for (addr, pid) in registry.connected_addrs() {
        if let Some(ep) = registry.get(pid) {
            match ep.role {
                PeerRole::TemporaryHelper => helper_count += 1,
                PeerRole::Permanent => {
                    if matches!(
                        live_ready.get(&addr),
                        Some(Some(OutboundRole::BlockRelayOnly))
                    ) {
                        steady_block_relay_assigned += 1;
                    }
                }
            }
        }
    }

    // Register newly ready IBD peers in deterministic SocketAddr order.
    let mut candidates: Vec<(SocketAddr, Option<OutboundRole>)> = live_ready
        .into_iter()
        .filter(|(sa, _)| registry.id_for_addr(sa).is_none())
        .collect();
    candidates.sort_by_key(|(sa, _)| *sa);

    for (addr, outbound_role) in candidates {
        let role = classify_peer_role(
            addr,
            outbound_role,
            &effective_pinned,
            steady_block_relay_assigned,
            helper_count,
            helper_cap,
        );
        if role == PeerRole::TemporaryHelper {
            helper_count += 1;
        } else if outbound_role == Some(OutboundRole::BlockRelayOnly) {
            steady_block_relay_assigned += 1;
        }
        let pid = registry.insert(addr, role);
        let score = peer_scorer.get_score(&addr);
        // Translate PeerScorer score into a conservative initial RTT prior when available.
        let rtt_prior_ms = if score > 0.0 {
            Some((120.0 / score.clamp(0.25, 4.0)).clamp(20.0, 600.0))
        } else {
            None
        };
        sched.on_peer_connected(pid, role, rtt_prior_ms, now_ms);
        debug!(
            "[IBD_FRONTIER] peer connected: {} id={:?} role={:?}",
            addr, pid, role
        );
    }
}

async fn dispatch_actions(
    actions: Vec<SchedulerAction>,
    net: &Arc<NetworkManager>,
    blockstore: &Arc<BlockStore>,
    registry: &mut PeerRegistry,
    sched: &mut FrontierScheduler,
    in_flight: &mut FuturesUnordered<PendingReceiptFuture>,
    now_ms: u64,
) {
    for action in actions {
        match action {
            SchedulerAction::SendGetData {
                peer,
                heights,
                is_hedge,
            } => {
                let Some(ep) = registry.get(peer).cloned() else {
                    continue;
                };
                let mut pairs: Vec<(u64, Hash)> = Vec::with_capacity(heights.len());
                for h in heights {
                    match blockstore.get_hash_by_height(h) {
                        Ok(Some(hash)) => pairs.push((h, hash)),
                        _ => {
                            // Header not yet stored for this height; cancel ownership cleanly.
                            sched.on_request_cancelled(peer, h);
                        }
                    }
                }
                if pairs.is_empty() {
                    continue;
                }

                let hashes: Vec<Hash> = pairs.iter().map(|(_, hash)| *hash).collect();
                for &(h, hash) in &pairs {
                    wire_hash_gate::note_want(hash, h);
                }
                let rxs = net.register_flat_block_requests_batch(ep.addr, &hashes);
                let inventory: Vec<InventoryVector> = pairs
                    .iter()
                    .map(|&(h, hash)| InventoryVector {
                        inv_type: ibd_getdata_inv_type(blockstore, h, hash),
                        hash,
                    })
                    .collect();

                let wire_msg = match ProtocolParser::serialize_message(&ProtocolMessage::GetData(
                    GetDataMessage { inventory },
                )) {
                    Ok(m) => m,
                    Err(e) => {
                        warn!("[IBD_FRONTIER] failed to serialize GetData: {e}");
                        for &(h, hash) in &pairs {
                            net.cancel_flat_block_request(ep.addr, hash);
                            wire_hash_gate::forget_want(hash);
                            sched.on_request_cancelled(peer, h);
                        }
                        continue;
                    }
                };

                if let Err(e) = net.send_to_peer(ep.addr, wire_msg).await {
                    debug!(
                        "[IBD_FRONTIER] send GetData to {} failed ({} blocks, hedge={}): {e}",
                        ep.addr,
                        pairs.len(),
                        is_hedge
                    );
                    for &(_, hash) in &pairs {
                        net.cancel_flat_block_request(ep.addr, hash);
                        wire_hash_gate::forget_want(hash);
                    }
                    registry.remove_by_id(peer);
                    sched.on_peer_disconnected(peer, now_ms);
                    continue;
                }

                if is_hedge {
                    debug!(
                        "[IBD_FRONTIER] frontier hedge sent: height={} peer={}",
                        pairs[0].0, ep.addr
                    );
                }

                for ((h, hash), rx) in pairs.into_iter().zip(rxs.into_iter()) {
                    let addr = ep.addr;
                    in_flight.push(Box::pin(async move {
                        let res = rx.await;
                        (peer, addr, h, hash, res)
                    }));
                }
            }
            SchedulerAction::RotateHelperPeer { peer } => {
                let Some(ep) = registry.remove_by_id(peer) else {
                    continue;
                };
                // Hard safety invariant: never disconnect a permanent peer during helper rotation.
                if ep.role != PeerRole::TemporaryHelper {
                    warn!(
                        "[IBD_FRONTIER] refusing to rotate non-helper peer {}",
                        ep.addr
                    );
                    continue;
                }
                info!(
                    "[IBD_FRONTIER] rotating lowest-goodput temporary helper peer {}",
                    ep.addr
                );
                sched.on_peer_disconnected(peer, now_ms);
                net.disconnect_ibd_helper_peer(ep.addr);

                // Spawn non-blocking helper replacement dial only when automatic outbound is enabled.
                if !crate::network::ibd_peers_pinned()
                    && net.network_timing().effective_target_outbound_peers() > 0
                    && net.is_network_active_async().await
                {
                    let net_clone = Arc::clone(net);
                    let target = frontier_outbound_target();
                    tokio::spawn(async move {
                        if let Err(e) = net_clone.connect_peers_from_database(target).await {
                            debug!("[IBD_FRONTIER] helper replacement dial failed: {e}");
                        }
                    });
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use blvm_protocol::{BlockHeader, OutPoint, Transaction, TransactionInput, TransactionOutput};

    fn make_test_block(prev_hash: Hash, height: u64) -> Block {
        Block {
            header: BlockHeader {
                version: 1,
                prev_block_hash: prev_hash,
                merkle_root: [height as u8; 32],
                timestamp: 1_700_000_000 + height,
                bits: 0x207fffff,
                nonce: height,
            },
            transactions: vec![Transaction {
                version: 1,
                inputs: vec![TransactionInput {
                    prevout: OutPoint {
                        hash: [0u8; 32],
                        index: u32::MAX,
                    },
                    script_sig: height.to_le_bytes().to_vec(),
                    sequence: u64::from(u32::MAX),
                }]
                .into(),
                outputs: vec![TransactionOutput {
                    value: 5_000_000_000,
                    script_pubkey: vec![0x51],
                }]
                .into(),
                lock_time: 0,
            }]
            .into(),
        }
    }

    #[test]
    fn classify_peer_role_protects_permanent_pinned_lan_and_first_two_block_relay() {
        let wan1: SocketAddr = "8.8.8.1:8333".parse().unwrap();
        let wan2: SocketAddr = "8.8.8.2:8333".parse().unwrap();
        let lan: SocketAddr = "192.168.1.10:8333".parse().unwrap();
        let mut pinned = HashSet::new();
        pinned.insert(wan2);

        // FullRelay, inbound (None), LAN, and pinned are always Permanent.
        assert_eq!(
            classify_peer_role(wan1, Some(OutboundRole::FullRelay), &pinned, 2, 0, 8),
            PeerRole::Permanent
        );
        assert_eq!(
            classify_peer_role(wan1, None, &pinned, 2, 0, 8),
            PeerRole::Permanent
        );
        assert_eq!(
            classify_peer_role(lan, Some(OutboundRole::BlockRelayOnly), &pinned, 2, 0, 8),
            PeerRole::Permanent
        );
        assert_eq!(
            classify_peer_role(wan2, Some(OutboundRole::BlockRelayOnly), &pinned, 2, 0, 8),
            PeerRole::Permanent
        );

        // First 2 BlockRelayOnly are Permanent; 3rd..10th (up to helper_cap=8) are TemporaryHelper.
        assert_eq!(
            classify_peer_role(wan1, Some(OutboundRole::BlockRelayOnly), &pinned, 0, 0, 8),
            PeerRole::Permanent
        );
        assert_eq!(
            classify_peer_role(wan1, Some(OutboundRole::BlockRelayOnly), &pinned, 1, 0, 8),
            PeerRole::Permanent
        );
        assert_eq!(
            classify_peer_role(wan1, Some(OutboundRole::BlockRelayOnly), &pinned, 2, 0, 8),
            PeerRole::TemporaryHelper
        );
        assert_eq!(
            classify_peer_role(wan1, Some(OutboundRole::BlockRelayOnly), &pinned, 2, 7, 8),
            PeerRole::TemporaryHelper
        );
        // Once helper cap (8) is full, any extra peer is treated conservatively as Permanent.
        assert_eq!(
            classify_peer_role(wan1, Some(OutboundRole::BlockRelayOnly), &pinned, 2, 8, 8),
            PeerRole::Permanent
        );
    }

    #[test]
    fn memory_caps_for_pressure_shrinks_monotonically_with_pressure() {
        let (b_none, w_none) = memory_caps_for_pressure(PressureLevel::None, 1024);
        let (b_elev, w_elev) = memory_caps_for_pressure(PressureLevel::Elevated, 1024);
        let (b_crit, w_crit) = memory_caps_for_pressure(PressureLevel::Critical, 1024);
        let (b_emer, w_emer) = memory_caps_for_pressure(PressureLevel::Emergency, 1024);

        assert!(b_none > b_elev && b_elev > b_crit && b_crit > b_emer);
        assert!(w_none > w_elev && w_elev > w_crit && w_crit > w_emer);
        assert_eq!(b_emer, 32 * 1024 * 1024);

        // Also respects tighter `max_ahead_live`.
        let (_, w_clamped) = memory_caps_for_pressure(PressureLevel::None, 256);
        assert_eq!(w_clamped, 256);
    }

    #[test]
    fn base_ahead_bytes_scales_with_rss_budget_across_host_envelopes() {
        const MIB: u64 = 1024 * 1024;
        assert_eq!(
            base_ahead_bytes_for_rss_budget_mb(0),
            DEFAULT_AHEAD_BYTES_CAP
        );
        // 4 GiB host stays clamped at 128 MiB floor (tighter than old fixed 256 MiB).
        assert_eq!(base_ahead_bytes_for_rss_budget_mb(2_662), 128 * MIB);
        // 94 GiB Shared host (rss_budget = 18,918 MiB) scales to ~591 MiB ahead / ~295 MiB global.
        let shared_94g = base_ahead_bytes_for_rss_budget_mb(18_918);
        assert_eq!(shared_94g, (18_918 * MIB) / 32);
        let (ahead_s, global_s, _) =
            memory_caps_for_pressure_with_base(shared_94g, PressureLevel::None, 1024);
        assert_eq!(ahead_s, shared_94g);
        assert_eq!(global_s, shared_94g / 2);
        // 64 GiB Dedicated host (rss_budget = 32,768 MiB) hits the 1 GiB ahead / 512 MiB global cap.
        assert_eq!(base_ahead_bytes_for_rss_budget_mb(32_768), 1024 * MIB);
        assert_eq!(base_ahead_bytes_for_rss_budget_mb(65_536), 1024 * MIB);
        // Emergency pressure always collapses to the 32 MiB floor regardless of host RAM.
        let (ahead_e, global_e, win_e) =
            memory_caps_for_pressure_with_base(1024 * MIB, PressureLevel::Emergency, 1024);
        assert_eq!(ahead_e, 32 * MIB);
        assert_eq!(global_e, 32 * MIB);
        assert_eq!(win_e, 128);
    }

    #[tokio::test]
    async fn frontier_driver_replays_local_disk_blocks_in_order_and_exits_cleanly() {
        let temp_dir = tempfile::tempdir().unwrap();
        let db = crate::storage::database::create_database(
            temp_dir.path(),
            crate::storage::database::default_backend(),
            None,
        )
        .unwrap();
        let blockstore = Arc::new(BlockStore::new(Arc::from(db)).unwrap());

        let mut prev = [0u8; 32];
        for h in 1..=32u64 {
            let block = make_test_block(prev, h);
            let hash = blockstore.get_block_hash(&block);
            blockstore.store_header(&hash, &block.header).unwrap();
            blockstore
                .store_block_with_witness(&block, &[vec![]], h)
                .unwrap();
            prev = hash;
        }

        let (block_tx, mut block_rx) = tokio::sync::mpsc::channel(64);
        let validation_height = Arc::new(AtomicU64::new(0));
        let effective_end_live = Arc::new(AtomicU64::new(32));
        let max_ahead_live = Arc::new(AtomicU64::new(1024));

        let ctx = FrontierDriverCtx {
            start_height: 1,
            initial_target_height: 32,
            initial_peers: vec!["local-disk".to_string()],
            pinned_peers: Vec::new(),
            blockstore: Arc::clone(&blockstore),
            network: None,
            peer_scorer: Arc::new(PeerScorer::new()),
            block_tx,
            validation_height: Arc::clone(&validation_height),
            effective_end_live,
            max_ahead_live,
            protocol_version: ProtocolVersion::Regtest,
            confirmed_body_height: 32,
            rss_budget_mb: 0,
        };

        let driver = tokio::spawn(run_frontier_download_driver(ctx));

        let mut received_heights = Vec::new();
        while let Some((h, _blk)) = block_rx.recv().await {
            received_heights.push(h);
            validation_height.store(h, Ordering::Relaxed);
        }

        driver.await.unwrap().unwrap();
        assert_eq!(received_heights, (1..=32u64).collect::<Vec<_>>());
    }

    #[test]
    fn frontier_scheduler_default_is_on_with_chunk_opt_out() {
        // Unset / empty selects frontier by default.
        assert!(frontier_scheduler_enabled_from_spec(None));
        assert!(frontier_scheduler_enabled_from_spec(Some("")));
        assert!(frontier_scheduler_enabled_from_spec(Some("  ")));
        assert!(frontier_scheduler_enabled_from_spec(Some("frontier")));
        assert!(frontier_scheduler_enabled_from_spec(Some("FRONTIER")));

        // Explicit opt-outs select ChunkAssigner.
        for opt_out in ["chunk", "CHUNK", "chunk_assigner", "legacy", "0", "false", "off"] {
            assert!(
                !frontier_scheduler_enabled_from_spec(Some(opt_out)),
                "{opt_out} must opt out to ChunkAssigner"
            );
        }
    }
}
