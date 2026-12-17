//! Item 7: Power-loss harness for the IBD commit protocol.
//!
//! Extends the SIGKILL crash tests by simulating real OS crash / power loss
//! (losing unsynced page-cache bytes) across EVERY file the protocol writes:
//!   - `utxo_table.bin` (`UtxoTable`)
//!   - `utxo_table.bin.segs/seg_*.bin` (`DiskSegment` spills & compactions)
//!   - `.commit_wal` (`CommitWalWriter`)
//!   - `.commit_undo` (engine commit undo log)
//!   - `.commit_a` / `.commit_b` / `*.tmp` (ping-pong commit slots)
//!   - `blocks/blkNNNNN.dat` / `blocks/revNNNNN.dat` + LMDB locators (Item 1 hook)
//!
//! Runs >= 200 randomized power-loss cycles, logs per-crash-point coverage,
//! recovers after every crash, and asserts exact tip height and `MuHash3072`
//! parity against a clean uninterrupted reference chain.

#![cfg(feature = "production")]

use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::sync::Arc;

use blvm_consensus::reorganization::{BlockUndoLog, UndoEntry};
use blvm_muhash::MuHash3072;
use blvm_node::storage::blockstore::BlockStore;
use blvm_node::storage::database::{DatabaseBackend, create_database};
use blvm_node::storage::hashing::header_double_sha256;
use blvm_node::storage::ibd_engine::commit;
use blvm_node::storage::ibd_engine::database::UtxoDatabase;
use blvm_node::storage::ibd_engine::power_loss::{CrashPoint, PowerLossScope};
use blvm_node::storage::ibd_engine::types::{OutputDetail, OutputHeader, OutputId, OutputKV};
use blvm_protocol::serialization::block::serialize_block_with_witnesses;
use blvm_protocol::types::{
    Block, BlockHeader, OutPoint, Transaction, TransactionInput, TransactionOutput,
};
use sha2::{Digest, Sha256};

const POWER_LOSS_CYCLES: usize = 220;
const FLAT_SEG_CAP_BYTES: u64 = 4096;

/// Deterministic xorshift64* PRNG for reproducible CI runs.
struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Self(seed.max(1))
    }

    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    fn gen_range(&mut self, bound: usize) -> usize {
        (self.next_u64() as usize) % bound.max(1)
    }
}

fn hash_bytes(tag: &[u8], height: i32, salt: u32) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(tag);
    h.update(height.to_le_bytes());
    h.update(salt.to_le_bytes());
    let d = h.finalize();
    let mut out = [0u8; 32];
    out.copy_from_slice(&d);
    out
}

/// Deterministic synthetic chain block at height `h >= 1`:
/// - coinbase with 2 outputs
/// - for `h >= 4`, spends 1 output from `h - 3` and creates 2 new outputs (so every block
///   exercises both adds and cross-height/cross-segment spends!).
fn synth_block(h: i32) -> (Block, Vec<[u8; 32]>, Vec<u8>) {
    let cb_txid = hash_bytes(b"pl-cb", h, 0);
    let mut txs = vec![Transaction {
        version: 1,
        inputs: vec![TransactionInput {
            prevout: OutPoint {
                hash: [0u8; 32],
                index: u32::MAX,
            },
            script_sig: h.to_le_bytes().to_vec(),
            sequence: u64::from(u32::MAX),
        }]
        .into(),
        outputs: vec![
            TransactionOutput {
                value: 5_000_000_000,
                script_pubkey: vec![0x51, 0x20, (h & 0xff) as u8, ((h >> 8) & 0xff) as u8],
            },
            TransactionOutput {
                value: 100_000 + (h as i64),
                script_pubkey: vec![0x76, 0xa9, (h & 0xff) as u8],
            },
        ]
        .into(),
        lock_time: 0,
    }];
    let mut txids = vec![cb_txid];

    if h >= 4 {
        let prev_cb = hash_bytes(b"pl-cb", h - 3, 0);
        let sp_txid = hash_bytes(b"pl-sp", h, 1);
        txs.push(Transaction {
            version: 2,
            inputs: vec![TransactionInput {
                prevout: OutPoint {
                    hash: prev_cb,
                    index: 1,
                },
                script_sig: vec![0x01, (h & 0xff) as u8],
                sequence: u64::from(u32::MAX),
            }]
            .into(),
            outputs: vec![
                TransactionOutput {
                    value: 50_000 + (h as i64),
                    script_pubkey: vec![0x00, 0x14, (h & 0xff) as u8, 0x42],
                },
                TransactionOutput {
                    value: 49_000,
                    script_pubkey: vec![0x51, 0x02, (h & 0xff) as u8, 0x99],
                },
            ]
            .into(),
            lock_time: 0,
        });
        txids.push(sp_txid);
    }

    let block = Block {
        header: BlockHeader {
            version: 1,
            prev_block_hash: if h == 1 {
                [0u8; 32]
            } else {
                hash_bytes(b"pl-hdr", h - 1, 9)
            },
            merkle_root: txids[0],
            timestamp: 1_700_000_000 + (h as u64) * 600,
            bits: 0x1d00ffff,
            nonce: h as u64,
        },
        transactions: txs.into(),
    };
    let witnesses = vec![Vec::new(); block.transactions.len()];
    let wire_bytes = serialize_block_with_witnesses(&block, &witnesses, false);
    (block, txids, wire_bytes)
}

