# BLVM Parallel IBD Architecture & Design Record

This document is the design record for BLVM's Initial Block Download (IBD) subsystem in `blvm-node`. It covers the end-to-end data flow from peer bytes to sealed commit, the thread map, the durability ordering rules, the memory tiers, crash recovery, and the default-flip decision records.

Related documents and executable proofs:
- Environment variable reference: [`docs/IBD_ENV_VARS.md`](IBD_ENV_VARS.md)
- Zero-copy `FlatBlock` design (P7 Phase B): [`docs/IBD_P7_PHASE_B_DESIGN.md`](IBD_P7_PHASE_B_DESIGN.md)
- Headers `PRESYNC` → `REDOWNLOAD` anti-DoS record: [`docs/HEADERS_SYNC_ANTI_DOS.md`](HEADERS_SYNC_ANTI_DOS.md)
- Formal models (BFS-checked in `tests/formal_models.rs`):
  - [`docs/models/COMMIT_SLOT_PROTOCOL.md`](models/COMMIT_SLOT_PROTOCOL.md)
  - [`docs/models/FRONTIER_SCHEDULER_PROTOCOL.md`](models/FRONTIER_SCHEDULER_PROTOCOL.md)

---

## 1. End-to-End Data Flow (Peer → Sealed Commit)

### Phase 1 — Headers Sync (`src/node/parallel_ibd/headers.rs`, `headers_presync.rs`)

1. **`PRESYNC` (zero disk writes):** Downloads headers from peers, tracking cumulative chain work and verifying retarget difficulty using a bounded 2,017-entry in-RAM ancestor window (`<= 48 KiB`). Records per-session 128-bit SipHash-2-4 salted 1-bit commitments (`BitCommitments`, ~189 bytes for 980k mainnet headers at `commitment_period = 649`). No header is written to LMDB until `nMinimumChainWork` is proven.
2. **`REDOWNLOAD`:** Once cumulative work reaches `nMinimumChainWork`, frees the RAM retarget window, resets to the `PRESYNC` anchor, re-downloads headers, verifies every committed bit against the session salt, and persists canonical headers to LMDB. Any peer fault or commitment mismatch rolls back the batch cursor without advancing `tip_height`.
3. **`FINAL`:** Hands the canonical height→hash map to the block download scheduler.

### Phase 2 — Block Download & Admission (`frontier_scheduler.rs`, `frontier_driver.rs`, `download_parts/`, `persist_lane.rs`)

```text
  P2P TCP/V2 Peers (8 FullRelay + 2 BlockRelayOnly + up to 8 temporary IBD helpers)
          │
          ▼  raw wire bytes Arc<[u8]>
  wire_hash_gate / parse_offload
          │  1. Verify header PoW & expected canonical hash
          │  2. FlatBlock::parse(Arc<[u8]>) -> single zero-copy view (no owned Block)
          │  3. Verify Merkle root directly over wire slices
          ▼
  download_parts::admit  ──┬──▶ persist_lane (async flat-file blkNNNNN.dat batch append
                           │       + fdatasync + LMDB 24-byte BLVF locator commit)
                           └──▶ reorder_buffer (BTreeMap<height, Arc<FlatBlock>>)
                                   │
                                   ▼
                              ibd-feeder thread (contiguous height stream)
```

- **One block representation (P7 Phase B / Item 10):** A downloaded block enters as a single `Arc<[u8]>` wire buffer wrapped in `Arc<FlatBlock>` (header + compact transaction/input/output/witness byte-offset tables). No second owned `Block` or `Vec<Vec<Witness>>` copy is materialized in the IBD hot path.
- **Download schedulers (`chunk_assigner.rs` default; `frontier_scheduler.rs`, `frontier_driver.rs` opt-in):** `ChunkAssigner` remains the default scheduler (`BLVM_IBD_SCHEDULER=chunk`) after Item 3 gate testing; `FrontierScheduler` (`BLVM_IBD_SCHEDULER=frontier`) provides a per-height active window with per-peer and global in-flight caps, single-height frontier hedging (`<= 2` owners, at most 1 active hedge), slow helper-peer rotation (never evicting permanent, pinned, persistent, or manual peers), and strict isolation for connect-only/addnode-only, `setnetworkactive(false)`, non-TCP transports, `max_peers`, and ban lists.

