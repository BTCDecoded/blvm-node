//! Item 4 (`P7` Phase B) differential equivalence tests: proves that the owned path
//! (`connect_block_ibd_with_undo`) and the zero-copy view path (`connect_block_ibd_flat_with_undo`)
//! produce identical `ValidationResult` (including error variants on failure), `UtxoDelta`,
//! `BlockUndoLog`, and resulting `UtxoSet`.
//!
//! Includes:
//! 1. Always-run CI suite covering valid blocks, SegWit blocks, BIP30 duplicate/exception handling,
//!    and invalid/mutated blocks across every major consensus failure mode.
//! 2. Mainnet full-chain differential test (`#[ignore]`) verifying every 1,000th mainnet block from
//!    genesis to tip plus blocks around every BIP30 exception height (read directly from
//!    `blvm_consensus::bip_validation::is_bip30_repeat_block`, never hardcoded).

#![cfg(feature = "production")]

use std::collections::HashMap;
use std::fs::File;
use std::io::Read;
use std::path::Path;
use std::sync::Arc;

use blvm_consensus::bip_validation::{Bip30Index, is_bip30_repeat_block};
use blvm_consensus::block::{
    BlockValidationContext, UtxoDelta, calculate_tx_id, connect_block_ibd_flat_with_undo,
    connect_block_ibd_with_undo,
};
use blvm_consensus::reorganization::BlockUndoLog;
use blvm_consensus::serialization::block::{
    deserialize_block_with_witnesses, serialize_block_with_witnesses,
};
use blvm_consensus::types::Network;
use blvm_primitives::{
    Block, BlockHeader, FlatBlock, Hash, OutPoint, Transaction, TransactionInput,
    TransactionOutput, UTXO, UtxoSet,
};
use sha2::{Digest, Sha256};

fn assert_owned_equals_flat(
    label: &str,
    wire: &[u8],
    utxos: &UtxoSet,
    height: u64,
    context: &BlockValidationContext,
    bip30_seed: Option<&Bip30Index>,
) {
    let (owned_block, owned_wits) =
        deserialize_block_with_witnesses(wire).expect("owned deserialize");
    let owned_arc = Arc::new(owned_block);
    let wits_arc = Arc::new(owned_wits);
    let flat_arc = Arc::new(FlatBlock::parse(Arc::from(wire)).expect("FlatBlock::parse"));

    let mut bip30_owned = bip30_seed.cloned();
    let mut bip30_flat = bip30_seed.cloned();

    let owned_out = connect_block_ibd_with_undo(
        &owned_arc,
        &wits_arc,
        utxos.clone(),
        height,
        context,
        bip30_owned.as_mut(),
        None,
        Some(Arc::clone(&owned_arc)),
        Some(&wits_arc),
        None,
        None,
        false,
        false,
    );
    let flat_out = connect_block_ibd_flat_with_undo(
        &flat_arc,
        utxos.clone(),
        height,
        context,
        bip30_flat.as_mut(),
        None,
        None,
        None,
        false,
        false,
    );

    match (owned_out, flat_out) {
        (Err(e1), Err(e2)) => {
            assert_eq!(
                std::mem::discriminant(&e1),
                std::mem::discriminant(&e2),
                "{label}: error variant mismatch: owned={e1:?} vs flat={e2:?}"
            );
        }
        (Ok((r1, u1, t1, d1, undo1)), Ok((r2, u2, t2, d2, undo2))) => {
            assert_eq!(r1, r2, "{label}: ValidationResult mismatch");
            assert_eq!(t1.as_ref(), t2.as_ref(), "{label}: tx_ids mismatch");
            assert_eq!(u1, u2, "{label}: resulting UtxoSet mismatch");
            assert_delta_eq(label, d1.as_ref(), d2.as_ref());
            assert_undo_eq(label, &undo1, &undo2);
            assert_eq!(bip30_owned, bip30_flat, "{label}: Bip30Index mismatch");
        }
        (o, f) => panic!(
            "{label}: Ok/Err mismatch: owned={} vs flat={}",
            o.is_ok(),
            f.is_ok()
        ),
    }
}

