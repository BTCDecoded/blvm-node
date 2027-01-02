//! Pure, per-height frontier block download scheduler for parallel IBD (P8).
//!
//! Formal specification & exhaustive BFS model check: `docs/models/FRONTIER_SCHEDULER_PROTOCOL.md`
//! (`tests/formal_models.rs`).
//!
//! Modeled after Bitcoin Core's `node/block_download.h` and `tla/BlockDownloadScheduler.tla`:
//! - A fixed ring buffer over `[tip, tip + window)` (`window <= 1024`) with one state per height:
//!   `Empty`, `Needed`, `InFlight` (1 or 2 distinct peer owners), `Received`, or `Stored`.
//! - Per-peer smoothed delivery rate and RTT model (`PeerModel`), ETA placement against the
//!   validation need horizon, and a 2-second wire pipeline target per peer.
//! - Strictly **frontier-only** hedging (`h == lowest non-received height`), gated on incumbent
//!   modeled ETA + stall margin (`max(2 * rtt, 500 ms)`), candidate ETA beating incumbent
//!   remaining ETA, and a hard **5% steady-state + 8 MiB burst** duplicate-byte budget.
//! - Slow permanent peers are never dropped for speed; they receive work where their ETA fits
//!   plus a single tail probe every 30 s.
//! - Temporary `BlockRelayOnly` helper peers (up to 8) rotate the slowest by goodput every 60 s.
//!
//! This module is intentionally **pure**: it holds no locks, no channels, no sockets, and never
//! reads wall-clock time (`now_ms: u64` is passed explicitly). That allows deterministic WAN
//! simulation and exhaustive TLA+-style state-machine invariant verification.

use std::collections::{BTreeMap, HashMap};

/// Fixed power-of-two ring capacity covering `[tip, tip + RING_CAP)`.
pub const RING_CAP: usize = 1024;
const RING_MASK: usize = RING_CAP - 1;

/// Maximum hashes batched into a single `GetData` wire message.
pub const GETDATA_BATCH_MAX: usize = 64;

/// Maximum in-flight bytes allowed on a single peer (64 MiB).
pub const MAX_PEER_INFLIGHT_BYTES: u64 = 64 * 1024 * 1024;

/// Maximum in-flight blocks allowed on a single peer (128 blocks).
pub const MAX_PEER_INFLIGHT_BLOCKS: u32 = 128;

/// Default maximum ahead bytes (`inflight + received_unvalidated`, 256 MiB).
pub const DEFAULT_AHEAD_BYTES_CAP: u64 = 256 * 1024 * 1024;

/// Default global in-flight byte budget (128 MiB).
pub const DEFAULT_GLOBAL_INFLIGHT_CAP: u64 = 128 * 1024 * 1024;

/// Floor on the global in-flight byte budget (32 MiB) so small-RAM hosts never deadlock.
pub const MIN_GLOBAL_INFLIGHT_FLOOR: u64 = 32 * 1024 * 1024;

/// Target wire pipeline depth per peer (seconds of modeled throughput).
pub const WIRE_PIPELINE_SECS: f64 = 2.0;

/// Minimum wire pipeline byte floor (1 MiB) so small early-era blocks (`<= 64 KiB`) always
/// pipeline multi-block `GetData` batches instead of collapsing to 1-block stop-and-wait per RTT.
/// Large late-era blocks (`> 1 MiB`) still use `min_block_bytes` as their floor (1 block on slow peers).
const MIN_SMALL_BLOCK_PIPELINE_BYTES: u64 = 1024 * 1024;

/// Blocks smaller than this delivered with only 1 block in flight are RTT-dominated, not
/// bandwidth-limited; never let them collapse `PeerModel::rate_bps` to `MIN_RATE_BPS`.
const SMALL_UNPIPELINED_BLOCK_BYTES: u32 = 64 * 1024;

/// Steady-state duplicate-byte budget for frontier hedging (5% of valid received bytes).
pub const DEFAULT_HEDGE_RATE_FRACTION: f64 = 0.05;

/// Burst allowance for the duplicate-byte token bucket (8 MiB).
pub const DEFAULT_HEDGE_BURST_BYTES: u64 = 8 * 1024 * 1024;

/// Floor on frontier stall margin before hedging (500 ms; R-301 histogram showed 80% of
/// `tip_hole` seconds sit >= 500 ms while 150-300 ms hedges normal WAN variance).
pub const DEFAULT_STALL_MARGIN_FLOOR_MS: u64 = 500;

/// Tail probe interval for slow permanent peers whose ETA exceeds the current window (30 s).
pub const SLOW_PEER_TAIL_PROBE_INTERVAL_MS: u64 = 30_000;

/// Maximum temporary `BlockRelayOnly` helper peers above steady-state outbound slots.
pub const MAX_TEMPORARY_HELPERS: usize = 8;

/// Interval between temporary helper goodput rotation checks (60 s).
pub const HELPER_ROTATE_INTERVAL_MS: u64 = 60_000;

/// Minimum tenure before a temporary helper can be rotated out for low goodput (45 s).
pub const HELPER_MIN_TENURE_MS: u64 = 45_000;

/// Hard timeout floor for an unanswered frontier request (10 s).
pub const FRONTIER_HARD_TIMEOUT_FLOOR_MS: u64 = 10_000;

/// Hard timeout floor for an unanswered non-frontier request (15 s).
pub const AHEAD_HARD_TIMEOUT_FLOOR_MS: u64 = 15_000;

/// Minimum modeled delivery rate (16 KiB/s) to prevent division blowup.
const MIN_RATE_BPS: f64 = 16.0 * 1024.0;

/// Maximum modeled delivery rate (1 GiB/s).
const MAX_RATE_BPS: f64 = 1024.0 * 1024.0 * 1024.0;

/// Conservative initial delivery rate before a peer's first measured block (512 KiB/s).
const COLD_START_RATE_BPS: f64 = 512.0 * 1024.0;

/// Conservative initial RTT before a peer's first measured reply (150 ms).
const COLD_START_RTT_MS: f64 = 150.0;

/// Opaque peer handle owned by the scheduler driver.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PeerId(pub u64);

/// Whether a connected peer is a permanent outbound/inbound peer or a temporary IBD helper.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PeerRole {
    /// Permanent full-relay / steady-state peer — never dropped for speed.
    Permanent,
    /// Temporary `BlockRelayOnly` IBD helper peer — eligible for goodput rotation & IBD teardown.
    TemporaryHelper,
}

/// Configuration for [`FrontierScheduler`].
#[derive(Debug, Clone)]
pub struct FrontierConfig {
    pub window_blocks: usize,
    pub ahead_bytes_cap: u64,
    pub global_inflight_cap: u64,
    pub hedge_enabled: bool,
    pub hedge_rate_fraction: f64,
    pub hedge_burst_bytes: u64,
    pub stall_margin_floor_ms: u64,
    pub max_temporary_helpers: usize,
    pub helper_rotate_interval_ms: u64,
    pub helper_min_tenure_ms: u64,
}

impl Default for FrontierConfig {
    fn default() -> Self {
        Self {
            window_blocks: RING_CAP,
            ahead_bytes_cap: DEFAULT_AHEAD_BYTES_CAP,
            global_inflight_cap: DEFAULT_GLOBAL_INFLIGHT_CAP,
            hedge_enabled: true,
            hedge_rate_fraction: DEFAULT_HEDGE_RATE_FRACTION,
            hedge_burst_bytes: DEFAULT_HEDGE_BURST_BYTES,
            stall_margin_floor_ms: DEFAULT_STALL_MARGIN_FLOOR_MS,
            max_temporary_helpers: MAX_TEMPORARY_HELPERS,
            helper_rotate_interval_ms: HELPER_ROTATE_INTERVAL_MS,
            helper_min_tenure_ms: HELPER_MIN_TENURE_MS,
        }
    }
}

/// State of a single height slot in the scheduler ring.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SlotState {
    /// Outside active `[tip, min(tip + window, target_height)]` range.
    Empty,
    /// Needed from the network; zero owners.
    Needed,
    /// Requested from 1 or 2 distinct peers.
    InFlight,
    /// Valid block body received and delivered to the feeder; awaiting validation tip advance.
    Received,
    /// Pre-existing local/stored block; awaiting validation tip advance.
    Stored,
}

/// One in-flight assignment for a height slot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InFlightOwner {
    pub peer: PeerId,
    pub assigned_ms: u64,
    pub expected_arrival_ms: u64,
    pub est_bytes: u32,
    pub is_hedge: bool,
}

#[derive(Debug, Clone, Copy)]
struct HeightSlot {
    height: u64,
    state: SlotState,
    est_bytes: u32,
    received_bytes: u32,
    owners: [Option<InFlightOwner>; 2],
    delivered_once: bool,
}

impl HeightSlot {
    const fn empty() -> Self {
        Self {
            height: 0,
            state: SlotState::Empty,
            est_bytes: 0,
            received_bytes: 0,
            owners: [None, None],
            delivered_once: false,
        }
    }

    #[inline]
    fn owner_count(&self) -> usize {
        usize::from(self.owners[0].is_some()) + usize::from(self.owners[1].is_some())
    }

    #[inline]
    fn has_owner(&self, peer: PeerId) -> bool {
        self.owners
            .iter()
            .any(|o| matches!(o, Some(x) if x.peer == peer))
    }

    #[inline]
    fn add_owner(&mut self, owner: InFlightOwner) -> bool {
        debug_assert!(!self.has_owner(owner.peer));
        for slot in &mut self.owners {
            if slot.is_none() {
                *slot = Some(owner);
                return true;
            }
        }
        false
    }

    #[inline]
    fn remove_owner(&mut self, peer: PeerId) -> Option<InFlightOwner> {
        if let Some(o) = self.owners[0]
            && o.peer == peer
        {
            self.owners[0] = self.owners[1].take();
            return Some(o);
        }
        if let Some(o) = self.owners[1]
            && o.peer == peer
        {
            return self.owners[1].take();
        }
        None
    }

    #[inline]
    fn first_owner(&self) -> Option<InFlightOwner> {
        self.owners[0].or(self.owners[1])
    }
}

/// Smoothed per-peer network model and in-flight accounting.
#[derive(Debug, Clone)]
pub struct PeerModel {
    pub id: PeerId,
    pub role: PeerRole,
    pub connected_at_ms: u64,
    pub rtt_ms: f64,
    pub rate_bps: f64,
    pub has_rate_sample: bool,
    pub inflight_bytes: u64,
    pub inflight_blocks: u32,
    pub last_activity_ms: u64,
    pub last_delivery_ms: u64,
    /// `assigned_ms` of the most recently delivered block from this peer.
    /// Used to distinguish FIFO progress behind an earlier stall (no false cascade hedges)
    /// from out-of-order skipping/withholding of an older frontier slot.
    pub last_delivery_assigned_ms: u64,
    pub last_tail_probe_ms: u64,
    pub goodput_window_bytes: u64,
    pub goodput_window_start_ms: u64,
    pub total_delivered_bytes: u64,
    pub frontier_timeouts: u32,
}

impl PeerModel {
    fn new(id: PeerId, role: PeerRole, initial_rtt_ms: Option<f64>, now_ms: u64) -> Self {
        let rtt = initial_rtt_ms
            .unwrap_or(COLD_START_RTT_MS)
            .clamp(5.0, 5_000.0);
        Self {
            id,
            role,
            connected_at_ms: now_ms,
            rtt_ms: rtt,
            rate_bps: COLD_START_RATE_BPS,
            has_rate_sample: false,
            inflight_bytes: 0,
            inflight_blocks: 0,
            last_activity_ms: now_ms,
            last_delivery_ms: now_ms,
            last_delivery_assigned_ms: 0,
            last_tail_probe_ms: 0,
            goodput_window_bytes: 0,
            goodput_window_start_ms: now_ms,
            total_delivered_bytes: 0,
            frontier_timeouts: 0,
        }
    }