fn synth_undo_log(h: i32) -> BlockUndoLog {
    BlockUndoLog {
        entries: vec![UndoEntry {
            outpoint: OutPoint {
                hash: hash_bytes(b"pl-undo", h, 7),
                index: (h as u32) % 4,
            },
            previous_utxo: None,
            new_utxo: None,
        }],
    }
}

fn muhash_coin_bytes(txid: &[u8; 32], vout: u32, hdr: &OutputHeader, script: &[u8]) -> Vec<u8> {
    let mut buf = Vec::with_capacity(32 + 4 + 4 + 8 + 4 + script.len());
    buf.extend_from_slice(txid);
    buf.extend_from_slice(&vout.to_le_bytes());
    let height_code: u32 = ((hdr.height as u32) << 1) | u32::from(hdr.is_coinbase());
    buf.extend_from_slice(&height_code.to_le_bytes());
    buf.extend_from_slice(&(hdr.amount as u64).to_le_bytes());
    buf.extend_from_slice(&(script.len() as u32).to_le_bytes());
    buf.extend_from_slice(script);
    buf
}

fn live_muhash_and_count(db: &UtxoDatabase) -> ([u8; 32], usize) {
    let live = db.scan_live();
    let ids: Vec<OutputId> = live.iter().map(|kv| kv.id).collect();
    let mut details: Vec<OutputDetail> = Vec::with_capacity(ids.len());
    let fetched = db
        .fetch(&ids, &mut details)
        .expect("fetch live outputs from UtxoTable");
    assert_eq!(
        fetched,
        live.len(),
        "UtxoTable missing live outputs: fetched={fetched} expected={}",
        live.len()
    );
    let mut mh = MuHash3072::new();
    for (kv, det) in live.iter().zip(details.iter()) {
        let mut txid = [0u8; 32];
        txid.copy_from_slice(&kv.key[..32]);
        let vout = u32::from_be_bytes(kv.key[32..36].try_into().unwrap());
        mh = mh.insert(&muhash_coin_bytes(
            &txid,
            vout,
            &det.header,
            &det.utxo.script_pubkey,
        ));
    }
    (mh.finalize(), live.len())
}

/// Independent in-memory reference model computing exact `(MuHash3072, live_count)` at every height.
struct ReferenceSnapshots {
    coins: HashMap<([u8; 32], u32), (OutputHeader, Vec<u8>)>,
    mh: MuHash3072,
    by_height: HashMap<i32, ([u8; 32], usize)>,
    max_height: i32,
}

impl ReferenceSnapshots {
    fn new() -> Self {
        let mut by_height = HashMap::new();
        by_height.insert(-1, (MuHash3072::new().finalize(), 0));
        by_height.insert(0, (MuHash3072::new().finalize(), 0));
        Self {
            coins: HashMap::new(),
            mh: MuHash3072::new(),
            by_height,
            max_height: 0,
        }
    }