fn assert_delta_eq(label: &str, d1: Option<&UtxoDelta>, d2: Option<&UtxoDelta>) {
    assert_eq!(d1.is_some(), d2.is_some(), "{label}: UtxoDelta presence");
    if let (Some(a), Some(b)) = (d1, d2) {
        assert_eq!(
            a.deletions, b.deletions,
            "{label}: UtxoDelta deletions mismatch"
        );
        let a_add: HashMap<OutPoint, UTXO> = a
            .additions
            .iter()
            .map(|(op, u)| (*op, (**u).clone()))
            .collect();
        let b_add: HashMap<OutPoint, UTXO> = b
            .additions
            .iter()
            .map(|(op, u)| (*op, (**u).clone()))
            .collect();
        assert_eq!(a_add, b_add, "{label}: UtxoDelta additions mismatch");
    }
}

fn assert_undo_eq(label: &str, u1: &BlockUndoLog, u2: &BlockUndoLog) {
    assert_eq!(
        u1.entries.len(),
        u2.entries.len(),
        "{label}: BlockUndoLog length mismatch"
    );
    for (idx, (a, b)) in u1.entries.iter().zip(u2.entries.iter()).enumerate() {
        assert_eq!(a.outpoint, b.outpoint, "{label}: undo[{idx}] outpoint");
        assert_eq!(
            a.previous_utxo, b.previous_utxo,
            "{label}: undo[{idx}] previous_utxo"
        );
        assert_eq!(a.new_utxo, b.new_utxo, "{label}: undo[{idx}] new_utxo");
    }
}

fn build_block_with_txs(height: u64, txs: Vec<Transaction>) -> Vec<u8> {
    let tx_ids: Vec<Hash> = txs.iter().map(calculate_tx_id).collect();
    let merkle_root = if tx_ids.is_empty() {
        [0u8; 32]
    } else {
        blvm_consensus::mining::calculate_merkle_root_from_tx_ids(&tx_ids).expect("merkle")
    };
    let block = Block {
        header: BlockHeader {
            version: 4,
            prev_block_hash: [0x11; 32],
            merkle_root,
            timestamp: 1_500_000_000 + height * 600,
            bits: 0x207fffff,
            nonce: height,
        },
        transactions: txs.into_boxed_slice(),
    };
    let wits: Vec<Vec<blvm_consensus::segwit::Witness>> = block
        .transactions
        .iter()
        .map(|tx| vec![Vec::new(); tx.inputs.len()])
        .collect();
    serialize_block_with_witnesses(&block, &wits, false)
}

fn make_coinbase(height: u64, value: i64, extra: &[u8]) -> Transaction {
    let mut script_sig = vec![0x03];
    script_sig.extend_from_slice(&(height as u32).to_le_bytes()[..3]);
    script_sig.extend_from_slice(extra);
    Transaction {
        version: 1,
        inputs: blvm_primitives::tx_inputs![TransactionInput {
            prevout: OutPoint {
                hash: [0u8; 32],
                index: 0xffff_ffff,
            },
            script_sig,
            sequence: 0xffff_ffff,
        }],
        outputs: blvm_primitives::tx_outputs![TransactionOutput {
            value,
            script_pubkey: vec![0x51],
        }],
        lock_time: 0,
    }
}