### Phase 3 — Validation, UTXO Apply & Sealed Commit (`validation_loop_parts/`, `ibd_engine/`)

`run_validation_loop` is split into explicit stage modules under `src/node/parallel_ibd/validation_loop_parts/`:

| Stage Module | Responsibility |
|---|---|
| `state.rs` | Explicit orchestrator state (`ValidationLoopState`, channels, counters, timers) |
| `binder.rs` | UTXO pre-binding, `SpendSession` lookup assembly, BIP30 index binding |
| `workers.rs` | Dedicated worker pool (`ibd-val-worker-*`) running `connect_block_ibd_flat_with_undo` |
| `dispatch.rs` | Ordered job preparation (`ibd-engine-prep`) and worker dispatch |
| `collect.rs` | Out-of-order worker result collection into height-indexed completion map |
| `drain.rs` | Strict ascending height retirement: engine UTXO apply, undo enqueue, tip advance |
| `backpressure.rs` | `MemoryGuard` sampling, `max_ahead` adjustment, admission throttling |
| `housekeeping.rs` | Periodic `[MEM_REPORT]`, checkpoints, telemetry, compacter status |
| `watchdog.rs` | Freeze/stall detection and diagnostics |
| `scoreboard.rs` | Thin top-level loop driver + `CommitSealWorker` / `CommitSealDurabilityBarrier` |
| `shutdown.rs` | Graceful drain, final flat-file sync, final commit seal, clean teardown |

```text
  ibd-feeder
      │  Arc<FlatBlock> in ascending height order
      ▼
  ibd-engine-prep (binder.rs)
      │  Builds SpendSession (P9 RamUtxoHashIndex / MemoryRun / DiskIndex lookups)
      ▼
  ibd-val-worker-* (workers.rs) ──▶ Rayon script pool (zero-copy raw script slices)
      │  connect_block_ibd_flat_with_undo -> ValidationResult + UtxoDelta + BlockUndoLog
      ▼
  drain.rs (strict ascending H = next_height)
      │  1. Apply UtxoDelta to UtxoDatabase (append UtxoTable + MemoryRun + WAL)
      │  2. Queue BlockUndoLog to revNNNNN.dat flat-file writer
      │  3. Periodically enqueue seal(H) to CommitSealWorker
      ▼
  CommitSealWorker (scoreboard.rs)
      │  1. Wait on CommitSealDurabilityBarrier:
      │       a) blkNNNNN.dat & revNNNNN.dat fdatasync >= H
      │       b) LMDB BLVF/BLVR locators committed >= H
      │       c) UtxoTable + disk segments + WAL + undo fdatasync >= H
      │  2. Write alternating commit slot (.commit_a or .commit_b) with monotonic
      │     generation + SHA-256 checksum, fdatasync slot + parent directory
      ▼
  Durable Tip H
```

---

## 2. Thread Map

| Thread / Pool | Count | Role |
|---|---|---|
| Tokio async runtime | 4–8 workers | P2P TCP/V2 I/O, handshake, message framing, `frontier_driver` / `ChunkAssigner`, RPC |
| `parse-offload` | Dedicated pool | Offloads wire framing hash check and `FlatBlock::parse` off Tokio I/O workers |
| `ibd-persist-lane` | 1–2 threads | Batched `blkNNNNN.dat` appends, per-batch `fdatasync`, LMDB 24-byte `BLVF` commits |
| `ibd-undo-flusher` | 1 thread | Batched `revNNNNN.dat` appends, per-batch `fdatasync`, LMDB 24-byte `BLVR` commits |
| `ibd-feeder` | 1 thread | Contiguous height emission from `reorder_buffer` / local blockstore to validation |
| `ibd-engine-prep` | 1 thread | Extracts input outpoints from `FlatBlock` and resolves UTXO `SpendSession` ahead of workers |
| `ibd-validation` (orchestrator) | 1 thread | Runs stage loop (`dispatch` → `collect` → `drain` → `backpressure` → `housekeeping`) |
| `ibd-val-worker-*` | Scaled to CPU | Parallel block consensus validation (`connect_block_ibd_flat_with_undo`) |
| Rayon global pool | `RAYON_NUM_THREADS` | Intra-block parallel ECDSA / Schnorr / Taproot script verification |
| `ibd-compacter` | 1 background thread | Merges aged `MemoryRun`s into sorted `DiskSegment`s and compacts LSM levels |
| `ibd-commit-seal` | 1 background thread | Enforces durability barrier and seals alternating `.commit_a` / `.commit_b` slots |

