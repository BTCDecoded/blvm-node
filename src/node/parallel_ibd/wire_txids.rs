//! `P6`: zero-copy transaction ID computation directly from raw Bitcoin wire bytes.
//!
//! Instead of re-serializing every [`blvm_protocol::Transaction`] into a scratch buffer before
//! double-SHA256 hashing (`compute_tx_id_with_pool`), this module walks the raw wire block once:
//! - Legacy transactions are hashed directly from their contiguous `[tx_start..tx_end]` wire slice.
//! - SegWit transactions (`marker = 0x00, flag = 0x01`) stream `[version] || [inputs+outputs] ||
//!   [locktime]` directly into SHA-256 without copying or allocating an intermediate buffer.
//!
//! Verified `tx_ids` from the WAN merkle-root gate (or local block load) are stashed under
//! `(height, block.header.merkle_root)` so `ibd-engine-prep` and the validation dispatcher reuse
//! them directly without re-hashing the block.

use blvm_protocol::{Block, Hash};
use parking_lot::Mutex;
use rustc_hash::FxHashMap;
use sha2::{Digest, Sha256};
use std::sync::LazyLock;

/// Upper bound on stashed `(height, merkle_root) -> Vec<Hash>` entries.
/// Covers the full download reorder window while preventing unbounded memory growth on aborts.
const MAX_STASHED_BLOCKS: usize = 4096;

static WIRE_TX_IDS_STASH: LazyLock<Mutex<FxHashMap<(u64, Hash), Vec<Hash>>>> =
    LazyLock::new(|| Mutex::new(FxHashMap::default()));

/// Read a canonical Bitcoin CompactSize varint at `*pos`, advancing `*pos`.
/// Returns `None` on truncation or non-canonical encoding (caller falls back to spec path).
#[inline]
fn read_compact_size(bytes: &[u8], pos: &mut usize) -> Option<u64> {
    let first = *bytes.get(*pos)?;
    *pos += 1;
    match first {
        0x00..=0xFC => Some(first as u64),
        0xFD => {
            let slice = bytes.get(*pos..*pos + 2)?;
            *pos += 2;
            let v = u16::from_le_bytes([slice[0], slice[1]]) as u64;
            (v >= 0xFD).then_some(v)
        }
        0xFE => {
            let slice = bytes.get(*pos..*pos + 4)?;
            *pos += 4;
            let v = u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]) as u64;
            (v >= 0x1_0000).then_some(v)
        }
        0xFF => {
            let slice = bytes.get(*pos..*pos + 8)?;
            *pos += 8;
            let v = u64::from_le_bytes([
                slice[0], slice[1], slice[2], slice[3], slice[4], slice[5], slice[6], slice[7],
            ]);
            (v >= 0x1_0000_0000).then_some(v)
        }
    }
}

#[inline]
fn skip_bytes(bytes: &[u8], pos: &mut usize, n: usize) -> Option<()> {
    let end = pos.checked_add(n)?;
    if end > bytes.len() {
        return None;
    }
    *pos = end;
    Some(())
}

/// Skip `vin_count` serialized transaction inputs starting at `*pos`.
#[inline]
fn skip_inputs(bytes: &[u8], pos: &mut usize, vin_count: u64) -> Option<()> {
    for _ in 0..vin_count {
        // 32-byte prevout txid + 4-byte vout
        skip_bytes(bytes, pos, 36)?;
        let script_len = usize::try_from(read_compact_size(bytes, pos)?).ok()?;
        skip_bytes(bytes, pos, script_len)?;
        // 4-byte sequence
        skip_bytes(bytes, pos, 4)?;
    }
    Some(())
}

/// Skip `vout_count` serialized transaction outputs starting at `*pos`.
#[inline]
fn skip_outputs(bytes: &[u8], pos: &mut usize, vout_count: u64) -> Option<()> {
    for _ in 0..vout_count {
        // 8-byte value
        skip_bytes(bytes, pos, 8)?;
        let script_len = usize::try_from(read_compact_size(bytes, pos)?).ok()?;
        skip_bytes(bytes, pos, script_len)?;
    }
    Some(())
}