    /// Modeled arrival time (ms from now) if a block of `est_bytes` is appended to this peer's queue.
    #[inline]
    pub fn eta_ms(&self, est_bytes: u32) -> f64 {
        let queued = self.inflight_bytes + u64::from(est_bytes);
        self.rtt_ms + (queued as f64 / self.rate_bps.max(MIN_RATE_BPS)) * 1000.0
    }

    /// Target wire pipeline byte depth (2 s of modeled throughput, clamped to peer ceiling).
    #[inline]
    pub fn target_pipeline_bytes(&self, min_block_bytes: u32) -> u64 {
        self.target_pipeline_bytes_capped(min_block_bytes, MAX_PEER_INFLIGHT_BYTES)
    }

    #[inline]
    fn target_pipeline_bytes_capped(&self, min_block_bytes: u32, peer_byte_cap: u64) -> u64 {
        let floor = u64::from(min_block_bytes)
            .max(MIN_SMALL_BLOCK_PIPELINE_BYTES)
            .min(peer_byte_cap.max(u64::from(min_block_bytes).max(1)));
        let cap = peer_byte_cap.max(floor);
        let raw = (self.rate_bps * WIRE_PIPELINE_SECS) as u64;
        raw.clamp(floor, cap)
    }

    #[inline]
    fn has_hard_headroom(&self, est_bytes: u32, peer_byte_cap: u64, peer_block_cap: u32) -> bool {
        self.inflight_blocks < peer_block_cap
            && self.inflight_bytes.saturating_add(u64::from(est_bytes)) <= peer_byte_cap
    }

    #[inline]
    fn has_pipeline_headroom(
        &self,
        est_bytes: u32,
        peer_byte_cap: u64,
        peer_block_cap: u32,
    ) -> bool {
        self.has_hard_headroom(est_bytes, peer_byte_cap, peer_block_cap)
            && (self.inflight_blocks == 0
                || self.inflight_bytes
                    < self.target_pipeline_bytes_capped(est_bytes, peer_byte_cap))
    }

    #[inline]
    fn goodput_bps(&self, now_ms: u64) -> f64 {
        let elapsed_ms = now_ms.saturating_sub(self.goodput_window_start_ms).max(1);
        (self.goodput_window_bytes as f64) / (elapsed_ms as f64 / 1000.0)
    }
}

/// Pure actions emitted by [`FrontierScheduler::on_tick`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SchedulerAction {
    /// Send a batched `GetData` (up to `GETDATA_BATCH_MAX` = 64 heights) to `peer`.
    SendGetData {
        peer: PeerId,
        heights: Vec<u64>,
        is_hedge: bool,
    },
    /// Disconnect and replace the slowest temporary `BlockRelayOnly` helper peer.
    RotateHelperPeer { peer: PeerId },
}

/// Outcome returned by [`FrontierScheduler::on_block_received`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BlockReceiptOutcome {
    /// First valid arrival for `height` — hand off to `FeederBuffer`.
    DeliverToFeeder {
        height: u64,
        was_hedged: bool,
        won_hedge: bool,
    },
    /// Duplicate arrival (hedge loser or already stored) — drop and account in `body_dup`.
    DropDuplicate { height: u64, bytes: u32 },
    /// Height is outside `[tip, tip + window)` (already validated or beyond window).
    OutOfWindow { height: u64, bytes: u32 },
}

/// Cumulative telemetry snapshot for observability and tests.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SchedulerStats {
    pub valid_bytes_received: u64,
    pub duplicate_bytes_received: u64,
    pub hedged_requests_issued: u64,
    pub hedged_bytes_issued: u64,
    pub hedge_wins: u64,
    pub hedge_losses: u64,
    pub hedge_budget_rejections: u64,
    pub hard_timeouts: u64,
    pub tail_probes_issued: u64,
    pub helper_rotations: u64,
}

/// Pure per-height frontier download scheduler.
pub struct FrontierScheduler {
    config: FrontierConfig,
    /// Lowest height not yet retired by validation (ring base).
    tip: u64,
    /// Inclusive target height (headers tip).
    target_height: u64,
    /// Active ring window size (`1..=RING_CAP`), adjusted by `MemoryGuard`.
    active_window: usize,
    /// Maximum ahead bytes (`global_inflight_bytes + received_ahead_bytes`).
    ahead_bytes_cap: u64,
    /// Global in-flight byte budget (`>= MIN_GLOBAL_INFLIGHT_FLOOR`).
    global_inflight_cap: u64,
    /// Fixed power-of-two ring buffer indexed by `h & RING_MASK`.
    slots: Box<[HeightSlot; RING_CAP]>,
    /// Connected peer models.
    peers: HashMap<PeerId, PeerModel>,
    /// Exact sum of `owner.est_bytes` across all `InFlight` owners.
    global_inflight_bytes: u64,
    /// Exact sum of `slot.received_bytes` across all `Received`/`Stored` slots in the ring.
    received_ahead_bytes: u64,
    /// Smoothed validation consumption rate (blocks/sec) for need-horizon placement.
    validation_bps: f64,
    /// Rolling smoothed block size (bytes) refined from received blocks.
    ewma_block_bytes: f64,
    /// Timestamp of last temporary helper goodput rotation check.
    last_helper_rotate_ms: u64,
    /// Cumulative counters.
    stats: SchedulerStats,
    /// Number of valid first-arrival blocks received (for warming `ewma_block_bytes`).
    valid_blocks_received: u64,
}

impl FrontierScheduler {
    /// Construct a new scheduler starting at `start_tip` (inclusive) through `target_height` (inclusive).
    pub fn new(start_tip: u64, target_height: u64, config: FrontierConfig, now_ms: u64) -> Self {
        let active_window = config.window_blocks.clamp(1, RING_CAP);
        let global_inflight_cap = config.global_inflight_cap.max(MIN_GLOBAL_INFLIGHT_FLOOR);
        let ahead_bytes_cap = config.ahead_bytes_cap.max(global_inflight_cap);

        let mut sched = Self {
            config,
            tip: start_tip,
            target_height,
            active_window,
            ahead_bytes_cap,
            global_inflight_cap,
            slots: Box::new([HeightSlot::empty(); RING_CAP]),
            peers: HashMap::new(),
            global_inflight_bytes: 0,
            received_ahead_bytes: 0,
            validation_bps: 20.0,
            ewma_block_bytes: Self::era_block_bytes(start_tip) as f64,
            last_helper_rotate_ms: now_ms,
            stats: SchedulerStats::default(),
            valid_blocks_received: 0,
        };
        sched.activate_range(start_tip, sched.active_end_exclusive());
        sched
    }

    #[inline]
    pub fn tip(&self) -> u64 {
        self.tip
    }

    #[inline]
    pub fn target_height(&self) -> u64 {
        self.target_height
    }

    #[inline]
    pub fn is_complete(&self) -> bool {
        self.tip > self.target_height
    }

    #[inline]
    pub fn global_inflight_bytes(&self) -> u64 {
        self.global_inflight_bytes
    }

    #[inline]
    pub fn received_ahead_bytes(&self) -> u64 {
        self.received_ahead_bytes
    }

    #[inline]
    pub fn stats(&self) -> SchedulerStats {
        self.stats
    }

    #[inline]
    pub fn peer(&self, id: PeerId) -> Option<&PeerModel> {
        self.peers.get(&id)
    }

    #[inline]
    pub fn peer_count(&self) -> usize {
        self.peers.len()
    }

    pub fn peer_ids(&self) -> Vec<PeerId> {
        self.peers.keys().copied().collect()
    }

    pub fn peer_role(&self, peer: PeerId) -> Option<PeerRole> {
        self.peers.get(&peer).map(|p| p.role)
    }

    /// Active window end (exclusive) currently tracked in the ring.
    #[inline]
    pub fn active_window_end_exclusive(&self) -> u64 {
        self.active_end_exclusive()
    }

    /// Return the peer IDs currently owning `height` (at most 2).
    pub fn slot_owner_peers(&self, height: u64) -> [Option<PeerId>; 2] {
        if !self.in_active_window(height) {
            return [None, None];
        }
        let s = &self.slots[(height as usize) & RING_MASK];
        if s.height == height {
            [s.owners[0].map(|o| o.peer), s.owners[1].map(|o| o.peer)]
        } else {
            [None, None]
        }
    }

    #[inline]
    pub fn slot_state(&self, height: u64) -> SlotState {
        if !self.in_active_window(height) {
            return SlotState::Empty;
        }
        let s = &self.slots[(height as usize) & RING_MASK];
        if s.height == height {
            s.state
        } else {
            SlotState::Empty
        }
    }

    #[inline]
    pub fn slot_owner_count(&self, height: u64) -> usize {
        if !self.in_active_window(height) {
            return 0;
        }
        let s = &self.slots[(height as usize) & RING_MASK];
        if s.height == height {
            s.owner_count()
        } else {
            0
        }
    }

    /// Lowest height in `[tip, active_end)` that is neither `Received` nor `Stored`.
    pub fn frontier_height(&self) -> Option<u64> {
        let end = self.active_end_exclusive();
        for h in self.tip..end {
            let s = &self.slots[(h as usize) & RING_MASK];
            if s.height == h && matches!(s.state, SlotState::Needed | SlotState::InFlight) {
                return Some(h);
            }
        }
        None
    }

    /// Effective per-peer in-flight byte ceiling derived from `global_inflight_cap` and peer count.
    ///
    /// Mirrors Bitcoin Core's `BlockDownloadScheduler::ComputePeerByteBudget`:
    /// - A lone active download peer (e.g., fast LAN/pinned sync) can use the full
    ///   `global_inflight_cap` rather than sitting at half capacity.
    /// - Multi-peer pools cap each peer at half of `global_inflight_cap` (with a 32 MiB floor)
    ///   so no single peer monopolizes the global budget while high-RAM hosts scale beyond 64 MiB.
    #[inline]
    pub fn effective_peer_inflight_cap(&self) -> u64 {
        if self.peers.len() <= 1 {
            self.global_inflight_cap
        } else {
            (self.global_inflight_cap / 2)
                .max(MIN_GLOBAL_INFLIGHT_FLOOR)
                .min(self.global_inflight_cap)
        }
    }

    /// Effective per-peer in-flight block ceiling derived from active window and peer count.
    ///
    /// Allows a lone peer up to 256 blocks (bounded by `active_window / 4`, floor 128) so small
    /// early-IBD blocks (~50-200 KiB) do not starve the wire before the byte cap is reached.
    #[inline]
    pub fn effective_peer_block_cap(&self) -> u32 {
        if self.peers.len() <= 1 {
            ((self.active_window / 4) as u32).clamp(MAX_PEER_INFLIGHT_BLOCKS, 256)
        } else {
            MAX_PEER_INFLIGHT_BLOCKS
        }
    }

    /// Update dynamic `MemoryGuard` budgets without dropping already-valid or in-flight state.
    pub fn set_memory_budgets(
        &mut self,
        window_blocks: usize,
        ahead_bytes_cap: u64,
        global_inflight_cap: u64,
    ) {
        let old_end = self.active_end_exclusive();
        self.active_window = window_blocks.clamp(1, RING_CAP);
        self.global_inflight_cap = global_inflight_cap.max(MIN_GLOBAL_INFLIGHT_FLOOR);
        self.ahead_bytes_cap = ahead_bytes_cap.max(self.global_inflight_cap);
        let new_end = self.active_end_exclusive();
        if new_end > old_end {
            self.activate_range(old_end, new_end);
        } else if new_end < old_end {
            // Reclaim any purely `Needed` slots beyond the shrunk window so future
            // `activate_range` stays consistent; keep `InFlight`/`Received`/`Stored`
            // intact until they arrive or tip advances (never leak byte accounting).
            for h in new_end..old_end {
                let slot = &mut self.slots[(h as usize) & RING_MASK];
                if slot.height == h && slot.state == SlotState::Needed {
                    *slot = HeightSlot::empty();
                }
            }
        }
    }