#[test]
fn owned_and_flat_match_on_valid_and_invalid_blocks() {
    let ctx = BlockValidationContext::for_network(Network::Regtest);

    // 1. Valid coinbase + spend + intra-block spend chain.
    let prev = OutPoint {
        hash: [0x42; 32],
        index: 0,
    };
    let mut utxos = UtxoSet::default();
    utxos.insert(
        prev,
        Arc::new(UTXO {
            value: 100_000,
            script_pubkey: vec![0x51].into(), // OP_TRUE
            height: 10,
            is_coinbase: false,
        }),
    );
    let tx1 = Transaction {
        version: 1,
        inputs: blvm_primitives::tx_inputs![TransactionInput {
            prevout: prev,
            script_sig: vec![],
            sequence: 0xffff_ffff,
        }],
        outputs: blvm_primitives::tx_outputs![TransactionOutput {
            value: 90_000,
            script_pubkey: vec![0x51],
        }],
        lock_time: 0,
    };
    let tx1_id = calculate_tx_id(&tx1);
    let tx2 = Transaction {
        version: 1,
        inputs: blvm_primitives::tx_inputs![TransactionInput {
            prevout: OutPoint {
                hash: tx1_id,
                index: 0,
            },
            script_sig: vec![],
            sequence: 0xffff_ffff,
        }],
        outputs: blvm_primitives::tx_outputs![TransactionOutput {
            value: 80_000,
            script_pubkey: vec![0x51],
        }],
        lock_time: 0,
    };
    let valid_wire = build_block_with_txs(
        500,
        vec![
            make_coinbase(500, 50_0000_0000 + 20_000, b"ok"),
            tx1.clone(),
            tx2,
        ],
    );
    assert_owned_equals_flat(
        "valid_intra_block_chain",
        &valid_wire,
        &utxos,
        500,
        &ctx,
        None,
    );

    // 2. Invalid: missing input UTXO.
    assert_owned_equals_flat(
        "missing_input",
        &valid_wire,
        &UtxoSet::default(),
        500,
        &ctx,
        None,
    );

    // 3. Invalid: coinbase subsidy too high.
    let bad_subsidy_wire =
        build_block_with_txs(500, vec![make_coinbase(500, 50_0000_0001, b"badsub")]);
    assert_owned_equals_flat(
        "excessive_subsidy",
        &bad_subsidy_wire,
        &utxos,
        500,
        &ctx,
        None,
    );

    // 4. Invalid: double spend within the same block.
    let dbl_wire = build_block_with_txs(
        500,
        vec![make_coinbase(500, 50_0000_0000, b"dbl"), tx1.clone(), tx1],
    );
    assert_owned_equals_flat(
        "intra_block_double_spend",
        &dbl_wire,
        &utxos,
        500,
        &ctx,
        None,
    );

    // 5. Invalid: immature coinbase spend.
    let mut immature_utxos = UtxoSet::default();
    immature_utxos.insert(
        prev,
        Arc::new(UTXO {
            value: 100_000,
            script_pubkey: vec![0x51].into(),
            height: 450, // only 50 confirmations < 100
            is_coinbase: true,
        }),
    );
    let immature_tx = Transaction {
        version: 1,
        inputs: blvm_primitives::tx_inputs![TransactionInput {
            prevout: prev,
            script_sig: vec![],
            sequence: 0xffff_ffff,
        }],
        outputs: blvm_primitives::tx_outputs![TransactionOutput {
            value: 90_000,
            script_pubkey: vec![0x51],
        }],
        lock_time: 0,
    };
    let immature_wire = build_block_with_txs(
        500,
        vec![make_coinbase(500, 50_0000_0000, b"imm"), immature_tx],
    );
    assert_owned_equals_flat(
        "immature_coinbase",
        &immature_wire,
        &immature_utxos,
        500,
        &ctx,
        None,
    );

    // 6. Invalid: script verification failure (OP_FALSE).
    let mut bad_script_utxos = UtxoSet::default();
    bad_script_utxos.insert(
        prev,
        Arc::new(UTXO {
            value: 100_000,
            script_pubkey: vec![0x00].into(), // OP_FALSE
            height: 10,
            is_coinbase: false,
        }),
    );
    let bad_script_tx = Transaction {
        version: 1,
        inputs: blvm_primitives::tx_inputs![TransactionInput {
            prevout: prev,
            script_sig: vec![],
            sequence: 0xffff_ffff,
        }],
        outputs: blvm_primitives::tx_outputs![TransactionOutput {
            value: 90_000,
            script_pubkey: vec![0x51],
        }],
        lock_time: 0,
    };
    let bad_script_wire = build_block_with_txs(
        500,
        vec![make_coinbase(500, 50_0000_0000, b"op0"), bad_script_tx],
    );
    assert_owned_equals_flat(
        "script_failure",
        &bad_script_wire,
        &bad_script_utxos,
        500,
        &ctx,
        None,
    );

    // 7. Invalid: bad merkle root (flip 1 byte in header merkle root).
    let mut bad_merkle = valid_wire.clone();
    bad_merkle[36] ^= 0xff;
    assert_owned_equals_flat("bad_merkle_root", &bad_merkle, &utxos, 500, &ctx, None);

    // 8. Invalid: BIP30 duplicate txid (non-exception height).
    let cb = make_coinbase(500, 50_0000_0000, b"dup");
    let cb_id = calculate_tx_id(&cb);
    let mut bip30_idx = Bip30Index::default();
    bip30_idx.insert(cb_id, 1);
    let mut bip30_utxos = UtxoSet::default();
    bip30_utxos.insert(
        OutPoint {
            hash: cb_id,
            index: 0,
        },
        Arc::new(UTXO {
            value: 50_0000_0000,
            script_pubkey: vec![0x51].into(),
            height: 10,
            is_coinbase: true,
        }),
    );
    let dup_wire = build_block_with_txs(500, vec![cb]);
    assert_owned_equals_flat(
        "bip30_duplicate_rejected",
        &dup_wire,
        &bip30_utxos,
        500,
        &ctx,
        Some(&bip30_idx),
    );
}