---

## 3. Durability Ordering Rules (Happens-Before Barriers)

Every write path obeys four strict happens-before invariants (formally model-checked in `docs/models/COMMIT_SLOT_PROTOCOL.md` and stress-tested across 220 simulated OS power-loss cycles in `tests/ibd_power_loss_harness.rs`):

1. **Flat-file bytes before LMDB locator (`SafetyFlatBeforeLocator`):**
   Before any LMDB transaction commits a 24-byte `BLVF` (block body) or `BLVR` (undo log) locator pointing at `(file_no, offset, len, crc32)`, `FlatBlockFiles` calls `fdatasync` once per batch across all dirty segments touched by that batch (and `fsync` on segment creation/rollover + directory). A durable LMDB locator can therefore never point at unsynced page-cache bytes, regardless of LMDB `NO_SYNC` / `NO_META_SYNC` flags.
2. **Preimage + flat-file durability before commit seal (`SafetySealDurability`):**
   `CommitSealWorker` never writes a commit slot for height `H` until **all** of the following are `fdatasync`ed:
   - `blkNNNNN.dat` and `revNNNNN.dat` through height `H`, and their LMDB locators;
   - `UtxoTable` (`utxo_table.bin`) through the sealed table length;
   - all referenced `DiskSegment` files (`seg_*.dat`) and directory entries;
   - the active commit WAL and undo stream through height `H`.
3. **Alternating dual-slot seal (`SafetyDualSlotSurvival`):**
   Commits alternate between `.commit_a` and `.commit_b`, always overwriting the *older* (lower-generation) or invalid slot, with a strictly increasing `generation` counter and full-record SHA-256 checksum. If power fails mid-write and tears the target slot, the partner slot remains intact at the previous sealed tip.
4. **No silent space leak on prune:**
   `remove_block_body` / `remove_block` remove LMDB rows; after a prune pass and once at open, `BlockStore` scans all 24-byte `BLVF`/`BLVR` locators, collects referenced segment numbers, and unlinks older unreferenced `blkNNNNN.dat` / `revNNNNN.dat` segments (never unlinking the active append segment). Duplicate body appends are skipped when a valid locator for `(height, hash)` already exists.

---

## 4. Memory Tiers & Budgets

### Process Envelope & `MemoryGuard` (`src/node/parallel_ibd/memory.rs`)

`MemoryGuard` computes the effective RSS budget from host RAM, Linux cgroup `memory.max` (if set), and `BLVM_IBD_RSS_BUDGET_MB` (if set), latching a workload class (`Dedicated` vs `Shared`) once per process to avoid oscillation. Pressure transitions depend strictly on process `RssAnon` (+ process `VmSwap` when host `MemAvailable < 32 GiB`), with a host-OOM backstop only below `1536 MiB` `MemAvailable`:

| `PressureLevel` | Trigger | Action |
|---|---|---|
| `None` | Below elevated line | Recover download `max_ahead` toward nominal |
| `Elevated` | Process footprint >= elevated line | Halve `max_ahead` (min 128), flush engine more aggressively |
| `Critical` | Process footprint >= critical line | Shrink `max_ahead` to 1/4–1/3, force `MemoryRun` spill + shed hot caches |
| `Emergency` | Process footprint >= emergency line or host `MemAvailable < 1536 MiB` | Minimal pipeline (`max_ahead` min 48), synchronous drain + jemalloc purge |

### Age-Tiered UTXO Engine & P9 RAM Index (`src/storage/ibd_engine/`)