    /// Advance the headers target height (e.g., as headers sync progresses).
    pub fn set_target_height(&mut self, target_height: u64) {
        if target_height <= self.target_height {
            return;
        }
        let old_end = self.active_end_exclusive();
        self.target_height = target_height;
        let new_end = self.active_end_exclusive();
        if new_end > old_end {
            self.activate_range(old_end, new_end);
        }
    }

    /// Update smoothed validation consumption rate (blocks/sec) for need-horizon placement.
    pub fn set_validation_bps(&mut self, val_bps: f64) {
        if val_bps.is_finite() && val_bps > 0.0 {
            self.validation_bps = val_bps.clamp(1.0, 50_000.0);
        }
    }

    /// Register a newly connected IBD-capable peer.
    pub fn on_peer_connected(
        &mut self,
        peer: PeerId,
        role: PeerRole,
        initial_rtt_ms: Option<f64>,
        now_ms: u64,
    ) {
        self.peers
            .entry(peer)
            .or_insert_with(|| PeerModel::new(peer, role, initial_rtt_ms, now_ms));
    }

    /// Remove a disconnected peer and return every slot it uniquely owned to `Needed`.
    pub fn on_peer_disconnected(&mut self, peer: PeerId, _now_ms: u64) {
        if self.peers.remove(&peer).is_none() {
            return;
        }
        for slot in self.slots.iter_mut() {
            if slot.state == SlotState::InFlight
                && let Some(owner) = slot.remove_owner(peer)
            {
                self.global_inflight_bytes = self
                    .global_inflight_bytes
                    .saturating_sub(u64::from(owner.est_bytes));
                if slot.owner_count() == 0 {
                    slot.state = SlotState::Needed;
                }
            }
        }
    }

    /// Mark an in-window height as already stored on disk (resume / local-disk replay).
    pub fn mark_stored(&mut self, height: u64, actual_bytes: u32) {
        if height < self.tip || height > self.target_height {
            return;
        }
        if height >= self.tip.saturating_add(RING_CAP as u64) {
            return;
        }
        let idx = (height as usize) & RING_MASK;
        let slot = &mut self.slots[idx];
        if slot.height != height && slot.state != SlotState::Empty {
            return;
        }
        if slot.state == SlotState::InFlight {
            self.clear_slot_owners(idx);
        }
        let slot = &mut self.slots[idx];
        if matches!(slot.state, SlotState::Received | SlotState::Stored) {
            return;
        }
        slot.height = height;
        slot.state = SlotState::Stored;
        slot.received_bytes = actual_bytes;
        slot.delivered_once = true;
        self.received_ahead_bytes = self
            .received_ahead_bytes
            .saturating_add(u64::from(actual_bytes));
    }

    /// Cancel a single in-flight request for `(peer, height)` while keeping `peer` connected
    /// (e.g. send failure on one request, empty-witness rejection, or cancelled oneshot).
    /// Preserves `ByteAccounting` and `StateConsistency`: if no owner remains, the slot returns
    /// immediately to `Needed` for prompt reassignment.
    pub fn on_request_cancelled(&mut self, peer: PeerId, height: u64) {
        if !self.in_active_window(height) {
            return;
        }
        let idx = (height as usize) & RING_MASK;
        if self.slots[idx].height != height || self.slots[idx].state != SlotState::InFlight {
            return;
        }
        if let Some(owner) = self.slots[idx].remove_owner(peer) {
            self.global_inflight_bytes = self
                .global_inflight_bytes
                .saturating_sub(u64::from(owner.est_bytes));
            if let Some(pm) = self.peers.get_mut(&peer) {
                pm.inflight_bytes = pm.inflight_bytes.saturating_sub(u64::from(owner.est_bytes));
                pm.inflight_blocks = pm.inflight_blocks.saturating_sub(1);
            }
            if self.slots[idx].owner_count() == 0 {
                self.slots[idx].state = SlotState::Needed;
            }
        }
    }

    /// Record arrival of a valid block body for `height` from `peer`.
    pub fn on_block_received(
        &mut self,
        peer: PeerId,
        height: u64,
        actual_bytes: u32,
        now_ms: u64,
    ) -> BlockReceiptOutcome {
        if height < self.tip || height >= self.tip.saturating_add(RING_CAP as u64) {
            self.stats.duplicate_bytes_received = self
                .stats
                .duplicate_bytes_received
                .saturating_add(u64::from(actual_bytes));
            return BlockReceiptOutcome::OutOfWindow {
                height,
                bytes: actual_bytes,
            };
        }

        let idx = (height as usize) & RING_MASK;
        if self.slots[idx].height != height || self.slots[idx].state == SlotState::Empty {
            self.stats.duplicate_bytes_received = self
                .stats
                .duplicate_bytes_received
                .saturating_add(u64::from(actual_bytes));
            return BlockReceiptOutcome::OutOfWindow {
                height,
                bytes: actual_bytes,
            };
        }

        // Remove `peer` as an owner (if present) and update its rate/RTT model.
        let removed_owner = self.slots[idx].remove_owner(peer);
        if let Some(owner) = removed_owner {
            self.global_inflight_bytes = self
                .global_inflight_bytes
                .saturating_sub(u64::from(owner.est_bytes));
            if let Some(pm) = self.peers.get_mut(&peer) {
                let was_single = pm.inflight_blocks == 1;
                pm.inflight_bytes = pm.inflight_bytes.saturating_sub(u64::from(owner.est_bytes));
                pm.inflight_blocks = pm.inflight_blocks.saturating_sub(1);
                Self::update_peer_delivery(pm, owner, actual_bytes, was_single, now_ms);
            }
        } else if let Some(pm) = self.peers.get_mut(&peer) {
            pm.last_delivery_ms = now_ms;
            pm.last_activity_ms = now_ms;
            pm.total_delivered_bytes = pm
                .total_delivered_bytes
                .saturating_add(u64::from(actual_bytes));
        }

        let slot_state = self.slots[idx].state;
        if matches!(slot_state, SlotState::Received | SlotState::Stored) {
            // Hedge loser or late duplicate — drop without touching feeder.
            self.stats.duplicate_bytes_received = self
                .stats
                .duplicate_bytes_received
                .saturating_add(u64::from(actual_bytes));
            return BlockReceiptOutcome::DropDuplicate {
                height,
                bytes: actual_bytes,
            };
        }

        // First valid arrival for this height!
        let had_second_owner = self.slots[idx].owner_count() > 0;
        let was_hedged = had_second_owner || matches!(removed_owner, Some(o) if o.is_hedge);
        let won_hedge = matches!(removed_owner, Some(o) if o.is_hedge);
        if was_hedged {
            if won_hedge {
                self.stats.hedge_wins += 1;
            } else {
                self.stats.hedge_losses += 1;
            }
        }

        // Release any losing peer's ownership so it regains pipeline headroom immediately.
        // (When the losing body eventually arrives on the wire, it hits the `Received` branch
        // above and returns `DropDuplicate` cleanly.)
        self.clear_slot_owners(idx);

        let slot = &mut self.slots[idx];
        slot.state = SlotState::Received;
        slot.received_bytes = actual_bytes;
        slot.delivered_once = true;
        self.received_ahead_bytes = self
            .received_ahead_bytes
            .saturating_add(u64::from(actual_bytes));
        self.stats.valid_bytes_received = self
            .stats
            .valid_bytes_received
            .saturating_add(u64::from(actual_bytes));
        self.valid_blocks_received += 1;
        if self.valid_blocks_received == 1 {
            self.ewma_block_bytes = actual_bytes.max(1024) as f64;
        } else {
            self.ewma_block_bytes =
                0.85 * self.ewma_block_bytes + 0.15 * (actual_bytes.max(1024) as f64);
        }

        BlockReceiptOutcome::DeliverToFeeder {
            height,
            was_hedged,
            won_hedge,
        }
    }

    /// Advance the validation tip to `new_tip` (all heights `< new_tip` have been retired).
    pub fn on_tip_advanced(&mut self, new_tip: u64, _now_ms: u64) {
        if new_tip <= self.tip {
            return;
        }
        let old_tip = self.tip;
        let old_end = self.active_end_exclusive();
        let clear_end = new_tip.min(old_tip.saturating_add(RING_CAP as u64));

        for h in old_tip..clear_end {
            let idx = (h as usize) & RING_MASK;
            if self.slots[idx].height == h {
                if self.slots[idx].state == SlotState::InFlight {
                    self.clear_slot_owners(idx);
                }
                if matches!(
                    self.slots[idx].state,
                    SlotState::Received | SlotState::Stored
                ) {
                    self.received_ahead_bytes = self
                        .received_ahead_bytes
                        .saturating_sub(u64::from(self.slots[idx].received_bytes));
                }
                self.slots[idx] = HeightSlot::empty();
            }
        }

        // If new_tip jumped by >= RING_CAP, sweep the entire ring so no stale slots survive.
        if new_tip.saturating_sub(old_tip) >= RING_CAP as u64 {
            for idx in 0..RING_CAP {
                if self.slots[idx].state == SlotState::InFlight {
                    self.clear_slot_owners(idx);
                }
                if matches!(
                    self.slots[idx].state,
                    SlotState::Received | SlotState::Stored
                ) {
                    self.received_ahead_bytes = self
                        .received_ahead_bytes
                        .saturating_sub(u64::from(self.slots[idx].received_bytes));
                }
                self.slots[idx] = HeightSlot::empty();
            }
        }

        self.tip = new_tip;
        let new_end = self.active_end_exclusive();
        let activate_from = old_end.max(new_tip);
        if new_end > activate_from {
            self.activate_range(activate_from, new_end);
        }
    }

    /// Run one scheduling tick: reap hard timeouts, hedge a stalled frontier if eligible,
    /// place needed heights by ETA against the validation horizon, issue 30 s slow-peer tail
    /// probes, and rotate the slowest temporary helper peer every 60 s.
    pub fn on_tick(&mut self, now_ms: u64) -> Vec<SchedulerAction> {
        let mut actions = Vec::new();
        if self.is_complete() || self.peers.is_empty() {
            return actions;
        }

        // 1. Reap hard timeouts on any in-flight owners.
        self.reap_hard_timeouts(now_ms);

        // 2. Frontier scheduling + frontier-only hedge.
        let mut frontier_hedge_action: Option<SchedulerAction> = None;
        let mut batch_by_peer: BTreeMap<PeerId, Vec<u64>> = BTreeMap::new();

        let frontier = self.frontier_height();
        if let Some(fh) = frontier {
            let idx = (fh as usize) & RING_MASK;
            match self.slots[idx].state {
                SlotState::Needed => {
                    let sz = self.slots[idx].est_bytes;
                    if let Some(best_peer) = self.best_peer_for_frontier(sz, None) {
                        self.assign_slot(idx, best_peer, false, now_ms);
                        batch_by_peer.entry(best_peer).or_default().push(fh);
                    }
                }
                SlotState::InFlight
                    if self.config.hedge_enabled && self.slots[idx].owner_count() == 1 =>
                {
                    if let Some(hedge_peer) = self.try_pick_frontier_hedge(idx, now_ms) {
                        self.assign_slot(idx, hedge_peer, true, now_ms);
                        frontier_hedge_action = Some(SchedulerAction::SendGetData {
                            peer: hedge_peer,
                            heights: vec![fh],
                            is_hedge: true,
                        });
                    }
                }
                _ => {}
            }
        }

        // 3. ETA placement for ahead `Needed` heights (`h > frontier`).
        let start_ahead = frontier.map_or(self.tip, |fh| fh.saturating_add(1));
        let end = self.active_end_exclusive();
        for h in start_ahead..end {
            let idx = (h as usize) & RING_MASK;
            if self.slots[idx].height != h || self.slots[idx].state != SlotState::Needed {
                continue;
            }
            let sz = self.slots[idx].est_bytes;
            if self.global_inflight_bytes.saturating_add(u64::from(sz)) > self.global_inflight_cap {
                break;
            }
            if self
                .global_inflight_bytes
                .saturating_add(self.received_ahead_bytes)
                .saturating_add(u64::from(sz))
                > self.ahead_bytes_cap
            {
                break;
            }
            let horizon_ms = self.need_horizon_ms(h);
            if let Some(peer) = self.pick_peer_for_ahead(sz, horizon_ms) {
                self.assign_slot(idx, peer, false, now_ms);
                batch_by_peer.entry(peer).or_default().push(h);
            } else {
                // No peer has pipeline headroom or fits the horizon at this height;
                // a farther height has a larger horizon, so keep scanning only if some
                // peer still has pipeline headroom!
                let peer_byte_cap = self.effective_peer_inflight_cap();
                let peer_block_cap = self.effective_peer_block_cap();
                if !self
                    .peers
                    .values()
                    .any(|p| p.has_pipeline_headroom(sz, peer_byte_cap, peer_block_cap))
                {
                    break;
                }
            }
        }

        // 4. Slow permanent peer tail probe (1 block every 30 s so recovered peers re-enter).
        self.schedule_slow_peer_tail_probes(start_ahead, end, now_ms, &mut batch_by_peer);

        // Emit frontier hedge first (highest latency priority), then batched GetData per peer.
        if let Some(act) = frontier_hedge_action {
            actions.push(act);
        }
        for (peer, heights) in batch_by_peer {
            for chunk in heights.chunks(GETDATA_BATCH_MAX) {
                actions.push(SchedulerAction::SendGetData {
                    peer,
                    heights: chunk.to_vec(),
                    is_hedge: false,
                });
            }
        }

        // 5. Periodic goodput rotation of temporary `BlockRelayOnly` helpers.
        if let Some(slow_helper) = self.maybe_pick_helper_to_rotate(frontier, now_ms) {
            actions.push(SchedulerAction::RotateHelperPeer { peer: slow_helper });
        }

        actions
    }

