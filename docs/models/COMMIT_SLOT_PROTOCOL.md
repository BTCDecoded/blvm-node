# Formal Model: Commit-Slot Protocol with Flat Block/Undo Files

**Executable model checker:** `tests/formal_models.rs` (`commit_slot_*` tests, runs in CI via `cargo test --test formal_models`).  
**Code described:**
- `src/storage/ibd_engine/commit.rs` (`.commit_a` / `.commit_b` dual-slot generations, SHA-256 checksums, `seal`, `load`, `demote_winner`, `truncate_logs`)
- `src/storage/flat_block_files.rs` (`blk*.dat` / `rev*.dat` append, per-segment `fdatasync`, segment rollover)
- `src/storage/blockstore.rs` (flat-file batch sync before LMDB locator commit, open-time newest-2000 repair)
- `src/node/parallel_ibd/validation_loop_parts/scoreboard.rs` (`CommitSealDurabilityBarrier` / `CommitSealWorker`)

---

## 1. State Space

For bounded horizon \(H_{\max}\) (checked exhaustively for \(H_{\max} = 3\) across all interleavings of appends, fsyncs, LMDB commits, dual-slot writes, OS power-loss crashes, and recovery):

```tla
VARIABLES
    flat_written,     \* Highest height appended to blk/rev flat files (page cache)
    flat_synced,      \* Highest height durable on disk in blk/rev flat files (fdatasync)
    lmdb_locators,    \* Highest height whose 24-byte BLVF/BLVR locator is durable in LMDB
    table_written,    \* Highest height appended to UtxoTable + segments + WAL/undo (page cache)
    table_synced,     \* Highest height durable on disk in UtxoTable + segments + WAL/undo
    slot_a,           \* Absent | Valid(gen, h) | Torn (partial write on power loss)
    slot_b,           \* Absent | Valid(gen, h) | Torn (partial write on power loss)
    next_gen,         \* Monotonic commit generation counter (1, 2, ...)
    durable_tip       \* Highest recovered/confirmed sealed tip observed so far (monotonicity ghost)
```

Initial state: all heights `0`, `slot_a = Absent`, `slot_b = Absent`, `next_gen = 1`, `durable_tip = 0`.

## 2. Actions

1. **`AppendFlat(h)`** (`h = flat_written + 1 <= H_MAX`):
   Appends block/undo bytes to page cache (`flat_written' = h`). Not yet durable.
2. **`SyncFlat`**:
   `fdatasync`s all dirty flat-file segments (`flat_synced' = flat_written`).
3. **`CommitLmdbLocators`**:
   Requires `flat_written > lmdb_locators`.
   - **Correct protocol:** requires `flat_synced >= flat_written` (or commits only up to `flat_synced`, i.e., `lmdb_locators' = flat_synced`).
   - **Broken variant (`OmitFlatSyncBeforeLmdb`):** allows `lmdb_locators' = flat_written` without `SyncFlat` (reproduces `0.3.30` #191).
4. **`AppendTable(h)`** (`h = table_written + 1 <= H_MAX`):
   Appends UTXO table/WAL/undo records to page cache (`table_written' = h`).
5. **`SyncTable`**:
   `fdatasync`s UTXO table, segments, WAL, and undo (`table_synced' = table_written`).
6. **`BeginSealSlot(target_slot, h)`**:
   Alternates to the older/empty slot (`slot_a` if `slot_a` is Absent/Torn or `gen(slot_a) < gen(slot_b)`, else `slot_b`).
   - **Correct protocol:** requires `h <= table_synced` AND `h <= lmdb_locators` AND `h <= flat_synced` (`CommitSealDurabilityBarrier` waits for both flat-file sync and engine preimage sync), and `h >= max_valid_slot_height`.
   - **Broken variant (`OmitFlatSyncBeforeSeal`):** checks only `h <= table_synced`, allowing a seal to publish ahead of `flat_synced`.
   - Models BOTH:
     - **Clean completion:** `target_slot' = Valid(next_gen, h)`, `next_gen' = next_gen + 1`, `durable_tip' = max(durable_tip, h)`.
     - **Mid-write power loss (torn slot):** `target_slot' = Torn`, page caches lost (`flat_written' = flat_synced`, `table_written' = table_synced`).
7. **`PowerLoss`**:
   Simulates OS crash / power failure losing all unsynced page-cache bytes:
   `flat_written' = flat_synced`, `table_written' = table_synced`.
8. **`Recover`**:
   Selects the valid slot with the highest `generation` (`recovered_h`, or `0` if none). Asserts recovered state is consistent, truncates uncommitted page-cache tails (`flat_written' = flat_synced`, `table_written' = table_synced`), and verifies `recovered_h >= durable_tip`.

## 3. Properties Checked

| Property | Formula | What It Guarantees |
|---|---|---|
| **`SafetyFlatBeforeLocator`** | `lmdb_locators <= flat_synced` | No durable LMDB locator can point at unsynced flat-file bytes after power loss. |
| **`SafetySealDurability`** | `∀ s ∈ {slot_a, slot_b}: s = Valid(_, h) ⟹ h <= flat_synced ∧ h <= table_synced ∧ h <= lmdb_locators` | A sealed commit slot never references unsynced flat-file bytes, missing locators, or unsynced UTXO/WAL/undo preimages. |
| **`SafetyDualSlotSurvival`** | `durable_tip > 0 ⟹ (slot_a = Valid(_, ha) ∧ ha >= durable_tip) ∨ (slot_b = Valid(_, hb) ∧ hb >= durable_tip)` | Even if a power loss tears the slot currently being written, the alternating partner slot preserves the previously sealed durable tip. |
| **`SafetyRecoveryMonotonicity`** | On every `Recover` action, `recovered_h >= durable_tip` and `recovered_h <= min(flat_synced, table_synced)` | Power loss + recovery never regresses a confirmed sealed tip and never yields a dangling height. |

## 4. Non-Vacuity Proofs (Deliberately Broken Variants)

- **`OmitFlatSyncBeforeLmdb`:** fails `SafetyFlatBeforeLocator` in 2 transitions (`AppendFlat(1) -> CommitLmdbLocators`), reproducing the `0.3.30` bug.
- **`OmitFlatSyncBeforeSeal`:** fails `SafetySealDurability` with a concrete counterexample trace where `slot_a = Valid(1, 1)` while `flat_synced = 0`.
- **`OverwriteActiveSlot`:** writing a new seal over the *higher*-generation slot instead of the older slot fails `SafetyDualSlotSurvival` on torn-write power loss.