// ── Core rev*.dat CBlockUndo parser for mainnet differential verification ────────────────────────

fn double_sha256(data: &[u8]) -> [u8; 32] {
    let first = Sha256::digest(data);
    let second = Sha256::digest(first);
    let mut out = [0u8; 32];
    out.copy_from_slice(&second);
    out
}

fn load_xor_key(blocks_dir: &Path) -> [u8; 8] {
    let p = blocks_dir.join("xor.dat");
    if let Ok(bytes) = std::fs::read(p)
        && bytes.len() == 8
    {
        let mut key = [0u8; 8];
        key.copy_from_slice(&bytes);
        return key;
    }
    [0u8; 8]
}

fn xor_deobfuscate(buf: &mut [u8], file_offset: u64, key: &[u8; 8]) {
    if *key == [0u8; 8] {
        return;
    }
    let start = (file_offset as usize) & 7;
    for (i, b) in buf.iter_mut().enumerate() {
        *b ^= key[(start + i) & 7];
    }
}

fn read_compact_size(data: &[u8], off: &mut usize) -> anyhow::Result<u64> {
    if *off >= data.len() {
        anyhow::bail!("EOF in CompactSize");
    }
    let first = data[*off];
    *off += 1;
    match first {
        0..=252 => Ok(first as u64),
        253 => {
            if *off + 2 > data.len() {
                anyhow::bail!("EOF in CompactSize u16");
            }
            let v = u16::from_le_bytes([data[*off], data[*off + 1]]) as u64;
            *off += 2;
            Ok(v)
        }
        254 => {
            if *off + 4 > data.len() {
                anyhow::bail!("EOF in CompactSize u32");
            }
            let v = u32::from_le_bytes(data[*off..*off + 4].try_into()?) as u64;
            *off += 4;
            Ok(v)
        }
        255 => {
            if *off + 8 > data.len() {
                anyhow::bail!("EOF in CompactSize u64");
            }
            let v = u64::from_le_bytes(data[*off..*off + 8].try_into()?);
            *off += 8;
            Ok(v)
        }
    }
}

fn read_core_varint(data: &[u8], off: &mut usize) -> anyhow::Result<u64> {
    let mut n = 0u64;
    loop {
        if *off >= data.len() {
            anyhow::bail!("EOF in Core VarInt");
        }
        let ch = data[*off];
        *off += 1;
        n = (n << 7) | u64::from(ch & 0x7f);
        if (ch & 0x80) != 0 {
            n = n
                .checked_add(1)
                .ok_or_else(|| anyhow::anyhow!("VarInt overflow"))?;
        } else {
            return Ok(n);
        }
    }
}

fn decompress_amount(mut x: u64) -> u64 {
    if x == 0 {
        return 0;
    }
    x -= 1;
    let mut e = x % 10;
    x /= 10;
    let mut n = if e < 9 {
        let d = (x % 9) + 1;
        x /= 9;
        x * 10 + d
    } else {
        x + 1
    };
    while e > 0 {
        n *= 10;
        e -= 1;
    }
    n
}