/// Skip `vin_count` witness stacks starting at `*pos`.
#[inline]
fn skip_witnesses(bytes: &[u8], pos: &mut usize, vin_count: u64) -> Option<()> {
    for _ in 0..vin_count {
        let stack_items = read_compact_size(bytes, pos)?;
        for _ in 0..stack_items {
            let item_len = usize::try_from(read_compact_size(bytes, pos)?).ok()?;
            skip_bytes(bytes, pos, item_len)?;
        }
    }
    Some(())
}

/// Compute all transaction IDs (`txid`, non-witness double-SHA256) directly from a raw wire block
/// payload without re-serializing any transaction.
///
/// Returns `None` if `wire_bytes` is truncated, has trailing bytes, uses non-canonical varints,
/// or contains an unrecognized SegWit flag — callers should fall back to
/// `blvm_protocol::block::compute_block_tx_ids(block)`.
pub(crate) fn compute_block_tx_ids_from_wire(wire_bytes: &[u8]) -> Option<Vec<Hash>> {
    // 80-byte block header.
    let mut pos: usize = 80;
    if wire_bytes.len() < pos {
        return None;
    }

    let tx_count = usize::try_from(read_compact_size(wire_bytes, &mut pos)?).ok()?;
    // Guard against absurd claimed counts on truncated payloads.
    if tx_count > wire_bytes.len().saturating_sub(pos) / 10 {
        return None;
    }

    let mut tx_ids = Vec::with_capacity(tx_count);

    for _ in 0..tx_count {
        let tx_start = pos;
        // 4-byte version.
        skip_bytes(wire_bytes, &mut pos, 4)?;
        let version_end = pos;

        // Detect BIP144 SegWit serialization (`marker == 0x00, flag == 0x01`).
        let is_segwit = match wire_bytes.get(pos) {
            Some(&0x00) => {
                let flag = *wire_bytes.get(pos + 1)?;
                if flag != 0x01 {
                    return None;
                }
                pos += 2;
                true
            }
            Some(_) => false,
            None => return None,
        };

        let mid_start = pos;
        let vin_count = read_compact_size(wire_bytes, &mut pos)?;
        if is_segwit && vin_count == 0 {
            return None;
        }
        skip_inputs(wire_bytes, &mut pos, vin_count)?;

        let vout_count = read_compact_size(wire_bytes, &mut pos)?;
        skip_outputs(wire_bytes, &mut pos, vout_count)?;
        let mid_end = pos;

        if is_segwit {
            skip_witnesses(wire_bytes, &mut pos, vin_count)?;
            let locktime_start = pos;
            skip_bytes(wire_bytes, &mut pos, 4)?;
            let locktime_end = pos;

            let mut hasher = Sha256::new();
            hasher.update(&wire_bytes[tx_start..version_end]);
            hasher.update(&wire_bytes[mid_start..mid_end]);
            hasher.update(&wire_bytes[locktime_start..locktime_end]);
            let first = hasher.finalize();
            let second = Sha256::digest(first);
            let mut hash = [0u8; 32];
            hash.copy_from_slice(&second);
            tx_ids.push(hash);
        } else {
            // 4-byte locktime completes the contiguous legacy transaction slice.
            skip_bytes(wire_bytes, &mut pos, 4)?;
            let tx_end = pos;
            tx_ids.push(crate::storage::hashing::double_sha256(
                &wire_bytes[tx_start..tx_end],
            ));
        }
    }

    if pos != wire_bytes.len() {
        return None;
    }

    Some(tx_ids)
}

