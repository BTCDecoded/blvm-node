# blvm-node Configuration Guide

## Overview

Covers configuration options for blvm-node, including RBF modes, mempool policies, and other node settings.

**Precedence, highest first:** CLI, then environment, then the config file, then the built-in default. An omitted table stays at the built-in default. A present table fills every key from that table's defaults.

RocksDB file settings follow environment, then file, then the built-in default. Heed3 map size follows a caller override, then the environment, then the file, then disk auto-tune.

## Assume-valid

`[block_validation]` has `assume_valid_height` and `assume_valid_hash`. Signatures skip only when the connected block is below that height, the block is on that pin's chain, chainwork is at least the minimum, the hash is set, and the pin is more than two weeks of proof-equivalent time behind the best header. A height with no hash does not skip. A build without the `production` feature does not skip.

With no `[block_validation]` table, the binary seeds mainnet `912683` with the checked header hash, testnet `4550000`, and signet `267665`. `local` and `minimal-hardened` do not get that seed. Testnet and signet leave the hash unset. Their log says script checks still run until a hash is set. Testnet4 and regtest seed `0`.

`BLVM_ASSUME_VALID_HEIGHT` overrides the height only. There is no hash environment variable. `--assumevalid` with 64 hex digits sets the hash and keeps the seeded or file height. `--noassumevalid` and `--assumevalid 0` clear both. A 64-character block id in the file or on the CLI is stored in the internal byte order `connect_block` compares.

## Table of Contents