    fn ensure_height(&mut self, target_h: i32) -> ([u8; 32], usize) {
        while self.max_height < target_h {
            let h = self.max_height + 1;
            let (blk, txids, _) = synth_block(h);
            for (ti, tx) in blk.transactions.iter().enumerate() {
                let is_cb = ti == 0;
                if !is_cb {
                    for inp in &tx.inputs {
                        let k = (inp.prevout.hash, inp.prevout.index);
                        let (hdr, script) = self
                            .coins
                            .remove(&k)
                            .unwrap_or_else(|| panic!("ref missing input at h={h}: {k:?}"));
                        self.mh = self
                            .mh
                            .clone()
                            .remove(&muhash_coin_bytes(&k.0, k.1, &hdr, &script));
                    }
                }
                for (vout, out) in tx.outputs.iter().enumerate() {
                    let hdr = OutputHeader {
                        height: h,
                        flags: u32::from(is_cb),
                        amount: out.value,
                    };
                    let k = (txids[ti], vout as u32);
                    self.mh = self.mh.clone().insert(&muhash_coin_bytes(
                        &k.0,
                        k.1,
                        &hdr,
                        &out.script_pubkey,
                    ));
                    self.coins.insert(k, (hdr, out.script_pubkey.clone()));
                }
            }
            self.max_height = h;
            self.by_height
                .insert(h, (self.mh.clone().finalize(), self.coins.len()));
        }
        *self
            .by_height
            .get(&target_h)
            .unwrap_or_else(|| panic!("missing ref snapshot for height {target_h}"))
    }
}

fn open_blockstore(root: &Path) -> BlockStore {
    let db =
        create_database(root.join("heed3"), DatabaseBackend::Heed3, None).expect("open heed3 db");
    let flat_dir = root.join("blocks");
    BlockStore::new(Arc::from(db))
        .expect("open blockstore")
        .with_flat_block_dir_capped(&flat_dir, FLAT_SEG_CAP_BYTES)
        .expect("attach capped flat block dir")
}