/// Verify `block.header.merkle_root` (including CVE-2012-2459 duplicate-tail protection) using
/// zero-copy wire txid hashing when `wire_payload` is available, returning the verified `tx_ids`
/// on success so downstream IBD prep can reuse them without re-hashing.
pub(crate) fn verify_block_merkle_root_and_tx_ids(
    block: &Block,
    wire_payload: Option<&[u8]>,
) -> Option<Vec<Hash>> {
    if block.transactions.is_empty() {
        return None;
    }
    let tx_ids = wire_payload
        .and_then(compute_block_tx_ids_from_wire)
        .filter(|ids| ids.len() == block.transactions.len())
        .unwrap_or_else(|| blvm_protocol::block::compute_block_tx_ids(block));
    match blvm_protocol::mining::calculate_merkle_root_from_tx_ids(&tx_ids) {
        Ok(root) if root == block.header.merkle_root => Some(tx_ids),
        _ => None,
    }
}

/// Stash verified `tx_ids` keyed by `(height, block.header.merkle_root)` for downstream IBD prep.
pub(crate) fn stash_wire_tx_ids(height: u64, merkle_root: Hash, tx_ids: Vec<Hash>) {
    if tx_ids.is_empty() {
        return;
    }
    let mut map = WIRE_TX_IDS_STASH.lock();
    if map.len() >= MAX_STASHED_BLOCKS {
        // Evict the lowest heights (already drained or stale from an aborted chunk).
        let mut heights: Vec<(u64, Hash)> = map.keys().copied().collect();
        heights.sort_unstable_by_key(|&(h, _)| h);
        let drop_n = heights.len() / 4;
        for key in heights.into_iter().take(drop_n.max(1)) {
            map.remove(&key);
        }
    }
    map.insert((height, merkle_root), tx_ids);
}

/// Take stashed `tx_ids` for `(height, merkle_root)` if present and length matches `expected_len`.
pub(crate) fn take_wire_tx_ids(
    height: u64,
    merkle_root: Hash,
    expected_len: usize,
) -> Option<Vec<Hash>> {
    let mut map = WIRE_TX_IDS_STASH.lock();
    map.remove(&(height, merkle_root))
        .filter(|ids| ids.len() == expected_len)
}

/// Clear all stashed wire txids (called at IBD session teardown).
pub(crate) fn clear_wire_tx_ids() {
    WIRE_TX_IDS_STASH.lock().clear();
}

#[cfg(test)]
mod tests {
    use super::*;
    use blvm_protocol::segwit::Witness;
    use blvm_protocol::serialization::block::serialize_block_with_witnesses;
    use blvm_protocol::{BlockHeader, OutPoint, Transaction, TransactionInput, TransactionOutput};

    fn dummy_header(merkle_root: Hash) -> BlockHeader {
        BlockHeader {
            version: 0x2000_0000,
            prev_block_hash: [0x11; 32],
            merkle_root,
            timestamp: 1_700_000_000,
            bits: 0x1d00_ffff,
            nonce: 42,
        }
    }

    fn make_coinbase(height: u32, extra_script_len: usize) -> Transaction {
        let mut script_sig = vec![0x03];
        script_sig.extend_from_slice(&height.to_le_bytes()[..3]);
        script_sig.resize(4 + extra_script_len, 0xaa);
        Transaction {
            version: 2,
            inputs: vec![TransactionInput {
                prevout: OutPoint {
                    hash: [0u8; 32],
                    index: 0xFFFF_FFFF,
                },
                sequence: 0xFFFF_FFFF,
                script_sig,
            }]
            .into(),
            outputs: vec![TransactionOutput {
                value: 625_000_000,
                script_pubkey: vec![
                    0x00, 0x14, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19,
                    20,
                ],
            }]
            .into(),
            lock_time: 0,
        }
    }

