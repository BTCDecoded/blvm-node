//! Shared reference UTXO model + byte-driven block-sequence fuzzer for `ibd_engine` (Item 6).
//!
//! Used by both `tests/ibd_engine_reference_model.rs` (proptest + deterministic regressions in CI)
//! and `fuzz/fuzz_targets/ibd_engine_model.rs` (libFuzzer / cargo-fuzz).

#![allow(dead_code)]

use blvm_consensus::utxo_overlay::UtxoLookup;
use blvm_muhash::{MuHash3072, serialize_coin_for_muhash};
use blvm_node::storage::ibd_engine::ram_index::RamUtxoHashIndex;
use blvm_node::storage::ibd_engine::types::OutputKV;
use blvm_node::storage::ibd_engine::{
    SortedSpendSession, SortedSpendSessionLookup, SpendSession, UtxoDatabase,
};
use blvm_protocol::serialization::block::serialize_block_with_witnesses;
use blvm_protocol::transaction::is_coinbase;
use blvm_protocol::{
    Block, BlockHeader, OutPoint, Transaction, TransactionInput, TransactionOutput, UTXO,
};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;

pub const COINBASE_MATURITY: i32 = 100;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RefCoin {
    pub value: i64,
    pub script_pubkey: Vec<u8>,
    pub height: i32,
    pub is_coinbase: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RejectReason {
    MissingInput,
    BackwardOrSelfIntraBlockSpend,
    DoubleSpendOld,
    DoubleSpendNew,
    ImmatureCoinbase,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EngineTier {
    Disabled,
    FullShadow,
    BoundedTiny,
    FullWithShed,
}

impl EngineTier {
    pub fn from_byte(b: u8) -> Self {
        match b % 4 {
            0 => Self::Disabled,
            1 => Self::FullShadow,
            2 => Self::BoundedTiny,
            _ => Self::FullWithShed,
        }
    }

    pub const ALL: [EngineTier; 4] = [
        EngineTier::Disabled,
        EngineTier::FullShadow,
        EngineTier::BoundedTiny,
        EngineTier::FullWithShed,
    ];
}

#[inline]
fn is_provably_unspendable(script: &[u8]) -> bool {
    script.first() == Some(&0x6a) || script.len() > 10_000
}

pub fn make_txid(seed: u64, salt: u32) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(b"blvm-ibd-engine-model-tx");
    h.update(seed.to_le_bytes());
    h.update(salt.to_le_bytes());
    let d1 = h.finalize();
    let d2 = Sha256::digest(d1);
    let mut out = [0u8; 32];
    out.copy_from_slice(&d2);
    out
}

pub fn make_script(seed: u32, op_return: bool) -> Vec<u8> {
    if op_return {
        let mut s = vec![0x6a, 0x04];
        s.extend_from_slice(&seed.to_le_bytes());
        return s;
    }
    // Standard 25-byte P2PKH-shaped spendable script.
    let mut s = Vec::with_capacity(25);
    s.extend_from_slice(&[0x76, 0xa9, 0x14]);
    for i in 0..5u32 {
        s.extend_from_slice(&seed.wrapping_add(i.wrapping_mul(0x9e37_79b9)).to_le_bytes());
    }
    s.extend_from_slice(&[0x88, 0xac]);
    s
}

pub fn make_coinbase_tx(height: i32, num_outputs: usize, include_op_return: bool) -> Transaction {
    let mut sig = vec![0x03];
    sig.extend_from_slice(&(height as u32).to_le_bytes());
    let mut outputs = Vec::with_capacity(num_outputs.max(1));
    for i in 0..num_outputs.max(1) {
        let op_ret = include_op_return && i + 1 == num_outputs && num_outputs > 1;
        outputs.push(TransactionOutput {
            value: if op_ret {
                0
            } else {
                5_000_000_000i64 - (i as i64) * 1000
            },
            script_pubkey: make_script((height as u32) * 100 + i as u32, op_ret),
        });
    }
    Transaction {
        version: 2,
        inputs: vec![TransactionInput {
            prevout: OutPoint {
                hash: [0u8; 32],
                index: 0xFFFF_FFFF,
            },
            script_sig: sig,
            sequence: 0xFFFF_FFFF,
        }]
        .into(),
        outputs: outputs.into(),
        lock_time: 0,
    }
}

pub fn make_spend_tx(
    prevouts: Vec<OutPoint>,
    num_outputs: usize,
    seed: u32,
    op_return_last: bool,
) -> Transaction {
    let inputs: Vec<TransactionInput> = prevouts
        .into_iter()
        .enumerate()
        .map(|(i, prevout)| TransactionInput {
            prevout,
            script_sig: vec![0x51, (i & 0xff) as u8],
            sequence: 0xFFFF_FFFE,
        })
        .collect();
    let mut outputs = Vec::with_capacity(num_outputs.max(1));
    for i in 0..num_outputs.max(1) {
        let op_ret = op_return_last && i + 1 == num_outputs && num_outputs > 1;
        outputs.push(TransactionOutput {
            value: if op_ret {
                0
            } else {
                10_000 + ((seed as i64 + i as i64) % 90_000)
            },
            script_pubkey: make_script(seed.wrapping_add(i as u32), op_ret),
        });
    }
    Transaction {
        version: 2,
        inputs: inputs.into(),
        outputs: outputs.into(),
        lock_time: 0,
    }
}

pub fn make_block(height: i32, txs: Vec<Transaction>) -> (Block, Vec<[u8; 32]>) {
    let tx_ids: Vec<[u8; 32]> = txs
        .iter()
        .enumerate()
        .map(|(idx, tx)| {
            // Deterministic unique txid from height, index, and tx contents.
            let mut h = Sha256::new();
            h.update(b"blvm-model-txid");
            h.update(height.to_le_bytes());
            h.update((idx as u32).to_le_bytes());
            h.update((tx.inputs.len() as u32).to_le_bytes());
            for inp in &tx.inputs {
                h.update(inp.prevout.hash);
                h.update(inp.prevout.index.to_le_bytes());
                h.update(&inp.script_sig);
            }
            h.update((tx.outputs.len() as u32).to_le_bytes());
            for out in &tx.outputs {
                h.update(out.value.to_le_bytes());
                h.update(&out.script_pubkey);
            }
            let d = Sha256::digest(h.finalize());
            let mut id = [0u8; 32];
            id.copy_from_slice(&d);
            id
        })
        .collect();

    let mut prev_hash = [0u8; 32];
    prev_hash[..4].copy_from_slice(&(height.saturating_sub(1) as u32).to_le_bytes());
    let block = Block {
        header: BlockHeader {
            version: 0x2000_0000,
            prev_block_hash: prev_hash,
            merkle_root: tx_ids.first().copied().unwrap_or([0u8; 32]),
            timestamp: 1_700_000_000 + (height as u64) * 600,
            bits: 0x1d00_ffff,
            nonce: height as u64,
        },
        transactions: txs.into(),
    };
    (block, tx_ids)
}

/// Simple, crystal-clear in-memory reference UTXO set.
#[derive(Debug, Default, Clone)]
pub struct RefUtxoModel {
    pub coins: BTreeMap<([u8; 32], u32), RefCoin>,
    pub spent_history: Vec<OutPoint>,
    pub tip_height: i32,
}

#[inline]
fn op_key(op: &OutPoint) -> ([u8; 32], u32) {
    (op.hash, op.index)
}

impl RefUtxoModel {
    pub fn new() -> Self {
        Self {
            coins: BTreeMap::new(),
            spent_history: Vec::new(),
            tip_height: 0,
        }
    }

    pub fn muhash_bytes(&self) -> Vec<u8> {
        let mut mh = MuHash3072::new();
        for ((hash, index), coin) in &self.coins {
            let pre = serialize_coin_for_muhash(
                hash,
                *index,
                coin.height as u32,
                coin.is_coinbase,
                coin.value,
                &coin.script_pubkey,
            );
            mh.insert_mut(&pre);
        }
        mh.serialize_running_state().to_vec()
    }

    /// Apply a block atomically. Returns `Ok(())` on acceptance (updating `self.coins` and
    /// `self.tip_height`) or `Err(RejectReason)` leaving `self` completely unchanged.
    pub fn apply_block(
        &mut self,
        block: &Block,
        tx_ids: &[[u8; 32]],
        height: i32,
    ) -> Result<(), RejectReason> {
        assert_eq!(block.transactions.len(), tx_ids.len());
        assert!(!block.transactions.is_empty());
        assert!(is_coinbase(&block.transactions[0]));

        // Track all outputs created by *any* tx in this block so we can classify
        // backward/self-spends and same-block coinbase spends explicitly.
        let mut tx_pos_by_id: HashMap<[u8; 32], usize> = HashMap::with_capacity(tx_ids.len());
        for (i, id) in tx_ids.iter().enumerate() {
            tx_pos_by_id.insert(*id, i);
        }

        let mut intra_created: HashMap<OutPoint, RefCoin> = HashMap::new();
        let mut spent_old: HashSet<OutPoint> = HashSet::new();
        let mut spent_new: HashSet<OutPoint> = HashSet::new();
        let mut cb_outputs: Vec<(OutPoint, RefCoin)> = Vec::new();

        for (tx_idx, (tx, txid)) in block.transactions.iter().zip(tx_ids.iter()).enumerate() {
            if tx_idx == 0 {
                for (vout, out) in tx.outputs.iter().enumerate() {
                    if is_provably_unspendable(&out.script_pubkey) {
                        continue;
                    }
                    cb_outputs.push((
                        OutPoint {
                            hash: *txid,
                            index: vout as u32,
                        },
                        RefCoin {
                            value: out.value,
                            script_pubkey: out.script_pubkey.clone(),
                            height,
                            is_coinbase: true,
                        },
                    ));
                }
                continue;
            }

            // Validate every input of this non-coinbase transaction before publishing its outputs.
            for inp in &tx.inputs {
                let op = inp.prevout;
                if let Some(&creator_idx) = tx_pos_by_id.get(&op.hash) {
                    if creator_idx == 0 {
                        // Spending this block's own coinbase (age 0 < 100).
                        if (op.index as usize) < block.transactions[0].outputs.len()
                            && !is_provably_unspendable(
                                &block.transactions[0].outputs[op.index as usize].script_pubkey,
                            )
                        {
                            return Err(RejectReason::ImmatureCoinbase);
                        }
                        return Err(RejectReason::MissingInput);
                    }
                    if creator_idx >= tx_idx {
                        // Backward or self intra-block spend.
                        return Err(RejectReason::BackwardOrSelfIntraBlockSpend);
                    }
                    if spent_new.contains(&op) {
                        return Err(RejectReason::DoubleSpendNew);
                    }
                    if !intra_created.contains_key(&op) {
                        return Err(RejectReason::MissingInput);
                    }
                    spent_new.insert(op);
                } else {
                    if spent_old.contains(&op) {
                        return Err(RejectReason::DoubleSpendOld);
                    }
                    let Some(coin) = self.coins.get(&op_key(&op)) else {
                        return Err(RejectReason::MissingInput);
                    };
                    if coin.is_coinbase && height - coin.height < COINBASE_MATURITY {
                        return Err(RejectReason::ImmatureCoinbase);
                    }
                    spent_old.insert(op);
                }
            }

            // Publish this tx's spendable outputs for subsequent transactions in the same block.
            for (vout, out) in tx.outputs.iter().enumerate() {
                if is_provably_unspendable(&out.script_pubkey) {
                    continue;
                }
                intra_created.insert(
                    OutPoint {
                        hash: *txid,
                        index: vout as u32,
                    },
                    RefCoin {
                        value: out.value,
                        script_pubkey: out.script_pubkey.clone(),
                        height,
                        is_coinbase: false,
                    },
                );
            }
        }

        // Atomic commit into reference model.
        for op in &spent_old {
            self.coins.remove(&op_key(op));
            if self.spent_history.len() < 256 {
                self.spent_history.push(*op);
            }
        }
        for (op, coin) in cb_outputs {
            self.coins.insert(op_key(&op), coin);
        }
        for (op, coin) in intra_created {
            if !spent_new.contains(&op) {
                self.coins.insert(op_key(&op), coin);
            }
        }
        self.tip_height = height;
        Ok(())
    }

    pub fn mature_spendable_coins(&self, next_height: i32) -> Vec<OutPoint> {
        self.coins
            .iter()
            .filter(|(_, c)| !c.is_coinbase || next_height - c.height >= COINBASE_MATURITY)
            .map(|(&(hash, index), _)| OutPoint { hash, index })
            .collect()
    }

    pub fn immature_coinbase_coins(&self, next_height: i32) -> Vec<OutPoint> {
        self.coins
            .iter()
            .filter(|(_, c)| c.is_coinbase && next_height - c.height < COINBASE_MATURITY)
            .map(|(&(hash, index), _)| OutPoint { hash, index })
            .collect()
    }
}

/// Validate a block strictly against the engine's `SortedSpendSession` (external coins resolved
/// via `SortedSpendSessionLookup` + earlier non-coinbase intra-block outputs resolved via
/// `session.local_spends`). Mirrors `UtxoOverlay` + `connect_block` semantics.
fn validate_with_engine_session(
    session: &SortedSpendSession,
    block: &Block,
    tx_ids: &[[u8; 32]],
    height: i32,
) -> Result<(), RejectReason> {
    let lookup = SortedSpendSessionLookup(session);
    let mut tx_pos_by_id: HashMap<[u8; 32], usize> = HashMap::with_capacity(tx_ids.len());
    for (i, id) in tx_ids.iter().enumerate() {
        tx_pos_by_id.insert(*id, i);
    }

    let mut local_map: HashMap<OutPoint, &UTXO> =
        HashMap::with_capacity(session.local_spends.len());
    for (k, det) in &session.local_spends {
        let op = blvm_node::storage::ibd_engine::output_key_to_outpoint(k);
        local_map.insert(op, &det.utxo);
    }

    let mut block_created: HashMap<OutPoint, (i64, Vec<u8>)> = HashMap::new();
    let mut spent_old: HashSet<OutPoint> = HashSet::new();
    let mut spent_new: HashSet<OutPoint> = HashSet::new();

    for (tx_idx, (tx, txid)) in block.transactions.iter().zip(tx_ids.iter()).enumerate() {
        if tx_idx == 0 {
            continue;
        }
        for inp in &tx.inputs {
            let op = inp.prevout;
            if let Some(&creator_idx) = tx_pos_by_id.get(&op.hash) {
                if creator_idx == 0 {
                    // Engine must NOT serve this block's own coinbase via external lookup
                    // (before=height excludes height) or via local_spends.
                    assert!(
                        lookup.get(&op).is_none(),
                        "engine leaked same-block coinbase through external lookup at h={height}"
                    );
                    if (op.index as usize) < block.transactions[0].outputs.len()
                        && !is_provably_unspendable(
                            &block.transactions[0].outputs[op.index as usize].script_pubkey,
                        )
                    {
                        return Err(RejectReason::ImmatureCoinbase);
                    }
                    return Err(RejectReason::MissingInput);
                }
                if creator_idx >= tx_idx {
                    // Engine must NOT serve backward/self intra-block outputs.
                    assert!(
                        lookup.get(&op).is_none(),
                        "engine leaked backward/self intra-block output at h={height}"
                    );
                    assert!(
                        !local_map.contains_key(&op),
                        "engine leaked backward/self intra-block output into local_spends at h={height}"
                    );
                    return Err(RejectReason::BackwardOrSelfIntraBlockSpend);
                }
                if spent_new.contains(&op) {
                    return Err(RejectReason::DoubleSpendNew);
                }
                let Some((exp_val, exp_script)) = block_created.get(&op) else {
                    assert!(
                        !local_map.contains_key(&op),
                        "engine resolved non-existent/unspendable intra-block output at h={height}"
                    );
                    return Err(RejectReason::MissingInput);
                };
                // Verify the engine actually resolved this intra-block spend from UtxoTable
                // with exact value, script, height, and coinbase flag.
                let det = local_map.get(&op).unwrap_or_else(|| {
                    panic!("engine missed valid forward intra-block spend {op:?} at h={height}")
                });
                assert_eq!(
                    det.value, *exp_val,
                    "intra-block value mismatch at h={height}"
                );
                assert_eq!(
                    det.script_pubkey.as_ref(),
                    exp_script.as_slice(),
                    "intra-block script mismatch at h={height}"
                );
                assert_eq!(det.height as i32, height);
                assert!(!det.is_coinbase);
                spent_new.insert(op);
            } else {
                if spent_old.contains(&op) {
                    return Err(RejectReason::DoubleSpendOld);
                }
                let Some(utxo) = lookup.get(&op) else {
                    return Err(RejectReason::MissingInput);
                };
                if utxo.is_coinbase && height - (utxo.height as i32) < COINBASE_MATURITY {
                    return Err(RejectReason::ImmatureCoinbase);
                }
                spent_old.insert(op);
            }
        }

        for (vout, out) in tx.outputs.iter().enumerate() {
            if is_provably_unspendable(&out.script_pubkey) {
                continue;
            }
            block_created.insert(
                OutPoint {
                    hash: *txid,
                    index: vout as u32,
                },
                (out.value, out.script_pubkey.clone()),
            );
        }
    }

    Ok(())
}

fn attach_ram_index(db: &mut UtxoDatabase, tier: EngineTier) {
    let ram = match tier {
        EngineTier::Disabled => None,
        EngineTier::FullShadow => Some(Arc::new(RamUtxoHashIndex::new_full_resident(
            8 * 1024 * 1024,
            true,
        ))),
        EngineTier::BoundedTiny => Some(Arc::new(RamUtxoHashIndex::new_bounded_cache(
            32 * 1024,
            false,
        ))),
        EngineTier::FullWithShed => Some(Arc::new(RamUtxoHashIndex::new_full_resident(
            4 * 1024 * 1024,
            false,
        ))),
    };
    db.set_ram_index(ram);
    if tier != EngineTier::Disabled && db.contiguous_length() > 0 {
        db.warm_ram_index_from_live();
    }
}

pub struct EngineModelHarness {
    _tmp: tempfile::TempDir,
    table_path: PathBuf,
    tier: EngineTier,
    pub db: Option<Arc<UtxoDatabase>>,
    pub model: RefUtxoModel,
    pub accepted_blocks: usize,
    pub rejected_blocks: usize,
    pub spills: usize,
    pub compactions: usize,
    pub restarts: usize,
    last_sealed_height: i32,
}

impl EngineModelHarness {
    pub fn new(tier: EngineTier) -> anyhow::Result<Self> {
        let tmp = tempfile::tempdir()?;
        let table_path = tmp.path().join("utxo_table.bin");
        let mut db = UtxoDatabase::open_with_commit_mode(&table_path, 256, true)?;
        attach_ram_index(&mut db, tier);
        Ok(Self {
            _tmp: tmp,
            table_path,
            tier,
            db: Some(Arc::new(db)),
            model: RefUtxoModel::new(),
            accepted_blocks: 0,
            rejected_blocks: 0,
            spills: 0,
            compactions: 0,
            restarts: 0,
            last_sealed_height: 0,
        })
    }

    fn db_arc(&self) -> Arc<UtxoDatabase> {
        Arc::clone(self.db.as_ref().expect("engine open"))
    }

    pub fn assert_invariants(&self, context: &str) {
        let db = self.db_arc();
        if self.model.tip_height == 0 {
            assert!(
                db.contiguous_length() <= 0,
                "{context}: empty engine contiguous_length should be <= 0, got {} (tier={:?})",
                db.contiguous_length(),
                self.tier
            );
        } else {
            assert_eq!(
                db.contiguous_length(),
                self.model.tip_height,
                "{context}: contiguous_length mismatch (tier={:?})",
                self.tier
            );
        }
        let engine_mh = db
            .live_set_muhash_bytes()
            .unwrap_or_else(|e| panic!("{context}: live_set_muhash_bytes failed: {e:?}"));
        let ref_mh = self.model.muhash_bytes();
        assert_eq!(
            engine_mh,
            ref_mh,
            "{context}: MuHash3072 mismatch at tip={} (tier={:?}, ref_coins={}, engine_live={})",
            self.model.tip_height,
            self.tier,
            self.model.coins.len(),
            db.scan_live().len()
        );
    }

    pub fn apply_block(
        &mut self,
        block: &Block,
        tx_ids: &[[u8; 32]],
        use_flat: bool,
    ) -> Result<(), RejectReason> {
        let next_height = self.model.tip_height + 1;
        let db = self.db_arc();

        let partial = if use_flat {
            let wire = serialize_block_with_witnesses(
                block,
                &vec![vec![]; block.transactions.len()],
                false,
            );
            let wire_arc: Arc<[u8]> = Arc::from(wire.into_boxed_slice());
            let flat = blvm_primitives::FlatBlock::parse(wire_arc)
                .expect("serialized model block must parse as FlatBlock");
            SpendSession::append_flat(Arc::clone(&db), &flat, tx_ids, next_height)
                .expect("append_flat failed")
        } else {
            SpendSession::append(Arc::clone(&db), block, tx_ids, next_height)
                .expect("append failed")
        };

        let session = partial.complete_sorted().expect("complete_sorted failed");
        let engine_res = validate_with_engine_session(&session, block, tx_ids, next_height);
        let ref_res = self.model.apply_block(block, tx_ids, next_height);

        if engine_res.is_ok() {
            db.retire_ram_index_through(next_height);
            self.accepted_blocks += 1;
        } else {
            db.erase_since(next_height);
            self.rejected_blocks += 1;
        }

        assert_eq!(
            engine_res, ref_res,
            "accept/reject divergence at height={next_height} (tier={:?}, use_flat={use_flat})",
            self.tier
        );

        // Also check that every resolved external key agrees with the reference model pre-commit
        // (via live MuHash + contiguous_length check immediately after accept or rollback).
        let ctx = format!("after block h={next_height} res={engine_res:?} use_flat={use_flat}");
        self.assert_invariants(&ctx);
        engine_res
    }

    pub fn force_spill(&mut self) {
        let db = self.db_arc();
        let _ = db.spill_memory_to_disk().expect("spill_memory_to_disk");
        self.spills += 1;
        self.assert_invariants("after force_spill");
    }

    pub fn force_compact(&mut self) {
        if self.model.tip_height <= 0 {
            return;
        }
        let db = self.db_arc();
        let _ = db
            .compact_for_checkpoint_sync_with_sink(
                self.model.tip_height,
                None::<fn(OutputKV) -> anyhow::Result<()>>,
            )
            .expect("compact_for_checkpoint_sync_with_sink");
        self.compactions += 1;
        self.assert_invariants("after force_compact");
    }

    pub fn shed_caches(&mut self) {
        let db = self.db_arc();
        db.shed_all_optional_caches();
        self.assert_invariants("after shed_caches");
    }

    pub fn seal_and_restart(&mut self) {
        if self.model.tip_height <= 0 {
            return;
        }
        let tip = self.model.tip_height;
        let ref_mh = self.model.muhash_bytes();
        let mut tip_hash = [0u8; 32];
        tip_hash[..4].copy_from_slice(&(tip as u32).to_le_bytes());

        {
            let db = self.db_arc();
            if tip > self.last_sealed_height {
                db.note_seal_muhash(&ref_mh);
                db.seal_commit(tip, tip_hash, &tip.to_le_bytes())
                    .expect("seal_commit failed");
                self.last_sealed_height = tip;
            }
            db.request_shutdown();
        }
        // Drop the database completely before reopening from disk.
        self.db = None;

        let mut reopened = UtxoDatabase::open_with_commit_mode(&self.table_path, 256, true)
            .expect("reopen UtxoDatabase failed");
        attach_ram_index(&mut reopened, self.tier);
        self.db = Some(Arc::new(reopened));
        self.restarts += 1;
        self.assert_invariants(&format!("after seal_and_restart at tip={tip}"));
    }
}

struct ByteCursor<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> ByteCursor<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }

    fn next_u8(&mut self) -> Option<u8> {
        if self.pos >= self.data.len() {
            return None;
        }
        let b = self.data[self.pos];
        self.pos += 1;
        Some(b)
    }

    fn next_u8_or(&mut self, default: u8) -> u8 {
        self.next_u8().unwrap_or(default)
    }
}

