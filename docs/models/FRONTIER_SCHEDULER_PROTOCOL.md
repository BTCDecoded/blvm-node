# Formal Model: Frontier IBD Download Scheduler

**Executable model checker:** `tests/formal_models.rs` (`frontier_scheduler_*` tests, runs in CI via `cargo test --test formal_models`).  
**Code described:**
- `src/node/parallel_ibd/frontier_scheduler.rs` (`FrontierScheduler`, `SlotState`, `PeerRole`, `SchedulerAction`)
- `src/node/parallel_ibd/frontier_driver.rs` (`run_frontier_download_driver`, `classify_peer_role`, `RotateHelperPeer`)

---

## 1. State Space

For bounded target horizon `TARGET = 4`, active window `W = 3`, `N_PEERS = 3` (1 `Permanent`, 2 `TemporaryHelper`), per-peer cap `PEER_CAP = 2`, global in-flight cap `GLOBAL_CAP = 4`, and hedging cap `MAX_HEDGES = 1` (at frontier only, `MAX_OWNERS = 2`):

```tla
VARIABLES
    tip,                \* Next height awaiting delivery (1 .. TARGET + 1)
    slots,              \* Map h in [1..TARGET] -> Needed | InFlight(owner_bitset) | Stored
    peer_alive,         \* Map p in 0..N_PEERS -> Bool
    peer_role,          \* Fixed role: p=0 is Permanent, p in {1,2} are TemporaryHelper
    peer_inflight,      \* Map p -> count of heights in [1..TARGET] currently owned by p
    global_inflight     \* Total active (peer, height) requests across all peers
```

Derived:
- `frontier = min { h in [tip .. min(TARGET, tip + W - 1)] : slots[h] != Stored }` (if any).
- `hedges_active = |{ h in [1..TARGET] : owners(slots[h]) == 2 }|`.

## 2. Actions

1. **`AssignPrimary(p, h)`**:
   Requires `peer_alive[p]`, `h in [tip .. min(TARGET, tip + W - 1)]`, `slots[h] == Needed`, `peer_inflight[p] < PEER_CAP`, `global_inflight < GLOBAL_CAP`.
   Sets `slots[h] = InFlight({p})`, increments `peer_inflight[p]` and `global_inflight`.
2. **`AssignHedge(p, h)`**:
   - **Correct protocol:** requires `peer_alive[p]`, `Some(h) == frontier`, `slots[h] == InFlight(owners)`, `|owners| == 1`, `p not in owners`, `hedges_active < MAX_HEDGES`, `peer_inflight[p] < PEER_CAP`, `global_inflight < GLOBAL_CAP`.
   - **Broken variant (`AllowNonFrontierHedge`):** drops `Some(h) == frontier` (allows hedging any in-flight height), violating `SafetyHedgeCap`.
   - Adds `p` to `owners`, increments `peer_inflight[p]` and `global_inflight`.
3. **`Deliver(p, h)`**:
   Requires `slots[h] == InFlight(owners)` with `p in owners`.
   Marks `slots[h] = Stored`, decrements `peer_inflight[q]` for every `q in owners` (loser cancelled on receipt), decrements `global_inflight` by `|owners|`, and advances `tip` past all contiguous `Stored` slots.
4. **`CancelOrDisconnect(p)`**:
   Requires `peer_alive[p]` and at least one other peer remains alive (or `p` disconnects and can reconnect).
   - **Correct protocol:** removes `p` from every `InFlight(owners)` slot it owns; any slot whose `owners` becomes empty transitions back to `Needed`. Resets `peer_inflight[p] = 0` and decrements `global_inflight` accordingly.
   - **Broken variant (`DropOwnerWithoutRequeue`):** removes `p` from `owners` but leaves an empty `InFlight({})` slot instead of transitioning to `Needed`, stranding the block forever.
5. **`RotateHelper(p)`**:
   Requires `peer_alive[p]` and `peer_role[p] == TemporaryHelper` (never `Permanent`), disconnects `p` (requeuing its in-flight heights as `Needed`), and allows `Reconnect(p)`.
6. **`Reconnect(p)`**:
   Requires `!peer_alive[p]`; sets `peer_alive[p] = true` with `peer_inflight[p] = 0`.

## 3. Properties Checked

| Property | Formula | What It Guarantees |
|---|---|---|
| **`SafetyInFlightCaps`** | `∀ p: peer_inflight[p] <= PEER_CAP ∧ global_inflight <= GLOBAL_CAP ∧ global_inflight == ∑_p peer_inflight[p]` | Neither per-peer pipes nor the global in-flight cap can ever be exceeded, and accounting never drifts. |
| **`SafetyHedgeCap`** | `hedges_active <= 1 ∧ ∀ h: |owners(h)| <= 2 ∧ (|owners(h)| == 2 ⟹ Some(h) == frontier)` | At most one height is hedged at any time, only the frontier height is ever hedged, and no block is ever assigned more than twice. |
| **`SafetyPermanentNeverRotated`** | `peer_alive[0] == true` under all `RotateHelper` transitions (when only rotations occur) | Permanent / pinned / full-relay peers are never evicted for helper speed rotation. |
| **`LivenessNoBlockLost`** | Every reachable state with `≥ 1` alive peer has a finite path in the state graph to a terminal state with `tip == TARGET + 1` (checked via reverse BFS backward reachability over the entire state graph) | No height can ever be permanently lost or deadlocked across arbitrary hedges, cancellations, disconnects, and helper rotations. |

## 4. Non-Vacuity Proofs (Deliberately Broken Variants)

- **`AllowNonFrontierHedge`:** fails `SafetyHedgeCap` with a 3-step counterexample trace hedging a non-frontier slot.
- **`DropOwnerWithoutRequeue`:** fails `LivenessNoBlockLost` (and `SafetyNoEmptyInFlight`) with a 2-step counterexample where disconnecting the sole owner strands height `1` permanently with no path to `tip == TARGET + 1`.
