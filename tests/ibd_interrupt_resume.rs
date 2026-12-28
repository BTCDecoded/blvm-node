//! F-006: an interrupted IBD that resumes from a mid-run commit, with no
//! completed export (`export_h=0`), must finish with the same UTXO count and
//! MuHash as an uninterrupted run.
//!
//! The live failure resumed at commit height 5837 while the sidecar was 6202
//! and `export_h` was 0, then exported 69,701 coins against 67,919. This test
//! drives the same engine sequence the resume path uses: seal a commit, keep
//! applying blocks, drop the process state, reopen the commit, and replay the
//! blocks after the commit height.

use std::collections::HashMap;

use blvm_muhash::MuHash3072;
use blvm_node::storage::hashing::header_double_sha256;
use blvm_node::storage::ibd_engine::database::UtxoDatabase;
use blvm_node::storage::ibd_engine::types::{OutputDetail, OutputHeader, OutputId};
use blvm_protocol::types::{
    Block, BlockHeader, OutPoint, Transaction, TransactionInput, TransactionOutput,
};
use sha2::{Digest, Sha256};

const SEAL_HEIGHT: i32 = 40;
const INTERRUPT_HEIGHT: i32 = 70;
const TIP_HEIGHT: i32 = 90;

const WIDE_SEAL: i32 = 1_800;
const WIDE_INTERRUPT: i32 = 2_400;
const WIDE_TIP: i32 = 2_600;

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

/// Coinbase with two outputs. From height 4, one spend of the coinbase output
/// created three blocks earlier, so the set both grows and shrinks.
fn synth_block(h: i32) -> (Block, Vec<[u8; 32]>) {
    let cb_txid = hash_bytes(b"f006-cb", h, 0);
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
        let prev_cb = hash_bytes(b"f006-cb", h - 3, 0);
        let sp_txid = hash_bytes(b"f006-sp", h, 1);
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
                hash_bytes(b"f006-hdr", h - 1, 9)
            },
            merkle_root: txids[0],
            timestamp: 1_700_000_000 + (h as u64) * 600,
            bits: 0x1d00ffff,
            nonce: h as u64,
        },
        transactions: txs.into(),
    };
    (block, txids)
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
    let fetched = db.fetch(&ids, &mut details).expect("fetch live outputs");
    assert_eq!(fetched, live.len(), "live outputs missing from the table");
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

fn apply_range(db: &UtxoDatabase, from: i32, to: i32) {
    for h in from..=to {
        let (blk, txids) = synth_block(h);
        db.append_and_classify(&blk, &txids, h)
            .unwrap_or_else(|e| panic!("append height {h}: {e}"));
        if h % 10 == 0 {
            db.spill_memory_to_disk().expect("spill");
        }
    }
}