1. [RBF Configuration](#rbf-configuration)
2. [Mempool Policies](#mempool-policies)
3. [Fee Estimator](#fee-estimator)
4. [Network Configuration](#network-configuration)
5. [Storage Configuration](#storage-configuration)
6. [Module Configuration](#module-configuration)
7. [RPC Configuration](#rpc-configuration)
8. [Example Configurations](#example-configurations)

## RBF Configuration

See [RBF_CONFIGURATION.md](./RBF_CONFIGURATION.md) for detailed RBF configuration guide.

### Quick Reference

```toml
[rbf]
mode = "standard"  # disabled, conservative, standard, aggressive
min_fee_rate_multiplier = 1.1
min_fee_bump_satoshis = 1000
min_confirmations = 0
allow_package_replacements = true
max_replacements_per_tx = 10
cooldown_seconds = 60
```

## Mempool Policies

See [MEMPOOL_POLICIES.md](./MEMPOOL_POLICIES.md) for detailed mempool policy guide.

### Quick Reference

```toml
[mempool]
max_mempool_mb = 300
max_mempool_txs = 100000
min_relay_fee_rate = 1  # sat/vB
min_tx_fee = 1000
incremental_relay_fee = 1000
max_ancestor_count = 25
max_ancestor_size = 101000
max_descendant_count = 25
max_descendant_size = 101000
eviction_strategy = "lowest_fee_rate"
mempool_expiry_hours = 336
persist_mempool = false
mempool_persistence_path = "data/mempool.dat"
```

## Fee Estimator

Omit `[fees]` to use the built-in defaults. The estimator stays on. Bucket spacing, decays, and success thresholds are fixed. Setting both `history_enabled` and `mempool_enabled` to false is a startup error. Every other key is rejected by name when it is outside the range below.

`health_required` omitted is false on regtest and true on every other network.

```toml
[fees]
enabled = true
history_enabled = true
mempool_enabled = true
allow_mempool_only = true

mempool_horizon_blocks = 1            # 1..=12
mempool_percentile_conservative = 50  # 1..=99; a lower percentile is a higher rate
mempool_percentile_economical = 75    # 1..=99, and >= conservative
projection_full_threshold = 0.95      # 0.0 disables the short-block floor

health_window_blocks = 6              # 1..=144
health_min_ratio = 0.75               # 0.0..=1.0
# health_required = true

recompute_interval_secs = 7           # 1..=300
multiplier = 1.0                      # 0.5..=10.0; scales the estimate, not the floor
# min_fee_sat_per_kvb = 1000          # optional extra floor, sat/kvB, with the relay floor

state_path = "data/fee_estimator.dat"
persist_interval_blocks = 6           # 1..=1008
max_state_age_blocks = 6048
# eval_log_path = "data/fee-eval.jsonl"  # optional; one JSONL line per accepted block

lnd_targets = [1, 2, 3, 6, 12, 24, 48, 144, 504, 1008]
```

`lnd_targets` is used only by `GET /api/v1/fees/lnd`. JSON-RPC `estimatesmartfee` and the REST fee routes are in [RPC_REFERENCE.md](./RPC_REFERENCE.md). When `eval_log_path` is set, each accepted block appends the pre-block quotes and that block's fee-rate band. `scripts/score-fee-eval.py` scores the file.

## Network Configuration

`NodeConfig` has **no** `[network]` table. Use top-level keys (and optional `[network_timing]`, etc.):

```toml
listen_addr = "0.0.0.0:8333"
max_peers = 100
protocol_version = "mainnet"
transport_preference = "tcponly"
enable_self_advertisement = true
```

Advertising an **external** reachable address for inbound peers is **not** a single `external_address` field in current `NodeConfig` — use **`enable_self_advertisement`**, **`persistent_peers`**, and operational discovery (DNS, `addnode`-style peers) as appropriate. **JSON-RPC listen** is set by the **`blvm`** process (`--rpc-addr` / `BLVM_RPC_ADDR`), not a `bind_address` key in this file.

## Storage Configuration

```toml
[storage]
data_dir = "data"
database_backend = "auto"  # typical `blvm` build: heed3 (LMDB); or force "heed3" | "rocksdb" | "redb"
```

Database backend options:
- **auto** (config default): **heed3 (LMDB)** when the `heed3` feature is enabled (standard release builds), else RocksDB, then redb — see `default_backend()` in `blvm-node`
- **heed3**: LMDB + rkyv UTXO encoding; zero-copy reads (requires `heed3` feature + liblmdb)
- **rocksdb**: High-performance; common on-disk layout interop
- **redb**: Pure-Rust embedded ACID database (common in minimal / no-RocksDB builds)
- **sled**: Retired empty feature. Naming it returns an error; it does not open a store.

### Advanced Indexing

```toml
[storage.indexing]
enable_address_index = false
enable_value_index = false
strategy = "eager"  # or "lazy" (defer until query / background_indexing thread)
max_indexed_addresses = 0  # 0 = unlimited
enable_compression = false  # zstd index blobs; requires compression (blvm default features)
background_indexing = false  # lazy only: txindex-bg thread after block connect
```

## Module Configuration

Each module reads `{modules.data_dir}/{manifest name}/config.toml`. `[modules.<manifest name>]` overrides only fields that module marks for the environment overlay. The manifest name is the table key.

Payment is that module file alone. A `[payment]` table in the node file is ignored. Miner TCP is `[modules.blvm-stratum-v2]`, not `[stratum_v2]` and not `[modules.stratum-v2]`. `[stratum_v2]` only sets `p2p_stratum_demux`.

```toml
[modules.blvm-selective-sync]
witness_mode = "strict"
```

### WebAssembly in-process modules (`wasm-modules`)

When **`blvm-sdk`** loads guests with wasmtime (`wasm-modules`), optional **`[modules.<name>]`** string keys configure embedder budgets (defaults are suitable for maintainer-signed modules; tighten for untrusted WASM):

| Key | Meaning | Default |
|-----|---------|--------|
| `wasm_max_linear_memory_bytes` | Cap for guest linear memory (bytes) | `33554432` (32 MiB) |
| `wasm_fuel_per_invocation` | Fuel reset before each guest entry (`dispatch_*`, string exports) | `50000000` |
| `wasm_max_instances` | Max Wasm instances in the store | `8` |
| `wasm_max_tables` | Max tables | `64` |
| `wasm_max_memories` | Max memories | `4` |

Example:

```toml
[modules.my-wasm-mod]
wasm_max_linear_memory_bytes = "16777216"
wasm_fuel_per_invocation = "10000000"
```

## RPC configuration

**RPC listen address** is `rpc_addr` on `NodeConfig`. The `blvm` binary resolves CLI `--rpc-addr`, then `BLVM_RPC_ADDR`, then that field, then the network default. There is no `bind_address` key.

The optional **`[rpc]`** table configures **limits and rate limits** on the JSON-RPC server:

```toml
[rpc]
max_request_size_bytes = 1048576
rate_limit_when_auth_disabled = true
ip_rate_limit_burst = 50
ip_rate_limit_rate = 5
max_connections_per_ip_per_minute = 10
batch_rate_multiplier_cap = 10
connection_rate_limit_window_seconds = 60
```

**Authentication and token rate limits** use **`[rpc_auth]`** (documented in the **blvm-docs** configuration reference).

Optional **`rest_api`** / QUIC RPC are separate features; see node docs for `RestApiConfig` / `quinn` when enabled.

**Transport × authentication** (TCP JSON-RPC, QUIC, REST): [RPC transport × authentication](https://docs.btcdecoded.org/blvm/security/rpc-transport-auth-matrix.html).

**Deployment posture** (exposure classes, P2P, backups, modules): [Deployment posture](https://docs.btcdecoded.org/blvm/security/deployment-posture.html).

## Example Configurations

### Exchange Node (Conservative)

```toml
[rbf]
mode = "conservative"
min_fee_rate_multiplier = 2.0
min_fee_bump_satoshis = 5000
min_confirmations = 1
max_replacements_per_tx = 3
cooldown_seconds = 300

[mempool]
max_mempool_mb = 500
max_mempool_txs = 200000
min_relay_fee_rate = 2
eviction_strategy = "lowest_fee_rate"
max_ancestor_count = 25
max_descendant_count = 25
persist_mempool = true
```

### Mining Pool (Aggressive)

```toml
[rbf]
mode = "aggressive"
min_fee_rate_multiplier = 1.05
min_fee_bump_satoshis = 500
allow_package_replacements = true
max_replacements_per_tx = 10
cooldown_seconds = 60

[mempool]
max_mempool_mb = 1000
max_mempool_txs = 500000
min_relay_fee_rate = 1
eviction_strategy = "lowest_fee_rate"
max_ancestor_count = 50
max_descendant_count = 50
```

### Standard Node (Default)

```toml
[rbf]
mode = "standard"

[mempool]
max_mempool_mb = 300
max_mempool_txs = 100000
min_relay_fee_rate = 1
eviction_strategy = "lowest_fee_rate"
max_ancestor_count = 25
max_descendant_count = 25
```

## Best Practices

1. **Exchanges**: Use conservative RBF and higher fee thresholds
2. **Miners**: Use aggressive RBF and larger mempool sizes
3. **General Users**: Use standard/default settings
4. **High-Throughput Nodes**: Increase size limits and use aggressive eviction

## See Also

- [RBF_CONFIGURATION.md](./RBF_CONFIGURATION.md) - Detailed RBF configuration
- [MEMPOOL_POLICIES.md](./MEMPOOL_POLICIES.md) - Detailed mempool policy configuration
- [RPC_REFERENCE.md](./RPC_REFERENCE.md) - `estimatesmartfee` and the REST fee routes

