# IBD Headers Sync: Cold-Start Measurement and Anti-DoS Comparison

## Cold-Start Measurement (Mainnet, 0 -> 980,555)

Measured on cold-start WAN mainnet IBD (`blvm-node` `0.3.30` baseline / Round 3 `p9ab-off-1`, `/home/josh/blvm-ibd-r3-p9ab-off-1`, Arch Linux x86_64, `--noassumevalid`):

| Metric | BLVM (measured) | Share of full IBD (~150 min) |
|---|---|---|
| Headers downloaded | `980,555` | — |
| Cold-start headers sync wall time | `80.4 s` | **~0.9%** |
| Sustained rate | `~12,196 headers/s` | — |
| Active peers rotated | `6` (rotates on RTT > 400 ms or short batch) | — |

Because headers sync is **< 1% of total IBD wall time**, parallel multi-peer headers download (as in Bitcoin Core's `p2p-ibd-arch-v2`) would save at most tens of seconds on a ~150 minute run.

## Anti-DoS Comparison Against Bitcoin Core (`HeadersSyncState`)

| Property | Core `HeadersSyncState` | BLVM before (`0.3.30`) | BLVM after (this PR) |
|---|---|---|---|
| Disk writes during `PRESYNC` (`work < nMinimumChainWork`) | **0** | Wrote every batch to LMDB via `store_headers_batch` | **0** (LMDB writes gated on `PRESYNC` completion) |
| Commitment size per `commitment_period` (649 mainnet) | **1 bit** (salted SipHash-2-4, random offset) | 32-byte raw hash (never verified) | **1 bit** (per-session 128-bit SipHash-2-4 key + random offset, ~189 B for 980k headers) |
| Retarget difficulty verification during `PRESYNC` | Full PoW + retarget check | Used LMDB | Bounded 2,017-entry in-RAM window (48 KiB max), zero disk writes |
| Chain-swap detection during `REDOWNLOAD` | Rejects peer on 1-bit mismatch ($2^{-k}$ forgery bound) | Not implemented | Rejects peer, rolls back batch cursor, rotates to next peer |
| Low-work chain termination | Zero headers stored | Left unverified headers on disk | Zero headers stored; returns `may_assign = false` and persisted `tip_height` |