fn reference_at(height: i32) -> ([u8; 32], usize) {
    let mut coins: HashMap<([u8; 32], u32), (OutputHeader, Vec<u8>)> = HashMap::new();
    let mut mh = MuHash3072::new();
    for h in 1..=height {
        let (blk, txids) = synth_block(h);
        for (ti, tx) in blk.transactions.iter().enumerate() {
            let is_cb = ti == 0;
            if !is_cb {
                for inp in &tx.inputs {
                    let k = (inp.prevout.hash, inp.prevout.index);
                    let (hdr, script) = coins.remove(&k).expect("reference spend");
                    mh = mh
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
                mh = mh
                    .clone()
                    .insert(&muhash_coin_bytes(&k.0, k.1, &hdr, &out.script_pubkey));
                coins.insert(k, (hdr, out.script_pubkey.clone()));
            }
        }
    }
    (mh.finalize(), coins.len())
}

#[test]
fn interrupted_commit_resume_matches_uninterrupted_utxo_set() {
    let expected = reference_at(TIP_HEIGHT);

    let clean_dir = tempfile::tempdir().expect("clean dir");
    let clean_path = clean_dir.path().join("utxo_table.bin");
    let clean = UtxoDatabase::open_with_commit_mode(&clean_path, 256, true).expect("open clean");
    apply_range(&clean, 1, TIP_HEIGHT);
    let clean_live = live_muhash_and_count(&clean);
    assert_eq!(
        clean_live, expected,
        "uninterrupted engine disagrees with the reference set"
    );
    drop(clean);

    let resume_dir = tempfile::tempdir().expect("resume dir");
    let resume_path = resume_dir.path().join("utxo_table.bin");
    {
        let db = UtxoDatabase::open_with_commit_mode(&resume_path, 256, true).expect("open resume");
        apply_range(&db, 1, SEAL_HEIGHT);
        let (blk, _) = synth_block(SEAL_HEIGHT);
        let tip = header_double_sha256(&blk.header);
        db.seal_commit(SEAL_HEIGHT, tip, b"f006-seal")
            .expect("seal mid-IBD commit");
        apply_range(&db, SEAL_HEIGHT + 1, INTERRUPT_HEIGHT);
        assert_eq!(db.contiguous_length(), INTERRUPT_HEIGHT);
        // Interrupt: drop without a completed export. export_h stays 0.
    }

    // Resume path used when a commit file matches start_height: reopen the
    // commit and skip the heed reseed. The node then replays from commit+1.
    let resumed = UtxoDatabase::open(&resume_path, 256).expect("reopen commit");
    assert_eq!(
        resumed.contiguous_length(),
        SEAL_HEIGHT,
        "reopen must roll the coin tip back to the sealed commit"
    );
    let at_commit = live_muhash_and_count(&resumed);
    let expect_commit = reference_at(SEAL_HEIGHT);
    assert_eq!(
        at_commit, expect_commit,
        "commit reopen left a different set than the sealed height: got count {} want {}",
        at_commit.1, expect_commit.1
    );
    apply_range(&resumed, SEAL_HEIGHT + 1, TIP_HEIGHT);
    let resumed_live = live_muhash_and_count(&resumed);
    assert_eq!(
        resumed_live.1, expected.1,
        "interrupted resume UTXO count {} != uninterrupted {}",
        resumed_live.1, expected.1
    );
    assert_eq!(
        resumed_live.0, expected.0,
        "interrupted resume MuHash differs from the uninterrupted run"
    );
}

/// Live hc-4 sealed commit height 5837 during shutdown while validation had
/// already reached 6202. Reopen must restore the set at the sealed height,
/// not the later tip, and replaying the later blocks must match a clean run.
#[test]
fn lagging_commit_seal_resume_matches_uninterrupted_utxo_set() {
    let expected = reference_at(TIP_HEIGHT);
    let dir = tempfile::tempdir().expect("lag dir");
    let path = dir.path().join("utxo_table.bin");
    {
        let db = UtxoDatabase::open_with_commit_mode(&path, 256, true).expect("open");
        apply_range(&db, 1, INTERRUPT_HEIGHT);
        let (blk, _) = synth_block(SEAL_HEIGHT);
        let tip = header_double_sha256(&blk.header);
        db.seal_commit(SEAL_HEIGHT, tip, b"f006-lagging-seal")
            .expect("seal a height behind the engine tip");
        assert_eq!(db.contiguous_length(), INTERRUPT_HEIGHT);
    }

    let resumed = UtxoDatabase::open(&path, 256).expect("reopen lagging commit");
    assert_eq!(
        resumed.contiguous_length(),
        SEAL_HEIGHT,
        "lagging commit must fence the coin tip at the sealed height"
    );
    let at_commit = live_muhash_and_count(&resumed);
    let expect_commit = reference_at(SEAL_HEIGHT);
    assert_eq!(
        at_commit.1, expect_commit.1,
        "lagging seal restored {} coins, sealed height has {}",
        at_commit.1, expect_commit.1
    );
    assert_eq!(
        at_commit.0, expect_commit.0,
        "lagging seal MuHash differs at the sealed height"
    );
    apply_range(&resumed, SEAL_HEIGHT + 1, TIP_HEIGHT);
    let resumed_live = live_muhash_and_count(&resumed);
    assert_eq!(
        resumed_live.1, expected.1,
        "lagging-seal resume UTXO count {} != uninterrupted {}",
        resumed_live.1, expected.1
    );
    assert_eq!(
        resumed_live.0, expected.0,
        "lagging-seal resume MuHash differs"
    );
}

/// Same lagging seal as the live interrupt, on a chain long enough to spill
/// and compact. The live set was thousands of blocks past the sealed commit.
#[test]
fn wide_lagging_commit_resume_matches_uninterrupted_utxo_set() {
    let expected = reference_at(WIDE_TIP);
    let dir = tempfile::tempdir().expect("wide dir");
    let path = dir.path().join("utxo_table.bin");
    {
        let db = UtxoDatabase::open_with_commit_mode(&path, 256, true).expect("open wide");
        apply_range(&db, 1, WIDE_INTERRUPT);
        let (blk, _) = synth_block(WIDE_SEAL);
        let tip = header_double_sha256(&blk.header);
        db.seal_commit(WIDE_SEAL, tip, b"f006-wide-seal")
            .expect("seal wide lagging commit");
    }
    let resumed = UtxoDatabase::open(&path, 256).expect("reopen wide commit");
    assert_eq!(resumed.contiguous_length(), WIDE_SEAL);
    let at_commit = live_muhash_and_count(&resumed);
    let expect_commit = reference_at(WIDE_SEAL);
    assert_eq!(
        at_commit.1, expect_commit.1,
        "wide lagging seal restored {} coins, sealed height has {}",
        at_commit.1, expect_commit.1
    );
    assert_eq!(at_commit.0, expect_commit.0);
    apply_range(&resumed, WIDE_SEAL + 1, WIDE_TIP);
    let resumed_live = live_muhash_and_count(&resumed);
    assert_eq!(
        resumed_live.1, expected.1,
        "wide resume UTXO count {} != uninterrupted {}",
        resumed_live.1, expected.1
    );
    assert_eq!(resumed_live.0, expected.0, "wide resume MuHash differs");
}

/// Reopen a copied commit directory and report whether the replayed live set
/// still contains outputs that the commit WAL records as spent.
///
/// `F006_ENGINE_DIR` is the directory that holds `utxo_table.bin`.
/// `F006_SPENT_KEYS` is a file of 36-byte output keys. Both are optional; the
/// test is a no-op when they are unset so CI does not depend on a datadir.
#[test]
fn reopen_commit_live_set_against_spent_keys() {
    let Ok(dir) = std::env::var("F006_ENGINE_DIR") else {
        return;
    };
    let path = std::path::Path::new(&dir).join("utxo_table.bin");
    let db = UtxoDatabase::open(&path, 2048).expect("reopen commit");
    let live = db.scan_live();
    let mut live_keys = std::collections::HashSet::new();
    for kv in &live {
        live_keys.insert(kv.key);
    }
    println!(
        "reopen height={} live={}",
        db.contiguous_length(),
        live.len()
    );
    if let Ok(out_path) = std::env::var("F006_LIVE_OUT") {
        let mut out = Vec::with_capacity(live.len().saturating_mul(36));
        for kv in &live {
            out.extend_from_slice(&kv.key);
        }
        std::fs::write(&out_path, out).expect("write live keys");
    }
    let Ok(spent_path) = std::env::var("F006_SPENT_KEYS") else {
        return;
    };
    let bytes = std::fs::read(&spent_path).expect("spent keys");
    assert_eq!(bytes.len() % 36, 0, "spent key file length");
    let mut still_live = 0usize;
    for chunk in bytes.chunks_exact(36) {
        let mut key = [0u8; 36];
        key.copy_from_slice(chunk);
        if live_keys.contains(&key) {
            still_live += 1;
        }
    }
    println!(
        "spent keys {} still live after reopen {}",
        bytes.len() / 36,
        still_live
    );
}