/// Execute a byte-encoded program of random blocks + maintenance actions against both the
/// engine and the reference UTXO model. Panics on any divergence.
pub fn run_fuzz_program(data: &[u8]) {
    if data.is_empty() {
        return;
    }
    let mut cur = ByteCursor::new(data);
    let tier = EngineTier::from_byte(cur.next_u8_or(0));
    let mut h = EngineModelHarness::new(tier).expect("init harness");

    // Seed 1..=101 coinbase blocks fast if bit 7 of byte 1 is set so coinbase maturity
    // transitions (>= 100) are reachable inside short fuzz inputs.
    let flags = cur.next_u8_or(0);
    if (flags & 0x80) != 0 {
        for _ in 0..101 {
            let next_h = h.model.tip_height + 1;
            let (blk, ids) = make_block(next_h, vec![make_coinbase_tx(next_h, 2, false)]);
            assert_eq!(h.apply_block(&blk, &ids, false), Ok(()));
        }
    }

    // Bound operations per fuzz input so CI / libFuzzer stays fast.
    const MAX_OPS: usize = 36;
    for step in 0..MAX_OPS {
        let Some(op) = cur.next_u8() else {
            break;
        };
        let use_flat = (op & 0x80) != 0;
        let kind = op & 0x7F;
        let next_h = h.model.tip_height + 1;

        match kind % 14 {
            // 0: valid coinbase + spend mature coins + optional OP_RETURN
            0 | 1 => {
                let n_cb = 1 + (cur.next_u8_or(1) as usize % 3);
                let mut txs = vec![make_coinbase_tx(next_h, n_cb, (kind & 1) == 1)];
                let mature = h.model.mature_spendable_coins(next_h);
                if !mature.is_empty() {
                    let pick = cur.next_u8_or(0) as usize % mature.len();
                    let n_out = 1 + (cur.next_u8_or(2) as usize % 3);
                    txs.push(make_spend_tx(
                        vec![mature[pick]],
                        n_out,
                        (next_h as u32) * 31 + step as u32,
                        (step & 1) == 1,
                    ));
                }
                let (blk, ids) = make_block(next_h, txs);
                assert_eq!(h.apply_block(&blk, &ids, use_flat), Ok(()));
            }
            // 2: valid forward intra-block spend chain (tx1 -> tx2 -> tx3)
            2 => {
                let mature = h.model.mature_spendable_coins(next_h);
                let mut txs = vec![make_coinbase_tx(next_h, 1, false)];
                if !mature.is_empty() {
                    let pick = cur.next_u8_or(0) as usize % mature.len();
                    let tx1 =
                        make_spend_tx(vec![mature[pick]], 2, (next_h as u32) * 101 + 1, false);
                    txs.push(tx1);
                    let (_, tmp_ids) = make_block(next_h, txs.clone());
                    let tx1_id = tmp_ids[1];
                    let tx2 = make_spend_tx(
                        vec![OutPoint {
                            hash: tx1_id,
                            index: 0,
                        }],
                        2,
                        (next_h as u32) * 101 + 2,
                        false,
                    );
                    txs.push(tx2);
                    let (_, tmp_ids2) = make_block(next_h, txs.clone());
                    let tx2_id = tmp_ids2[2];
                    let tx3 = make_spend_tx(
                        vec![
                            OutPoint {
                                hash: tx1_id,
                                index: 1,
                            },
                            OutPoint {
                                hash: tx2_id,
                                index: 0,
                            },
                        ],
                        2,
                        (next_h as u32) * 101 + 3,
                        true,
                    );
                    txs.push(tx3);
                }
                let (blk, ids) = make_block(next_h, txs);
                assert_eq!(h.apply_block(&blk, &ids, use_flat), Ok(()));
            }
            // 3: INVALID backward intra-block spend (tx1 spends tx2)
            3 => {
                let mature = h.model.mature_spendable_coins(next_h);
                if !mature.is_empty() {
                    let pick = cur.next_u8_or(0) as usize % mature.len();
                    let tx_producer =
                        make_spend_tx(vec![mature[pick]], 2, (next_h as u32) * 201 + 2, false);
                    // Compute tx_producer's txid at position 2.
                    let placeholder = make_spend_tx(
                        vec![OutPoint {
                            hash: [0xEE; 32],
                            index: 0,
                        }],
                        1,
                        (next_h as u32) * 201 + 1,
                        false,
                    );
                    let (_, tmp_ids) = make_block(
                        next_h,
                        vec![
                            make_coinbase_tx(next_h, 1, false),
                            placeholder,
                            tx_producer.clone(),
                        ],
                    );
                    let producer_id = tmp_ids[2];
                    let tx_backward = make_spend_tx(
                        vec![OutPoint {
                            hash: producer_id,
                            index: 0,
                        }],
                        1,
                        (next_h as u32) * 201 + 1,
                        false,
                    );
                    let (blk, ids) = make_block(
                        next_h,
                        vec![make_coinbase_tx(next_h, 1, false), tx_backward, tx_producer],
                    );
                    assert_eq!(
                        h.apply_block(&blk, &ids, use_flat),
                        Err(RejectReason::BackwardOrSelfIntraBlockSpend)
                    );
                }
            }
            // 4: INVALID double spend of old coin (two inputs in block spend same prior coin)
            4 => {
                let mature = h.model.mature_spendable_coins(next_h);
                if !mature.is_empty() {
                    let pick = cur.next_u8_or(0) as usize % mature.len();
                    let dup = mature[pick];
                    let tx1 = make_spend_tx(vec![dup], 1, (next_h as u32) * 301 + 1, false);
                    let tx2 = make_spend_tx(vec![dup], 1, (next_h as u32) * 301 + 2, false);
                    let (blk, ids) =
                        make_block(next_h, vec![make_coinbase_tx(next_h, 1, false), tx1, tx2]);
                    assert_eq!(
                        h.apply_block(&blk, &ids, use_flat),
                        Err(RejectReason::DoubleSpendOld)
                    );
                }
            }
            // 5: INVALID double spend of new (intra-block) coin
            5 => {
                let mature = h.model.mature_spendable_coins(next_h);
                if !mature.is_empty() {
                    let pick = cur.next_u8_or(0) as usize % mature.len();
                    let tx1 =
                        make_spend_tx(vec![mature[pick]], 1, (next_h as u32) * 401 + 1, false);
                    let (_, tmp_ids) = make_block(
                        next_h,
                        vec![make_coinbase_tx(next_h, 1, false), tx1.clone()],
                    );
                    let tx1_out = OutPoint {
                        hash: tmp_ids[1],
                        index: 0,
                    };
                    let tx2 = make_spend_tx(vec![tx1_out], 1, (next_h as u32) * 401 + 2, false);
                    let tx3 = make_spend_tx(vec![tx1_out], 1, (next_h as u32) * 401 + 3, false);
                    let (blk, ids) = make_block(
                        next_h,
                        vec![make_coinbase_tx(next_h, 1, false), tx1, tx2, tx3],
                    );
                    assert_eq!(
                        h.apply_block(&blk, &ids, use_flat),
                        Err(RejectReason::DoubleSpendNew)
                    );
                }
            }
            // 6: INVALID missing input (nonexistent or already-spent historical coin)
            6 => {
                let missing = if !h.model.spent_history.is_empty() && (cur.next_u8_or(0) & 1) == 0 {
                    h.model.spent_history[step % h.model.spent_history.len()]
                } else {
                    OutPoint {
                        hash: make_txid(0xDEAD_BEEF + next_h as u64, step as u32),
                        index: 7,
                    }
                };
                let tx1 = make_spend_tx(vec![missing], 1, (next_h as u32) * 501, false);
                let (blk, ids) = make_block(next_h, vec![make_coinbase_tx(next_h, 1, false), tx1]);
                assert_eq!(
                    h.apply_block(&blk, &ids, use_flat),
                    Err(RejectReason::MissingInput)
                );
            }
            // 7: INVALID immature coinbase spend (prior immature coinbase OR same-block coinbase)
            7 => {
                let immature = h.model.immature_coinbase_coins(next_h);
                if !immature.is_empty() && (cur.next_u8_or(0) & 1) == 0 {
                    let pick = cur.next_u8_or(0) as usize % immature.len();
                    let tx1 = make_spend_tx(vec![immature[pick]], 1, (next_h as u32) * 601, false);
                    let (blk, ids) =
                        make_block(next_h, vec![make_coinbase_tx(next_h, 1, false), tx1]);
                    assert_eq!(
                        h.apply_block(&blk, &ids, use_flat),
                        Err(RejectReason::ImmatureCoinbase)
                    );
                } else {
                    // Spend this block's own coinbase (age 0 < 100).
                    let cb = make_coinbase_tx(next_h, 1, false);
                    let (_, tmp_ids) = make_block(next_h, vec![cb.clone()]);
                    let tx1 = make_spend_tx(
                        vec![OutPoint {
                            hash: tmp_ids[0],
                            index: 0,
                        }],
                        1,
                        (next_h as u32) * 602,
                        false,
                    );
                    let (blk, ids) = make_block(next_h, vec![cb, tx1]);
                    assert_eq!(
                        h.apply_block(&blk, &ids, use_flat),
                        Err(RejectReason::ImmatureCoinbase)
                    );
                }
            }
            // 8: Large block (64–128 outputs + multi-tx fan-out/fan-in)
            8 => {
                let fanout = 32 + (cur.next_u8_or(16) as usize % 65);
                let mut txs = vec![make_coinbase_tx(next_h, fanout, false)];
                let mature = h.model.mature_spendable_coins(next_h);
                for (i, op) in mature.into_iter().take(16).enumerate() {
                    txs.push(make_spend_tx(
                        vec![op],
                        4,
                        (next_h as u32) * 701 + i as u32,
                        false,
                    ));
                }
                let (blk, ids) = make_block(next_h, txs);
                assert_eq!(h.apply_block(&blk, &ids, use_flat), Ok(()));
            }
            // 9: Force spill memory ages -> DiskSegment
            9 => h.force_spill(),
            // 10: Force DiskIndex compaction
            10 => h.force_compact(),
            // 11: Seal commit slot + close + reopen restart
            11 => h.seal_and_restart(),
            // 12: Shed optional caches (exercises P9 BoundedCache / FullResident downgrade fallback)
            12 => h.shed_caches(),
            // 13: Small burst of valid coinbase blocks (helps advance maturity)
            _ => {
                let count = 1 + (cur.next_u8_or(3) as usize % 5);
                for _ in 0..count {
                    let h_now = h.model.tip_height + 1;
                    let (blk, ids) = make_block(h_now, vec![make_coinbase_tx(h_now, 2, false)]);
                    assert_eq!(h.apply_block(&blk, &ids, use_flat), Ok(()));
                }
            }
        }
    }

    // Always finish with a seal + close + reopen check if we accepted at least one block.
    if h.model.tip_height > 0 {
        h.seal_and_restart();
    }
}