    /// Check all 7 TLA+ safety invariants (intended for tests and simulation).
    #[cfg(test)]
    pub fn check_invariants(&self) {
        let mut peer_bytes: HashMap<PeerId, u64> = HashMap::new();
        let mut peer_blocks: HashMap<PeerId, u32> = HashMap::new();
        let mut sum_global_inflight: u64 = 0;
        let mut sum_received_ahead: u64 = 0;

        for slot in self.slots.iter() {
            // Invariant 1 (OwnerBound) & Invariant 2 (StateConsistency)
            let oc = slot.owner_count();
            assert!(oc <= 2, "OwnerBound violated: oc={oc}");
            if oc == 2 {
                let a = slot.owners[0].expect("owner 0");
                let b = slot.owners[1].expect("owner 1");
                assert_ne!(
                    a.peer, b.peer,
                    "OwnerBound violated: duplicate peer {:?} on h={}",
                    a.peer, slot.height
                );
            }
            match slot.state {
                SlotState::InFlight => {
                    assert!(
                        oc >= 1,
                        "StateConsistency violated: InFlight with 0 owners at h={}",
                        slot.height
                    );
                    assert!(!slot.delivered_once);
                }
                SlotState::Empty | SlotState::Needed => {
                    assert_eq!(
                        oc, 0,
                        "StateConsistency violated: {:?} has owners at h={}",
                        slot.state, slot.height
                    );
                }
                SlotState::Received | SlotState::Stored => {
                    assert_eq!(
                        oc, 0,
                        "StateConsistency violated: {:?} has owners at h={}",
                        slot.state, slot.height
                    );
                    assert!(slot.delivered_once);
                    sum_received_ahead += u64::from(slot.received_bytes);
                }
            }

            for owner in slot.owners.iter().flatten() {
                assert!(
                    self.peers.contains_key(&owner.peer),
                    "DisconnectSafety violated: dangling owner {:?} on h={}",
                    owner.peer,
                    slot.height
                );
                *peer_bytes.entry(owner.peer).or_insert(0) += u64::from(owner.est_bytes);
                *peer_blocks.entry(owner.peer).or_insert(0) += 1;
                sum_global_inflight += u64::from(owner.est_bytes);
            }
        }

        // Invariant 3 (ByteAccounting)
        assert_eq!(
            self.global_inflight_bytes, sum_global_inflight,
            "ByteAccounting violated: global_inflight_bytes drift"
        );
        assert_eq!(
            self.received_ahead_bytes, sum_received_ahead,
            "ByteAccounting violated: received_ahead_bytes drift"
        );
        let invariant_byte_cap = self
            .global_inflight_cap
            .max(self.config.global_inflight_cap)
            .max(MAX_PEER_INFLIGHT_BYTES);
        let invariant_block_cap = MAX_PEER_INFLIGHT_BLOCKS.max(256);
        for (&pid, pm) in &self.peers {
            let expected_b = peer_bytes.get(&pid).copied().unwrap_or(0);
            let expected_n = peer_blocks.get(&pid).copied().unwrap_or(0);
            assert_eq!(
                pm.inflight_bytes, expected_b,
                "ByteAccounting violated for peer {pid:?}"
            );
            assert_eq!(
                pm.inflight_blocks, expected_n,
                "BlockAccounting violated for peer {pid:?}"
            );
            assert!(
                pm.inflight_bytes <= invariant_byte_cap,
                "Per-peer byte cap exceeded for {pid:?}: {} > {invariant_byte_cap}",
                pm.inflight_bytes
            );
            assert!(
                pm.inflight_blocks <= invariant_block_cap,
                "Per-peer block cap exceeded for {pid:?}: {} > {invariant_block_cap}",
                pm.inflight_blocks
            );
        }

        // Invariant 5 (HedgeByteBudget)
        let allowed_hedge_bytes = self.allowed_hedge_bytes();
        assert!(
            self.stats.hedged_bytes_issued <= allowed_hedge_bytes,
            "HedgeByteBudget violated: issued={} > allowed={}",
            self.stats.hedged_bytes_issued,
            allowed_hedge_bytes
        );
    }

    // ─── Internal helpers ────────────────────────────────────────────────────

    #[inline]
    fn active_end_exclusive(&self) -> u64 {
        if self.tip > self.target_height {
            return self.tip;
        }
        let target_excl = self.target_height.saturating_add(1);
        self.tip
            .saturating_add(self.active_window as u64)
            .min(target_excl)
    }

    #[inline]
    fn in_active_window(&self, height: u64) -> bool {
        height >= self.tip && height < self.active_end_exclusive()
    }

    fn activate_range(&mut self, from: u64, to_excl: u64) {
        for h in from..to_excl {
            let idx = (h as usize) & RING_MASK;
            if self.slots[idx].state == SlotState::Empty {
                let est = self.estimate_block_bytes(h);
                self.slots[idx] = HeightSlot {
                    height: h,
                    state: SlotState::Needed,
                    est_bytes: est,
                    received_bytes: 0,
                    owners: [None, None],
                    delivered_once: false,
                };
            }
        }
    }

    #[inline]
    fn era_block_bytes(height: u64) -> u32 {
        if height < 200_000 {
            64 * 1024
        } else if height < 350_000 {
            384 * 1024
        } else if height < 480_000 {
            900 * 1024
        } else if height < 780_000 {
            1_350_000
        } else {
            1_750_000
        }
    }

    #[inline]
    fn estimate_block_bytes(&self, height: u64) -> u32 {
        let est = if self.valid_blocks_received >= 4 {
            self.ewma_block_bytes
        } else if self.valid_blocks_received > 0 {
            0.7 * self.ewma_block_bytes + 0.3 * (Self::era_block_bytes(height) as f64)
        } else {
            Self::era_block_bytes(height) as f64
        };
        est.clamp(4_096.0, 4_000_000.0) as u32
    }

    #[inline]
    fn need_horizon_ms(&self, height: u64) -> f64 {
        let delta = height.saturating_sub(self.tip) as f64;
        (delta / self.validation_bps.max(1.0)) * 1000.0
    }

    #[inline]
    fn allowed_hedge_bytes(&self) -> u64 {
        let steady = (self.stats.valid_bytes_received as f64
            * self.config.hedge_rate_fraction.clamp(0.0, 1.0)) as u64;
        steady.saturating_add(self.config.hedge_burst_bytes)
    }

    fn clear_slot_owners(&mut self, idx: usize) {
        let owners = self.slots[idx].owners;
        self.slots[idx].owners = [None, None];
        for owner in owners.into_iter().flatten() {
            self.global_inflight_bytes = self
                .global_inflight_bytes
                .saturating_sub(u64::from(owner.est_bytes));
            if let Some(pm) = self.peers.get_mut(&owner.peer) {
                pm.inflight_bytes = pm.inflight_bytes.saturating_sub(u64::from(owner.est_bytes));
                pm.inflight_blocks = pm.inflight_blocks.saturating_sub(1);
            }
        }
    }

    fn assign_slot(&mut self, idx: usize, peer: PeerId, is_hedge: bool, now_ms: u64) {
        let sz = self.slots[idx].est_bytes;
        let expected_arrival_ms = {
            let pm = self.peers.get_mut(&peer).expect("assigned peer must exist");
            let eta_ms = pm.eta_ms(sz).ceil() as u64;
            if pm.inflight_blocks == 0 {
                pm.last_activity_ms = now_ms;
            }
            pm.inflight_bytes = pm.inflight_bytes.saturating_add(u64::from(sz));
            pm.inflight_blocks = pm.inflight_blocks.saturating_add(1);
            now_ms.saturating_add(eta_ms.max(1))
        };
        let owner = InFlightOwner {
            peer,
            assigned_ms: now_ms,
            expected_arrival_ms,
            est_bytes: sz,
            is_hedge,
        };
        let added = self.slots[idx].add_owner(owner);
        debug_assert!(added, "assign_slot called on slot with 2 owners");
        self.slots[idx].state = SlotState::InFlight;
        self.global_inflight_bytes = self.global_inflight_bytes.saturating_add(u64::from(sz));
        if is_hedge {
            self.stats.hedged_requests_issued += 1;
            self.stats.hedged_bytes_issued =
                self.stats.hedged_bytes_issued.saturating_add(u64::from(sz));
        }
    }

    fn best_peer_for_frontier(&self, est_bytes: u32, exclude: Option<PeerId>) -> Option<PeerId> {
        let peer_byte_cap = self.effective_peer_inflight_cap();
        let peer_block_cap = self.effective_peer_block_cap();
        self.peers
            .values()
            .filter(|p| {
                Some(p.id) != exclude
                    && p.has_hard_headroom(est_bytes, peer_byte_cap, peer_block_cap)
            })
            .min_by(|a, b| {
                a.eta_ms(est_bytes)
                    .total_cmp(&b.eta_ms(est_bytes))
                    .then_with(|| a.id.cmp(&b.id))
            })
            .map(|p| p.id)
    }