    #[test]
    fn wire_txids_match_spec_for_legacy_and_large_scripts() {
        // Includes >252B script_sig and script_pubkey to exercise 0xFD CompactSize varint.
        let tx0 = make_coinbase(100, 260);
        let tx1 = Transaction {
            version: 1,
            inputs: vec![
                TransactionInput {
                    prevout: OutPoint {
                        hash: [0x22; 32],
                        index: 0,
                    },
                    script_sig: vec![0x55; 300],
                    sequence: 0xFFFF_FFFE,
                },
                TransactionInput {
                    prevout: OutPoint {
                        hash: [0x33; 32],
                        index: 7,
                    },
                    script_sig: vec![0x01, 0x02],
                    sequence: 0xFFFF_FFFF,
                },
            ]
            .into(),
            outputs: vec![
                TransactionOutput {
                    value: 100_000,
                    script_pubkey: vec![0x6a; 280],
                },
                TransactionOutput {
                    value: 50_000,
                    script_pubkey: vec![0x51],
                },
            ]
            .into(),
            lock_time: 500_000,
        };
        let mut block = Block {
            header: dummy_header([0u8; 32]),
            transactions: vec![tx0, tx1].into_boxed_slice(),
        };
        let expected = blvm_protocol::block::compute_block_tx_ids(&block);
        block.header.merkle_root =
            blvm_protocol::mining::calculate_merkle_root_from_tx_ids(&expected).unwrap();

        let witnesses: Vec<Vec<Witness>> = vec![vec![Vec::new()], vec![Vec::new(), Vec::new()]];
        let wire = serialize_block_with_witnesses(&block, &witnesses, false);
        let from_wire = compute_block_tx_ids_from_wire(&wire).expect("legacy wire parse");
        assert_eq!(from_wire, expected);

        let verified =
            verify_block_merkle_root_and_tx_ids(&block, Some(&wire)).expect("merkle verify");
        assert_eq!(verified, expected);
    }

    #[test]
    fn wire_txids_match_spec_for_mixed_segwit_and_legacy_randomized() {
        let mut rng: u64 = 0xD1CE_F00D_1234_5678;
        let mut next = || -> u64 {
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            rng
        };

        for blk_idx in 0u32..30 {
            let tx_n = 1 + (next() % 32) as usize;
            let mut txs = Vec::with_capacity(tx_n);
            let mut witnesses: Vec<Vec<Witness>> = Vec::with_capacity(tx_n);

            // Coinbase (with witness nonce on even blocks).
            txs.push(make_coinbase(481_824 + blk_idx, (next() % 40) as usize));
            if blk_idx % 2 == 0 {
                witnesses.push(vec![vec![vec![0u8; 32]]]);
            } else {
                witnesses.push(vec![Vec::new()]);
            }

            for _ in 1..tx_n {
                let in_n = 1 + (next() % 4) as usize;
                let out_n = 1 + (next() % 4) as usize;
                let is_segwit_tx = next() % 2 == 0;
                let mut inputs = Vec::with_capacity(in_n);
                let mut tx_wits: Vec<Witness> = Vec::with_capacity(in_n);
                for _ in 0..in_n {
                    let mut h = [0u8; 32];
                    h[..8].copy_from_slice(&next().to_le_bytes());
                    let sig_len = if is_segwit_tx {
                        0
                    } else {
                        (next() % 110) as usize
                    };
                    inputs.push(TransactionInput {
                        prevout: OutPoint {
                            hash: h,
                            index: (next() % 8) as u32,
                        },
                        script_sig: vec![(next() & 0xff) as u8; sig_len],
                        sequence: 0xFFFF_FFFD,
                    });
                    if is_segwit_tx && next() % 3 != 0 {
                        let stack_n = 1 + (next() % 3) as usize;
                        let mut stack = Vec::with_capacity(stack_n);
                        for _ in 0..stack_n {
                            let item_len = (next() % 90) as usize;
                            stack.push(vec![(next() & 0xff) as u8; item_len]);
                        }
                        tx_wits.push(stack);
                    } else {
                        tx_wits.push(Vec::new());
                    }
                }
                let mut outputs = Vec::with_capacity(out_n);
                for _ in 0..out_n {
                    let spk_len = (next() % 300) as usize;
                    outputs.push(TransactionOutput {
                        value: (next() % 100_000_000) as i64,
                        script_pubkey: vec![(next() & 0xff) as u8; spk_len],
                    });
                }
                txs.push(Transaction {
                    version: if is_segwit_tx { 2 } else { 1 },
                    inputs: inputs.into(),
                    outputs: outputs.into(),
                    lock_time: next() % 900_000,
                });
                witnesses.push(tx_wits);
            }

            let mut block = Block {
                header: dummy_header([0u8; 32]),
                transactions: txs.into_boxed_slice(),
            };
            let expected = blvm_protocol::block::compute_block_tx_ids(&block);
            block.header.merkle_root =
                blvm_protocol::mining::calculate_merkle_root_from_tx_ids(&expected).unwrap();

            let include_wit = blk_idx % 3 != 1;
            let wire = serialize_block_with_witnesses(&block, &witnesses, include_wit);
            let from_wire = compute_block_tx_ids_from_wire(&wire)
                .unwrap_or_else(|| panic!("wire parse failed at blk {blk_idx}"));
            assert_eq!(from_wire, expected, "txid mismatch at blk {blk_idx}");

            let verified = verify_block_merkle_root_and_tx_ids(&block, Some(&wire))
                .expect("merkle verification must succeed");
            assert_eq!(verified, expected);
        }
    }

