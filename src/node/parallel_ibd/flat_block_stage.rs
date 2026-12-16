//! `P7` Phase A: wire-backed [`blvm_primitives::FlatBlock`] stage cache for parallel IBD.
//!
//! When a WAN block arrives with raw wire bytes (`wire_payload`), parsing it once into
//! `Arc<FlatBlock>` (5 heap allocations) computes `tx_ids` directly from non-witness wire spans
//! and stashes `(Arc<FlatBlock>, Vec<Hash>)` keyed by `(height, block.header.merkle_root)`.
//! Downstream stages (`ibd-engine-prep`, `EngineMuHashJob`) consume the `Arc<FlatBlock>` to run
//! `UtxoDatabase::prepare_append_flat` and `fold_block_engine_muhash_flat` directly against the
//! single `Arc<[u8]>` wire buffer — eliminating per-output `UTXO` / `Vec<u8>` clones and
//! transaction re-serialization with zero changes to `blvm-consensus` or `spec_locked` proofs.

use blvm_primitives::FlatBlock;
use blvm_protocol::{Block, Hash};
use parking_lot::Mutex;
use rustc_hash::FxHashMap;
use std::sync::{Arc, LazyLock};

/// Upper bound on stashed `(height, merkle_root) -> (Arc<FlatBlock>, Vec<Hash>)` entries.
/// Bounded to keep stage RAM tight even on chunk aborts or reorgs.
const MAX_STASHED_FLAT_BLOCKS: usize = 2048;

type StashEntry = (Arc<FlatBlock>, Vec<Hash>);

static FLAT_BLOCK_STASH: LazyLock<Mutex<FxHashMap<(u64, Hash), StashEntry>>> =
    LazyLock::new(|| Mutex::new(FxHashMap::default()));

/// Parse raw wire bytes into `Arc<FlatBlock>`, compute non-witness `tx_ids` directly from the
/// wire spans, and verify `block.header.merkle_root` (including CVE-2012-2459 protection).
///
/// Falls back to `blvm_protocol::block::compute_block_tx_ids(block)` when `wire_payload` is
/// absent or fails wire parse. Returns `Some((Option<Arc<FlatBlock>>, tx_ids))` on merkle match.
pub(crate) fn parse_and_verify_flat_block(
    block: &Block,
    wire_payload: Option<&[u8]>,
) -> Option<(Option<Arc<FlatBlock>>, Vec<Hash>)> {
    if block.transactions.is_empty() {
        return None;
    }

    let flat_opt = wire_payload
        .and_then(|bytes| FlatBlock::parse(Arc::from(bytes)).ok())
        .filter(|flat| {
            flat.tx_count() == block.transactions.len()
                && flat.header().merkle_root == block.header.merkle_root
        })
        .map(Arc::new);

    let tx_ids = match flat_opt.as_ref() {
        Some(flat) => {
            let ids = flat.compute_tx_ids();
            // blvm-primitives 0.1.45 hashes the full extended wire span when a
            // SegWit transaction has zero inputs. Canonical serialization uses
            // that framing only when inputs are empty and outputs are not, so a
            // zero-input, zero-output transaction in extended framing gets a
            // different txid. Use the canonical block txids for that case.
            if flat
                .txs()
                .any(|tx| tx.is_segwit() && tx.input_count() == 0 && tx.output_count() == 0)
            {
                blvm_protocol::block::compute_block_tx_ids(block)
            } else {
                ids
            }
        }
        None => blvm_protocol::block::compute_block_tx_ids(block),
    };

    match blvm_protocol::mining::calculate_merkle_root_from_tx_ids(&tx_ids) {
        Ok(root) if root == block.header.merkle_root => Some((flat_opt, tx_ids)),
        _ => None,
    }
}

/// Stash a verified `(Arc<FlatBlock>, tx_ids)` keyed by `(height, block.header.merkle_root)`.
pub(crate) fn stash_flat_block(
    height: u64,
    merkle_root: Hash,
    flat: Arc<FlatBlock>,
    tx_ids: Vec<Hash>,
) {
    if tx_ids.is_empty() {
        return;
    }
    let mut map = FLAT_BLOCK_STASH.lock();
    if map.len() >= MAX_STASHED_FLAT_BLOCKS {
        let mut keys: Vec<(u64, Hash)> = map.keys().copied().collect();
        keys.sort_unstable_by_key(|&(h, _)| h);
        let drop_n = (keys.len() / 4).max(1);
        for key in keys.into_iter().take(drop_n) {
            map.remove(&key);
        }
    }
    map.insert((height, merkle_root), (flat, tx_ids));
}