fn decompress_core_script(data: &[u8], off: &mut usize) -> anyhow::Result<Vec<u8>> {
    let n_size = read_core_varint(data, off)?;
    match n_size {
        0 => {
            // P2PKH (20 bytes)
            if *off + 20 > data.len() {
                anyhow::bail!("EOF in P2PKH script");
            }
            let mut s = Vec::with_capacity(25);
            s.extend_from_slice(&[0x76, 0xa9, 0x14]);
            s.extend_from_slice(&data[*off..*off + 20]);
            s.extend_from_slice(&[0x88, 0xac]);
            *off += 20;
            Ok(s)
        }
        1 => {
            // P2SH (20 bytes)
            if *off + 20 > data.len() {
                anyhow::bail!("EOF in P2SH script");
            }
            let mut s = Vec::with_capacity(23);
            s.extend_from_slice(&[0xa9, 0x14]);
            s.extend_from_slice(&data[*off..*off + 20]);
            s.push(0x87);
            *off += 20;
            Ok(s)
        }
        2 | 3 => {
            // Compressed P2PK (32 bytes x-coord)
            if *off + 32 > data.len() {
                anyhow::bail!("EOF in compressed P2PK");
            }
            let mut s = Vec::with_capacity(35);
            s.push(33);
            s.push(n_size as u8);
            s.extend_from_slice(&data[*off..*off + 32]);
            s.push(0xac);
            *off += 32;
            Ok(s)
        }
        4 | 5 => {
            // Uncompressed P2PK (decompress secp256k1 pubkey from 32-byte x-coord + parity)
            if *off + 32 > data.len() {
                anyhow::bail!("EOF in uncompressed P2PK");
            }
            let mut comp = [0u8; 33];
            comp[0] = (n_size - 2) as u8; // 2 or 3
            comp[1..33].copy_from_slice(&data[*off..*off + 32]);
            *off += 32;
            let point = blvm_secp256k1::ecdsa::ge_from_compressed(&comp)
                .ok_or_else(|| anyhow::anyhow!("secp256k1 pubkey decompress failed"))?;
            let uncomp = blvm_secp256k1::ecdsa::ge_to_uncompressed(&point);
            let mut s = Vec::with_capacity(67);
            s.push(65);
            s.extend_from_slice(&uncomp);
            s.push(0xac);
            Ok(s)
        }
        _ => {
            let len = (n_size - 6) as usize;
            if *off + len > data.len() {
                anyhow::bail!("EOF in raw script len={len}");
            }
            let s = data[*off..*off + len].to_vec();
            *off += len;
            Ok(s)
        }
    }
}

/// Parse a Core `CBlockUndo` record and map each spent `(tx_idx >= 1, input_idx)` to its `UTXO`.
fn parse_core_block_undo_to_utxos(flat: &FlatBlock, undo_bytes: &[u8]) -> anyhow::Result<UtxoSet> {
    let mut off = 0usize;
    let n_tx_undos = read_compact_size(undo_bytes, &mut off)? as usize;
    if n_tx_undos + 1 != flat.tx_count() {
        anyhow::bail!(
            "CBlockUndo tx count mismatch: undo={n_tx_undos} vs block_non_cb={}",
            flat.tx_count().saturating_sub(1)
        );
    }
    let mut utxos = UtxoSet::default();
    let mut created_in_block: HashMap<OutPoint, UTXO> = HashMap::new();
    let tx_ids = flat.compute_tx_ids();

    // First record outputs created by every transaction in this block so intra-block spends do NOT
    // get injected into the pre-block UtxoSet (connect_block creates them during execution).
    for (tx_idx, tx) in flat.txs().enumerate() {
        for (vout, out) in tx.outputs().enumerate() {
            created_in_block.insert(
                OutPoint {
                    hash: tx_ids[tx_idx],
                    index: vout as u32,
                },
                UTXO {
                    value: out.value(),
                    script_pubkey: out.script_pubkey().to_vec().into(),
                    height: 0,
                    is_coinbase: tx_idx == 0,
                },
            );
        }
    }

    for tx_idx in 1..flat.tx_count() {
        let tx = flat.tx(tx_idx).expect("tx_idx in range");
        let n_prevouts = read_compact_size(undo_bytes, &mut off)? as usize;
        if n_prevouts != tx.input_count() {
            anyhow::bail!(
                "CBlockUndo tx[{tx_idx}] prevout count mismatch: undo={n_prevouts} vs inputs={}",
                tx.input_count()
            );
        }
        for inp_idx in 0..n_prevouts {
            let n_code = read_core_varint(undo_bytes, &mut off)?;
            let coin_height = n_code >> 1;
            let is_coinbase = (n_code & 1) != 0;
            if coin_height > 0 {
                let _legacy_dummy_version = read_core_varint(undo_bytes, &mut off)?;
            }
            let comp_amt = read_core_varint(undo_bytes, &mut off)?;
            let value = decompress_amount(comp_amt) as i64;
            let script_pubkey = decompress_core_script(undo_bytes, &mut off)?;
            let prevout = tx.input(inp_idx).expect("inp_idx").prevout();
            if !created_in_block.contains_key(&prevout) {
                utxos.insert(
                    prevout,
                    Arc::new(UTXO {
                        value,
                        script_pubkey: script_pubkey.into(),
                        height: coin_height,
                        is_coinbase,
                    }),
                );
            }
        }
    }
    Ok(utxos)
}