| Component | Tier / Scope | Memory Behaviour |
|---|---|---|
| `UtxoTable` (`utxo_table.bin`) | Disk append-only value log | Sequential writes + `POSIX_FADV_DONTNEED` eviction |
| `MemoryRun`s (`a0`–`a6`) | In-RAM recent UTXO index | Age-tiered runs; spilled & compacted into immutable sorted `DiskSegment`s |
| `DiskIndex` (`seg_*.dat`) | Immutable sorted on-disk LSM segments | Bloom filters + sparse block index in RAM; bounded view cache |
| P9 `RamUtxoHashIndex` (`ram_index.rs`) | Open-addressed flat hash table over `(OutPoint -> TableOffset)` | Auto-tiered by effective RAM: `< 16 GiB` → `Disabled`; `16–32 GiB` → `BoundedCache` (capped); `>= 32 GiB` → `FullResident` (up to 16 GiB cap, sheds cleanly on pressure) |

---

## 5. Crash & Power-Loss Recovery

On startup (`Storage::open` / `UtxoDatabase::open`):

1. **Flat-file open audit (`blockstore.rs`):** Scans the newest 2,000 `BLVF` block locators and newest 2,000 `BLVR` undo locators, verifying file bounds and IEEE CRC32 against disk bytes:
   - Any missing or CRC-corrupt block locator row is deleted so IBD gap recovery refetches the body from peers.
   - Any missing or CRC-corrupt undo locator row invokes `demote_winner()` on the UTXO commit slot below that height so replay regenerates the undo record cleanly.
   - Each repair is logged once with its height.
2. **Commit-slot winner selection (`commit.rs`):** Reads `.commit_a` and `.commit_b`, verifies magic, version, and SHA-256 checksum on each, and picks the valid slot with the highest `generation`. A torn or missing partner slot is ignored safely.
3. **Log & table truncation (`truncate_logs`):** Truncates `UtxoTable` and active WAL/undo files to the exact lengths recorded in the winning commit slot, discarding any partial post-seal writes that reached disk before power loss.
4. **Segment reclamation:** Unlinks orphaned unreferenced `DiskSegment`s and older unreferenced pruned `blk`/`rev` segments.
5. **Resume:** IBD resumes cleanly from `sealed_height + 1` with identical UTXO MuHash to an uninterrupted run.

---

## 6. Default-Flip & Verification Decision Records (Round 3)

### Decision Record — Item 2: P9 RAM Index (`BLVM_IBD_RAM_INDEX`) — **FLIPPED TO `auto`** (PR #211, `697b45f`)

- **Question:** Should unset `BLVM_IBD_RAM_INDEX` default to `"auto"` (with `"0"` as explicit opt-out)?
- **Outcome:** **Approved and merged (`697b45f`).** Unset `BLVM_IBD_RAM_INDEX` now defaults to `"auto"` (`Disabled` `< 16 GiB`, `BoundedCache` `16–32 GiB`, `FullResident` `>= 32 GiB` capped at 16 GiB); `"0"` / `"off"` / `"false"` remains available as an explicit opt-out.
- **Gate evidence:**
  - **Shadow equivalence (`BLVM_IBD_RAM_INDEX_SHADOW=1`, `--noassumevalid`, height `>= 400,000`):** **PASSED** (`0` mismatches through `405,000` on `/mnt/data/blvm-r3-p9shadow`; `0` mismatches through `589,324` on `/home/josh/blvm-ibd-r2-p9shadow`).
  - **Bounded-cache cgroup test (`systemd MemoryMax=24G`, `300,000 → 500,000`):** **PASSED** (sealed `500,000` at `42.9 BPS`, peak cgroup `20.34 GiB < 24 GiB`, `rss_hard_gates = 0`).
  - **Full-IBD A/B (`BLVM_IBD_RAM_INDEX=0` vs `"auto"`, 2× `--noassumevalid` runs each, gate `<= 3%` slower):** **PASSED** (`"auto"` mean `9,549.2s` vs `"0"` mean `9,968.4s`, **`-4.2%` faster**; peak RSS within budget).