/// 220 randomized OS power-loss cycles across all 14 protocol crash points covering
/// `UtxoTable`, `DiskSegment` spills/compactions, `.commit_wal`, `.commit_undo`,
/// ping-pong commit slots, and flat `blk`/`rev` files + LMDB locators.
#[test]
fn power_loss_220_cycles_commit_protocol_and_flat_files() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let root = tmp.path();
    let table_path = root.join("utxo_table.bin");
    let scope = PowerLossScope::attach(root);

    let mut rng = Rng::new(0xB17C_0140_DEAD_BEEF);
    let mut ref_snaps = ReferenceSnapshots::new();
    let mut coverage: BTreeMap<CrashPoint, usize> = BTreeMap::new();
    let mut total_files_truncated = 0usize;
    let mut total_bytes_lost = 0u64;
    let mut total_flat_truncated = 0usize;
    let mut total_demotions = 0usize;
    let mut total_spills = 0usize;
    let mut total_compactions = 0usize;

    let mut tip_height: i32 = 0;

    // Schedule: first 3 cycles cover BeforeFirstSeal (pre-first-commit power loss),
    // then remaining cycles exercise all other 13 crash points uniformly + randomly
    // across 220 total power-loss cycles.
    for cycle in 0..POWER_LOSS_CYCLES {
        let point = if cycle < 3 {
            CrashPoint::BeforeFirstSeal
        } else if cycle < 3 + (CrashPoint::ALL.len() - 1) * 2 {
            let pool: Vec<CrashPoint> = CrashPoint::ALL
                .iter()
                .copied()
                .filter(|&p| p != CrashPoint::BeforeFirstSeal)
                .collect();
            pool[(cycle - 3) % pool.len()]
        } else {
            let pool: Vec<CrashPoint> = CrashPoint::ALL
                .iter()
                .copied()
                .filter(|&p| p != CrashPoint::BeforeFirstSeal)
                .collect();
            pool[rng.gen_range(pool.len())]
        };

        // Ensure at least two sealed generations exist before testing BadFlatUndoDemoteWinner.
        let point = if point == CrashPoint::BadFlatUndoDemoteWinner && tip_height < 6 {
            CrashPoint::AfterSealWithUncommittedTail
        } else {
            point
        };
        *coverage.entry(point).or_insert(0) += 1;

        let store = open_blockstore(root);
        let db = UtxoDatabase::open_with_commit_mode(&table_path, 256, true)
            .unwrap_or_else(|e| panic!("cycle {cycle} open db failed: {e}"));
        let expected_open_cl = if tip_height == 0 { -1 } else { tip_height };
        assert_eq!(
            db.contiguous_length(),
            expected_open_cl,
            "cycle {cycle} unexpected recovered contiguous_length"
        );

        let batch_len = 1 + (rng.gen_range(3) as i32); // 1..=3 blocks before crash
        let mut cur_h = tip_height;

        match point {
            CrashPoint::BeforeFirstSeal => {
                // Append blocks, spill an unsynced segment to disk, append unsynced flat body,
                // then lose power BEFORE any `seal_commit` has ever run!
                for _ in 0..2 {
                    cur_h += 1;
                    let (blk, txids, wire) = synth_block(cur_h);
                    let _ = db.append_and_classify(&blk, &txids, cur_h).unwrap();
                    store
                        .append_unsynced_flat_block_for_power_loss_test(&wire)
                        .unwrap();
                }
                db.spill_memory_to_disk().unwrap();
                total_spills += 1;
                db.flush_table_tail().unwrap();
            }
            CrashPoint::BeforeWalSync
            | CrashPoint::AfterWalBeforeTableSync
            | CrashPoint::AfterTableBeforeUndoSync
            | CrashPoint::AfterUndoBeforeSegSync
            | CrashPoint::AfterSegSyncBeforeSlotPublish
            | CrashPoint::MidSlotWriteTorn
            | CrashPoint::AfterSlotRenameBeforeDirSync => {
                let mut last_tip = [0u8; 32];
                for _ in 0..batch_len {
                    cur_h += 1;
                    let (blk, txids, wire) = synth_block(cur_h);
                    let tip = header_double_sha256(&blk.header);
                    let _ = db.append_and_classify(&blk, &txids, cur_h).unwrap();
                    store
                        .store_blocks_wire_bytes_batch(&[(&blk, cur_h as u64, &wire)])
                        .unwrap();
                    store.store_undo_log(&tip, &synth_undo_log(cur_h)).unwrap();
                    last_tip = tip;
                }
                if cycle % 2 == 0 {
                    db.spill_memory_to_disk().unwrap();
                    total_spills += 1;
                }
                scope.arm_crash(point);
                let seal_res = db.seal_commit(cur_h, last_tip, &cur_h.to_le_bytes());
                assert!(
                    seal_res.is_err(),
                    "cycle {cycle}: expected injected crash at {point:?}"
                );
            }
            CrashPoint::AfterFlatAppendBeforeLmdb => {
                cur_h += 1;
                let (blk, txids, wire) = synth_block(cur_h);
                let _ = db.append_and_classify(&blk, &txids, cur_h).unwrap();
                store
                    .append_unsynced_flat_block_for_power_loss_test(&wire)
                    .unwrap();
                db.flush_table_tail().unwrap();
            }
            CrashPoint::AfterFlatSyncBeforeSeal => {
                cur_h += 1;
                let (blk, txids, wire) = synth_block(cur_h);
                let tip = header_double_sha256(&blk.header);
                let _ = db.append_and_classify(&blk, &txids, cur_h).unwrap();
                store
                    .store_blocks_wire_bytes_batch(&[(&blk, cur_h as u64, &wire)])
                    .unwrap();
                store.store_undo_log(&tip, &synth_undo_log(cur_h)).unwrap();
            }
            CrashPoint::AfterSealWithUncommittedTail => {
                cur_h += 1;
                let (blk, txids, wire) = synth_block(cur_h);
                let tip = header_double_sha256(&blk.header);
                let _ = db.append_and_classify(&blk, &txids, cur_h).unwrap();
                store
                    .store_blocks_wire_bytes_batch(&[(&blk, cur_h as u64, &wire)])
                    .unwrap();
                store.store_undo_log(&tip, &synth_undo_log(cur_h)).unwrap();
                if cycle % 3 == 0 {
                    db.spill_memory_to_disk().unwrap();
                    total_spills += 1;
                }
                let seal_mh = db.live_set_muhash_bytes().unwrap();
                db.note_seal_muhash(&seal_mh);
                db.seal_commit(cur_h, tip, &cur_h.to_le_bytes()).unwrap();
                tip_height = cur_h;

                // Uncommitted trailing block + unsynced flat append + unsynced table flush!
                let tail_h = cur_h + 1;
                let (tblk, ttxids, twire) = synth_block(tail_h);
                let _ = db.append_and_classify(&tblk, &ttxids, tail_h).unwrap();
                store
                    .append_unsynced_flat_block_for_power_loss_test(&twire)
                    .unwrap();
                db.flush_table_tail().unwrap();
            }
            CrashPoint::MidCompactionBeforeSeal => {
                for _ in 0..2 {
                    cur_h += 1;
                    let (blk, txids, wire) = synth_block(cur_h);
                    let tip = header_double_sha256(&blk.header);
                    let _ = db.append_and_classify(&blk, &txids, cur_h).unwrap();
                    store
                        .store_blocks_wire_bytes_batch(&[(&blk, cur_h as u64, &wire)])
                        .unwrap();
                    store.store_undo_log(&tip, &synth_undo_log(cur_h)).unwrap();
                }
                db.spill_memory_to_disk().unwrap();
                total_spills += 1;
                let _ = db.compact_for_checkpoint_sync_with_sink(
                    cur_h,
                    None::<fn(OutputKV) -> anyhow::Result<()>>,
                );
                total_compactions += 1;
            }
            CrashPoint::AfterCompactionBeforeSlotPublish => {
                let mut last_tip = [0u8; 32];
                for _ in 0..2 {
                    cur_h += 1;
                    let (blk, txids, wire) = synth_block(cur_h);
                    let tip = header_double_sha256(&blk.header);
                    let _ = db.append_and_classify(&blk, &txids, cur_h).unwrap();
                    store
                        .store_blocks_wire_bytes_batch(&[(&blk, cur_h as u64, &wire)])
                        .unwrap();
                    store.store_undo_log(&tip, &synth_undo_log(cur_h)).unwrap();
                    last_tip = tip;
                }
                db.spill_memory_to_disk().unwrap();
                total_spills += 1;
                let _ = db.compact_for_checkpoint_sync_with_sink(
                    cur_h,
                    None::<fn(OutputKV) -> anyhow::Result<()>>,
                );
                total_compactions += 1;
                scope.arm_crash(CrashPoint::AfterCompactionBeforeSlotPublish);
                let res = db.seal_commit(cur_h, last_tip, &cur_h.to_le_bytes());
                assert!(
                    res.is_err(),
                    "cycle {cycle}: expected injected crash at AfterCompactionBeforeSlotPublish"
                );
            }
            CrashPoint::BadFlatUndoDemoteWinner => {
                cur_h += 1;
                let (blk, txids, wire) = synth_block(cur_h);
                let tip = header_double_sha256(&blk.header);
                let _ = db.append_and_classify(&blk, &txids, cur_h).unwrap();
                store
                    .store_blocks_wire_bytes_batch(&[(&blk, cur_h as u64, &wire)])
                    .unwrap();
                // Fault-inject unsynced flat undo write so power loss truncates it -> open repair
                // detects the bad undo and demotes the commit slot via `demote_winner()`.
                store.set_flat_skip_sync_for_power_loss_test(true);
                store.store_undo_log(&tip, &synth_undo_log(cur_h)).unwrap();
                store.set_flat_skip_sync_for_power_loss_test(false);
                let seal_mh = db.live_set_muhash_bytes().unwrap();
                db.note_seal_muhash(&seal_mh);
                db.seal_commit(cur_h, tip, &cur_h.to_le_bytes()).unwrap();
            }
        }

        // Simulate OS power loss: truncate unsynced flat files first (while handles exist),
        // drop handles abruptly (no clean seal), then truncate all unsynced engine files!
        let flat_trunc = store.simulate_flat_files_power_loss().unwrap();
        total_flat_truncated += flat_trunc;
        drop(store);
        drop(db);

        let report = scope.simulate_power_loss().unwrap();
        total_files_truncated += report.files_truncated;
        total_bytes_lost += report.bytes_lost;

        // Reopen BlockStore (runs Item 1 open-time verification & repair on newest 2,000 locators).
        let recovered_store = open_blockstore(root);
        let (_, undos_removed, min_bad_undo_h) = recovered_store.last_flat_repair_summary();
        if let Some(bad_h) = min_bad_undo_h {
            assert!(undos_removed > 0);
            while let Ok(commit::LoadCommit::Record(rec)) = commit::load(&table_path) {
                if (rec.height as u64) >= bad_h {
                    let demoted_to = commit::demote_winner(&table_path)
                        .expect("demote_winner after bad flat undo");
                    total_demotions += 1;
                    tip_height = demoted_to;
                } else {
                    break;
                }
            }
        }
        drop(recovered_store);

        // Reopen UtxoDatabase and verify exact recovered tip + exact MuHash3072!
        let recovered_db = UtxoDatabase::open_with_commit_mode(&table_path, 256, true)
            .unwrap_or_else(|e| panic!("cycle {cycle} ({point:?}) recovery open failed: {e}"));
        let recovered_cl = recovered_db.contiguous_length();
        let recovered_tip = if recovered_cl < 0 { 0 } else { recovered_cl };

        if point == CrashPoint::AfterSlotRenameBeforeDirSync {
            assert!(
                recovered_tip == tip_height || recovered_tip == cur_h,
                "cycle {cycle}: AfterSlotRenameBeforeDirSync recovered {recovered_tip}, expected {tip_height} or {cur_h}"
            );
            tip_height = recovered_tip;
        } else {
            assert_eq!(
                recovered_tip, tip_height,
                "cycle {cycle} ({point:?}): recovered tip {recovered_tip} != expected {tip_height}"
            );
        }

        if recovered_tip > 0 {
            assert!(
                recovered_db.sealed_commit_matches_files(),
                "cycle {cycle} ({point:?}): sealed_commit_matches_files() returned false"
            );
        }

        let (actual_mh, actual_count) = live_muhash_and_count(&recovered_db);
        let (expected_mh, expected_count) = ref_snaps.ensure_height(recovered_tip);
        assert_eq!(
            actual_count, expected_count,
            "cycle {cycle} ({point:?}) at h={recovered_tip}: live UTXO count mismatch"
        );
        assert_eq!(
            actual_mh, expected_mh,
            "cycle {cycle} ({point:?}) at h={recovered_tip}: MuHash3072 mismatch"
        );

        // Periodically seal 1 clean block so the chain steadily advances through many
        // segment spills, compactions, and flat-file rollovers across the 220 cycles.
        if cycle >= 2 && point != CrashPoint::AfterSealWithUncommittedTail {
            let next_h = tip_height + 1;
            let (blk, txids, wire) = synth_block(next_h);
            let advance_store = open_blockstore(root);
            let tip = header_double_sha256(&blk.header);
            let _ = recovered_db
                .append_and_classify(&blk, &txids, next_h)
                .unwrap();
            advance_store
                .store_blocks_wire_bytes_batch(&[(&blk, next_h as u64, &wire)])
                .unwrap();
            advance_store
                .store_undo_log(&tip, &synth_undo_log(next_h))
                .unwrap();
            if next_h % 7 == 0 {
                recovered_db.spill_memory_to_disk().unwrap();
                total_spills += 1;
            }
            if next_h % 19 == 0 {
                let _ = recovered_db.compact_for_checkpoint_sync_with_sink(
                    next_h,
                    None::<fn(OutputKV) -> anyhow::Result<()>>,
                );
                total_compactions += 1;
            }
            let seal_mh = recovered_db.live_set_muhash_bytes().unwrap();
            recovered_db.note_seal_muhash(&seal_mh);
            recovered_db
                .seal_commit(next_h, tip, &next_h.to_le_bytes())
                .unwrap();
            tip_height = next_h;
            drop(advance_store);
        }

        drop(recovered_db);
        scope.resync_after_recovery();
    }

    // Verify every single crash point was exercised and print coverage summary.
    eprintln!(
        "\n[ITEM7_POWER_LOSS_COVERAGE] cycles={POWER_LOSS_CYCLES} final_tip={tip_height} \
         engine_files_truncated={total_files_truncated} engine_bytes_lost={total_bytes_lost} \
         flat_files_truncated={total_flat_truncated} spills={total_spills} \
         compactions={total_compactions} demotions={total_demotions}"
    );
    for cp in CrashPoint::ALL {
        let count = coverage.get(&cp).copied().unwrap_or(0);
        eprintln!("  {cp:?}: {count}");
        assert!(count > 0, "crash point {cp:?} was never covered!");
    }

    // Final full verification: reopen both stores and confirm every committed block body
    // and undo record is readable, and final MuHash matches the clean reference!
    let final_store = open_blockstore(root);
    let final_db = UtxoDatabase::open_with_commit_mode(&table_path, 256, true).unwrap();
    assert_eq!(final_db.contiguous_length(), tip_height);
    assert!(final_db.sealed_commit_matches_files());
    let (final_mh, final_count) = live_muhash_and_count(&final_db);
    let (ref_mh, ref_count) = ref_snaps.ensure_height(tip_height);
    assert_eq!(final_count, ref_count);
    assert_eq!(final_mh, ref_mh);
    for h in 1..=tip_height {
        let (expected_blk, _, _) = synth_block(h);
        let tip = header_double_sha256(&expected_blk.header);
        let got_blk = final_store
            .get_block(&tip)
            .unwrap()
            .unwrap_or_else(|| panic!("missing flat block body at height {h}"));
        assert_eq!(
            got_blk.transactions.len(),
            expected_blk.transactions.len(),
            "flat block body tx count mismatch at height {h}"
        );
        let undo = final_store
            .get_undo_log(&tip)
            .unwrap()
            .unwrap_or_else(|| panic!("missing flat undo log at height {h}"));
        assert_eq!(undo.entries.len(), 1, "flat undo mismatch at height {h}");
    }
}

