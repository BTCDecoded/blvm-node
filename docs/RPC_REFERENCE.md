# RPC API Reference

## Overview

Implements a JSON-RPC 2.0 API compatible with common Bitcoin RPC method names. API organized into categories: blockchain, network, mining, mempool, raw transactions, and control.

## Endpoints

**Default RPC Endpoint** (when `--rpc-addr` is omitted): mainnet `http://localhost:8332`, testnet `http://localhost:18332`, regtest `http://localhost:18443` (Core-aligned)

**Protocol**: HTTP POST with JSON-RPC 2.0

**Content-Type**: `application/json`

## Authentication

Authentication is optional. When enabled, use:
- **Token-based**: `Authorization: Bearer <token>`
- **Certificate-based**: TLS client certificates

For **TCP HTTP vs QUIC JSON-RPC vs REST** and which auth modes apply, see **[RPC transport × authentication](https://docs.btcdecoded.org/blvm/security/rpc-transport-auth-matrix.html)** (BLVM docs).

## Rate Limiting

Rate limiting is enforced per IP, per user, and per method. Default limits:
- Authenticated users: 100 burst, 10 req/sec
- Unauthenticated: 50 burst, 5 req/sec
- Per-method limits may override defaults

---

## Blockchain Methods

### getblockchaininfo

Returns blockchain state information.

**Parameters**: None

**Returns**:
```json
{
  "chain": "regtest",
  "blocks": 123456,
  "headers": 123456,
  "bestblockhash": "0000...",
  "difficulty": 4.656542373906925e-10,
  "mediantime": 1234567890,
  "verificationprogress": 1.0,
  "initialblockdownload": false,
  "chainwork": "0000...",
  "size_on_disk": 1234567890,
  "pruned": false,
  "pruneheight": 0,
  "automatic_pruning": false,
  "warnings": ""
}
```

`initialblockdownload` is true while the connected chain is behind the stored header tip, or while no header height is stored. `verificationprogress` is connected height divided by that header tip while the chain has not passed it, and `1.0` when both are zero. `pruneheight` is `0` when no prune height is stored. The method also returns `softforks`.

---

### getblock

Returns block information.

**Parameters**:
1. `hash` (string, required) - Block hash
2. `verbosity` (numeric, optional, default=1) - 0=hex, 1=JSON, 2=JSON with transaction details

**Returns**: Block data (format depends on verbosity)

**Example**:
```json
{
  "hash": "0000...",
  "confirmations": 1,
  "size": 285,
  "strippedsize": 285,
  "weight": 1140,
  "height": 123456,
  "version": 536870912,
  "versionHex": "20000000",
  "merkleroot": "0000...",
  "tx": ["txid1", "txid2"],
  "time": 1234567890,
  "mediantime": 1234567890,
  "nonce": 0,
  "bits": "207fffff",
  "difficulty": 4.656542373906925e-10,
  "chainwork": "0000...",
  "nTx": 2,
  "previousblockhash": "0000...",
  "nextblockhash": "0000..."
}
```

---

### getblockhash

Returns block hash for given height.

**Parameters**:
1. `height` (numeric, required) - Block height

**Returns**: Block hash (string)

---

### getblockheader

Returns block header information.

**Parameters**:
1. `hash` (string, required) - Block hash
2. `verbose` (boolean, optional, default=true) - Return JSON object vs hex string

**Returns**: Block header (JSON object or hex string)

---

### getbestblockhash

Returns hash of best (tip) block.

**Parameters**: None

**Returns**: Block hash (string)

---

### getblockcount

Returns current block height.

**Parameters**: None

**Returns**: Block height (numeric)

---

### getdifficulty

Returns current proof-of-work difficulty.

**Parameters**: None

**Returns**: Difficulty (numeric)

---

### gettxoutsetinfo

Returns UTXO set statistics.

**Parameters**: None

**Returns**:
```json
{
  "height": 123456,
  "bestblock": "0000...",
  "transactions": 1234567,
  "txouts": 2345678,
  "bogosize": 123456789,
  "muhash": "0000...",
  "disk_size": 1234567890,
  "total_amount": 21000000.0
}
```

---

### verifychain

Verifies blockchain database.

**Parameters**:
1. `checklevel` (numeric, optional, default=3) - Verification level (0-4)
2. `nblocks` (numeric, optional, default=6) - Number of blocks to check (0=all)

**Returns**: `true` if verification passed, `false` otherwise

---

### getchaintips

Returns information about all known chain tips.

**Parameters**: None

**Returns**: Array of chain tip objects

---

### getchaintxstats

Returns statistics about total number and rate of transactions.

**Parameters**:
1. `nblocks` (numeric, optional) - Number of blocks to analyze
2. `blockhash` (string, optional) - Block hash to analyze from

**Returns**: Transaction statistics

---

### getblockstats

Returns per-block statistics.

**Parameters**:
1. `hash_or_height` (string|numeric, required) - Block hash or height
2. `stats` (array, optional) - Specific stats to return

**Returns**: Block statistics

---

### pruneblockchain

Prunes the blockchain to specified height.

**Parameters**:
1. `height` (numeric, required) - Height to prune to

**Returns**: Pruned height (numeric)

---

### getpruneinfo

Returns pruning information.

**Parameters**: None

**Returns** (storage present, pruning manager absent):
```json
{
  "pruning_enabled": false,
  "mode": "disabled",
  "auto_prune": false,
  "current_height": 0
}
```

With a pruning manager, the object also includes `auto_prune_interval` (144), `keep_blocks`, `last_prune_height`, `total_blocks_pruned`, `total_blocks_kept`, `total_headers_kept`, and `total_storage_freed_bytes`.

---

### invalidateblock

Permanently marks a block as invalid.

**Parameters**:
1. `blockhash` (string, required) - Block hash to invalidate

**Returns**: `null` on success

---

### reconsiderblock

Removes invalidation status of a block, its ancestors, and its descendants, then activates the best valid chain.

**Parameters**:
1. `blockhash` (string, required) - Block hash to reconsider

**Returns**: `null` on success

---

### waitfornewblock

Waits for a new block and returns its hash.

**Parameters**:
1. `timeout` (numeric, optional, default=0) - Timeout in seconds (0=no timeout)

**Returns**: Block hash and height

---

### waitforblock

Waits for a specific block.

**Parameters**:
1. `blockhash` (string, required) - Block hash to wait for
2. `timeout` (numeric, optional, default=0) - Timeout in seconds

**Returns**: Block hash and height

---

### waitforblockheight

Waits for a specific block height.

**Parameters**:
1. `height` (numeric, required) - Block height to wait for
2. `timeout` (numeric, optional, default=0) - Timeout in seconds

**Returns**: Block hash and height

---

### getblockfilter

Returns BIP 157 compact block filter.

**Parameters**:
1. `blockhash` (string, required) - Block hash
2. `filtertype` (string, optional, default="basic") - Filter type

**Returns**: Block filter (hex string)

---

### getindexinfo

Returns status of optional indexes.

**Parameters**: None

**Returns**: Index status information

---

## Network Methods

### getnetworkinfo

Returns network information.

**Parameters**: None

**Returns**:
```json
{
  "version": 70015,
  "subversion": "/BLVM:0.3.9(Bitcoin Commons)/",
  "protocolversion": 70015,
  "localservices": "0000000000000001",
  "localrelay": true,
  "timeoffset": 0,
  "networkactive": true,
  "connections": 8,
  "networks": [...],
  "relayfee": 0.00001000,
  "incrementalfee": 0.00001000,
  "localaddresses": [],
  "warnings": ""
}
```

---

### getpeerinfo

Returns peer connection information.

**Parameters**: None

**Returns**: Array of peer objects

---

### getconnectioncount

Returns number of connections.

**Parameters**: None

**Returns**: Connection count (numeric)

---

### ping

Pings all connected peers.

**Parameters**: None

**Returns**: `null` on success

---

### addnode

Adds a node to the connection list.

**Parameters**:
1. `node` (string, required) - Node address (IP:port)
2. `command` (string, required) - "add", "remove", "onetry"

**Returns**: `null` on success

---

### disconnectnode

Disconnects from a peer. The connection is closed and its state is cleared before the call returns. A peer added with `addnode` is queued for reconnection, as after any other disconnect.

**Parameters**:
1. `address` (string, optional) - Peer address
2. `nodeid` (numeric, optional) - Peer node ID

**Returns**: `null` on success

---

### getnettotals

Returns network traffic statistics.

**Parameters**: None

**Returns**:
```json
{
  "totalbytesrecv": 1234567890,
  "totalbytessent": 1234567890,
  "timemillis": 1234567890123
}
```

---

### clearbanned

Clears all banned IPs.

**Parameters**: None

**Returns**: `null` on success

---

### setban

Bans or unbans an IP address. A ban also closes open connections from that IP.

**Parameters**:
1. `subnet` (string, required) - IP address or subnet
2. `command` (string, required) - "add" or "remove"
3. `bantime` (numeric, optional) - Ban duration in seconds
4. `absolute` (boolean, optional) - Use absolute time

**Returns**: `null` on success

---

### listbanned

Lists all banned IPs.

**Parameters**: None

**Returns**: Array of banned IP objects

---

### getaddednodeinfo

Returns information about manually added nodes.

**Parameters**:
1. `dummy` (boolean, required) - Dummy parameter
2. `node` (string, optional) - Specific node address

**Returns**: Array of node information objects

---

### getnodeaddresses

Returns known node addresses.

**Parameters**:
1. `count` (numeric, optional, default=1) - Number of addresses to return

**Returns**: Array of node address objects

---

### setnetworkactive

Enables or disables network activity.

**Parameters**:
1. `state` (boolean, required) - `true` to enable, `false` to disable

**Returns**: `null` on success

---

## Mining Methods

### getmininginfo

Returns mining information.

**Parameters**: None

**Returns**:
```json
{
  "blocks": 123456,
  "currentblocksize": 285,
  "currentblocktx": 1,
  "difficulty": 4.656542373906925e-10,
  "networkhashps": 0.0,
  "pooledtx": 0,
  "chain": "regtest",
  "warnings": ""
}
```

---

### getblocktemplate

Returns block template for mining.

**Parameters**:
1. `template_request` (object, optional) - Template request options

**Returns**:
```json
{
  "capabilities": ["proposal"],
  "version": 536870912,
  "rules": ["segwit"],
  "vbavailable": {},
  "vbrequired": 0,
  "previousblockhash": "0000...",
  "transactions": [...],
  "coinbaseaux": {},
  "coinbasevalue": 5000000000,
  "longpollid": "...",
  "target": "0000...",
  "mintime": 1234567890,
  "mutable": ["time", "transactions", "prevblock"],
  "noncerange": "00000000ffffffff",
  "sigoplimit": 80000,
  "sizelimit": 4000000,
  "weightlimit": 4000000,
  "curtime": 1234567890,
  "bits": "207fffff",
  "height": 123456
}
```

---

### submitblock

Submits a new block to the network.

**Parameters**:
1. `hexdata` (string, required) - Serialized block (hex)
2. `dummy` (string, optional) - Dummy parameter

**Returns**: `null` on success, error string on failure

---

### estimatesmartfee

Estimates a fee rate for a confirmation target. `feerate` is BTC per kvB (`sat_per_kvb / 100_000_000`).

**Parameters** (positional):

1. `conf_target` (numeric, optional, default `6`) - Confirmation target, from 1 to 1008.
2. `estimate_mode` (string, optional, default `"conservative"`) - `unset`, `economical`, or `conservative`. Matching is case-insensitive. `unset` is conservative.
3. `fee_rate_estimator` (string, optional, default `"none"`) - `none` (the resolved estimator's combined quote), `history`, `mempool`, or a registered estimator name. `none`, `history`, and `mempool` are the native columns. A registered name returns that estimator's merged quote for this call. Matching is case-insensitive.
4. `verbosity` (numeric, optional, default `0`) - `0`, `1`, or `2`.

An unknown mode, an unknown estimator, a target outside 1 to 1008, or a verbosity outside 0 to 2 is an `invalid_params` error. A registered name with no fresh table returns the failure object below with `reason` `"external_stale"`.

**Returns**, verbosity 0:

```json
{
  "feerate": 0.00001000,
  "blocks": 6
}
```

`blocks` is the requested target. A history-only quote whose returned target is larger than the request reports that returned target instead. A one-block history quote is reported as 2.

Verbosity 1 adds `source` (`"history"`, `"mempool"`, `"min"`, `"external"`, or `"external_min"`), `mempool_healthy` (bool), `requested_estimator`, `active_estimator`, and `degraded`. `"min"` means both native layers had a value and the published rate is the lower one. `"external"` means a module table replaced the native quote. `"external_min"` means a module table lowered it. `degraded` is true when the configured estimator was missing or stale and the quote fell back to `native`.

Verbosity 2 also adds `tip_height`, `tip_hash` (display byte order), `table_age_secs`, and `health`:

```json
{
  "feerate": 0.00001000,
  "blocks": 1,
  "source": "mempool",
  "mempool_healthy": true,
  "tip_height": 5,
  "tip_hash": "0505050505050505050505050505050505050505050505050505050505050505",
  "table_age_secs": 0.01,
  "health": { "window": 6, "ratio": 0.2, "required_ratio": 0.75 }
}
```

`health.window` is `health_window_blocks`. `health.ratio` is found weight over block weight in the current ring. `health.required_ratio` is `health_min_ratio`.

When no rate is available, verbosity 0 is:

```json
{
  "errors": ["Insufficient data or no feerate found"],
  "blocks": 6
}
```

`blocks` is the requested target. Verbosity 1 and 2 add `reason`: `"warming_up"`, `"mempool_unhealthy"`, `"empty_mempool"`, `"disabled"`, or `"external_stale"`. They also add `requested_estimator`, `active_estimator`, and `degraded` when an estimator is attached. With no estimator attached, verbosity 0 stays the object above and verbosity 1 or higher uses `"disabled"`.

### listfeeestimators

Lists `native` and every estimator a module has registered. A configured name that no module has registered is included with `resolved` false.

**Parameters**: none.

**Returns**:

```json
[
  {
    "name": "native",
    "module": null,
    "description": "built-in",
    "resolved": true,
    "fresh": true,
    "last_submit_age_secs": null,
    "active": true
  }
]
```

`module` is the session id that registered the name. `fresh` means a stored table is still inside `ttl_secs` and matches the node's tip. `last_submit_age_secs` is the age of that table, or null when the name has no table. `active` is the name currently merged into the combined quote.

### REST fee routes

`GET /api/v1/fees/estimate?blocks=N&mode=conservative|economical`

`blocks` defaults to 6 and must be from 1 to 1008. `mode` is optional and case-insensitive; only `conservative` and `economical` are accepted. The handler calls `estimatesmartfee` with that target and mode, so `data` is the verbosity 0 object above, inside the REST envelope (`data`, `meta.version` `"1.0"`, `meta.request_id`). A bad `blocks` or `mode` is HTTP 400. The body message is `blocks must be between 1 and 1008` or `mode must be conservative or economical`.

`GET /api/v1/fees/lnd`

Raw JSON for lnd `SparseConfFeeSource`, not the REST envelope. Integer sat/kvB, conservative combined quotes, for each configured `lnd_targets` entry that has a quote. The map below shows three of those keys. `current_block_hash` is display byte order. `min_relay_feerate` is the relay floor in sat/kvB. HTTP 503 `fee estimates unavailable` when the map would be empty.

```json
{
  "current_block_height": 0,
  "current_block_hash": "0000000000000000000000000000000000000000000000000000000000000000",
  "fee_by_block_target": { "1": 10000, "6": 10000, "1008": 10000 },
  "min_relay_feerate": 1000
}
```

---

### prioritisetransaction

Accepts the transaction into mined blocks at a higher priority.

**Parameters**:
1. `txid` (string, required) - Transaction ID
2. `dummy` (numeric, optional) - Dummy parameter
3. `fee_delta` (numeric, required) - Fee delta (satoshis)

**Returns**: `true` on success

---

## Mempool Methods

### getmempoolinfo

Returns mempool information.

**Parameters**: None

**Returns**:
```json
{
  "loaded": true,
  "size": 123,
  "bytes": 30750,
  "usage": 30750,
  "maxmempool": 300000000,
  "mempoolminfee": 0.00001000,
  "minrelaytxfee": 0.00001000
}
```

---

### getrawmempool

Returns transaction IDs in mempool.

**Parameters**:
1. `verbose` (boolean, optional, default=false) - Return verbose information

**Returns**: Array of transaction IDs or objects

---

### savemempool

Saves mempool to disk.

**Parameters**: None

**Returns**: `null` on success

---

### getmempoolancestors

Returns mempool ancestors of a transaction. A txid that is not in the mempool returns error -5.

**Parameters**:
1. `txid` (string, required) - Transaction ID
2. `verbose` (boolean, optional, default=false) - Return verbose information

**Returns**: Array of transaction IDs or objects

---

### getmempooldescendants

Returns mempool descendants of a transaction. A txid that is not in the mempool returns error -5.

**Parameters**:
1. `txid` (string, required) - Transaction ID
2. `verbose` (boolean, optional, default=false) - Return verbose information

**Returns**: Array of transaction IDs or objects

---

### getmempoolentry

Returns mempool entry for a transaction.

**Parameters**:
1. `txid` (string, required) - Transaction ID

**Returns**: Mempool entry object

---

## Raw Transaction Methods

### createrawtransaction

Creates an unsigned raw transaction.

**Parameters**:
1. `inputs` (array, required) - Objects with `txid`, `vout`, and an optional `sequence`
2. `outputs` (object or array, required) - An object mapping each address to an amount in BTC, or an array whose entries each hold one such pair. The key `data` adds an OP_RETURN output from a hex string. Array entries in the older `{"address": "<address>", "amount": n}` form are also accepted.
3. `locktime` (numeric, optional) - Lock time (default: 0)
4. `replaceable` (boolean, optional) - Signal replaceability (default: true)
5. `version` (numeric, optional) - Transaction version (default: 2)

**Returns**: Serialized transaction (hex string)

---

### sendrawtransaction

Submits a raw transaction to the network.

**Parameters**:
1. `hexstring` (string, required) - Serialized transaction (hex)
2. `maxfeerate` (numeric, optional) - Maximum fee rate

**Returns**: Transaction ID (string)

---

### testmempoolaccept

Tests if a transaction would be accepted to mempool.

**Parameters**:
1. `rawtxs` (array, required) - Array of raw transactions (hex)
2. `maxfeerate` (numeric, optional) - Maximum fee rate

**Returns**: Array of acceptance results

---

### decoderawtransaction

Decodes a raw transaction.

**Parameters**:
1. `hexstring` (string, required) - Serialized transaction (hex)
2. `iswitness` (boolean, optional) - Whether transaction is SegWit

**Returns**: Decoded transaction object

---

### getrawtransaction

Returns raw transaction data.

**Parameters**:
1. `txid` (string, required) - Transaction ID
2. `verbose` (boolean, optional, default=false) - Return verbose information
3. `blockhash` (string, optional) - Block hash to search in. Only that block is searched, and no transaction index is needed

**Returns**: Transaction data (hex string or JSON object)

---

### gettxout

Returns transaction output information.

**Parameters**:
1. `txid` (string, required) - Transaction ID
2. `n` (numeric, required) - Output index
3. `include_mempool` (boolean, optional, default=true) - Include mempool

**Returns**: Transaction output object or `null`

---

### gettxoutproof

Returns merkle proof for a transaction.

**Parameters**:
1. `txids` (array, required) - Array of transaction IDs
2. `blockhash` (string, optional) - Block hash

**Returns**: Merkle proof (hex string)

---

### verifytxoutproof

Verifies a merkle proof.

**Parameters**:
1. `proof` (string, required) - Merkle proof (hex)

**Returns**: Array of transaction IDs proven by the proof

---

## Control Methods

### stop

Stops the node.

**Parameters**: None

**Returns**: `"blvm-node stopping"`

---

### uptime

Returns node uptime.

**Parameters**: None

**Returns**: Uptime in seconds (numeric)

---

### getmemoryinfo

Returns memory usage information.

**Parameters**:
1. `mode` (string, optional, default="stats") - "stats" or "mallocinfo"

**Returns**: Memory usage information

---

### getrpcinfo

Returns RPC server information.

**Parameters**: None

**Returns**:
```json
{
  "active_commands": ["getblockchaininfo", "getblock", ...],
  "logpath": ""
}
```

---

### help

Returns help for RPC methods.

**Parameters**:
1. `command` (string, optional) - Specific command to get help for

**Returns**: Help text (string)

---

### logging

Controls logging levels.

**Parameters**:
1. `include` (array, optional) - Categories to include
2. `exclude` (array, optional) - Categories to exclude

**Returns**: Logging configuration

---

### gethealth

Returns node health status.

**Parameters**: None

**Returns**: Health status object

---

### getmetrics

Returns Prometheus metrics.

**Parameters**: None

**Returns**: Prometheus-formatted metrics (text)

---

### listtimers

Lists module timers. An optional module name limits the result to that module.

**Parameters**: `[module]`

**Returns**: Array of timer info objects

---

### gettimerstats

Returns the timer service counters: fire outcomes, lateness samples, and acknowledgement samples.

**Parameters**: None

**Returns**: Object with `fires`, `lateness_count`, `ack_count`, and `skipped_rate`

The Prometheus metrics endpoint also includes `blvm_timer_active`, `blvm_timer_fires_total`, `blvm_timer_lateness_ms`, `blvm_timer_ack_ms`, and `blvm_timer_breaker_trips_total`.

---

### gettimerjournal

Returns the append-only audit journal for timers created with `Durable { audit: true }`. Each record's hash is `SHA256(prev_hash || canonical_bytes)`. This detects a changed record. It does not stop someone who can rewrite the whole tree and recompute every hash. Copy the latest hash to a log the datadir writer cannot change if that distinction matters.

**Parameters**: `[from, to, module]`

`from` and `to` are inclusive indexes. Omit them for the whole chain. `module` keeps one module's records.

**Returns**: Array of journal records

---

### verifytimerjournal

Recomputes the journal hash chain.

**Parameters**: None

**Returns**: `{ "ok": true }` or `{ "ok": false, "index", "reason" }` for the first break.

---

## Error Responses

All methods return JSON-RPC 2.0 error responses on failure:

```json
{
  "jsonrpc": "2.0",
  "id": 1,
  "error": {
    "code": -32602,
    "message": "Invalid params"
  }
}
```

**Error Codes**:
- `-32700`: Parse error
- `-32600`: Invalid Request
- `-32601`: Method not found
- `-32602`: Invalid params
- `-32603`: Internal error
- `-32000` to `-32099`: Server errors

---

## Related Documentation

- [High Availability](HIGH_AVAILABILITY.md) - Health checks and metrics
- [Configuration reference](https://docs.btcdecoded.org/blvm/reference/configuration-reference.html) ([BLVM Documentation](https://docs.btcdecoded.org/blvm/))
- [Module System](MODULE_SYSTEM.md) - Module system documentation
