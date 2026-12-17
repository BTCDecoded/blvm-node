# P7 Phase B Design Note — Zero-Copy Block Validation (`FlatBlock` / `BlockRef`)

- **Date:** 2026-12-17
- **Status:** Design record for Stages 1–3
- **Pinned baseline:** `blvm-node` `64c8756` (`0.3.30`), `blvm-primitives` `01bae50` (`0.1.46`), `blvm-consensus` `7f46c22` (`0.1.96`), `blvm-protocol` `7bdb14b` (`0.1.61`)

---

## 1. Goal & Current Phase A Gap

Phase A introduced `blvm_primitives::FlatBlock` (5 heap allocations per wire block: one `Arc<[u8]>` plus contiguous `txs`, `inputs`, `outputs`, `witness_items` index slices) and wired it into `flat_block_stage.rs` for txid/merkle verification, `ibd-engine-prep`, and off-worker MuHash folding.

However, at `blvm-node 0.3.30`:

1. `network/protocol.rs` still eagerly deserializes every downloaded wire block via `deserialize_block_with_witnesses`, creating 10,000–35,000 owned `Vec<u8>` allocations per block.
2. `download_parts/fetch.rs` then parses the same wire bytes a second time into `Arc<FlatBlock>`, so both an owned `(Block, Vec<Vec<Witness>>)` and an `Arc<FlatBlock>` coexist in the download/reorder/feeder pipeline.
3. `parallel_ibd` validation workers call `blvm_consensus::block::connect_block_ibd_with_undo(&Block, &[Vec<Witness>], ...)`, requiring the owned block tree until validation finishes and relying on `ibd-drop` to free the 10k–35k allocations off the orchestrator thread.

**Phase B eliminates the owned `Block` and `Vec<Vec<Witness>>` parse from the entire IBD hot path.** Raw block bytes stay in one `Arc<[u8]>` from peer socket receipt through `FlatBlock::parse`, reorder, feeder, flat-file persistence, engine append, consensus validation (including script verification and sighash), and MuHash folding.

---

## 2. View Types (`Stage 1: blvm-primitives`)

`blvm-primitives::flat_block` already defines `ByteSpan`, `FlatInputMeta`, `FlatOutputMeta`, `FlatTxMeta`, `FlatBlock`, `FlatTxRef<'a>`, `FlatInputRef<'a>`, and `FlatOutputRef<'a>`. Stage 1 adds the missing wire accessors on `FlatBlock` / `FlatTxRef` and introduces unified zero-copy borrowed views so `blvm-consensus` has a single implementation for both flat wire blocks and legacy owned `Block` callers without monomorphization bloat or allocation.

### 2.1 Additions to `FlatBlock` and `FlatTxRef<'a>`

| Type | Method | Returns | Purpose |
|---|---|---|---|
| `FlatTxRef<'a>` | `raw_tx_bytes(&self)` | `&'a [u8]` | Exact wire slice `[tx_start .. locktime_off + 4]` (zero-copy) |
| `FlatTxRef<'a>` | `non_witness_parts(&self)` | `(&'a [u8], &'a [u8], &'a [u8])` | `(version_4b, non_wit_body, locktime_4b)` for zero-alloc txid/sighash |
| `FlatTxRef<'a>` | `wtx_id(&self)` | `Hash` | BIP141 witness txid (`hash256(raw_tx_bytes)` if SegWit, else `tx_id()`) |
| `FlatTxRef<'a>` | `stripped_size(&self)` | `usize` | Exact non-witness serialized byte length (no re-serialization) |
| `FlatTxRef<'a>` | `total_size(&self)` | `usize` | Exact wire byte length (`locktime_off + 4 - tx_start`) |
| `FlatTxRef<'a>` | `weight(&self)` | `u64` | `3 * stripped_size + total_size` (BIP141) |
| `FlatTxRef<'a>` | `has_non_empty_witness(&self)` | `bool` | True iff any input has `witness_len() > 0` |
| `FlatBlock` | `block_weight(&self)` | `u64` | `4 * (80 + compact_size_len(tx_count)) + sum(tx.weight())` |
| `FlatBlock` | `raw_block_size(&self)` | `usize` | `bytes_consumed` |

### 2.2 Unified Zero-Copy Borrowed Views (`blvm_primitives::block_view`)

All view types are `Copy`, zero-allocation, and return `&'a [u8]` slices directly into either `FlatBlock::raw` or an owned `Transaction`/`Witness`:

```rust
#[derive(Debug, Clone, Copy)]
pub enum BlockRef<'a> {
    Owned {
        block: &'a Block,
        witnesses: &'a [Vec<Witness>],
    },
    Flat(&'a FlatBlock),
}

#[derive(Debug, Clone, Copy)]
pub enum TxRef<'a> {
    Owned {
        tx: &'a Transaction,
        witnesses: Option<&'a [Witness]>,
    },
    Flat(FlatTxRef<'a>),
}

#[derive(Debug, Clone, Copy)]
pub enum InputRef<'a> {
    Owned {
        input: &'a TransactionInput,
        witness: Option<&'a Witness>,
    },
    Flat(FlatInputRef<'a>),
}

#[derive(Debug, Clone, Copy)]
pub enum OutputRef<'a> {
    Owned(&'a TransactionOutput),
    Flat(FlatOutputRef<'a>),
}

#[derive(Debug, Clone, Copy)]
pub enum WitnessStackRef<'a> {
    Owned(&'a [ByteString]),
    Flat(FlatInputRef<'a>),
}
```

Key accessors:
- `BlockRef<'a>`: `header(&self) -> &BlockHeader`, `tx_count(&self) -> usize`, `tx(&self, idx: usize) -> Option<TxRef<'a>>`, `txs(&self) -> impl ExactSizeIterator<Item = TxRef<'a>>`, `witness_rows_len(&self) -> usize`.
- `TxRef<'a>`: `version(&self) -> u64`, `lock_time(&self) -> u64`, `input_count(&self) -> usize`, `output_count(&self) -> usize`, `is_coinbase(&self) -> bool`, `input(&self, i: usize) -> Option<InputRef<'a>>`, `inputs(&self)`, `output(&self, i: usize) -> Option<OutputRef<'a>>`, `outputs(&self)`, `has_non_empty_witness(&self) -> bool`, `witness_stack(&self, input_idx: usize) -> Option<WitnessStackRef<'a>>`.
- `InputRef<'a>`: `prevout_hash(&self) -> &'a [u8; 32]`, `prevout_index(&self) -> u32`, `prevout(&self) -> OutPoint`, `sequence(&self) -> u64`, `script_sig(&self) -> &'a [u8]`, `witness(&self) -> WitnessStackRef<'a>`.
- `OutputRef<'a>`: `value(&self) -> i64`, `script_pubkey(&self) -> &'a [u8]`.
- `WitnessStackRef<'a>`: `len(&self) -> usize`, `is_empty(&self) -> bool`, `get(&self, i: usize) -> Option<&'a [u8]>`, `last(&self) -> Option<&'a [u8]>`, `iter(&self) -> impl ExactSizeIterator<Item = &'a [u8]>`.

**Why a closed `Copy` enum instead of generic traits `<B: BlockView>`:**
- Avoids monomorphizing ~15,000 lines of `connect.rs`, `script/mod.rs`, and `transaction_hash.rs` twice (compile time & code-cache footprint).
- Branch prediction on the 1-byte discriminant is 100% static within a block (`Flat` throughout IBD, `Owned` for RPC/tests).
- Guarantees zero heap copies on both variants.

---

## 3. Consensus Functions Taking Views & Owned Adapters (`Stage 2: blvm-consensus`)

### 3.1 Public Entry Points (Additive, Semver-Safe)

| Function | Signature | Role |
|---|---|---|
| `block::connect_block_ibd_flat_with_undo` | `(&FlatBlock, UtxoSet, Natural, &BlockValidationContext, ...)` | **New** zero-copy IBD entry point; wraps `BlockRef::Flat(flat)` and calls `connect_block_inner`. |
| `block::connect_block_ibd_with_undo` | `(&Block, &[Vec<Witness>], ...)` *(unchanged)* | **Kept as thin adapter**: wraps `BlockRef::Owned { block, witnesses }` and calls `connect_block_inner`. |
| `block::connect_block_ibd` | `(&Block, &[Vec<Witness>], ...)` *(unchanged)* | **Kept as thin adapter** over `connect_block_inner`. |
| `block::connect_block` | `(&Block, &[Vec<Witness>], ...)` *(unchanged)* | **Kept as thin adapter** over `connect_block_inner`. |
| `block::connect_block_with_chainwork` | `(&Block, &[Vec<Witness>], ...)` *(unchanged)* | **Kept as thin adapter** over `connect_block_inner`. |

### 3.2 Internal View Functions (Shared Single Implementation)

Every validation sub-step called by `connect_block_inner` is refactored to take `BlockRef<'_>` / `TxRef<'_>` / `WitnessStackRef<'_>` / `&[u8]`, while existing public functions on `&Block` / `&Transaction` / `&Witness` stay as thin one-line adapters:

| Module | Internal View Function | Existing Owned Public Function (Thin Adapter) |
|---|---|---|
| `block/connect.rs` | `connect_block_inner(block: BlockRef<'_>, ...)` | `connect_block`, `connect_block_ibd`, `connect_block_ibd_with_undo` |
| `block/connect.rs` | `enforce_tx_finality_view(block: BlockRef<'_>, ...)` | called internally |
| `block/connect.rs` | `enforce_relative_locks_view(tx: TxRef<'_>, ...)` | called internally |
| `transaction.rs` | `check_transaction_view(tx: TxRef<'_>)` | `check_transaction(&Transaction)` |
| `transaction.rs` | `check_tx_inputs_view(tx: TxRef<'_>, ...)` | `check_tx_inputs(&Transaction, ...)`, `check_tx_inputs_with_owned_data(...)` |
| `segwit.rs` | `calculate_block_weight_view(block: BlockRef<'_>)` | `calculate_block_weight_from_nested(&Block, &[Vec<Witness>])` |
| `segwit.rs` | `validate_segwit_block_view(block: BlockRef<'_>, tx_ids, height)` | `validate_segwit_block(&Block, &[Witness], height)` |
| `sigop.rs` | `count_sigops_in_script_slice(script: &[u8], accurate: bool)` | `count_sigops_in_script(&ByteString, accurate)` |
| `sigop.rs` | `get_transaction_sigop_cost_view(tx: TxRef<'_>, ...)` | `get_transaction_sigop_cost*(&Transaction, ...)` |
| `bip_validation.rs` | `check_bip30_view`, `check_bip34_view`, `check_bip54_*_view` | `check_bip30`, `check_bip34`, `check_bip54_*` |
| `transaction_hash.rs` | `compute_legacy_sighash_view(tx: TxRef<'_>, ...)` | `compute_legacy_sighash_nocache`, `compute_legacy_sighash_buffered`, `calculate_transaction_sighash*` |
| `transaction_hash.rs` | `Bip143PrecomputedHashes::compute_view(tx: TxRef<'_>)` + `calculate_bip143_sighash_view` | `Bip143PrecomputedHashes::compute`, `calculate_bip143_sighash`, `batch_compute_bip143_sighashes` |
| `taproot.rs` | `Bip341PrecomputedHashes::compute_view(tx: TxRef<'_>, ...)` + `compute_taproot_sighash_view` | `Bip341PrecomputedHashes::compute`, `compute_taproot_sighash` |
| `script/context.rs` | `ScriptContext<'a>` stores `tx: TxRef<'a>` and `script_sig_for_sighash: Option<&'a [u8]>` | `verify_script_with_context_full` wraps `TxRef::Owned` & `WitnessStackRef::Owned` |
| `script/mod.rs` | `verify_script_with_context_view(script_sig: &[u8], script_pubkey: &[u8], witness: Option<WitnessStackRef<'_>>, flags, tx: TxRef<'_>, ...)` | `verify_script`, `verify_script_with_context`, `verify_script_with_context_full` |
| `utxo_overlay.rs` | `apply_transaction_view_to_overlay_no_undo_cached(overlay, tx: TxRef<'_>, ...)` | `apply_transaction_to_overlay_no_undo_cached` |

**Note on `ScriptContext`:** `ScriptContext` is `pub` in `blvm-consensus::script::context`. To preserve 100% semver compatibility for external callers inspecting `ScriptContext::tx: &'a Transaction`, `ScriptContext` remains unchanged on the public owned API while an internal `pub(crate) struct ScriptViewContext<'a>` carries `tx: TxRef<'a>` and `script_sig_for_sighash: Option<&'a [u8]>`.

---

## 4. `spec-lock` Obligations Audit

Every `#[cfg_attr(feature = "spec-lock", spec_locked(...))]` annotation in `blvm-consensus` was audited against `cargo-spec-lock` and `.github/workflows/ci.yml`:

| Function | Spec Section & Formula | Tier-1 (`body_translated`)? | Phase B Impact |
|---|---|---|---|
| `block::connect_block` | `5.3` `ConnectBlock` | No (type-level) | Unchanged signature & `#[spec_locked]` attribute; delegates to `connect_block_inner(BlockRef::Owned)` |
| `block::connect_block_ibd` | `5.3` `ConnectBlock` | No (type-level) | Unchanged signature & `#[spec_locked]` attribute; delegates to `connect_block_inner(BlockRef::Owned)` |
| `block::connect_block_ibd_with_undo` | `5.3` `ConnectBlock` | No (type-level) | Unchanged signature & `#[spec_locked]` attribute; delegates to `connect_block_inner(BlockRef::Owned)` |
| `block::connect_block_ibd_flat_with_undo` | `5.3` `ConnectBlock` | No (additive) | **Added** `#[spec_locked("5.3", "ConnectBlock")]` |
| `block::compute_block_tx_ids_spec` | `8.4.1` `ComputeMerkleRoot` | **Yes (Tier-1)** | **Untouched** |
| `transaction::check_transaction` | `5.1` `CheckTransaction` | No | Unchanged signature & `#[spec_locked]` attribute |
| `transaction::check_tx_inputs` | `5.1` `CheckTxInputs` | No | Unchanged signature & `#[spec_locked]` attribute |
| `transaction::is_coinbase` | `6.4` `IsCoinbase` | No | **Untouched** |
| `segwit::calculate_block_weight*` | `11.1.1` `CalculateBlockWeight` | No | Unchanged signatures & `#[spec_locked]` attributes |
| `segwit::validate_segwit_block` | `11.1.7` `ValidateSegWitBlock` | No | Unchanged signature & `#[spec_locked]` attribute |
| `sigop::count_sigops_in_script`, `get_*_sigop_*` | `5.2.2`, `11.1`, `11.2.8` | No | Unchanged signatures & `#[spec_locked]` attributes |
| `transaction_hash::compute_legacy_sighash*`, `calculate_bip143_sighash*` | `5.1.1` `CalculateSighash`, `11.1.9` `ComputeWitnessSignatureHash` | No | Unchanged signatures & `#[spec_locked]` attributes |
| `script::verify_script*`, `eval_script` | `5.2` `VerifyScript`, `EvalScript` | No | Unchanged signatures & `#[spec_locked]` attributes |
| `bip_validation::check_bip30/34/54/66/90/147` | `5.4.1`–`5.4.9` | No | Unchanged signatures & `#[spec_locked]` attributes |
| `pow::*`, `economic::*`, `reorganization::*`, `spec_witnesses::*` | `6.*`, `7.*`, `11.3`, `13.*` | **Yes (7 Tier-1 fns)** | **Untouched** |

**Conclusion:** **Zero `spec-lock` obligations are dropped, weakened, or degraded from `body_translated=true` to `false`.** All 8 Tier-1 body-translated functions remain completely untouched, all existing `#[spec_locked]` public functions preserve their signatures and contracts, and `connect_block_ibd_flat_with_undo` adds a new `#[spec_locked("5.3", "ConnectBlock")]` binding. Stage 2 will run `cargo-spec-lock check-drift` and `cargo-spec-lock verify` locally and in CI before merge.

---

## 5. IBD Pipeline Cutover (`Stage 3: blvm-node`)

Stage 3 lands **after** the `run_validation_loop` modular split (Item 5) and **after** `blvm-primitives` (Stage 1) and `blvm-consensus` (Stage 2) are published on crates.io:

1. **Wire receipt (`network/protocol.rs` / `download_parts/fetch.rs` / `frontier_driver.rs`):** During IBD, receive raw wire bytes as `Arc<[u8]>` and parse once with `FlatBlock::parse(raw)` (5 heap allocations). Remove the duplicate `deserialize_block_with_witnesses` call from the IBD download path and remove the `flat_block_stage` side-stash (no longer needed once `Arc<FlatBlock>` is the sole block type in the channel).
2. **Reorder, Feeder, Persist, Engine Prep, MuHash (`parallel_ibd`):** Carry `Arc<FlatBlock>` end-to-end. Persistence writes `flat.raw_bytes()` directly to `FlatBlockFiles` without re-serialization.
3. **Validation workers (`validation_loop_parts`):** Call `blvm_consensus::block::connect_block_ibd_flat_with_undo(&flat, ...)`.
4. **Memory accounting:** Update `estimate_block_bytes` to use `flat.estimated_heap_bytes()`. `ibd-drop` now frees 5 allocations per block instead of 10k–35k.

---

## 6. Acceptance Criteria (Stages 1–3 Combined)

1. **Allocation reduction:** ≥ 90% fewer heap allocations per block on a 1,000-block 2015-era mainnet sample, measured with a counting allocator comparing owned `deserialize_block_with_witnesses` + `connect_block_ibd_with_undo` vs `FlatBlock::parse` + `connect_block_ibd_flat_with_undo`.
2. **Differential consensus equivalence:** Identical `(ValidationResult, UtxoDelta, BlockUndoLog)` — including identical error variants/messages on invalid blocks — between owned and flat paths on every 1,000th mainnet block from genesis to tip and on blocks around `BIP30_REPEAT_91842` and `BIP30_REPEAT_91880` (read from `blvm_consensus::bip_validation`).
3. **Bitcoin Core differential:** `blvm-bench` differential against Core reports zero divergence.
4. **Benchmark evidence:** Full-IBD wall time, peak RSS, and 50,000-height band table before and after, with datadir, host, RSS budget, and commit hashes.