    /// Five-condition frontier hedge gate:
    /// 1. Caller guarantees `idx` is the frontier (`h == lowest non-received height`) and has 1 owner.
    /// 2. `now_ms >= incumbent.expected_arrival_ms + max(2 * incumbent.rtt_ms, stall_margin_floor_ms)`.
    /// 3. Candidate `q != incumbent.peer` has hard peer headroom and `ETA(q, sz) < remaining_eta(inc)`.
    /// 4. Duplicate byte budget (`5% * valid_bytes + 8 MiB burst`) covers `sz`.
    fn try_pick_frontier_hedge(&mut self, idx: usize, now_ms: u64) -> Option<PeerId> {
        let inc = self.slots[idx].first_owner()?;
        let sz = self.slots[idx].est_bytes;
        let inc_peer = self.peers.get(&inc.peer)?;

        let stall_margin_ms =
            (2.0 * inc_peer.rtt_ms).max(self.config.stall_margin_floor_ms as f64) as u64;
        // On a TCP FIFO stream, if the incumbent just delivered an *earlier*-assigned block
        // (`last_delivery_assigned_ms <= inc.assigned_ms`), the peer has un-stalled and is now
        // transmitting the queued blocks behind it — do not cascade false hedges while the
        // pipe is actively draining. If the peer delivered a *later*-assigned block instead
        // (skipping/withholding `inc`), grant zero grace.
        let single_tx_ms =
            ((f64::from(sz) / inc_peer.rate_bps.max(MIN_RATE_BPS)) * 1000.0).ceil() as u64;
        let effective_expected_ms = if inc_peer.last_delivery_ms > inc.assigned_ms
            && inc_peer.last_delivery_assigned_ms <= inc.assigned_ms
        {
            inc.expected_arrival_ms
                .max(inc_peer.last_delivery_ms.saturating_add(single_tx_ms))
        } else {
            inc.expected_arrival_ms
        };
        if now_ms < effective_expected_ms.saturating_add(stall_margin_ms) {
            return None;
        }

        // Duplicate-byte budget check (5% steady-state + 8 MiB burst), bounded against
        // both issued hedge bytes and real duplicate wire bytes observed so far.
        let used_dup_bytes = self
            .stats
            .hedged_bytes_issued
            .max(self.stats.duplicate_bytes_received);
        if used_dup_bytes.saturating_add(u64::from(sz)) > self.allowed_hedge_bytes() {
            self.stats.hedge_budget_rejections += 1;
            return None;
        }

        // Once the incumbent has missed its effective expected arrival + stall margin, model
        // its remaining wait as `overdue + max(expected_dur, fresh_tx)` so healthy pipelined
        // peers beat a stalled incumbent while genuinely slow peers are still rejected.
        let overdue_ms = now_ms.saturating_sub(effective_expected_ms) as f64;
        let expected_dur_ms = inc.expected_arrival_ms.saturating_sub(inc.assigned_ms) as f64;
        let fresh_tx_ms = inc_peer.rtt_ms + (single_tx_ms as f64);
        let inc_remaining_eta_ms = overdue_ms + expected_dur_ms.max(fresh_tx_ms);

        let candidate = self.best_peer_for_frontier(sz, Some(inc.peer))?;
        let cand_eta_ms = self.peers.get(&candidate)?.eta_ms(sz);
        if cand_eta_ms < inc_remaining_eta_ms {
            Some(candidate)
        } else {
            None
        }
    }

    /// Pick the best peer for an ahead height `h > frontier`:
    /// strictly require `ETA(p, sz) <= horizon_ms` so slow peers never grab near-frontier
    /// blocks. Only the single globally fastest peer (across ALL connected peers, not just
    /// peers with spare headroom) may exceed `horizon_ms` when validation temporarily outruns
    /// every peer's modeled rate.
    fn pick_peer_for_ahead(&self, est_bytes: u32, horizon_ms: f64) -> Option<PeerId> {
        let peer_byte_cap = self.effective_peer_inflight_cap();
        let peer_block_cap = self.effective_peer_block_cap();
        let mut best_fit: Option<(PeerId, f64)> = None;
        let mut fastest_with_headroom: Option<(PeerId, f64)> = None;

        for p in self.peers.values() {
            if !p.has_pipeline_headroom(est_bytes, peer_byte_cap, peer_block_cap) {
                continue;
            }
            let eta = p.eta_ms(est_bytes);
            if eta <= horizon_ms {
                match best_fit {
                    None => best_fit = Some((p.id, eta)),
                    Some((bid, beta)) if eta < beta || (eta == beta && p.id < bid) => {
                        best_fit = Some((p.id, eta));
                    }
                    _ => {}
                }
            }
            match fastest_with_headroom {
                None => fastest_with_headroom = Some((p.id, eta)),
                Some((fid, feta)) if eta < feta || (eta == feta && p.id < fid) => {
                    fastest_with_headroom = Some((p.id, eta));
                }
                _ => {}
            }
        }

        if let Some((pid, _)) = best_fit {
            return Some(pid);
        }

        // Only allow the globally fastest peer (by base single-block ETA = rtt + sz/rate)
        // to exceed the need horizon so slow peers can never inherit near-tip work when
        // fast peers hit their 128-block / 64 MiB pipeline ceiling.
        let (fastest_id, _) = fastest_with_headroom?;
        let base_eta = |p: &PeerModel| {
            p.rtt_ms + (f64::from(est_bytes) / p.rate_bps.max(MIN_RATE_BPS)) * 1000.0
        };
        let globally_fastest = self
            .peers
            .values()
            .min_by(|a, b| {
                base_eta(a)
                    .total_cmp(&base_eta(b))
                    .then_with(|| a.id.cmp(&b.id))
            })
            .map(|p| p.id);
        if globally_fastest == Some(fastest_id) {
            Some(fastest_id)
        } else {
            None
        }
    }

    /// Give each idle slow permanent peer at most one tail-probe block every 30 s so if its
    /// throughput improves it re-enters normal ETA placement without ever being dropped.
    fn schedule_slow_peer_tail_probes(
        &mut self,
        start_ahead: u64,
        end: u64,
        now_ms: u64,
        batch_by_peer: &mut BTreeMap<PeerId, Vec<u64>>,
    ) {
        if start_ahead >= end {
            return;
        }
        let mut eligible_slow: Vec<PeerId> = self
            .peers
            .values()
            .filter(|p| {
                p.role == PeerRole::Permanent
                    && p.inflight_blocks == 0
                    && now_ms.saturating_sub(p.last_tail_probe_ms)
                        >= SLOW_PEER_TAIL_PROBE_INTERVAL_MS
                    && now_ms.saturating_sub(p.last_delivery_ms) >= SLOW_PEER_TAIL_PROBE_INTERVAL_MS
            })
            .map(|p| p.id)
            .collect();
        if eligible_slow.is_empty() {
            return;
        }
        eligible_slow.sort_unstable();

        // Pick from the far tail of the window (`end - 1` downward) so tail probes never
        // threaten the frontier.
        let mut cursor = end;
        for pid in eligible_slow {
            while cursor > start_ahead {
                cursor -= 1;
                let idx = (cursor as usize) & RING_MASK;
                if self.slots[idx].height == cursor && self.slots[idx].state == SlotState::Needed {
                    let sz = self.slots[idx].est_bytes;
                    if self.global_inflight_bytes.saturating_add(u64::from(sz))
                        > self.global_inflight_cap
                        || self
                            .global_inflight_bytes
                            .saturating_add(self.received_ahead_bytes)
                            .saturating_add(u64::from(sz))
                            > self.ahead_bytes_cap
                    {
                        return;
                    }
                    self.assign_slot(idx, pid, false, now_ms);
                    if let Some(pm) = self.peers.get_mut(&pid) {
                        pm.last_tail_probe_ms = now_ms;
                    }
                    self.stats.tail_probes_issued += 1;
                    batch_by_peer.entry(pid).or_default().push(cursor);
                    break;
                }
            }
        }
    }

    fn reap_hard_timeouts(&mut self, now_ms: u64) {
        let frontier = self.frontier_height();
        let end = self.active_end_exclusive();
        let mut penalized_peers: Vec<PeerId> = Vec::new();
        for h in self.tip..end {
            let idx = (h as usize) & RING_MASK;
            if self.slots[idx].height != h || self.slots[idx].state != SlotState::InFlight {
                continue;
            }
            let is_frontier = frontier == Some(h);
            let floor_ms = if is_frontier {
                FRONTIER_HARD_TIMEOUT_FLOOR_MS
            } else {
                AHEAD_HARD_TIMEOUT_FLOOR_MS
            };

            let owners = self.slots[idx].owners;
            for owner in owners.into_iter().flatten() {
                let expected_dur = owner.expected_arrival_ms.saturating_sub(owner.assigned_ms);
                let timeout_ms = expected_dur.saturating_mul(4).max(floor_ms);
                if now_ms.saturating_sub(owner.assigned_ms) >= timeout_ms
                    && let Some(removed) = self.slots[idx].remove_owner(owner.peer)
                {
                    self.global_inflight_bytes = self
                        .global_inflight_bytes
                        .saturating_sub(u64::from(removed.est_bytes));
                    if let Some(pm) = self.peers.get_mut(&removed.peer) {
                        pm.inflight_bytes = pm
                            .inflight_bytes
                            .saturating_sub(u64::from(removed.est_bytes));
                        pm.inflight_blocks = pm.inflight_blocks.saturating_sub(1);
                        if !penalized_peers.contains(&removed.peer) {
                            pm.rate_bps = (pm.rate_bps * 0.5).max(MIN_RATE_BPS);
                            pm.rtt_ms = (pm.rtt_ms * 1.5).min(5_000.0);
                            penalized_peers.push(removed.peer);
                        }
                        if is_frontier {
                            pm.frontier_timeouts = pm.frontier_timeouts.saturating_add(1);
                        }
                    }
                    self.stats.hard_timeouts += 1;
                }
            }

            if self.slots[idx].owner_count() == 0 {
                self.slots[idx].state = SlotState::Needed;
            }
        }
    }

    fn update_peer_delivery(
        pm: &mut PeerModel,
        owner: InFlightOwner,
        actual_bytes: u32,
        was_single_inflight: bool,
        now_ms: u64,
    ) {
        let elapsed_since_activity_ms = now_ms.saturating_sub(pm.last_activity_ms).max(1);
        let total_block_ms = now_ms.saturating_sub(owner.assigned_ms).max(1);

        // Update RTT on unpipelined / first-block replies where wire queueing is minimal.
        if was_single_inflight {
            let est_tx_ms = (f64::from(actual_bytes) / pm.rate_bps.max(MIN_RATE_BPS)) * 1000.0;
            let sample_rtt = ((total_block_ms as f64) - est_tx_ms).clamp(5.0, 5_000.0);
            pm.rtt_ms = 0.8 * pm.rtt_ms + 0.2 * sample_rtt;
        }

        // Update sustained delivery rate from inter-arrival window while pipe is active.
        // An unpipelined tiny block (< 64 KiB) is RTT-dominated (e.g. 350 B / 160 ms = 2 KB/s),
        // not bandwidth-limited: allow it to raise the estimate if faster, never collapse it.
        let raw_sample_rate =
            (f64::from(actual_bytes) / (elapsed_since_activity_ms as f64 / 1000.0))
                .clamp(MIN_RATE_BPS, MAX_RATE_BPS);
        let sample_rate = if was_single_inflight && actual_bytes < SMALL_UNPIPELINED_BLOCK_BYTES {
            raw_sample_rate.max(pm.rate_bps)
        } else {
            raw_sample_rate
        };
        if pm.has_rate_sample {
            pm.rate_bps =
                (0.75 * pm.rate_bps + 0.25 * sample_rate).clamp(MIN_RATE_BPS, MAX_RATE_BPS);
        } else if !(was_single_inflight && actual_bytes < SMALL_UNPIPELINED_BLOCK_BYTES) {
            pm.rate_bps = sample_rate;
            pm.has_rate_sample = true;
        } else {
            pm.rate_bps = sample_rate;
        }

        pm.last_activity_ms = now_ms;
        pm.last_delivery_ms = now_ms;
        pm.last_delivery_assigned_ms = owner.assigned_ms;
        pm.total_delivered_bytes = pm
            .total_delivered_bytes
            .saturating_add(u64::from(actual_bytes));
        pm.goodput_window_bytes = pm
            .goodput_window_bytes
            .saturating_add(u64::from(actual_bytes));
    }