/// Take a stashed `(Arc<FlatBlock>, tx_ids)` if `(height, merkle_root)` matches and `tx_count`
/// matches `expected_tx_count`.
pub(crate) fn take_flat_block(
    height: u64,
    merkle_root: Hash,
    expected_tx_count: usize,
) -> Option<(Arc<FlatBlock>, Vec<Hash>)> {
    let mut map = FLAT_BLOCK_STASH.lock();
    map.remove(&(height, merkle_root)).filter(|(flat, ids)| {
        flat.tx_count() == expected_tx_count && ids.len() == expected_tx_count
    })
}

/// Clear all stashed flat blocks (called at IBD session teardown).
pub(crate) fn clear_flat_block_stash() {
    FLAT_BLOCK_STASH.lock().clear();
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::ibd_engine::database::UtxoDatabase;
    use crate::storage::ibd_engine::spend_session::SpendSession;
    use blvm_protocol::segwit::Witness;
    use blvm_protocol::serialization::block::serialize_block_with_witnesses;
    use blvm_protocol::{BlockHeader, OutPoint, Transaction, TransactionInput, TransactionOutput};
    use tempfile::NamedTempFile;

    fn dummy_header(merkle_root: Hash) -> BlockHeader {
        BlockHeader {
            version: 0x2000_0000,
            prev_block_hash: [0x11; 32],
            merkle_root,
            timestamp: 1_700_000_000,
            bits: 0x1d00_ffff,
            nonce: 7,
        }
    }

    fn coinbase_tx(height: u32, value: i64) -> Transaction {
        Transaction {
            version: 2,
            inputs: vec![TransactionInput {
                prevout: OutPoint {
                    hash: [0u8; 32],
                    index: 0xFFFF_FFFF,
                },
                script_sig: height.to_le_bytes().to_vec(),
                sequence: 0xFFFF_FFFF,
            }]
            .into(),
            outputs: vec![TransactionOutput {
                value,
                script_pubkey: vec![
                    0x00, 0x14, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19,
                    20,
                ],
            }]
            .into(),
            lock_time: 0,
        }
    }

    fn spend_tx(prev_hash: Hash, prev_vout: u32, value: i64, spk: Vec<u8>) -> Transaction {
        Transaction {
            version: 2,
            inputs: vec![TransactionInput {
                prevout: OutPoint {
                    hash: prev_hash,
                    index: prev_vout,
                },
                script_sig: vec![],
                sequence: 0xFFFF_FFFD,
            }]
            .into(),
            outputs: vec![TransactionOutput {
                value,
                script_pubkey: spk,
            }]
            .into(),
            lock_time: 0,
        }
    }

    #[test]
    fn flat_prepare_append_and_muhash_match_owned_block_bit_for_bit() {
        let tmp_owned = NamedTempFile::new().unwrap();
        let tmp_flat = NamedTempFile::new().unwrap();
        let db_owned = Arc::new(UtxoDatabase::open(tmp_owned.path(), 0).unwrap());
        let db_flat = Arc::new(UtxoDatabase::open(tmp_flat.path(), 0).unwrap());

        // Block 1: coinbase + OP_RETURN output.
        let mut cb1 = coinbase_tx(1, 5_000_000_000);
        cb1.outputs.push(TransactionOutput {
            value: 0,
            script_pubkey: vec![0x6a, 0x04, 1, 2, 3, 4],
        });
        let mut b1 = Block {
            header: dummy_header([0u8; 32]),
            transactions: vec![cb1].into_boxed_slice(),
        };
        let ids1 = blvm_protocol::block::compute_block_tx_ids(&b1);
        b1.header.merkle_root =
            blvm_protocol::mining::calculate_merkle_root_from_tx_ids(&ids1).unwrap();
        let w1: Vec<Vec<Witness>> = vec![vec![Vec::new()]];
        let wire1 = serialize_block_with_witnesses(&b1, &w1, false);
        let (flat1_opt, wire_ids1) =
            parse_and_verify_flat_block(&b1, Some(&wire1)).expect("b1 merkle verify");
        let flat1 = flat1_opt.expect("b1 flat parsed");
        assert_eq!(wire_ids1, ids1);

        let p1_owned = SpendSession::append(Arc::clone(&db_owned), &b1, &ids1, 1).unwrap();
        let p1_flat =
            SpendSession::append_flat(Arc::clone(&db_flat), &flat1, &wire_ids1, 1).unwrap();
        let _s1_owned = p1_owned.complete().unwrap();
        let _s1_flat = p1_flat.complete().unwrap();

        // Block 2: coinbase + tx1 spending b1 coinbase + tx2 spending tx1 (intra-block SegWit!).
        let cb2 = coinbase_tx(2, 5_000_000_000);
        let tx1 = spend_tx(ids1[0], 0, 4_999_000_000, vec![0x51, 0x20, 9, 9]);
        let tx1_id = blvm_protocol::block::compute_block_tx_ids(&Block {
            header: dummy_header([0u8; 32]),
            transactions: vec![tx1.clone()].into_boxed_slice(),
        })[0];
        let tx2 = spend_tx(tx1_id, 0, 4_998_000_000, vec![0x00, 0x14, 7, 7]);
        let mut b2 = Block {
            header: dummy_header([0u8; 32]),
            transactions: vec![cb2, tx1, tx2].into_boxed_slice(),
        };
        let ids2 = blvm_protocol::block::compute_block_tx_ids(&b2);
        b2.header.merkle_root =
            blvm_protocol::mining::calculate_merkle_root_from_tx_ids(&ids2).unwrap();
        let w2: Vec<Vec<Witness>> = vec![
            vec![vec![vec![0u8; 32]]],
            vec![vec![vec![0x30; 71], vec![0x02; 33]]],
            vec![vec![vec![0xaa; 64]]],
        ];
        let wire2 = serialize_block_with_witnesses(&b2, &w2, true);
        let (flat2_opt, wire_ids2) =
            parse_and_verify_flat_block(&b2, Some(&wire2)).expect("b2 merkle verify");
        let flat2 = flat2_opt.expect("b2 flat parsed");
        assert_eq!(wire_ids2, ids2);

        let prep_owned = UtxoDatabase::prepare_append(&b2, &ids2, 2);
        let prep_flat = UtxoDatabase::prepare_append_flat(&flat2, &wire_ids2, 2);
        assert_eq!(prep_owned.local_buf, prep_flat.local_buf);
        assert_eq!(prep_owned.entries, prep_flat.entries);
        assert_eq!(prep_owned.external_keys, prep_flat.external_keys);
        assert_eq!(
            prep_owned.intra_block_rel_ids,
            prep_flat.intra_block_rel_ids
        );

        let s2_owned = SpendSession::append_prepared(Arc::clone(&db_owned), prep_owned)
            .unwrap()
            .complete()
            .unwrap();
        let s2_flat = SpendSession::append_prepared(Arc::clone(&db_flat), prep_flat)
            .unwrap()
            .complete_sorted()
            .unwrap();

        let mut mh_owned = blvm_muhash::MuHash3072::new();
        let mut mh_flat = blvm_muhash::MuHash3072::new();
        crate::storage::ibd_utxo_muhash::fold_block_engine_muhash(
            &b2,
            &ids2,
            2,
            &s2_owned,
            &mut mh_owned,
        );
        crate::storage::ibd_utxo_muhash::fold_block_engine_muhash_flat_sorted(
            &flat2,
            &wire_ids2,
            2,
            &s2_flat,
            &mut mh_flat,
        );
        assert_eq!(mh_owned.finalize(), mh_flat.finalize());
    }

    #[test]
    fn flat_prepare_append_enforces_c1_no_forward_self_or_duplicate_intra_spends() {
        // tx1 tries to spend tx2 (forward spend!) — must NOT be classified as intra-block.
        let cb = coinbase_tx(10, 5_000_000_000);
        let tx2 = spend_tx([0x77; 32], 0, 1000, vec![0x51]);
        let tx2_id = blvm_protocol::block::compute_block_tx_ids(&Block {
            header: dummy_header([0u8; 32]),
            transactions: vec![tx2.clone()].into_boxed_slice(),
        })[0];
        let tx1_forward = spend_tx(tx2_id, 0, 900, vec![0x51]);
        let mut b = Block {
            header: dummy_header([0u8; 32]),
            transactions: vec![cb, tx1_forward, tx2].into_boxed_slice(),
        };
        let ids = blvm_protocol::block::compute_block_tx_ids(&b);
        b.header.merkle_root =
            blvm_protocol::mining::calculate_merkle_root_from_tx_ids(&ids).unwrap();
        let w: Vec<Vec<Witness>> = vec![vec![Vec::new()], vec![Vec::new()], vec![Vec::new()]];
        let wire = serialize_block_with_witnesses(&b, &w, false);
        let flat = FlatBlock::parse(Arc::from(wire.as_slice())).unwrap();

        let prep = UtxoDatabase::prepare_append_flat(&flat, &ids, 10);
        assert!(
            prep.intra_block_rel_ids.is_empty(),
            "forward intra-block spend must be classified as external (miss), never intra-block"
        );
        let mut expected_fwd_key = [0u8; 36];
        expected_fwd_key[..32].copy_from_slice(&tx2_id);
        assert!(prep.external_keys.contains(&expected_fwd_key));
    }

    #[test]
    fn flat_block_stash_authenticates_merkle_root_and_count() {
        let cb = coinbase_tx(1, 5_000_000_000);
        let mut b = Block {
            header: dummy_header([0u8; 32]),
            transactions: vec![cb].into_boxed_slice(),
        };
        let ids = blvm_protocol::block::compute_block_tx_ids(&b);
        b.header.merkle_root =
            blvm_protocol::mining::calculate_merkle_root_from_tx_ids(&ids).unwrap();
        let wire = serialize_block_with_witnesses(&b, &[vec![Vec::new()]], false);
        let flat = Arc::new(FlatBlock::parse(Arc::from(wire.as_slice())).unwrap());

        stash_flat_block(
            888_001,
            b.header.merkle_root,
            Arc::clone(&flat),
            ids.clone(),
        );
        assert!(take_flat_block(888_001, [0xEE; 32], 1).is_none());
        let (got_flat, got_ids) =
            take_flat_block(888_001, b.header.merkle_root, 1).expect("exact match");
        assert_eq!(got_ids, ids);
        assert_eq!(got_flat.raw_bytes(), wire.as_slice());
        assert!(take_flat_block(888_001, b.header.merkle_root, 1).is_none());
    }

    #[test]
    fn zero_input_zero_output_extended_framing_uses_canonical_txid() {
        let cb = coinbase_tx(1, 5_000_000_000);
        let empty = Transaction {
            version: 2,
            inputs: Vec::new().into(),
            outputs: Vec::new().into(),
            lock_time: 0,
        };
        let mut b = Block {
            header: dummy_header([0u8; 32]),
            transactions: vec![cb, empty].into_boxed_slice(),
        };
        let ids = blvm_protocol::block::compute_block_tx_ids(&b);
        b.header.merkle_root =
            blvm_protocol::mining::calculate_merkle_root_from_tx_ids(&ids).unwrap();

        // Legacy serialization of the empty transaction is version, vin=0, vout=0, locktime.
        let legacy = serialize_block_with_witnesses(&b, &[vec![Vec::new()], Vec::new()], false);
        let empty_legacy_len = 4 + 1 + 1 + 4;
        assert!(legacy.len() > empty_legacy_len);
        let prefix = &legacy[..legacy.len() - empty_legacy_len];
        // Extended framing: version, marker 0x00, flag 0x01, vin=0, vout=0, locktime.
        let mut wire = prefix.to_vec();
        wire.extend_from_slice(&2u32.to_le_bytes());
        wire.extend_from_slice(&[0x00, 0x01, 0x00, 0x00]);
        wire.extend_from_slice(&0u32.to_le_bytes());

        let flat = FlatBlock::parse(Arc::from(wire.as_slice())).expect("extended framing parses");
        let flat_ids = flat.compute_tx_ids();
        assert_ne!(
            flat_ids[1], ids[1],
            "precondition: primitives 0.1.45 hashes the extended span for this transaction"
        );

        let (flat_opt, verified) = parse_and_verify_flat_block(&b, Some(&wire))
            .expect("canonical merkle root must verify");
        assert!(flat_opt.is_some(), "flat block should still be stashed");
        assert_eq!(verified, ids);
    }
}