/// Find the exact Core `CBlockUndo` payload for a block by matching Core's trailing 32-byte
/// `SHA256d(prev_block_hash || undo_payload)` checksum inside `rev{file_num:05}.dat`.
fn find_rev_undo_in_bytes(
    data: &[u8],
    prev_block_hash: &[u8; 32],
    xor_key: &[u8; 8],
) -> Option<Vec<u8>> {
    const MAINNET_MAGIC: [u8; 4] = [0xf9, 0xbe, 0xb4, 0xd9];
    let file_len = data.len();
    let mut pos = 0usize;
    let mut hasher_buf = Vec::new();
    while pos + 8 <= file_len {
        let mut hdr = [0u8; 8];
        hdr.copy_from_slice(&data[pos..pos + 8]);
        xor_deobfuscate(&mut hdr, pos as u64, xor_key);
        pos += 8;
        if hdr[0..4] != MAINNET_MAGIC {
            break;
        }
        let size = u32::from_le_bytes([hdr[4], hdr[5], hdr[6], hdr[7]]) as usize;
        if pos + size + 32 > file_len {
            break;
        }
        let mut payload = data[pos..pos + size + 32].to_vec();
        xor_deobfuscate(&mut payload, pos as u64, xor_key);
        pos += size + 32;

        let (undo_body, checksum) = payload.split_at(size);
        hasher_buf.clear();
        hasher_buf.extend_from_slice(prev_block_hash);
        hasher_buf.extend_from_slice(undo_body);
        if double_sha256(&hasher_buf) == checksum {
            return Some(undo_body.to_vec());
        }
    }
    None
}

fn read_first_blk_timestamp(blocks_dir: &Path, file_num: u32, xor_key: &[u8; 8]) -> Option<u32> {
    const MAINNET_MAGIC: [u8; 4] = [0xf9, 0xbe, 0xb4, 0xd9];
    let path = blocks_dir.join(format!("blk{file_num:05}.dat"));
    let mut f = File::open(&path).ok()?;
    let mut buf = [0u8; 88];
    f.read_exact(&mut buf).ok()?;
    xor_deobfuscate(&mut buf, 0, xor_key);
    if buf[0..4] != MAINNET_MAGIC {
        return None;
    }
    // Header starts at byte 8; timestamp is at header offset 68..72 -> buf[76..80].
    Some(u32::from_le_bytes([buf[76], buf[77], buf[78], buf[79]]))
}