### Decision Record — Item 3: P8 Frontier Scheduler (`BLVM_IBD_SCHEDULER`) — **KEPT `chunk` DEFAULT** (Draft PR #213)

- **Question:** Should unset `BLVM_IBD_SCHEDULER` default to `frontier` (keeping `ChunkAssigner` opt-out for one release)?
- **Outcome:** **Held back as Draft PR #213 (`ChunkAssigner` retained as default).** `FrontierScheduler` remains available via `BLVM_IBD_SCHEDULER=frontier`.
- **Gate evidence:**
  - **Safety audit & unit tests:** **PASSED** — temporary `BlockRelayOnly` helper peers verified against connect-only/addnode-only (`target_outbound_peers == 0`), `setnetworkactive(false)`, non-TCP transports (Tor/proxy/Iroh), `max_peers`, ban list, and pinned/persistent/manual peer protection.
  - **Lone-peer tip sync (signet) & frontier-stall hedge recovery:** **PASSED** (`102/102` blocks sealed in `24.8s` under a stalled frontier peer; single-height hedging recovered cleanly).
  - **Throttled `25 Mbit/s` A/B throughput gate:** **FAILED** on early-era blocks vs `ChunkAssigner`; default flip was therefore rejected per the Round 3 gate rule.

### Decision Record — Item 10: Static Memory Budget Verification — **PASSED** (`896b03d`)

- **Run:** Full mainnet genesis→tip (`0 → 980,628` sealed) `--noassumevalid` on `896b03d` (includes PR #214 `PRESYNC` slow-peer RTT rotation, which reduced live `PRESYNC` from `~425s` to `33.2s`).
- **Result:** Wall time `9,465.4s` (`157.8 min`, `103.60 BPS`); **Peak RSS `11,366 MiB` (`11.10 GiB`) = `70.9%` of `16,035 MiB` budget** (`29.1%` headroom vs `>= 10%` target); Peak Anon `11,065 MiB`; **`0` `MemoryGuard` pressure transitions**, `0` spills/sheds, `0` throttles.

### Decision Record — Item 13: 3-Band `perf` Profile & Top 2 Non-Consensus Fixes — **MERGED** (PR #216, `df5e95c`)

- **Baseline 3-band `perf` (`896b03d`, `--call-graph dwarf,16384`, `cycles:u,cache-misses:u`):**
  - **Low (`~262k`):** Script/ECDSA `~86%` `cycles:u`; `AppendLog` (`crc32_ieee`) `3.39%` `cycles:u`; `AddressTable` `7.31%` `cache-misses:u`; lock contention `0.1%` cycles / `1.1%` cache-misses.
  - **Mid (`461k–469k`):** `AppendLog::read` + `append_batch` serial 1-byte `crc32_ieee` = **`34.12%–36.57%` `cycles:u`**; `AddressTable` `terrible_sockets()` + `HashSet` = **`~23%` `cache-misses:u`**; lock contention `0.1%` / `1.3%`.
  - **High (`780k`):** `AppendLog::read` (`65.09%`) + `append_batch` (`4.97%`) = **`70.06%` `cycles:u`**; `AddressTable` full-table scans (`RawIterRange` + `SipHasher` + `attempt_counts`) = **`27.7%` `cache-misses:u`**; lock contention `0.1%` / `0.8%`.
- **Fixes merged in PR #216 (`df5e95c`):**
  1. Replaced serial 1-byte `crc32_ieee` in `src/storage/flat_block_files.rs` with `crc32fast = "=1.5.6"` (PCLMULQDQ AVX-512/AVX2 SIMD, bit-for-bit identical IEEE 802.3 CRC32). Live post-fix `perf` at `466k`: `AppendLog` CRC32 dropped from **`34.1%–36.6%` → `1.30%`** (`~28×` reduction).
  2. Eliminated `O(N^2)` `terrible_sockets()` full-table scan and `HashSet` allocation on every `place_socket_new` / `promote_tried` in `src/network/address_table.rs` & `address_db.rs` via `O(1)` single-bucket lookups and lazy eviction. Live post-fix `perf` at `466k`: `AddressTable` L3 cache misses dropped from **`23%–27.7%` → `0.0%`**.