    #[test]
    fn wire_txids_rejects_truncated_trailing_and_non_canonical() {
        let tx0 = make_coinbase(1, 0);
        let mut block = Block {
            header: dummy_header([0u8; 32]),
            transactions: vec![tx0].into_boxed_slice(),
        };
        let expected = blvm_protocol::block::compute_block_tx_ids(&block);
        block.header.merkle_root =
            blvm_protocol::mining::calculate_merkle_root_from_tx_ids(&expected).unwrap();
        let wire = serialize_block_with_witnesses(&block, &[vec![Vec::new()]], false);

        // Truncated header / body.
        assert!(compute_block_tx_ids_from_wire(&wire[..79]).is_none());
        assert!(compute_block_tx_ids_from_wire(&wire[..wire.len() - 1]).is_none());

        // Trailing garbage.
        let mut trailing = wire.clone();
        trailing.push(0x00);
        assert!(compute_block_tx_ids_from_wire(&trailing).is_none());

        // Non-canonical tx_count varint (0xFD 0x01 0x00 for count=1).
        let mut non_canon = wire[..80].to_vec();
        non_canon.extend_from_slice(&[0xFD, 0x01, 0x00]);
        non_canon.extend_from_slice(&wire[81..]);
        assert!(compute_block_tx_ids_from_wire(&non_canon).is_none());

        // `verify_block_merkle_root_and_tx_ids` still succeeds via fallback when wire is bad.
        let fallback = verify_block_merkle_root_and_tx_ids(&block, Some(&trailing))
            .expect("fallback to spec compute_block_tx_ids must succeed");
        assert_eq!(fallback, expected);
    }

    #[test]
    fn stash_and_take_authenticates_merkle_root_and_length() {
        let root_a = [0xAA; 32];
        let root_b = [0xBB; 32];
        let ids = vec![[1u8; 32], [2u8; 32]];
        stash_wire_tx_ids(999_001, root_a, ids.clone());

        // Wrong merkle root misses.
        assert!(take_wire_tx_ids(999_001, root_b, 2).is_none());
        // Exact match returns and removes entry.
        assert_eq!(take_wire_tx_ids(999_001, root_a, 2), Some(ids));
        // Second take is None.
        assert!(take_wire_tx_ids(999_001, root_a, 2).is_none());

        // Wrong expected length returns None.
        stash_wire_tx_ids(999_002, root_a, vec![[3u8; 32]]);
        assert!(take_wire_tx_ids(999_002, root_a, 2).is_none());
    }
}