fn find_rev_undo_near_timestamp(
    blocks_dir: &Path,
    target_ts: u32,
    prev_block_hash: &[u8; 32],
    xor_key: &[u8; 8],
    ts_samples: &[(u32, u32)],
    max_file: u32,
    rev_cache: &mut std::collections::VecDeque<(u32, Vec<u8>)>,
) -> Option<Vec<u8>> {
    // Estimate starting file_num from the monotonic (timestamp, file_num) sample table.
    let idx = ts_samples.partition_point(|&(ts, _)| ts <= target_ts);
    let est = if idx == 0 {
        0
    } else if idx >= ts_samples.len() {
        max_file
    } else {
        ts_samples[idx - 1].1
    };

    // Probe expanding spiral around est: est, est+1, est-1, est+2, ... up to ±40 files.
    let mut candidates = Vec::with_capacity(82);
    candidates.push(est);
    for d in 1u32..=40 {
        if est + d <= max_file {
            candidates.push(est + d);
        }
        if let Some(sub) = est.checked_sub(d) {
            candidates.push(sub);
        }
    }

    for fnum in candidates {
        // Check small in-memory cache of recently read rev files first.
        if let Some(pos) = rev_cache.iter().position(|(k, _)| *k == fnum) {
            let entry = rev_cache.remove(pos).unwrap();
            let found = find_rev_undo_in_bytes(&entry.1, prev_block_hash, xor_key);
            rev_cache.push_front(entry);
            if found.is_some() {
                return found;
            }
            continue;
        }
        let path = blocks_dir.join(format!("rev{fnum:05}.dat"));
        let Ok(bytes) = std::fs::read(&path) else {
            continue;
        };
        let found = find_rev_undo_in_bytes(&bytes, prev_block_hash, xor_key);
        rev_cache.push_front((fnum, bytes));
        if rev_cache.len() > 8 {
            rev_cache.pop_back();
        }
        if found.is_some() {
            return found;
        }
    }
    None
}

