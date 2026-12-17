# BLVM Environment Variables Reference

This reference lists every remaining `BLVM_*` environment variable read in `blvm-node/src` after Round 3 Item 12 (deletion of the legacy `ValidateJob::Legacy` / `IbdUtxoStore` apply path, the `BLVM_IBD_SPEND_LOOKUP` fill path, and 202 decided experiment toggles).

## Cut Summary vs `blvm-node 0.3.30` (`64c8756`)

| Metric | `0.3.30` (`64c8756`) | After Item 12 | Delta |
|---|---:|---:|---:|
| Distinct `env::var*("BLVM_*")` in `src/` | 384 | **182** | **-202 (-52.6%)** |
| Distinct `env::var*("BLVM_IBD_*")` in `src/` | 358 | **123** | **-235 (-65.6%)** |
| Distinct quoted `"BLVM_*"` strings in `src/` | 424 | **223** | **-201 (-47.4%)** |
| `parallel_ibd/` + `ibd_engine/` LOC | 119,804 | **116,539** | **-3,265** |
| All `*ibd*` files LOC | 126,939 | **123,569** | **-3,370** |

**Target & rationale:** The Item 12 acceptance bar requires bringing total `BLVM_*` variables below `344`. We set an internal target of `<= 130` `BLVM_IBD_*` variables (`<= 200` total `BLVM_*`), cutting every decided experiment toggle whose winner was already locked in while preserving operator-facing configuration, active Round 3 rollout gates (`BLVM_IBD_RAM_INDEX`, `BLVM_IBD_SCHEDULER`), storage backend tuning, and deterministic test/fault-injection hooks. Note: `ChunkAssigner` legacy-scheduler tunables (marked below) remain only for the one-release transition period while `ChunkAssigner` stays in the tree as the opt-out for P8.

---

## 1. Core IBD Control & Execution

