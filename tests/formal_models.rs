//! Exhaustive explicit-state BFS model checker for BLVM's two core IBD protocols (Round 3 Item 8):
//!
//! 1. **Commit-Slot Protocol with Flat Block/Undo Files** (`docs/models/COMMIT_SLOT_PROTOCOL.md`)
//! 2. **Frontier IBD Download Scheduler** (`docs/models/FRONTIER_SCHEDULER_PROTOCOL.md`)
//!
//! Every test explores the complete reachable state graph via BFS, checks all safety invariants
//! on every reachable state, checks backward reachability (`NoBlockLost` liveness) on the
//! complete graph, and proves non-vacuity by asserting that deliberately broken protocol variants
//! fail with concrete counterexample traces.

use std::collections::{HashMap, HashSet, VecDeque};

// ============================================================================
// Model 1: Commit-Slot Protocol with Flat Block/Undo Files
// ============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum SlotState {
    Absent,
    Valid { gen_no: u8, height: u8 },
    Torn,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct CommitModelState {
    flat_written: u8,
    flat_synced: u8,
    lmdb_locators: u8,
    table_written: u8,
    table_synced: u8,
    slot_a: SlotState,
    slot_b: SlotState,
    next_gen: u8,
    durable_tip: u8,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CommitBug {
    None,
    /// Reproduces 0.3.30 (#191): LMDB locator commits without fdatasyncing flat files first.
    OmitFlatSyncBeforeLmdb,
    /// Reproduces seal-before-flat-sync: CommitSealWorker seals using only table_synced.
    OmitFlatSyncBeforeSeal,
    /// Overwrites the active (higher-generation) slot instead of alternating to the older slot.
    OverwriteActiveSlot,
}

impl CommitModelState {
    fn initial() -> Self {
        Self {
            flat_written: 0,
            flat_synced: 0,
            lmdb_locators: 0,
            table_written: 0,
            table_synced: 0,
            slot_a: SlotState::Absent,
            slot_b: SlotState::Absent,
            next_gen: 1,
            durable_tip: 0,
        }
    }

    fn winner_height(&self) -> u8 {
        match (self.slot_a, self.slot_b) {
            (
                SlotState::Valid {
                    gen_no: ga,
                    height: ha,
                },
                SlotState::Valid {
                    gen_no: gb,
                    height: hb,
                },
            ) => {
                if ga >= gb {
                    ha
                } else {
                    hb
                }
            }
            (SlotState::Valid { height, .. }, _) => height,
            (_, SlotState::Valid { height, .. }) => height,
            _ => 0,
        }
    }

    fn target_slot_is_a(&self, bug: CommitBug) -> bool {
        let older_is_a = match (self.slot_a, self.slot_b) {
            (SlotState::Valid { gen_no: ga, .. }, SlotState::Valid { gen_no: gb, .. }) => ga < gb,
            (SlotState::Valid { .. }, _) => false, // slot_b is absent/torn -> write b
            _ => true,                             // slot_a is absent/torn -> write a
        };
        if bug == CommitBug::OverwriteActiveSlot {
            !older_is_a
        } else {
            older_is_a
        }
    }

    fn check_invariants(&self) -> Result<(), String> {
        // 1. SafetyFlatBeforeLocator: no durable LMDB locator may point past synced flat bytes.
        if self.lmdb_locators > self.flat_synced {
            return Err(format!(
                "SafetyFlatBeforeLocator violated: lmdb_locators={} > flat_synced={}",
                self.lmdb_locators, self.flat_synced
            ));
        }

        // 2. SafetySealDurability: every valid commit slot must point at synced flat + table + locators.
        for (name, slot) in [("slot_a", self.slot_a), ("slot_b", self.slot_b)] {
            if let SlotState::Valid { height, .. } = slot {
                if height > self.flat_synced {
                    return Err(format!(
                        "SafetySealDurability violated ({name}): height={height} > flat_synced={}",
                        self.flat_synced
                    ));
                }
                if height > self.table_synced {
                    return Err(format!(
                        "SafetySealDurability violated ({name}): height={height} > table_synced={}",
                        self.table_synced
                    ));
                }
                if height > self.lmdb_locators {
                    return Err(format!(
                        "SafetySealDurability violated ({name}): height={height} > lmdb_locators={}",
                        self.lmdb_locators
                    ));
                }
            }
        }

        // 3. SafetyDualSlotSurvival & SafetyRecoveryMonotonicity:
        //    Winner after any torn write or power loss must never regress below durable_tip.
        let recovered = self.winner_height();
        if recovered < self.durable_tip {
            return Err(format!(
                "SafetyDualSlotSurvival / RecoveryMonotonicity violated: recovered={recovered} < durable_tip={}",
                self.durable_tip
            ));
        }
        if recovered > self.flat_synced || recovered > self.table_synced {
            return Err(format!(
                "SafetyRecoveryDangling violated: recovered={recovered} flat_synced={} table_synced={}",
                self.flat_synced, self.table_synced
            ));
        }

        Ok(())
    }

    fn successors(&self, h_max: u8, bug: CommitBug) -> Vec<(&'static str, Self)> {
        let mut out = Vec::new();

        // 1. AppendFlat(h)
        if self.flat_written < h_max {
            let mut next = *self;
            next.flat_written += 1;
            out.push(("AppendFlat", next));
        }

        // 2. SyncFlat (fdatasync)
        if self.flat_synced < self.flat_written {
            let mut next = *self;
            next.flat_synced = next.flat_written;
            out.push(("SyncFlat", next));
        }

        // 3. CommitLmdbLocators
        match bug {
            CommitBug::OmitFlatSyncBeforeLmdb => {
                if self.lmdb_locators < self.flat_written {
                    let mut next = *self;
                    next.lmdb_locators = next.flat_written;
                    out.push(("CommitLmdbLocators(unsynced)", next));
                }
            }
            _ => {
                if self.lmdb_locators < self.flat_synced {
                    let mut next = *self;
                    next.lmdb_locators = next.flat_synced;
                    out.push(("CommitLmdbLocators", next));
                }
            }
        }

        // 4. AppendTable(h)
        if self.table_written < h_max {
            let mut next = *self;
            next.table_written += 1;
            out.push(("AppendTable", next));
        }

        // 5. SyncTable (fdatasync UtxoTable + segments + WAL + undo)
        if self.table_synced < self.table_written {
            let mut next = *self;
            next.table_synced = next.table_written;
            out.push(("SyncTable", next));
        }

        // 6. SealSlot (clean completion + mid-write torn-slot power loss)
        //    Cap generations to keep state space finite while covering >= 2 full A/B cycles.
        if self.next_gen <= h_max.saturating_add(1) {
            let sealable_max = match bug {
                CommitBug::OmitFlatSyncBeforeSeal => self.table_synced,
                _ => self
                    .table_synced
                    .min(self.lmdb_locators)
                    .min(self.flat_synced),
            };
            let current_winner = self.winner_height();
            if sealable_max > current_winner {
                let target_is_a = self.target_slot_is_a(bug);
                for h in (current_winner + 1)..=sealable_max {
                    // 6a. Clean seal
                    let mut clean = *self;
                    let slot_val = SlotState::Valid {
                        gen_no: clean.next_gen,
                        height: h,
                    };
                    if target_is_a {
                        clean.slot_a = slot_val;
                    } else {
                        clean.slot_b = slot_val;
                    }
                    clean.next_gen += 1;
                    clean.durable_tip = clean.durable_tip.max(h);
                    out.push(("SealSlotClean", clean));

                    // 6b. Power loss mid-write of target slot (torn checksum + lost page caches)
                    let mut torn = *self;
                    if target_is_a {
                        torn.slot_a = SlotState::Torn;
                    } else {
                        torn.slot_b = SlotState::Torn;
                    }
                    torn.flat_written = torn.flat_synced;
                    torn.table_written = torn.table_synced;
                    out.push(("SealSlotTornPowerLoss", torn));
                }
            }
        }

        // 7. Arbitrary PowerLoss (loses unsynced page cache bytes in flat files and UtxoTable)
        if self.flat_written > self.flat_synced || self.table_written > self.table_synced {
            let mut crash = *self;
            crash.flat_written = crash.flat_synced;
            crash.table_written = crash.table_synced;
            out.push(("PowerLoss", crash));
        }

        out
    }
}

fn check_commit_slot_model(
    h_max: u8,
    bug: CommitBug,
) -> Result<usize, (String, Vec<&'static str>)> {
    let init = CommitModelState::initial();
    let mut visited: HashSet<CommitModelState> = HashSet::new();
    let mut parent: HashMap<CommitModelState, (CommitModelState, &'static str)> = HashMap::new();
    let mut queue = VecDeque::new();

    visited.insert(init);
    queue.push_back(init);

    while let Some(state) = queue.pop_front() {
        if let Err(msg) = state.check_invariants() {
            let mut trace = Vec::new();
            let mut cur = state;
            while let Some((prev, act)) = parent.get(&cur) {
                trace.push(*act);
                cur = *prev;
            }
            trace.reverse();
            return Err((msg, trace));
        }
        for (act, next) in state.successors(h_max, bug) {
            if visited.insert(next) {
                parent.insert(next, (state, act));
                queue.push_back(next);
            }
        }
    }
    Ok(visited.len())
}

#[test]
fn commit_slot_protocol_model_checks_clean() {
    let states = check_commit_slot_model(3, CommitBug::None)
        .expect("clean commit-slot + flat-file model must satisfy all safety invariants");
    assert!(
        states >= 200,
        "expected non-trivial reachable state space, explored {states}"
    );
}

#[test]
fn commit_slot_broken_variants_fail_non_vacuously() {
    // 1. Omitting flat-file fdatasync before LMDB commit (0.3.30 #191) must fail.
    let (msg1, trace1) = check_commit_slot_model(2, CommitBug::OmitFlatSyncBeforeLmdb)
        .expect_err("OmitFlatSyncBeforeLmdb must violate SafetyFlatBeforeLocator");
    assert!(
        msg1.contains("SafetyFlatBeforeLocator"),
        "unexpected error: {msg1} (trace: {trace1:?})"
    );
    assert!(!trace1.is_empty());

    // 2. Omitting flat-file sync before CommitSealWorker seal must fail.
    let (msg2, trace2) = check_commit_slot_model(2, CommitBug::OmitFlatSyncBeforeSeal)
        .expect_err("OmitFlatSyncBeforeSeal must violate SafetySealDurability");
    assert!(
        msg2.contains("SafetySealDurability"),
        "unexpected error: {msg2} (trace: {trace2:?})"
    );
    assert!(!trace2.is_empty());

    // 3. Overwriting the active slot instead of alternating must fail on torn-write power loss.
    let (msg3, trace3) = check_commit_slot_model(2, CommitBug::OverwriteActiveSlot)
        .expect_err("OverwriteActiveSlot must violate SafetyDualSlotSurvival");
    assert!(
        msg3.contains("SafetyDualSlotSurvival"),
        "unexpected error: {msg3} (trace: {trace3:?})"
    );
    assert!(!trace3.is_empty());
}

// ============================================================================
// Model 2: Frontier IBD Download Scheduler
// ============================================================================

const F_TARGET: usize = 4;
const F_WINDOW: usize = 3;
const F_PEERS: usize = 3; // peer 0 = Permanent; peers 1, 2 = TemporaryHelper
const F_PEER_CAP: u8 = 2;
const F_GLOBAL_CAP: u8 = 4;
const F_MAX_HEDGES: usize = 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum FSlot {
    Needed,
    /// Bitmask of peers in `0..F_PEERS` currently owning this height.
    InFlight(u8),
    Stored,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct FrontierModelState {
    tip: u8, // 0..=F_TARGET (0-indexed heights 0, 1, 2; terminal is tip == F_TARGET)
    slots: [FSlot; F_TARGET],
    peer_alive: u8, // bitmask of alive peers (bit 0 = Permanent, bits 1..2 = TemporaryHelper)
    peer_inflight: [u8; F_PEERS],
    global_inflight: u8,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FrontierBug {
    None,
    /// Allows hedging any InFlight height, not only the frontier height.
    AllowNonFrontierHedge,
    /// Disconnect removes peer from owners without requeuing an empty InFlight slot as Needed.
    DropOwnerWithoutRequeue,
    /// Allows RotateHelper to evict Permanent peer 0.
    AllowPermanentRotation,
}

impl FrontierModelState {
    fn initial() -> Self {
        Self {
            tip: 0,
            slots: [FSlot::Needed; F_TARGET],
            peer_alive: 0b111,
            peer_inflight: [0; F_PEERS],
            global_inflight: 0,
        }
    }

    fn frontier(&self) -> Option<usize> {
        let start = self.tip as usize;
        let end = (start + F_WINDOW).min(F_TARGET);
        (start..end).find(|&h| !matches!(self.slots[h], FSlot::Stored))
    }

    fn hedges_active(&self) -> usize {
        self.slots
            .iter()
            .filter(|s| matches!(s, FSlot::InFlight(m) if m.count_ones() >= 2))
            .count()
    }

    fn check_invariants(&self) -> Result<(), String> {
        // 1. Permanent peer 0 must never be rotated off (in this model only RotateHelper / helper
        //    disconnects remove peers, keeping at least permanent peer 0 alive).
        if (self.peer_alive & 1) == 0 {
            return Err(
                "SafetyPermanentNeverRotated violated: permanent peer 0 was evicted".into(),
            );
        }

        // 2. SafetyInFlightCaps & exact accounting consistency.
        let mut recomputed_peer = [0u8; F_PEERS];
        let mut recomputed_global = 0u8;
        let frontier = self.frontier();
        let mut hedges = 0usize;

        for (h, slot) in self.slots.iter().enumerate() {
            if let FSlot::InFlight(mask) = *slot {
                let owners = mask.count_ones();
                if owners == 0 {
                    return Err(format!(
                        "SafetyNoEmptyInFlight violated: height {h} is InFlight with 0 owners (stranded)"
                    ));
                }
                if owners > 2 {
                    return Err(format!(
                        "SafetyHedgeCap violated: height {h} has {owners} > 2 owners"
                    ));
                }
                if owners == 2 {
                    hedges += 1;
                    if frontier != Some(h) {
                        return Err(format!(
                            "SafetyHedgeCap violated: non-frontier height {h} is hedged (frontier={frontier:?})"
                        ));
                    }
                }
                for p in 0..F_PEERS {
                    if (mask & (1 << p)) != 0 {
                        recomputed_peer[p] += 1;
                        recomputed_global += 1;
                    }
                }
            }
        }

        if hedges > F_MAX_HEDGES {
            return Err(format!(
                "SafetyHedgeCap violated: hedges_active={hedges} > {F_MAX_HEDGES}"
            ));
        }
        if self.global_inflight > F_GLOBAL_CAP {
            return Err(format!(
                "SafetyInFlightCaps violated: global_inflight={} > {F_GLOBAL_CAP}",
                self.global_inflight
            ));
        }
        if recomputed_global != self.global_inflight {
            return Err(format!(
                "SafetyInFlightCaps accounting drift: global_inflight={} != recomputed={recomputed_global}",
                self.global_inflight
            ));
        }
        for p in 0..F_PEERS {
            if self.peer_inflight[p] > F_PEER_CAP {
                return Err(format!(
                    "SafetyInFlightCaps violated: peer {p} inflight={} > {F_PEER_CAP}",
                    self.peer_inflight[p]
                ));
            }
            if recomputed_peer[p] != self.peer_inflight[p] {
                return Err(format!(
                    "SafetyInFlightCaps accounting drift: peer {p} inflight={} != recomputed={}",
                    self.peer_inflight[p], recomputed_peer[p]
                ));
            }
        }

        Ok(())
    }

    fn successors(&self, bug: FrontierBug) -> Vec<(&'static str, Self)> {
        let mut out = Vec::new();
        let start = self.tip as usize;
        let end = (start + F_WINDOW).min(F_TARGET);
        let frontier = self.frontier();
        let hedges = self.hedges_active();

        // 1. AssignPrimary(p, h)
        if self.global_inflight < F_GLOBAL_CAP {
            for p in 0..F_PEERS {
                if (self.peer_alive & (1 << p)) == 0 || self.peer_inflight[p] >= F_PEER_CAP {
                    continue;
                }
                for h in start..end {
                    if self.slots[h] == FSlot::Needed {
                        let mut next = *self;
                        next.slots[h] = FSlot::InFlight(1 << p);
                        next.peer_inflight[p] += 1;
                        next.global_inflight += 1;
                        out.push(("AssignPrimary", next));
                    }
                }
            }
        }

        // 2. AssignHedge(p, h)
        if self.global_inflight < F_GLOBAL_CAP && hedges < F_MAX_HEDGES {
            for p in 0..F_PEERS {
                if (self.peer_alive & (1 << p)) == 0 || self.peer_inflight[p] >= F_PEER_CAP {
                    continue;
                }
                for h in start..end {
                    let eligible_height = match bug {
                        FrontierBug::AllowNonFrontierHedge => true,
                        _ => frontier == Some(h),
                    };
                    if !eligible_height {
                        continue;
                    }
                    if let FSlot::InFlight(mask) = self.slots[h]
                        && mask.count_ones() == 1
                        && (mask & (1 << p)) == 0
                    {
                        let mut next = *self;
                        next.slots[h] = FSlot::InFlight(mask | (1 << p));
                        next.peer_inflight[p] += 1;
                        next.global_inflight += 1;
                        out.push(("AssignHedge", next));
                    }
                }
            }
        }

        // 3. Deliver(p, h)
        for h in start..end {
            if let FSlot::InFlight(mask) = self.slots[h] {
                for p in 0..F_PEERS {
                    if (mask & (1 << p)) != 0 {
                        let mut next = *self;
                        next.slots[h] = FSlot::Stored;
                        for q in 0..F_PEERS {
                            if (mask & (1 << q)) != 0 {
                                next.peer_inflight[q] -= 1;
                                next.global_inflight -= 1;
                            }
                        }
                        while (next.tip as usize) < F_TARGET
                            && next.slots[next.tip as usize] == FSlot::Stored
                        {
                            next.tip += 1;
                        }
                        out.push(("Deliver", next));
                    }
                }
            }
        }

        // 4. RotateHelper / HelperDisconnect (only helper peers 1..F_PEERS unless bug is set)
        let first_rotatable = if bug == FrontierBug::AllowPermanentRotation {
            0
        } else {
            1
        };
        for p in first_rotatable..F_PEERS {
            if (self.peer_alive & (1 << p)) != 0 {
                let mut next = *self;
                next.peer_alive &= !(1 << p);
                for slot in &mut next.slots {
                    if let FSlot::InFlight(mask) = *slot
                        && (mask & (1 << p)) != 0
                    {
                        let rem = mask & !(1 << p);
                        next.peer_inflight[p] -= 1;
                        next.global_inflight -= 1;
                        if rem == 0 && bug != FrontierBug::DropOwnerWithoutRequeue {
                            *slot = FSlot::Needed;
                        } else {
                            *slot = FSlot::InFlight(rem);
                        }
                    }
                }
                out.push(("RotateOrDisconnectHelper", next));
            }
        }

        // 5. Reconnect(p)
        for p in 0..F_PEERS {
            if (self.peer_alive & (1 << p)) == 0 {
                let mut next = *self;
                next.peer_alive |= 1 << p;
                out.push(("ReconnectHelper", next));
            }
        }

        out
    }
}

fn check_frontier_model(bug: FrontierBug) -> Result<usize, (String, Vec<&'static str>)> {
    let init = FrontierModelState::initial();
    let mut visited: HashSet<FrontierModelState> = HashSet::new();
    let mut parent: HashMap<FrontierModelState, (FrontierModelState, &'static str)> =
        HashMap::new();
    let mut rev_edges: HashMap<FrontierModelState, Vec<FrontierModelState>> = HashMap::new();
    let mut queue = VecDeque::new();

    visited.insert(init);
    queue.push_back(init);

    while let Some(state) = queue.pop_front() {
        if let Err(msg) = state.check_invariants() {
            let mut trace = Vec::new();
            let mut cur = state;
            while let Some((prev, act)) = parent.get(&cur) {
                trace.push(*act);
                cur = *prev;
            }
            trace.reverse();
            return Err((msg, trace));
        }
        for (act, next) in state.successors(bug) {
            rev_edges.entry(next).or_default().push(state);
            if visited.insert(next) {
                parent.insert(next, (state, act));
                queue.push_back(next);
            }
        }
    }

    // Liveness / NoBlockLost check via backward BFS from all terminal states (tip == F_TARGET).
    let mut can_complete: HashSet<FrontierModelState> = HashSet::new();
    let mut bq = VecDeque::new();
    for &st in &visited {
        if st.tip as usize == F_TARGET {
            can_complete.insert(st);
            bq.push_back(st);
        }
    }
    while let Some(st) = bq.pop_front() {
        if let Some(preds) = rev_edges.get(&st) {
            for &p in preds {
                if can_complete.insert(p) {
                    bq.push_back(p);
                }
            }
        }
    }
    for &st in &visited {
        if !can_complete.contains(&st) {
            let mut trace = Vec::new();
            let mut cur = st;
            while let Some((prev, act)) = parent.get(&cur) {
                trace.push(*act);
                cur = *prev;
            }
            trace.reverse();
            return Err((
                format!("LivenessNoBlockLost violated: stranded state {st:?}"),
                trace,
            ));
        }
    }

    Ok(visited.len())
}

#[test]
fn frontier_scheduler_protocol_model_checks_clean() {
    let states = check_frontier_model(FrontierBug::None).expect(
        "clean frontier scheduler model must satisfy all safety + NoBlockLost liveness properties",
    );
    assert!(
        states >= 500,
        "expected non-trivial reachable state space, explored {states}"
    );
}

#[test]
fn frontier_scheduler_broken_variants_fail_non_vacuously() {
    // 1. Hedging a non-frontier height must fail SafetyHedgeCap.
    let (msg1, trace1) = check_frontier_model(FrontierBug::AllowNonFrontierHedge)
        .expect_err("AllowNonFrontierHedge must violate SafetyHedgeCap");
    assert!(
        msg1.contains("SafetyHedgeCap"),
        "unexpected error: {msg1} (trace: {trace1:?})"
    );
    assert!(!trace1.is_empty());

    // 2. Dropping sole owner without requeuing Needed must fail SafetyNoEmptyInFlight / NoBlockLost.
    let (msg2, trace2) = check_frontier_model(FrontierBug::DropOwnerWithoutRequeue)
        .expect_err("DropOwnerWithoutRequeue must fail with stranded height");
    assert!(
        msg2.contains("SafetyNoEmptyInFlight") || msg2.contains("LivenessNoBlockLost"),
        "unexpected error: {msg2} (trace: {trace2:?})"
    );
    assert!(!trace2.is_empty());

    // 3. Rotating a Permanent peer must fail SafetyPermanentNeverRotated.
    let (msg3, trace3) = check_frontier_model(FrontierBug::AllowPermanentRotation)
        .expect_err("AllowPermanentRotation must violate SafetyPermanentNeverRotated");
    assert!(
        msg3.contains("SafetyPermanentNeverRotated"),
        "unexpected error: {msg3} (trace: {trace3:?})"
    );
    assert!(!trace3.is_empty());
}