    fn maybe_pick_helper_to_rotate(
        &mut self,
        frontier: Option<u64>,
        now_ms: u64,
    ) -> Option<PeerId> {
        if self.config.max_temporary_helpers == 0
            || now_ms.saturating_sub(self.last_helper_rotate_ms)
                < self.config.helper_rotate_interval_ms
        {
            return None;
        }
        self.last_helper_rotate_ms = now_ms;

        let helpers: Vec<&PeerModel> = self
            .peers
            .values()
            .filter(|p| p.role == PeerRole::TemporaryHelper)
            .collect();
        if helpers.len() < self.config.max_temporary_helpers {
            return None;
        }

        // Do not rotate the sole owner of the current frontier height.
        let sole_frontier_owner = frontier.and_then(|fh| {
            let slot = &self.slots[(fh as usize) & RING_MASK];
            if slot.height == fh && slot.owner_count() == 1 {
                slot.first_owner().map(|o| o.peer)
            } else {
                None
            }
        });

        let victim = helpers
            .into_iter()
            .filter(|p| {
                now_ms.saturating_sub(p.connected_at_ms) >= self.config.helper_min_tenure_ms
                    && Some(p.id) != sole_frontier_owner
            })
            .min_by(|a, b| {
                a.goodput_bps(now_ms)
                    .total_cmp(&b.goodput_bps(now_ms))
                    .then_with(|| a.id.cmp(&b.id))
            })
            .map(|p| p.id);

        // Reset goodput measurement windows for the next rotation interval.
        for p in self.peers.values_mut() {
            if p.role == PeerRole::TemporaryHelper {
                p.goodput_window_bytes = 0;
                p.goodput_window_start_ms = now_ms;
            }
        }

        if victim.is_some() {
            self.stats.helper_rotations += 1;
        }
        victim
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cmp::Reverse;
    use std::collections::BinaryHeap;

    #[test]
    fn frontier_only_hedge_enforces_all_five_gates_and_single_delivery() {
        let mut sched = FrontierScheduler::new(1, 500, FrontierConfig::default(), 0);
        sched.on_peer_connected(PeerId(1), PeerRole::Permanent, Some(50.0), 0);
        sched.on_peer_connected(PeerId(2), PeerRole::Permanent, Some(50.0), 0);
        // Make peer 1 slightly faster initially so it gets frontier h=1.
        sched.peers.get_mut(&PeerId(1)).unwrap().rate_bps = 10.0 * 1024.0 * 1024.0;
        sched.peers.get_mut(&PeerId(2)).unwrap().rate_bps = 8.0 * 1024.0 * 1024.0;

        let actions = sched.on_tick(0);
        assert!(!actions.is_empty());
        assert_eq!(sched.slot_state(1), SlotState::InFlight);
        assert_eq!(sched.slot_owner_count(1), 1);
        let inc = sched.slots[1 & RING_MASK].first_owner().unwrap();
        assert_eq!(inc.peer, PeerId(1));

        // Gate 2: before expected_arrival + 500 ms floor, NO hedge fires!
        let before_margin = inc.expected_arrival_ms + 499;
        let acts_early = sched.on_tick(before_margin);
        assert!(
            !acts_early
                .iter()
                .any(|a| matches!(a, SchedulerAction::SendGetData { is_hedge: true, .. })),
            "must not hedge before stall margin elapses"
        );
        assert_eq!(sched.slot_owner_count(1), 1);

        // Gate 3: if peer 2's ETA is WORSE than incumbent's remaining ETA, NO hedge fires!
        sched.peers.get_mut(&PeerId(2)).unwrap().rate_bps = 20.0 * 1024.0; // 20 KB/s -> ETA >> 500 ms
        let at_margin = inc.expected_arrival_ms + 500;
        let acts_slow_cand = sched.on_tick(at_margin);
        assert!(
            !acts_slow_cand
                .iter()
                .any(|a| matches!(a, SchedulerAction::SendGetData { is_hedge: true, .. })),
            "must not hedge onto a peer slower than incumbent remaining ETA"
        );
        assert_eq!(sched.slot_owner_count(1), 1);

        // Restore peer 2 speed -> hedge fires strictly on frontier h=1 (NOT on any h > 1).
        sched.peers.get_mut(&PeerId(2)).unwrap().rate_bps = 12.0 * 1024.0 * 1024.0;
        sched.peers.get_mut(&PeerId(2)).unwrap().inflight_bytes = 0;
        sched.peers.get_mut(&PeerId(2)).unwrap().inflight_blocks = 0;
        // Cleanly clear peer 2's ahead slots by disconnecting & reconnecting peer 2.
        sched.on_peer_disconnected(PeerId(2), at_margin);
        sched.on_peer_connected(PeerId(2), PeerRole::Permanent, Some(30.0), at_margin);
        sched.peers.get_mut(&PeerId(2)).unwrap().rate_bps = 12.0 * 1024.0 * 1024.0;

        let acts_hedge = sched.on_tick(at_margin + 1);
        let hedges: Vec<_> = acts_hedge
            .iter()
            .filter_map(|a| match a {
                SchedulerAction::SendGetData {
                    peer,
                    heights,
                    is_hedge: true,
                } => Some((*peer, heights.clone())),
                _ => None,
            })
            .collect();
        assert_eq!(hedges, vec![(PeerId(2), vec![1])]);
        assert_eq!(sched.slot_owner_count(1), 2);
        // No non-frontier height may have 2 owners!
        for h in 2..=500 {
            assert!(sched.slot_owner_count(h) <= 1, "non-frontier h={h} hedged");
        }
        sched.check_invariants();

        // Single-delivery invariant: peer 2 wins the hedge; peer 1 arrives later as DropDuplicate.
        let win = sched.on_block_received(PeerId(2), 1, 64_000, at_margin + 60);
        assert_eq!(
            win,
            BlockReceiptOutcome::DeliverToFeeder {
                height: 1,
                was_hedged: true,
                won_hedge: true,
            }
        );
        let lose = sched.on_block_received(PeerId(1), 1, 64_000, at_margin + 400);
        assert_eq!(
            lose,
            BlockReceiptOutcome::DropDuplicate {
                height: 1,
                bytes: 64_000,
            }
        );
        assert_eq!(sched.stats().hedge_wins, 1);
        assert_eq!(sched.stats().hedge_losses, 0);
        sched.check_invariants();
    }

    #[test]
    fn hedge_byte_budget_caps_duplicates_at_5pct_plus_burst() {
        let cfg = FrontierConfig {
            hedge_burst_bytes: 128 * 1024, // small burst (128 KiB) to test cap cleanly
            hedge_rate_fraction: 0.05,
            ..Default::default()
        };
        let mut sched = FrontierScheduler::new(1, 200, cfg, 0);
        sched.on_peer_connected(PeerId(1), PeerRole::Permanent, Some(20.0), 0);
        sched.on_peer_connected(PeerId(2), PeerRole::Permanent, Some(20.0), 0);
        sched.peers.get_mut(&PeerId(1)).unwrap().rate_bps = 10.0 * 1024.0 * 1024.0;
        sched.peers.get_mut(&PeerId(2)).unwrap().rate_bps = 8.0 * 1024.0 * 1024.0;

        // First two frontier stalls (64 KiB each = 128 KiB) consume the burst.
        let mut t = 0u64;
        for h in 1..=3u64 {
            // Reset peer 2 before each tick so it always has fresh headroom and fast rate.
            sched.on_peer_disconnected(PeerId(2), t);
            sched.on_peer_connected(PeerId(2), PeerRole::Permanent, Some(20.0), t);
            sched.peers.get_mut(&PeerId(2)).unwrap().rate_bps = 15.0 * 1024.0 * 1024.0;
            sched.on_tick(t);
            let inc = sched.slots[(h as usize) & RING_MASK].first_owner().unwrap();
            let other = if inc.peer == PeerId(1) {
                PeerId(2)
            } else {
                PeerId(1)
            };
            let hedge_t = inc.expected_arrival_ms + 600;
            // Ensure `other` has clean headroom for the hedge check.
            sched.on_peer_disconnected(other, hedge_t);
            sched.on_peer_connected(other, PeerRole::Permanent, Some(20.0), hedge_t);
            sched.peers.get_mut(&other).unwrap().rate_bps = 15.0 * 1024.0 * 1024.0;
            let acts = sched.on_tick(hedge_t);
            let hedged = acts
                .iter()
                .any(|a| matches!(a, SchedulerAction::SendGetData { is_hedge: true, .. }));
            if h <= 2 {
                assert!(hedged, "h={h} should fit inside 128 KiB burst");
            } else {
                assert!(
                    !hedged,
                    "h={h} must be rejected once 5% + burst budget is full"
                );
                assert!(sched.stats().hedge_budget_rejections >= 1);
            }
            // Complete h via mark_stored (zero valid_bytes refill) and advance tip.
            sched.mark_stored(h, 1024);
            sched.on_tip_advanced(h + 1, hedge_t + 10);
            sched.check_invariants();
            t = hedge_t + 20;
        }
    }

    #[test]
    fn slow_permanent_peer_never_dropped_and_gets_30s_tail_probes() {
        let cfg = FrontierConfig {
            hedge_enabled: false,
            ..Default::default()
        };
        let mut sched = FrontierScheduler::new(1, 500, cfg, 0);
        sched.set_validation_bps(500.0); // tight horizon (~1s for 500 blocks)
        sched.on_peer_connected(PeerId(1), PeerRole::Permanent, Some(20.0), 0);
        sched.on_peer_connected(PeerId(2), PeerRole::Permanent, Some(500.0), 0);
        sched.peers.get_mut(&PeerId(1)).unwrap().rate_bps = 25.0 * 1024.0 * 1024.0;
        sched.peers.get_mut(&PeerId(2)).unwrap().rate_bps = 20.0 * 1024.0; // 20 KB/s (ETA ~3.7s > horizon)

        // At t=0, peer 2's ETA (~3.7s) exceeds horizon for every height 1..=500 -> gets 0 blocks.
        let acts0 = sched.on_tick(0);
        assert!(
            !acts0.iter().any(|a| matches!(
                a,
                SchedulerAction::SendGetData {
                    peer: PeerId(2),
                    ..
                }
            )),
            "slow peer must not grab near-tip blocks when ETA exceeds horizon"
        );
        assert!(sched.peer(PeerId(2)).is_some());

        // Keep Peer 1 healthy (deliver h=1 at t=10s) while Peer 2 sits idle for 30s.
        let _ = sched.on_block_received(PeerId(1), 1, 64 * 1024, 10_000);
        sched.on_tip_advanced(2, 10_000);
        sched.peers.get_mut(&PeerId(1)).unwrap().rate_bps = 25.0 * 1024.0 * 1024.0;
        let _ = sched.on_tick(20_000);

        // At t=30_000 ms, slow permanent peer gets exactly 1 tail probe from the far end of the window!
        let acts30 = sched.on_tick(30_000);
        let p2_heights: Vec<u64> = acts30
            .iter()
            .filter_map(|a| match a {
                SchedulerAction::SendGetData {
                    peer: PeerId(2),
                    heights,
                    ..
                } => Some(heights.clone()),
                _ => None,
            })
            .flatten()
            .collect();
        assert_eq!(p2_heights.len(), 1);
        assert_eq!(
            p2_heights[0], 500,
            "tail probe must come from far end of window"
        );
        assert_eq!(sched.stats().tail_probes_issued, 1);
        sched.check_invariants();
    }

    #[test]
    fn fifo_cascade_guard_prevents_false_hedges_but_still_hedges_skipped_frontier() {
        let mut sched = FrontierScheduler::new(500_000, 500_200, FrontierConfig::default(), 0);
        sched.on_peer_connected(PeerId(1), PeerRole::Permanent, Some(30.0), 0);
        sched.on_peer_connected(PeerId(2), PeerRole::Permanent, Some(30.0), 0);
        sched.peers.get_mut(&PeerId(1)).unwrap().rate_bps = 10.0 * 1024.0 * 1024.0;
        sched.peers.get_mut(&PeerId(2)).unwrap().rate_bps = 10.0 * 1024.0 * 1024.0;

        // Assign h=500_000 at t=0 and h=500_001 at t=10 both to Peer 1.
        let idx0 = (500_000usize) & RING_MASK;
        let idx1 = (500_001usize) & RING_MASK;
        sched.assign_slot(idx0, PeerId(1), false, 0);
        sched.assign_slot(idx1, PeerId(1), false, 10);

        // Peer 1 stalls on h=500_000, then finally delivers it at t=4_000 ms.
        let _ = sched.on_block_received(PeerId(1), 500_000, 1_000_000, 4_000);
        sched.on_tip_advanced(500_001, 4_000);
        // Restore fast rate so single_tx_ms ~ 100 ms.
        sched.peers.get_mut(&PeerId(1)).unwrap().rate_bps = 10.0 * 1024.0 * 1024.0;

        // At t=4_050 ms, h=500_001's original expected_arrival_ms (~300ms) is 3.7s in the past,
        // BUT Peer 1 just delivered earlier-assigned h=500_000 at t=4_000 -> NO false cascade hedge!
        assert!(
            sched.try_pick_frontier_hedge(idx1, 4_050).is_none(),
            "active FIFO drain behind earlier stall must not trigger cascade false hedge"
        );

        // If Peer 1 ALSO stalls on h=500_001 after t=4_000, it hedges cleanly at t=4_700 ms.
        assert_eq!(
            sched.try_pick_frontier_hedge(idx1, 4_700),
            Some(PeerId(2)),
            "genuinely stalled next block must still hedge after single_tx + stall_margin"
        );

        // Now test the opposite: Peer 1 skips h=500_001 (assigned at t=10) and delivers a LATER-assigned
        // block h=500_002 (assigned at t=20) at t=4_040 -> ZERO grace, hedge immediately at t=4_050!
        let idx2 = (500_002usize) & RING_MASK;
        sched.assign_slot(idx2, PeerId(1), false, 20);
        let _ = sched.on_block_received(PeerId(1), 500_002, 1_000_000, 4_040);
        sched.peers.get_mut(&PeerId(1)).unwrap().rate_bps = 10.0 * 1024.0 * 1024.0;
        assert_eq!(
            sched.try_pick_frontier_hedge(idx1, 4_050),
            Some(PeerId(2)),
            "peer skipping/withholding older frontier must receive zero FIFO grace"
        );
    }

    #[test]
    fn temporary_helper_rotation_picks_slowest_helper_and_never_touches_permanent_peers() {
        let mut sched = FrontierScheduler::new(1, 500, FrontierConfig::default(), 0);
        // 1 ultra-slow permanent peer + 8 temporary helpers of varying goodput/speed.
        sched.on_peer_connected(PeerId(100), PeerRole::Permanent, Some(500.0), 0);
        for i in 1..=8u64 {
            sched.on_peer_connected(PeerId(i), PeerRole::TemporaryHelper, Some(40.0), 0);
            let p = sched.peers.get_mut(&PeerId(i)).unwrap();
            p.rate_bps = (i as f64) * 2.0 * 1024.0 * 1024.0; // Helper 8 is fastest (takes frontier)
            p.goodput_window_bytes = i * 1_000_000;
        }
        // Helper 1 has lowest goodput (1 MB), Permanent 100 has 0 bytes (must never rotate).
        let acts = sched.on_tick(HELPER_ROTATE_INTERVAL_MS);
        let rotated: Vec<PeerId> = acts
            .iter()
            .filter_map(|a| match a {
                SchedulerAction::RotateHelperPeer { peer } => Some(*peer),
                _ => None,
            })
            .collect();
        assert_eq!(rotated, vec![PeerId(1)]);
        assert_eq!(sched.stats().helper_rotations, 1);
        sched.check_invariants();
    }

    #[test]
    fn disconnect_clears_all_owned_slots_without_leaks() {
        let mut sched = FrontierScheduler::new(1, 200, FrontierConfig::default(), 0);
        sched.on_peer_connected(PeerId(1), PeerRole::Permanent, Some(30.0), 0);
        sched.on_peer_connected(PeerId(2), PeerRole::Permanent, Some(30.0), 0);
        let _ = sched.on_tick(0);
        assert!(sched.global_inflight_bytes() > 0);
        sched.on_peer_disconnected(PeerId(1), 50);
        sched.check_invariants();
        sched.on_peer_disconnected(PeerId(2), 60);
        assert_eq!(sched.global_inflight_bytes(), 0);
        for h in 1..=200 {
            assert_eq!(sched.slot_state(h), SlotState::Needed);
        }
        sched.check_invariants();
    }

    #[test]
    fn request_cancelled_returns_single_slot_to_needed_and_preserves_invariants() {
        let mut sched = FrontierScheduler::new(1, 50, FrontierConfig::default(), 0);
        sched.on_peer_connected(PeerId(1), PeerRole::Permanent, Some(25.0), 0);
        let _ = sched.on_tick(0);
        assert_eq!(sched.slot_state(1), SlotState::InFlight);
        let inflight_before = sched.global_inflight_bytes();
        sched.on_request_cancelled(PeerId(1), 1);
        assert_eq!(sched.slot_state(1), SlotState::Needed);
        assert!(sched.global_inflight_bytes() < inflight_before);
        assert!(sched.peer(PeerId(1)).is_some());
        sched.check_invariants();
    }

    // ─── Deterministic Discrete-Event WAN Simulator ──────────────────────────

    struct Lcg(u64);
    impl Lcg {
        fn next(&mut self) -> u64 {
            self.0 = self
                .0
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            self.0
        }
        fn gen_range(&mut self, n: u64) -> u64 {
            (self.next() >> 16) % n
        }
    }

    #[derive(Clone)]
    struct SimPeer {
        id: PeerId,
        role: PeerRole,
        rtt_ms: u64,
        rate_bps: f64,
        blackhole: bool,
        /// Probability (per 1000) of injecting an R-301-style heavy-tail stall (2.5–6.0 s).
        stall_permille: u64,
        /// Next timestamp at which this peer's wire pipe finishes transmitting queued blocks.
        wire_free_ms: u64,
    }

    #[derive(Debug)]
    struct SimResult {
        total_wall_ms: u64,
        tip_hole_ms: u64,
        stats: SchedulerStats,
        delivered_count: u64,
    }

    fn run_wan_simulation(
        start_height: u64,
        num_blocks: u64,
        block_size: u32,
        val_ms_per_block: u64,
        mut peers: Vec<SimPeer>,
        hedge_enabled: bool,
        seed: u64,
    ) -> SimResult {
        let mut rng = Lcg(seed);
        let cfg = FrontierConfig {
            hedge_enabled,
            ..Default::default()
        };
        let end_height = start_height + num_blocks - 1;
        let mut sched = FrontierScheduler::new(start_height, end_height, cfg, 0);
        sched.set_validation_bps(1000.0 / (val_ms_per_block.max(1) as f64));
        for p in &peers {
            sched.on_peer_connected(p.id, p.role, Some(p.rtt_ms as f64), 0);
        }

        // Priority queue of (arrival_ms, peer_id, height)
        let mut wire_events: BinaryHeap<Reverse<(u64, u64, u64)>> = BinaryHeap::new();
        let mut feeder_ready: std::collections::BTreeSet<u64> = std::collections::BTreeSet::new();
        let mut delivered_count = 0u64;
        let mut next_val_free_ms = 0u64;
        let mut tip_hole_ms = 0u64;
        let mut now_ms = 0u64;

        let mut peer_map: HashMap<PeerId, SimPeer> = peers.drain(..).map(|p| (p.id, p)).collect();

        // Step clock by event or 50 ms scheduler tick until all blocks are validated.
        let max_sim_ms = num_blocks * 1_000 + 600_000;
        while !sched.is_complete() && now_ms < max_sim_ms {
            // Deliver all wire arrivals due <= now_ms.
            while let Some(&Reverse((arr_ms, pid_raw, h))) = wire_events.peek() {
                if arr_ms > now_ms {
                    break;
                }
                wire_events.pop();
                match sched.on_block_received(PeerId(pid_raw), h, block_size, now_ms) {
                    BlockReceiptOutcome::DeliverToFeeder { height, .. } => {
                        let inserted = feeder_ready.insert(height);
                        assert!(inserted, "SingleDelivery violated for h={height}");
                        delivered_count += 1;
                    }
                    BlockReceiptOutcome::DropDuplicate { .. }
                    | BlockReceiptOutcome::OutOfWindow { .. } => {}
                }
            }

            // Advance validation as far as contiguous blocks exist in feeder_ready.
            while feeder_ready.contains(&sched.tip()) && now_ms >= next_val_free_ms {
                let h = sched.tip();
                feeder_ready.remove(&h);
                next_val_free_ms = now_ms + val_ms_per_block;
                sched.on_tip_advanced(h + 1, now_ms);
            }

            // Run scheduler tick and enqueue simulated wire arrivals.
            let actions = sched.on_tick(now_ms);
            for act in actions {
                if let SchedulerAction::SendGetData { peer, heights, .. } = act
                    && let Some(sp) = peer_map.get_mut(&peer)
                {
                    if sp.blackhole {
                        continue;
                    }
                    for h in heights {
                        let start_tx = sp.wire_free_ms.max(now_ms + sp.rtt_ms);
                        let tx_ms = ((f64::from(block_size) / sp.rate_bps) * 1000.0).ceil() as u64;
                        let stall_ms =
                            if sp.stall_permille > 0 && rng.gen_range(1000) < sp.stall_permille {
                                2_500 + rng.gen_range(3_500)
                            } else {
                                0
                            };
                        let arr_ms = start_tx + tx_ms.max(1) + stall_ms;
                        sp.wire_free_ms = arr_ms;
                        wire_events.push(Reverse((arr_ms, peer.0, h)));
                    }
                }
            }
            sched.check_invariants();

            // Advance simulation clock to next wire arrival, validation ready, or 50 ms tick.
            let next_wire = wire_events.peek().map(|Reverse((t, _, _))| *t);
            let mut next_t = now_ms + 50;
            if let Some(wt) = next_wire {
                next_t = next_t.min(wt);
            }
            if feeder_ready.contains(&sched.tip()) && next_val_free_ms > now_ms {
                next_t = next_t.min(next_val_free_ms);
            }
            let step = next_t.saturating_sub(now_ms).max(1);
            // Attribute `tip_hole_ms` whenever validation is free and waiting on `sched.tip()`.
            if !sched.is_complete()
                && !feeder_ready.contains(&sched.tip())
                && now_ms >= next_val_free_ms
            {
                tip_hole_ms += step;
            }
            now_ms += step;
        }

        assert!(
            sched.is_complete(),
            "simulation failed to complete (stuck at tip={})",
            sched.tip()
        );
        sched.check_invariants();

        SimResult {
            total_wall_ms: now_ms,
            tip_hole_ms,
            stats: sched.stats(),
            delivered_count,
        }
    }

    #[test]
    fn wan_sim_heterogeneous_peers_with_blackhole_and_slow_peers_completes_under_5pct_dupes() {
        let peers = vec![
            // 4 fast peers (8–15 MB/s, 35–60 ms RTT)
            SimPeer {
                id: PeerId(1),
                role: PeerRole::Permanent,
                rtt_ms: 35,
                rate_bps: 15e6,
                blackhole: false,
                stall_permille: 0,
                wire_free_ms: 0,
            },
            SimPeer {
                id: PeerId(2),
                role: PeerRole::Permanent,
                rtt_ms: 45,
                rate_bps: 12e6,
                blackhole: false,
                stall_permille: 0,
                wire_free_ms: 0,
            },
            SimPeer {
                id: PeerId(3),
                role: PeerRole::Permanent,
                rtt_ms: 55,
                rate_bps: 10e6,
                blackhole: false,
                stall_permille: 0,
                wire_free_ms: 0,
            },
            SimPeer {
                id: PeerId(4),
                role: PeerRole::Permanent,
                rtt_ms: 60,
                rate_bps: 8e6,
                blackhole: false,
                stall_permille: 0,
                wire_free_ms: 0,
            },
            // 2 very slow permanent peers (100–200 KB/s, 300 ms RTT)
            SimPeer {
                id: PeerId(5),
                role: PeerRole::Permanent,
                rtt_ms: 300,
                rate_bps: 100e3,
                blackhole: false,
                stall_permille: 0,
                wire_free_ms: 0,
            },
            SimPeer {
                id: PeerId(6),
                role: PeerRole::Permanent,
                rtt_ms: 300,
                rate_bps: 200e3,
                blackhole: false,
                stall_permille: 0,
                wire_free_ms: 0,
            },
            // 1 silent blackhole peer (never answers GetData)
            SimPeer {
                id: PeerId(7),
                role: PeerRole::TemporaryHelper,
                rtt_ms: 40,
                rate_bps: 10e6,
                blackhole: true,
                stall_permille: 0,
                wire_free_ms: 0,
            },
        ];
        let res = run_wan_simulation(500_000, 1_500, 1_000_000, 20, peers, true, 0xCAFE_1234);
        assert_eq!(res.delivered_count, 1_500);
        let dup_ratio =
            res.stats.duplicate_bytes_received as f64 / res.stats.valid_bytes_received as f64;
        eprintln!(
            "[P8_SIM_HETERO] wall={}ms tip_hole={}ms hedges={} wins={} dup_ratio={:.4}",
            res.total_wall_ms,
            res.tip_hole_ms,
            res.stats.hedged_requests_issued,
            res.stats.hedge_wins,
            dup_ratio
        );
        assert!(
            dup_ratio <= 0.05,
            "duplicate wire ratio {dup_ratio:.4} exceeded 5% cap"
        );
    }

    #[test]
    fn wan_sim_r301_heavy_tail_stalls_frontier_hedge_cuts_tip_hole_under_5pct_dupes() {
        let make_peers = || {
            vec![
                // 6 WAN peers each with a 1.5% chance of a 2.5-6.0s R-301-style tail stall.
                SimPeer {
                    id: PeerId(1),
                    role: PeerRole::Permanent,
                    rtt_ms: 40,
                    rate_bps: 10e6,
                    blackhole: false,
                    stall_permille: 15,
                    wire_free_ms: 0,
                },
                SimPeer {
                    id: PeerId(2),
                    role: PeerRole::Permanent,
                    rtt_ms: 50,
                    rate_bps: 9e6,
                    blackhole: false,
                    stall_permille: 15,
                    wire_free_ms: 0,
                },
                SimPeer {
                    id: PeerId(3),
                    role: PeerRole::Permanent,
                    rtt_ms: 55,
                    rate_bps: 8e6,
                    blackhole: false,
                    stall_permille: 15,
                    wire_free_ms: 0,
                },
                SimPeer {
                    id: PeerId(4),
                    role: PeerRole::Permanent,
                    rtt_ms: 60,
                    rate_bps: 8e6,
                    blackhole: false,
                    stall_permille: 15,
                    wire_free_ms: 0,
                },
                SimPeer {
                    id: PeerId(5),
                    role: PeerRole::TemporaryHelper,
                    rtt_ms: 45,
                    rate_bps: 10e6,
                    blackhole: false,
                    stall_permille: 15,
                    wire_free_ms: 0,
                },
                SimPeer {
                    id: PeerId(6),
                    role: PeerRole::TemporaryHelper,
                    rtt_ms: 65,
                    rate_bps: 7e6,
                    blackhole: false,
                    stall_permille: 15,
                    wire_free_ms: 0,
                },
            ]
        };
        let no_hedge = run_wan_simulation(
            500_000,
            1_000,
            1_000_000,
            15,
            make_peers(),
            false,
            0x3010_BEEF_u64,
        );
        let with_hedge = run_wan_simulation(
            500_000,
            1_000,
            1_000_000,
            15,
            make_peers(),
            true,
            0x3010_BEEF_u64,
        );

        let dup_ratio = with_hedge.stats.duplicate_bytes_received as f64
            / with_hedge.stats.valid_bytes_received as f64;
        eprintln!(
            "[P8_SIM_R301] no_hedge: wall={}ms tip_hole={}ms | with_hedge: wall={}ms tip_hole={}ms hedges={} wins={} dup_ratio={:.4}",
            no_hedge.total_wall_ms,
            no_hedge.tip_hole_ms,
            with_hedge.total_wall_ms,
            with_hedge.tip_hole_ms,
            with_hedge.stats.hedged_requests_issued,
            with_hedge.stats.hedge_wins,
            dup_ratio
        );
        assert_eq!(no_hedge.delivered_count, 1_000);
        assert_eq!(with_hedge.delivered_count, 1_000);
        assert!(
            with_hedge.stats.hedged_requests_issued > 0,
            "frontier hedge should fire on heavy-tail stalls"
        );
        assert!(
            with_hedge.tip_hole_ms < no_hedge.tip_hole_ms,
            "frontier hedge must reduce tip_hole_ms: with_hedge={} vs no_hedge={}",
            with_hedge.tip_hole_ms,
            no_hedge.tip_hole_ms
        );
        assert!(
            dup_ratio <= 0.05,
            "duplicate wire ratio {dup_ratio:.4} exceeded 5% cap"
        );
    }

    #[test]
    fn randomized_tla_invariant_stress_test_50k_events() {
        let mut rng = Lcg(0xDEAD_C0DE_55AA_1122);
        let mut sched = FrontierScheduler::new(1, 5_000, FrontierConfig::default(), 0);
        let mut active_peers: Vec<PeerId> = Vec::new();
        let mut ready: std::collections::BTreeSet<u64> = std::collections::BTreeSet::new();
        let mut now_ms = 0u64;

        for step in 0..50_000u64 {
            now_ms += 1 + rng.gen_range(25);
            match rng.gen_range(100) {
                // Connect a peer
                0..=5 if active_peers.len() < 16 => {
                    let pid = PeerId(1 + rng.gen_range(32));
                    if !active_peers.contains(&pid) {
                        let role = if rng.gen_range(2) == 0 {
                            PeerRole::Permanent
                        } else {
                            PeerRole::TemporaryHelper
                        };
                        sched.on_peer_connected(
                            pid,
                            role,
                            Some(20.0 + rng.gen_range(300) as f64),
                            now_ms,
                        );
                        active_peers.push(pid);
                    }
                }
                // Disconnect a peer
                6..=9 if !active_peers.is_empty() => {
                    let i = rng.gen_range(active_peers.len() as u64) as usize;
                    let pid = active_peers.swap_remove(i);
                    sched.on_peer_disconnected(pid, now_ms);
                }
                // Receive a block (either currently in-flight or random duplicate/out-of-window)
                10..=54 if !active_peers.is_empty() => {
                    let pid = active_peers[rng.gen_range(active_peers.len() as u64) as usize];
                    let offset = rng.gen_range(64);
                    let h = sched.tip().saturating_add(offset);
                    let sz = 50_000 + (rng.gen_range(1_500_000) as u32);
                    if let BlockReceiptOutcome::DeliverToFeeder { height, .. } =
                        sched.on_block_received(pid, h, sz, now_ms)
                    {
                        assert!(ready.insert(height), "duplicate delivery for h={height}");
                    }
                }
                // Mark a height pre-stored (local disk)
                55..=57 => {
                    let h = sched.tip().saturating_add(rng.gen_range(32));
                    sched.mark_stored(h, 250_000);
                    if h >= sched.tip() && h <= sched.target_height() {
                        ready.insert(h);
                    }
                }
                // Advance tip across contiguous ready blocks
                58..=74 => {
                    let mut new_tip = sched.tip();
                    while ready.remove(&new_tip) {
                        new_tip += 1;
                    }
                    if new_tip > sched.tip() {
                        sched.on_tip_advanced(new_tip, now_ms);
                    }
                }
                // Dynamic MemoryGuard budget change
                75..=78 => {
                    let w = [64, 256, 512, 1024][rng.gen_range(4) as usize];
                    let cap = [32, 64, 128, 256][rng.gen_range(4) as usize] * 1024 * 1024;
                    sched.set_memory_budgets(w, cap, cap / 2);
                }
                // Scheduler tick
                _ => {
                    let _ = sched.on_tick(now_ms);
                }
            }
            // Verify ALL TLA+ invariants after EVERY SINGLE STEP (not just at the end!).
            if step % 10 == 0 || step < 500 {
                sched.check_invariants();
            }
            if sched.is_complete() {
                break;
            }
        }
        sched.check_invariants();
    }

    #[test]
    fn peer_inflight_cap_scales_with_global_budget_and_grants_lone_peer_full_budget() {
        let cfg = FrontierConfig {
            ahead_bytes_cap: 1024 * 1024 * 1024,
            global_inflight_cap: 512 * 1024 * 1024,
            ..Default::default()
        };
        let mut sched = FrontierScheduler::new(700_000, 701_000, cfg, 0);
        // Lone fast peer gets full global in-flight budget (512 MiB) and 256-block cap.
        sched.on_peer_connected(PeerId(1), PeerRole::Permanent, Some(20.0), 0);
        assert_eq!(sched.effective_peer_inflight_cap(), 512 * 1024 * 1024);
        assert_eq!(sched.effective_peer_block_cap(), 256);

        // Give peer 1 a fast rate (~200 MB/s → 2 s wire pipeline = 400 MB > old 64 MiB ceiling).
        sched.peers.get_mut(&PeerId(1)).unwrap().rate_bps = 200.0 * 1024.0 * 1024.0;
        let _ = sched.on_tick(10);
        assert!(
            sched.peers[&PeerId(1)].inflight_bytes > MAX_PEER_INFLIGHT_BYTES,
            "lone fast peer should exceed old 64 MiB cap: got {}",
            sched.peers[&PeerId(1)].inflight_bytes
        );
        sched.check_invariants();

        // Adding a second peer shifts the per-peer dispatch ceiling to half of global (256 MiB)
        // and 128 blocks while preserving invariants for bytes already in flight.
        sched.on_peer_connected(PeerId(2), PeerRole::Permanent, Some(20.0), 20);
        assert_eq!(sched.effective_peer_inflight_cap(), 256 * 1024 * 1024);
        assert_eq!(sched.effective_peer_block_cap(), MAX_PEER_INFLIGHT_BLOCKS);
        sched.check_invariants();
    }

    #[test]
    fn small_blocks_over_wan_rtt_do_not_collapse_pipeline_to_stop_and_wait() {
        let mut sched = FrontierScheduler::new(1, 5_000, FrontierConfig::default(), 0);
        sched.on_peer_connected(PeerId(1), PeerRole::Permanent, Some(160.0), 0);

        // First tick sends an initial pipelined batch of small early-era blocks.
        let initial = sched.on_tick(0);
        let initial_sent: usize = initial
            .iter()
            .map(|a| match a {
                SchedulerAction::SendGetData { heights, .. } => heights.len(),
                _ => 0,
            })
            .sum();
        assert!(
            initial_sent >= 16,
            "cold-start lone peer must pipeline >= 16 early blocks, got {initial_sent}"
        );

        // Simulate 350-byte blocks arriving after 160 ms WAN RTT across multiple waves.
        let mut t = 160u64;
        let mut next_h = 1u64;
        for _wave in 0..8 {
            let mut delivered = 0u64;
            while next_h <= 5_000 && sched.slot_state(next_h) == SlotState::InFlight {
                let _ = sched.on_block_received(PeerId(1), next_h, 350, t);
                next_h += 1;
                delivered += 1;
            }
            assert!(
                delivered >= 16,
                "small blocks over 160 ms RTT collapsed pipeline to {delivered} blocks/wave"
            );
            sched.on_tip_advanced(next_h, t);
            let _ = sched.on_tick(t);
            assert!(
                sched.peers[&PeerId(1)].inflight_blocks >= 16,
                "lone peer must stay pipelined (>= 16 in flight), got {}",
                sched.peers[&PeerId(1)].inflight_blocks
            );
            t += 160;
        }
        sched.check_invariants();
    }
}