/// Negative regression test: proves our power-loss harness is non-vacuous and catches
/// the real `DiskSegment` missing-`fdatasync` bug that existed before Item 7's fix.
#[test]
fn power_loss_harness_catches_unsynced_disk_segment_when_sync_omitted() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let root = tmp.path();
    let table_path = root.join("utxo_table.bin");
    let scope = PowerLossScope::attach(root);

    // Intentionally disable `DiskSegment::ensure_synced()` (reproducing pre-fix behavior).
    scope.set_skip_segment_sync_for_negative_test(true);

    {
        let db = UtxoDatabase::open_with_commit_mode(&table_path, 256, true).unwrap();
        let mut last_tip = [0u8; 32];
        for h in 1..=6 {
            let (blk, txids, _) = synth_block(h);
            let _ = db.append_and_classify(&blk, &txids, h).unwrap();
            last_tip = hash_bytes(b"neg", h, 0);
        }
        db.spill_memory_to_disk().unwrap();
        db.seal_commit(6, last_tip, b"u6").unwrap();
    }

    // Power loss truncates the unsynced `seg_*.bin` back to 0 bytes!
    let report = scope.simulate_power_loss().unwrap();
    assert!(
        report.files_truncated >= 1 && report.bytes_lost > 0,
        "expected unsynced segment to lose bytes on simulated power loss, got {report:?}"
    );

    // Recovery MUST fail when segment sync was omitted, proving the harness catches the bug.
    let loaded_slot = commit::load(&table_path);
    let reopen = UtxoDatabase::open_with_commit_mode(&table_path, 256, true);
    assert!(
        reopen.is_err(),
        "expected reopen to fail when DiskSegment fdatasync was omitted before seal_commit; loaded_slot={loaded_slot:?} report={report:?}"
    );
}