| Variable | Default | Owner | Why It Exists |
|---|---|---|---|
| `BLVM_ASSUME_VALID_HEIGHT` | Chain default | `src/node/mod.rs` | Operator override for assumevalid height (`0` = full script verification from genesis). |
| `BLVM_DEDICATED_NODE` | Unset (auto) | `src/config/ibd.rs` | Explicit workload-class hint (`1` = dedicated host memory envelope). |
| `BLVM_ECDSA_WAVE_DEPTH` | `4` | `src/node/parallel_ibd/validation_loop_parts/binder.rs` | Batch wave depth for parallel signature verification. |
| `BLVM_IBD_BPS_CSV` | Unset | `src/node/parallel_ibd/validation_loop_parts/scoreboard.rs` | Optional path for periodic BPS/telemetry CSV export during benchmarking. |
| `BLVM_IBD_CHUNK_SIZE` | `16` | `src/node/parallel_ibd/mod.rs` | Default block chunk size for parallel IBD assignment. |
| `BLVM_IBD_COMMIT_INTERVAL_BLOCKS` | `1000` | `src/node/parallel_ibd/validation_loop_parts/scoreboard.rs` | Engine commit interval in blocks (crash-recovery granularity vs write amp). |
| `BLVM_IBD_COMMIT_INTERVAL_SECS` | `30` | `src/node/parallel_ibd/validation_loop_parts/scoreboard.rs` | Time-based upper bound between durable engine commits. |
| `BLVM_IBD_DEBUG` | Unset (`false`) | `src/node/parallel_ibd/validation_loop_parts/scoreboard.rs` | Enables verbose per-stage IBD diagnostic logging. |
| `BLVM_IBD_DOWNLOAD_TIMEOUT_SECS` | `30` | `src/node/parallel_ibd/mod.rs` | Per-chunk network download timeout. |
| `BLVM_IBD_DUMP_DIR` | Unset | `src/node/parallel_ibd/mod.rs` | Optional local block-dump directory for offline replay/benchmarking. |
| `BLVM_IBD_EARLIEST_FIRST` | `false` | `src/node/parallel_ibd/mod.rs` | Orders work assignment strictly earliest-height-first for replay/testing. |
| `BLVM_IBD_END_HEIGHT` | Chain tip | `src/node/parallel_ibd/mod.rs` | Stops IBD cleanly at a target height (benchmarking and partial-sync runs). |
| `BLVM_IBD_EVICTION` | Auto | `src/node/parallel_ibd/mod.rs` | Reorder/UTXO eviction mode override. |
| `BLVM_IBD_EXCLUSIVE` | `false` | `src/node/parallel_ibd/mod.rs`, `memory.rs` | Signals dedicated IBD host profile (higher RSS share). |
| `BLVM_IBD_FOLLOW_TIP` | `true` | `src/node/parallel_ibd/mod.rs` | Extends IBD target height automatically as peers announce new headers near tip. |
| `BLVM_IBD_FOLLOW_TIP_POLL_SECS` | `10` | `src/node/parallel_ibd/mod.rs` | Poll interval for header-tip extension near the end of IBD. |
| `BLVM_IBD_FORCE_RESUME_HEIGHT` | Unset | `src/node/mod.rs` | Operator emergency override to resume IBD from an explicit height. |
| `BLVM_IBD_HEADERS_MAX_FAILURES` | `5` | `src/node/parallel_ibd/mod.rs` | Max consecutive header-sync peer failures before rotating. |
| `BLVM_IBD_HEADERS_TIMEOUT` | `30` | `src/node/parallel_ibd/mod.rs` | Timeout (seconds) for `getheaders` responses. |
| `BLVM_IBD_LOCAL_DISK_PEERS` | Unset | `src/node/parallel_ibd/download.rs` | Local disk-backed peer paths for deterministic offline replay. |
| `BLVM_IBD_MAX_AHEAD` | Auto | `src/node/parallel_ibd/mod.rs` | Upper bound on download lead ahead of validation tip. |
| `BLVM_IBD_MAX_BLOCKS_IN_TRANSIT` | Auto | `src/node/parallel_ibd/mod.rs` | Upper bound on in-flight blocks between download and validation. |
| `BLVM_IBD_MAX_PARALLEL` | Auto (CPU/RAM) | `src/node/parallel_ibd/memory.rs`, `scoreboard.rs` | Caps parallel validation worker concurrency. |
| `BLVM_IBD_MEMORY_ONLY` | `false` | `src/node/parallel_ibd/mod.rs` | Ephemeral in-memory IBD mode (benchmarking/testing without persistence). |
| `BLVM_IBD_MODE` | Auto | `src/node/parallel_ibd/mod.rs` | Selects IBD execution mode (e.g., normal vs local replay). |
| `BLVM_IBD_PEERS` | Unset | `src/node/parallel_ibd/mod.rs`, `network/` | Explicit comma-separated peer override list for IBD. |
| `BLVM_IBD_PEER_HEIGHT_WAIT_MS` | `2000` | `src/node/mod.rs` | Initial wait for peer best-height discovery before launching IBD. |
| `BLVM_IBD_PIN_PEERS` | Unset | `src/network/ibd_pin.rs` | Pins specific peer addresses during IBD so rotation cannot drop them. |
| `BLVM_IBD_SCHEDULER` | `chunk` (default; `frontier` opt-in via PR #213) | `src/node/parallel_ibd/frontier_driver.rs` | Selects IBD download scheduler (`chunk` default vs `frontier` opt-in). |
| `BLVM_IBD_SNAPSHOT_DIR` | Unset | `src/node/parallel_ibd/mod.rs` | Local snapshot directory for fast replay benchmarks. |
| `BLVM_IBD_UNDO_HORIZON` | `288` | `src/node/parallel_ibd/local_block.rs` | Undo-data retention window below tip for reorg support. |
| `BLVM_IBD_WIRE_BYTES_STORE` | `true` | `src/node/parallel_ibd/local_block.rs` | Stores raw wire bytes directly to flat block files during IBD. |
| `BLVM_IBD_YIELD_INTERVAL` | `0` (off) | `src/node/parallel_ibd/mod.rs` | Cooperative yield cadence in tight validation loops. |
| `BLVM_PREFETCH_QUEUE_SIZE` | Auto | `src/node/parallel_ibd/mod.rs` | Prefetch stage channel capacity. |
| `BLVM_PREFETCH_WORKERS` | Auto | `src/node/parallel_ibd/mod.rs` | Number of UTXO prefetch worker threads. |
| `BLVM_UTXO_PREFETCH_LOOKAHEAD` | Auto | `src/node/parallel_ibd/mod.rs` | Lookahead depth for UTXO prefetching. |
| `BLVM_VERIFY_IBD_UTXO_MUHASH` | `false` | `src/config/ibd.rs`, `src/node/mod.rs` | Enables full UTXO MuHash verification check on IBD completion. |

---

## 2. IBD UTXO Engine, RAM Index (P9), & Durability

| Variable | Default | Owner | Why It Exists |
|---|---|---|---|
| `BLVM_ENGINE_COMMIT` | `true` | `src/storage/ibd_engine/database.rs` | Controls durable two-slot commit protocol in the UTXO engine. |
| `BLVM_FLAT_BLOCK_FILES` | `true` | `src/storage/flat_block_files.rs` | Flat `blk`/`rev` segment storage toggle (compatibility opt-out to inline LMDB). |
| `BLVM_IBD_AGGRESSIVE_REPAIR` | `false` | `src/storage/ibd_autorepair.rs` | Permits destructive wipe-and-rebuild during crash autorepair when requested. |
| `BLVM_IBD_ASYNC_DISK_SPILL` | `true` | `src/storage/ibd_engine/disk_index.rs` | Asynchronous background disk spill worker toggle. |
| `BLVM_IBD_COMPACT_MAX_ENTRIES` | Tier default | `src/storage/ibd_engine/disk_index.rs` | Caps per-pass disk compaction entry count for write-stall bounding. |
| `BLVM_IBD_DISK_FAN_IN` | `4` | `src/storage/ibd_engine/disk_index.rs` | Disk segment merge fan-in threshold. |
| `BLVM_IBD_ENGINE_MUHASH` | `true` | `src/config/ibd.rs` | Enables incremental MuHash tracking in the UTXO engine. |
| `BLVM_IBD_ENGINE_MUHASH_INTERVAL` | `1000` | `src/config/ibd.rs` | Height cadence for MuHash checkpoint verification. |
| `BLVM_IBD_ENGINE_PATH` | `<datadir>/ibd_engine` | `src/config/ibd.rs` | Overrides UTXO engine storage directory (e.g., separate NVMe device). |
| `BLVM_IBD_HOT_PIN` | `true` | `src/storage/ibd_engine/disk_segment.rs` | Keeps hot recent disk segments pinned in RAM to avoid repeated preads. |
| `BLVM_IBD_HOT_PIN_MAX_ENTRIES` | Tier default | `src/storage/ibd_engine/disk_segment.rs` | Maximum entries eligible for hot segment pinning. |
| `BLVM_IBD_HOT_PIN_MAX_SEGS` | Tier default | `src/storage/ibd_engine/disk_segment.rs` | Maximum number of disk segments hot-pinned concurrently. |
| `BLVM_IBD_HOT_PIN_MIN_ENTRIES` | Tier default | `src/storage/ibd_engine/disk_segment.rs` | Minimum segment size for hot-pin eligibility. |
| `BLVM_IBD_RAM_INDEX` | `auto` (default via PR #211; `0` disables) | `src/storage/ibd_engine/ram_index.rs` | P9 flat open-addressed RAM UTXO index (`auto`, `full`, `bounded`, `0`). |
| `BLVM_IBD_RAM_INDEX_MAX_MB` | Auto from RSS budget | `src/storage/ibd_engine/ram_index.rs` | Explicit RAM cap (MiB) for the P9 `BoundedCache` tier. |
| `BLVM_IBD_RAM_INDEX_SHADOW` | `false` | `src/storage/ibd_engine/ram_index.rs` | Cross-checks every P9 RAM index lookup against `DiskIndex` (`0` mismatch gate). |
| `BLVM_IBD_SKIP_AUTOREPAIR` | `false` | `src/storage/ibd_autorepair.rs` | Disables startup autorepair for forensic crash inspection. |
| `BLVM_IBD_TABLE_VIEW_RAM_MB` | Auto | `src/storage/ibd_engine/database.rs` | Memory budget for UtxoTable read-view cache. |
| `BLVM_IBD_VIEW_RAM_MB` | Auto | `src/storage/ibd_engine/database.rs` | Memory budget for UTXO index view layer. |

---

## 3. Memory & Resource Budgeting

| Variable | Default | Owner | Why It Exists |
|---|---|---|---|
| `BLVM_DBCACHE_MB` | Auto | `src/storage/database/mod.rs`, `heed3_impl.rs` | Bitcoin Core-compatible database cache target (MiB). |
| `BLVM_IBD_FORCE_PRESSURE` | Unset | `src/node/parallel_ibd/memory.rs` | Forces a `PressureLevel` (`elevated`/`critical`/`emergency`) in tests/chaos runs. |
| `BLVM_PROC_ANON_KILL_MB` | Unset | `src/node/parallel_ibd/mod_tests.rs` | Test-only threshold for anonymous RSS watchdog tests. |
| `BLVM_RAM_GB` | Auto-detected | `src/utils/ram_tier.rs` | Overrides detected host RAM (GiB) for container/test tier simulation. |
| `BLVM_RSS_BUDGET_MB` | Auto from host/cgroup | `src/node/parallel_ibd/memory.rs` | Explicit process RSS budget (MiB) for `MemoryGuard` and P9 sizing. |
| `BLVM_SYS_AVAIL_MB` | Auto-detected | `src/node/parallel_ibd/memory.rs`, `ram_tier.rs` | Overrides detected available RAM (MiB) for tier tests. |
| `BLVM_TOTAL_RAM_MB` | Auto-detected | `src/node/parallel_ibd/memory.rs`, `ram_tier.rs` | Overrides detected total RAM (MiB) for tier tests. |
| `BLVM_UTXO_CACHE_MAX_MB` | Auto from RSS budget | `src/node/parallel_ibd/memory.rs` | Upper bound on UTXO cache memory allocation (MiB). |

---

## 4. Download, Peer Roster & Legacy `ChunkAssigner` Transition Knobs

| Variable | Default | Owner | Why It Exists |
|---|---|---|---|
| `BLVM_IBD_FRONTIER_HELPERS` | `8` | `src/node/parallel_ibd/frontier_driver.rs` | Caps temporary `BlockRelayOnly` helper peers for the P8 frontier scheduler (`0` disables). |
| `BLVM_IBD_ROSTER_TARGET` | `48` | `src/node/parallel_ibd/mod.rs` | Target outbound IBD peer roster size. |
| `BLVM_IBD_ROSTER_TOPUP_SECS` | `30` | `src/node/parallel_ibd/mod.rs` | Interval for topping up under-populated IBD peer rosters. |
| `BLVM_IBD_PEER_DEPTH` | `16` | `src/node/parallel_ibd/mod.rs` | Per-peer pipelined `getdata` depth. |
| `BLVM_IBD_PEER_ROTATE_MAX_MBPS` | `8.0` | `src/node/parallel_ibd/download_parts/gap.rs` | Bandwidth ceiling below which slow peers are eligible for rotation. |
| `BLVM_IBD_PEER_ROTATE_MIN_SCORED` | `8` | `src/node/parallel_ibd/mod.rs` | Minimum scored peers required before rotating slow peers. |
| `BLVM_IBD_PEER_ROTATE_SECS` | `60` | `src/node/parallel_ibd/mod.rs` | Minimum interval between slow-peer rotations. |
| `BLVM_IBD_DEEP_STAGE_AHEAD` | `16384` (`0` in tests) | `src/node/parallel_ibd/mod.rs` | Disk-backed deep staging horizon ahead of validation tip. |
| `BLVM_IBD_DOWNLOAD_JOIN_SECS` | `30` | `src/node/parallel_ibd/mod.rs` | Graceful shutdown wait for download workers. |
| `BLVM_IBD_EMPTY_WITNESS_MAX` | `4` | `src/node/parallel_ibd/download_parts/gap.rs` | Max empty-witness replies before aborting/rotating a non-SegWit peer. |
| `BLVM_IBD_STALL_ABORT_GAP_FETCH` | `true` | `src/node/parallel_ibd/local_block.rs` | Controls abort-on-stall behavior for local gap fetches. |
| `BLVM_IBD_TIP_PROBE` | `true` | `src/node/parallel_ibd/tip_probe.rs` | Enables tip-peer latency probing. |
| `BLVM_IBD_WAN_SINGLE_PEER` | `false` | `src/node/parallel_ibd/mod.rs` | Forces single-peer WAN path (used by lone-peer regression tests). |
| `BLVM_IBD_A6M_FLOOR_ROTATE_COOLDOWN` | `120` | `src/node/parallel_ibd/chunk_assigner.rs` | Legacy `ChunkAssigner` transition knob (retires when `ChunkAssigner` is removed). |
| `BLVM_IBD_A6M_GD_SLOW_FEEDER_KEEP` | `4` | `src/node/parallel_ibd/chunk_assigner.rs` | Legacy `ChunkAssigner` transition knob. |
| `BLVM_IBD_A6M_GD_SLOW_TIP_BPS_KEEP` | `0.0` | `src/node/parallel_ibd/chunk_assigner.rs` | Legacy `ChunkAssigner` transition knob. |
| `BLVM_IBD_A6M_MAX_GETDATA_MS` | `800` | `src/node/parallel_ibd/chunk_assigner.rs` | Legacy `ChunkAssigner` transition knob. |
| `BLVM_IBD_A6M_MIN_BPS` | `40.0` | `src/node/parallel_ibd/chunk_assigner.rs` | Legacy `ChunkAssigner` transition knob. |
| `BLVM_IBD_A6M_RECENT_WINDOW_SECS` | `60` | `src/node/parallel_ibd/chunk_assigner.rs` | Legacy `ChunkAssigner` transition knob. |
| `BLVM_IBD_A6M_ROTATE_COOLDOWN` | `600` | `src/node/parallel_ibd/chunk_assigner.rs` | Legacy `ChunkAssigner` transition knob. |
| `BLVM_IBD_A6M_TENURE_SECS` | `300` | `src/node/parallel_ibd/chunk_assigner.rs` | Legacy `ChunkAssigner` transition knob. |
| `BLVM_IBD_ASSIGN` | `window` | `src/node/parallel_ibd/chunk_assigner_parts/impl_window.rs` | Legacy `ChunkAssigner` window/legacy assignment selector. |
| `BLVM_IBD_C1G_FREEZE_ON_HOLES` | `true` | `src/node/parallel_ibd/chunk_assigner_parts/impl_assign.rs` | Legacy `ChunkAssigner` transition knob (covered by unit tests). |
| `BLVM_IBD_C1I_MIN_CONTIG` | `8` | `src/node/parallel_ibd/chunk_assigner_parts/impl_assign.rs` | Legacy `ChunkAssigner` transition knob (covered by unit tests). |
| `BLVM_IBD_C1T_TIP_RACE_MS` | `120` | `src/node/parallel_ibd/chunk_assigner_parts/impl_tip_hole.rs` | Legacy `ChunkAssigner` transition knob (covered by unit tests). |
| `BLVM_IBD_CHEESE_HERO_H_COOLDOWN_SECS` | `15` | `src/node/parallel_ibd/chunk_assigner_parts/impl_tip_hole.rs` | Legacy `ChunkAssigner` transition knob. |
| `BLVM_IBD_GAP_FETCHERS` | `1` | `src/node/parallel_ibd/chunk_assigner_parts/impl_flight.rs` | Legacy `ChunkAssigner` transition knob. |
| `BLVM_IBD_GAP_PREEMPT_BATCH` | `16` | `src/node/parallel_ibd/chunk_assigner_parts/impl_flight.rs` | Legacy `ChunkAssigner` transition knob. |
| `BLVM_IBD_GD_SLOW_PIN_PROTECT_SECS` | `30` | `src/node/parallel_ibd/chunk_assigner.rs` | Legacy `ChunkAssigner` transition knob. |
| `BLVM_IBD_HANDOFF_PRIME` | `true` | `src/node/parallel_ibd/chunk_assigner_parts/impl_assign.rs` | Legacy `ChunkAssigner` transition knob. |
| `BLVM_IBD_HOLE_ANY` | `true` | `src/node/parallel_ibd/chunk_assigner_parts/impl_assign.rs` | Legacy `ChunkAssigner` transition knob. |
| `BLVM_IBD_H_SLOW_ROTATE` | `true` | `src/node/parallel_ibd/chunk_assigner.rs` | Legacy `ChunkAssigner` transition knob. |
| `BLVM_IBD_MUTE_SINGLE_REOPEN_SECS` | `3` | `src/node/parallel_ibd/chunk_assigner_parts/impl_tip_hole.rs` | Legacy `ChunkAssigner` transition knob. |
| `BLVM_IBD_NO_FARM` | `false` | `src/node/parallel_ibd/chunk_assigner_parts/impl_tip_hole.rs` | Legacy `ChunkAssigner` transition knob. |
| `BLVM_IBD_NO_TIP_ABORT` | `false` | `src/node/parallel_ibd/chunk_assigner_parts/impl_tip_hole.rs` | Legacy `ChunkAssigner` transition knob. |
| `BLVM_IBD_RUNWAY_TILE` | `64` | `src/node/parallel_ibd/chunk_assigner_parts/impl_tip_hole.rs` | Legacy `ChunkAssigner` transition knob. |
| `BLVM_IBD_RUNWAY_TILE_FROM` | `0` | `src/node/parallel_ibd/chunk_assigner_parts/impl_tip_hole.rs` | Legacy `ChunkAssigner` transition knob. |
| `BLVM_IBD_RUNWAY_TILE_MIN` | `4` | `src/node/parallel_ibd/chunk_assigner_parts/impl_tip_hole.rs` | Legacy `ChunkAssigner` transition knob. |
| `BLVM_IBD_TIP_ADMIT_TIGHT` | `false` | `src/node/parallel_ibd/mod.rs` | Legacy `ChunkAssigner` transition knob. |
| `BLVM_IBD_TIP_DEDUP_REARM_MS` | `250` | `src/node/parallel_ibd/chunk_assigner_parts/impl_assign.rs` | Legacy `ChunkAssigner` transition knob. |
| `BLVM_IBD_TIP_EMPTY_BRIDGE_CAP_TRIGGER_SECS` | `6` | `src/node/parallel_ibd/download_parts/gap.rs` | Legacy `ChunkAssigner` transition knob. |
| `BLVM_IBD_TIP_GAP_TIMEOUT_SECS` | `12` | `src/node/parallel_ibd/download_parts/gap.rs` | Legacy `ChunkAssigner` transition knob. |
| `BLVM_IBD_TIP_HEDGE_MS` | `500` | `src/node/parallel_ibd/mod.rs` | Legacy `ChunkAssigner` transition knob. |
| `BLVM_IBD_TIP_HEDGE_N` | `1` | `src/node/parallel_ibd/mod.rs` | Legacy `ChunkAssigner` transition knob. |
| `BLVM_IBD_TIP_HOLEY_PENDING_CAP_SECS` | `8` | `src/node/parallel_ibd/download_parts/gap.rs` | Legacy `ChunkAssigner` transition knob. |
| `BLVM_IBD_TIP_HOLE_CAP_TRIGGER_SECS` | `4` | `src/node/parallel_ibd/download_parts/gap.rs` | Legacy `ChunkAssigner` transition knob. |
| `BLVM_IBD_TIP_HOLE_GAP_TIMEOUT_SECS` | `8` | `src/node/parallel_ibd/download_parts/gap.rs` | Legacy `ChunkAssigner` transition knob. |
| `BLVM_IBD_TIP_HOLE_SLOW_FILL_CAP` | `16` | `src/node/parallel_ibd/policy.rs` | Legacy `ChunkAssigner` transition knob. |
| `BLVM_IBD_TIP_HOLE_SOLE_FLOOR_RECOVER_MS` | `5000` | `src/node/parallel_ibd/policy.rs` | Legacy `ChunkAssigner` transition knob. |
| `BLVM_IBD_TIP_HOLE_WARM_CAP` | `64` | `src/node/parallel_ibd/policy.rs` | Legacy `ChunkAssigner` transition knob. |
| `BLVM_IBD_TIP_OWNER_MUTE_COOLDOWN_SECS` | `60` | `src/node/parallel_ibd/chunk_assigner_parts/impl_tip_hole.rs` | Legacy `ChunkAssigner` transition knob. |
| `BLVM_IBD_TIP_PARTITION_WINDOW` | `128` | `src/node/parallel_ibd/chunk_assigner_parts/impl_flight.rs` | Legacy `ChunkAssigner` transition knob. |
| `BLVM_IBD_TIP_RUNWAY_STRIPE` | `64` | `src/node/parallel_ibd/chunk_assigner_parts/impl_flight.rs` | Legacy `ChunkAssigner` transition knob. |
| `BLVM_IBD_TIP_SLOW_DRIP_WINDOW_SECS` | `30` | `src/node/parallel_ibd/chunk_assigner_parts/impl_tip_hole.rs` | Legacy `ChunkAssigner` transition knob. |
| `BLVM_IBD_TIP_TRIAL` | `true` | `src/node/parallel_ibd/chunk_assigner_parts/impl_tip_hole.rs` | Legacy `ChunkAssigner` transition knob. |
| `BLVM_IBD_TIP_TRIAL_AWAIT_SECS` | `3` | `src/node/parallel_ibd/chunk_assigner_parts/impl_tip_hole.rs` | Legacy `ChunkAssigner` transition knob. |
| `BLVM_IBD_TIP_TRIAL_COOLDOWN_SECS` | `30` | `src/node/parallel_ibd/chunk_assigner_parts/impl_tip_hole.rs` | Legacy `ChunkAssigner` transition knob. |
| `BLVM_IBD_TIP_TRIAL_POST_OPEN_MS` | `500` | `src/node/parallel_ibd/chunk_assigner_parts/impl_tip_hole.rs` | Legacy `ChunkAssigner` transition knob. |
| `BLVM_IBD_TIP_TRIAL_SECS` | `8` | `src/node/parallel_ibd/chunk_assigner_parts/impl_tip_hole.rs` | Legacy `ChunkAssigner` transition knob. |
| `BLVM_IBD_TOP_PEER_IN_FLIGHT` | `1` | `src/node/parallel_ibd/chunk_assigner_tests.rs` | Unit-test harness check for legacy `ChunkAssigner`. |
| `BLVM_IBD_WAN_BULK_TIP_GAP_AHEAD` | `2048` | `src/node/parallel_ibd/mod.rs` | Legacy `ChunkAssigner` transition knob. |
| `BLVM_IBD_WAN_TIP_CLAIM_KEEP` | `false` | `src/node/parallel_ibd/chunk_assigner_parts/impl_assign.rs` | Legacy `ChunkAssigner` transition knob. |
| `BLVM_IBD_WEAK_STICKY_OPEN_MS` | `2000` | `src/node/parallel_ibd/chunk_assigner_parts/impl_tip_hole.rs` | Legacy `ChunkAssigner` transition knob. |
| `BLVM_IBD_WIDE_RUNWAY` | `false` | `src/node/parallel_ibd/mod.rs` | Legacy `ChunkAssigner` transition knob. |

---

## 5. Synthetic WAN & Crash Fault-Injection Harness (Test-Only)

| Variable | Default | Owner | Why It Exists |
|---|---|---|---|
| `BLVM_IBD_ALLOW_ZERO_PEERS` | `false` | `src/node/parallel_ibd/synthetic_wan.rs` | Allows synthetic offline IBD harness to run without live network peers. |
| `BLVM_IBD_SYNTH_DEDUP_REARM_MS` | `250` | `src/node/parallel_ibd/chunk_assigner_parts/impl_assign.rs` | Synthetic WAN dedup re-arm timer for reproducible tests. |
| `BLVM_IBD_SYNTH_GETDATA_DELAY_MS` | `0` | `src/node/parallel_ibd/synthetic_wan.rs` | Injects uniform synthetic `getdata` latency in offline tests. |
| `BLVM_IBD_SYNTH_GETDATA_DELAY_PEER_MS` | Unset | `src/node/parallel_ibd/synthetic_wan.rs` | Injects per-peer synthetic `getdata` latency profiles. |
| `BLVM_IBD_SYNTH_REPLAY` | `false` | `src/node/parallel_ibd/synthetic_wan.rs` | Activates synthetic replay source in tests. |
| `BLVM_IBD_SYNTH_WAN` | `false` | `src/node/parallel_ibd/synthetic_wan.rs` | Activates synthetic multi-peer WAN simulation harness. |
| `BLVM_IBD_SYNTH_WAN_BODY_TIP` | Unset | `src/node/parallel_ibd/synthetic_wan.rs` | Sets synthetic pre-existing body tip height. |
| `BLVM_IBD_SYNTH_WAN_FORCE_PEERS` | Unset | `src/node/parallel_ibd/synthetic_wan.rs` | Overrides synthetic peer count/topology. |
| `BLVM_IBD_SYNTH_WAN_PEER_COUNT` | `8` | `src/node/parallel_ibd/synthetic_wan.rs` | Number of virtual peers in synthetic WAN tests. |
| `BLVM_P1_SIGKILL_READY` | Unset | `src/storage/ibd_engine/database.rs` | Commit-protocol SIGKILL fault-injection point (commit ready). |
| `BLVM_P1_SIGKILL_SEAL` | Unset | `src/storage/ibd_engine/database.rs` | Commit-protocol SIGKILL fault-injection point (before/after seal). |
| `BLVM_P1_SIGKILL_START` | Unset | `src/storage/ibd_engine/database.rs` | Commit-protocol SIGKILL fault-injection point (commit start). |
| `BLVM_P1_SIGKILL_TABLE` | Unset | `src/storage/ibd_engine/database.rs` | Commit-protocol SIGKILL fault-injection point (after table append). |
| `BLVM_P1_SIGKILL_TAIL` | Unset | `src/storage/ibd_engine/database.rs` | Commit-protocol SIGKILL fault-injection point (tail flush). |
| `BLVM_TEST_UTXO_ENCODE_FAIL` | Unset | `src/storage/ibd_utxo_store.rs` | Unit-test fault injection for UTXO encoding error path. |

---

## 6. Storage Backends (LMDB / Heed3 & RocksDB)

| Variable | Default | Owner | Why It Exists |
|---|---|---|---|
| `BLVM_DATABASE_BACKEND` | `heed3` | `src/storage/rkyv_codec.rs` | Selects storage backend implementation. |
| `BLVM_DISABLE_SST_GC` | `false` | `src/storage/database/mod.rs` | Disables RocksDB SST garbage collection for diagnostics. |
| `BLVM_HEED3_COPY_RANGE_DONTNEED` | `true` | `src/storage/database/heed3_impl.rs` | Issues `POSIX_FADV_DONTNEED` during LMDB copy-range operations. |
| `BLVM_HEED3_COPY_RANGE_PREAD` | `true` | `src/storage/database/heed3_impl.rs` | Uses `pread` path for large LMDB range copies. |
| `BLVM_HEED3_MAP_SIZE_HARD` | Unset | `src/storage/database/heed3_impl.rs` | Hard upper cap on LMDB `map_size` growth. |
| `BLVM_HEED3_MAP_SIZE_MB` | Auto | `src/storage/database/heed3_impl.rs` | Initial LMDB `map_size` (MiB). |
| `BLVM_HEED3_MAX_DBS` | `64` | `src/storage/database/heed3_impl.rs` | Maximum named LMDB databases per environment. |
| `BLVM_HEED3_MAX_READERS` | `256` | `src/storage/database/heed3_impl.rs` | Maximum concurrent LMDB reader slots. |
| `BLVM_HEED3_MDB_HEADROOM_MB` | Auto | `src/storage/database/heed3_impl.rs` | Target free-space headroom before auto-growing LMDB map. |
| `BLVM_HEED3_MDB_MIN_HEADROOM_MB` | Auto | `src/storage/database/heed3_impl.rs` | Minimum LMDB headroom floor. |
| `BLVM_HEED3_PHASE3_HEADROOM_MB` | Auto | `src/storage/mod.rs` | LMDB headroom reserved for Phase 3 flush/compaction. |
| `BLVM_IBD_MADVISE_THRESHOLD_GB` | Auto | `src/storage/database/heed3_impl.rs` | File-size threshold (GiB) for applying `MADV_RANDOM`/`DONTNEED` on LMDB mmap. |
| `BLVM_IBD_UTXO_MAP_SIZE_MB` | Auto | `src/storage/database/mod.rs` | Initial LMDB map size for the UTXO environment. |
| `BLVM_MODULE_HEED3_MAP_SIZE_MB` | `256` | `src/storage/database/heed3_impl.rs` | LMDB map size for module private storage environments. |
| `BLVM_MODULE_HEED3_MAX_DBS` | `16` | `src/storage/database/heed3_impl.rs` | Max named DBs for module private storage environments. |
| `BLVM_ROCKSDB_BYTES_PER_SYNC` | `1048576` | `src/storage/database/mod.rs` | RocksDB background `bytes_per_sync` throttle. |
| `BLVM_ROCKSDB_DIRECT_IO_COMPACTION` | `false` | `src/storage/database/mod.rs` | Enables O_DIRECT for RocksDB compaction I/O. |
| `BLVM_ROCKSDB_IBD_MAX_WB_NUM` | Auto | `src/storage/database/mod.rs` | Max RocksDB memtables during IBD. |
| `BLVM_ROCKSDB_IBD_UTXOS_L0_TRIGGER` | Auto | `src/storage/database/mod.rs` | RocksDB UTXO CF L0 compaction trigger during IBD. |
| `BLVM_ROCKSDB_IBD_WB_MB` | Auto | `src/storage/database/mod.rs` | RocksDB write-buffer size (MiB) during IBD. |
| `BLVM_ROCKSDB_LEVEL0_COMPACTION_TRIGGER` | `4` | `src/storage/database/mod.rs` | RocksDB L0 file count compaction trigger. |
| `BLVM_ROCKSDB_MAX_BACKGROUND_COMPACTIONS` | Auto | `src/storage/database/mod.rs` | Max concurrent RocksDB compaction threads. |
| `BLVM_ROCKSDB_MAX_BACKGROUND_FLUSHES` | Auto | `src/storage/database/mod.rs` | Max concurrent RocksDB flush threads. |
| `BLVM_ROCKSDB_MAX_SUBCOMPACTIONS` | Auto | `src/storage/database/mod.rs` | RocksDB subcompaction parallelism. |
| `BLVM_ROCKSDB_PARALLELISM` | Auto | `src/storage/database/mod.rs` | RocksDB background thread pool size. |
| `BLVM_ROCKSDB_UTXO_BLOCK_CACHE_MB` | Auto | `src/storage/database/mod.rs` | RocksDB UTXO column-family block cache size (MiB). |
| `BLVM_ROCKSDB_WBM_MB` | Auto | `src/storage/database/mod.rs` | RocksDB WriteBufferManager total cap (MiB). |
| `BLVM_ROCKSDB_WRITE_BUFFER_MB` | Auto | `src/storage/database/mod.rs` | RocksDB default write-buffer size (MiB). |
| `BLVM_STORAGE_VALUE_CODEC` | `bincode` / `rkyv` | `src/storage/rkyv_codec.rs`, `utxo_value_codec.rs` | Selects serialized value codec for storage records. |

---

## 7. Node Operations, Serving & Bitcoin Core Migration

| Variable | Default | Owner | Why It Exists |
|---|---|---|---|
| `BLVM_AUTO_MIGRATE_CORE` | `false` | `src/config/storage.rs` | Enables automatic import from an existing Bitcoin Core datadir on startup. |
| `BLVM_CORE_MIGRATE_BLOCK_BATCH` | `500` | `src/storage/bitcoin_core_migrate.rs` | Batch size for importing blocks from Bitcoin Core. |
| `BLVM_CORE_MIGRATE_BLOCK_WORKERS` | Auto | `src/storage/bitcoin_core_migrate.rs` | Worker threads for Bitcoin Core block migration. |
| `BLVM_CORE_MIGRATE_DESTINATION` | Unset | `src/config/storage.rs` | Target datadir path for Bitcoin Core migration. |
| `BLVM_CORE_MIGRATE_STOP_AFTER` | Unset | `src/storage/bitcoin_core_migrate.rs` | Stops Core migration after a given height for testing. |
| `BLVM_GETDATA_SERVE_PIPE` | `true` | `src/config/ibd.rs`, `network/` | Enables pipelined `getdata` block serving for outbound peers. |
| `BLVM_LOG_LEVEL` | `info` | `src/utils/logging.rs` | Global tracing log level override. |
| `BLVM_REUSE_CORE_BLOCK_FILES` | `false` | `src/config/storage.rs` | Reads Bitcoin Core `blk*.dat` files directly without copying. |
| `BLVM_RPC_RATE_LIMIT_WHEN_AUTH_DISABLED` | `true` | `src/config/mod.rs` | Enforces RPC rate limits when RPC authentication is disabled. |
| `BLVM_SERVE_ONLY` | `false` | `src/config/ibd.rs` | Runs the node in block-serving mode without initiating IBD. |