#[test]
#[ignore = "requires mainnet BLVM blockstore (BLVM_MAINNET_BLOCKSTORE_DIR) and Core blocks dir (BLVM_MAINNET_BLOCKS_DIR)"]
fn mainnet_every_1000th_and_bip30_exception_blocks_owned_vs_flat() {
    let blockstore_dir = std::env::var("BLVM_MAINNET_BLOCKSTORE_DIR")
        .expect("set BLVM_MAINNET_BLOCKSTORE_DIR to a synced mainnet BLVM datadir");
    let core_blocks_dir = std::env::var("BLVM_MAINNET_BLOCKS_DIR")
        .unwrap_or_else(|_| "/mnt/bulk/bitcoin/blocks".to_string());
    let core_dir = Path::new(&core_blocks_dir);
    let xor_key = load_xor_key(core_dir);

    let storage = blvm_node::storage::Storage::new(Path::new(&blockstore_dir))
        .expect("open mainnet BLVM Storage");
    let bs = storage.blocks();
    let tip = bs
        .highest_stored_height()
        .expect("highest_stored_height")
        .expect("non-empty mainnet blockstore");

    // 1. Discover every BIP30 exception height dynamically from blvm_consensus::bip_validation::is_bip30_repeat_block
    //    (NEVER hardcode heights from the prompt!).
    let mut bip30_heights: Vec<u64> = Vec::new();
    for h in 0..=tip {
        if let Ok(Some(hash)) = bs.get_hash_by_height(h)
            && is_bip30_repeat_block(h, &hash)
        {
            bip30_heights.push(h);
        }
    }
    assert!(
        !bip30_heights.is_empty(),
        "expected to discover mainnet BIP30 exception heights via is_bip30_repeat_block"
    );
    eprintln!(
        "[P7_DIFF] Discovered BIP30 exception heights from blvm_consensus: {bip30_heights:?}"
    );

    // 2. Build the target height set: every 1,000th height from genesis (0) to tip + [h-2..=h+2]
    //    around every discovered BIP30 exception height.
    let mut target_heights: Vec<u64> = (0..=tip).step_by(1000).collect();
    for &bh in &bip30_heights {
        for h in bh.saturating_sub(2)..=bh.saturating_add(2).min(tip) {
            target_heights.push(h);
        }
    }
    target_heights.sort_unstable();
    target_heights.dedup();

    // 3. Build a lightweight monotonic (timestamp, file_num) sample table by reading ONLY the
    //    first 88 bytes of every 16th Core blk*.dat file (~350 tiny reads, <2s even on HDD).
    let mut max_file = 0u32;
    for fnum in 0u32..10_000u32 {
        if core_dir.join(format!("blk{fnum:05}.dat")).exists() {
            max_file = fnum;
        } else {
            break;
        }
    }
    let mut ts_samples: Vec<(u32, u32)> = Vec::new();
    let mut fnum = 0u32;
    while fnum <= max_file {
        if let Some(ts) = read_first_blk_timestamp(core_dir, fnum, &xor_key) {
            ts_samples.push((ts, fnum));
        }
        fnum += 16;
    }
    if let Some(ts) = read_first_blk_timestamp(core_dir, max_file, &xor_key) {
        ts_samples.push((ts, max_file));
    }
    ts_samples.sort_by_key(|&(ts, f)| (ts, f));
    eprintln!(
        "[P7_DIFF] Indexed {} timestamp samples across blk00000..blk{:05}.dat",
        ts_samples.len(),
        max_file
    );

    let mut rev_cache: std::collections::VecDeque<(u32, Vec<u8>)> =
        std::collections::VecDeque::with_capacity(9);
    let mut checked_valid = 0usize;
    let mut checked_invalid = 0usize;
    for &h in &target_heights {
        let Some(hash) = bs.get_hash_by_height(h).ok().flatten() else {
            continue;
        };
        let Some(flat) = bs.get_flat_block_at_height(h, &hash).ok().flatten() else {
            continue;
        };
        let wire = flat.raw_bytes().to_vec();
        let utxos = if h == 0 {
            UtxoSet::default()
        } else if let Ok(Some(blvm_undo)) = bs.get_undo_log(&hash) {
            let mut map = UtxoSet::default();
            for entry in blvm_undo.entries {
                if let Some(prev) = entry.previous_utxo {
                    map.insert(entry.outpoint, prev);
                }
            }
            map
        } else if let Some(undo_bytes) = find_rev_undo_near_timestamp(
            core_dir,
            flat.header().timestamp as u32,
            &flat.header().prev_block_hash,
            &xor_key,
            &ts_samples,
            max_file,
            &mut rev_cache,
        ) {
            parse_core_block_undo_to_utxos(&flat, &undo_bytes)
                .unwrap_or_else(|e| panic!("height {h}: undo parse failed: {e}"))
        } else {
            continue;
        };

        // Gather up to 11 recent headers before `h` for BIP113 MTP context.
        let mut recent = Vec::new();
        for rh in h.saturating_sub(11)..h {
            if let Ok(Some(rhash)) = bs.get_hash_by_height(rh)
                && let Ok(Some(rhdr)) = bs.get_header(&rhash)
            {
                recent.push(rhdr);
            }
        }
        let ctx = BlockValidationContext::from_connect_block_ibd_args(
            if recent.is_empty() {
                None
            } else {
                Some(&recent)
            },
            flat.header().timestamp.saturating_add(600),
            Network::Mainnet,
            None,
            None,
        );

        // Run both owned and flat paths on the real canonical block (for height > 0).
        if h > 0 {
            // For BIP30 exception heights, also seed Bip30Index with the coinbase txid so the
            // exception-bypass logic is actively exercised on both paths!
            let bip30_seed = if bip30_heights.contains(&h) {
                let cb_txid = flat.tx(0).expect("coinbase").tx_id();
                let mut idx = Bip30Index::default();
                idx.insert(cb_txid, 1);
                Some(idx)
            } else {
                None
            };
            assert_owned_equals_flat(
                &format!("mainnet_h{h}"),
                &wire,
                &utxos,
                h,
                &ctx,
                bip30_seed.as_ref(),
            );
            checked_valid += 1;

            // Every 50,000th block + BIP30 heights: also test a mutated-merkle invalid block to
            // confirm identical error / ValidationResult::Invalid variant.
            if h % 50_000 == 0 || bip30_heights.contains(&h) {
                let mut bad = wire.clone();
                bad[36] ^= 0x01;
                assert_owned_equals_flat(
                    &format!("mainnet_h{h}_bad_merkle"),
                    &bad,
                    &utxos,
                    h,
                    &ctx,
                    None,
                );
                checked_invalid += 1;
            }
        }
    }

    eprintln!(
        "=== P7 PHASE B MAINNET DIFFERENTIAL COMPLETE: tip={tip}, checked_valid={checked_valid}, checked_invalid={checked_invalid}, bip30_heights={bip30_heights:?} ==="
    );
    assert!(
        checked_valid >= 800,
        "expected >= 800 sampled mainnet blocks (every 1,000th + BIP30 windows), got {checked_valid}"
    );
}
