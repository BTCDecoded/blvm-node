//! Item 4 (`P7` Phase B) counting-allocator verification: proves allocation count per block drops
//! by >= 90% when switching from the owned `Block` + `Vec<Vec<Witness>>` parse to zero-copy
//! `FlatBlock::parse` + `connect_block_ibd_flat_with_undo`.
//!
//! Run with default allocator disabled so this binary installs its own `#[global_allocator]`:
//! ```text
//! cargo test --no-default-features --features "production,heed3" --test p7_phase_b_alloc_count -- --nocapture
//! BLVM_MAINNET_BLOCKS_DIR=/mnt/bulk/bitcoin/blocks \
//!   cargo test --release --no-default-features --features "production,heed3" --test p7_phase_b_alloc_count -- --ignored --nocapture
//! ```

#![cfg(all(
    feature = "production",
    not(feature = "jemalloc"),
    not(feature = "mimalloc")
))]

use std::alloc::{GlobalAlloc, Layout, System};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use blvm_consensus::block::{
    BlockValidationContext, connect_block_ibd_flat_with_undo, connect_block_ibd_with_undo,
};
use blvm_consensus::serialization::block::{
    deserialize_block_with_witnesses, serialize_block_with_witnesses,
};
use blvm_consensus::types::Network;
use blvm_primitives::{
    Block, BlockHeader, FlatBlock, Hash, OutPoint, Transaction, TransactionInput,
    TransactionOutput, UTXO, UtxoSet, ValidationResult,
};

struct CountingAlloc;

static TRACKING: AtomicBool = AtomicBool::new(false);
static ALLOC_COUNT: AtomicUsize = AtomicUsize::new(0);
static ALLOC_BYTES: AtomicUsize = AtomicUsize::new(0);

unsafe impl GlobalAlloc for CountingAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if TRACKING.load(Ordering::Relaxed) {
            ALLOC_COUNT.fetch_add(1, Ordering::Relaxed);
            ALLOC_BYTES.fetch_add(layout.size(), Ordering::Relaxed);
        }
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        if TRACKING.load(Ordering::Relaxed) {
            ALLOC_COUNT.fetch_add(1, Ordering::Relaxed);
            ALLOC_BYTES.fetch_add(new_size, Ordering::Relaxed);
        }
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static GLOBAL: CountingAlloc = CountingAlloc;

fn measure_allocs<R>(f: impl FnOnce() -> R) -> (R, usize, usize) {
    ALLOC_COUNT.store(0, Ordering::SeqCst);
    ALLOC_BYTES.store(0, Ordering::SeqCst);
    TRACKING.store(true, Ordering::SeqCst);
    let r = f();
    TRACKING.store(false, Ordering::SeqCst);
    let count = ALLOC_COUNT.load(Ordering::SeqCst);
    let bytes = ALLOC_BYTES.load(Ordering::SeqCst);
    (r, count, bytes)
}

/// Build a synthetic 2015-era-shaped block (~100 txs, P2PKH-sized scripts, OP_TRUE spendable UTXOs)
/// together with the UTXOs needed to validate it.
fn make_2015_shaped_block(seed: u64, n_txs: usize) -> (Vec<u8>, UtxoSet) {
    let mut utxos = UtxoSet::default();
    let mut txs = Vec::with_capacity(n_txs + 1);

    // Coinbases with BIP34 height prefix (height = 20 + seed, minimal 1-byte push 17..=127, under regtest first halving).
    let height = 20 + seed;
    let mut cb_script = vec![0x01, height as u8];
    cb_script.extend_from_slice(&seed.to_le_bytes());
    txs.push(Transaction {
        version: 1,
        inputs: blvm_primitives::tx_inputs![TransactionInput {
            prevout: OutPoint {
                hash: [0u8; 32],
                index: 0xffff_ffff,
            },
            script_sig: cb_script,
            sequence: 0xffff_ffff,
        }],
        outputs: blvm_primitives::tx_outputs![TransactionOutput {
            value: 25_0000_0000,
            script_pubkey: vec![
                0x76, 0xa9, 0x14, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x99, 0xaa, 0xbb,
                0xcc, 0xdd, 0xee, 0xff, 0x01, 0x02, 0x03, 0x04, 0x05, 0x88, 0xac
            ],
        }],
        lock_time: 0,
    });

    // 2015-era transactions: 2 inputs, 2 outputs each (OP_TRUE scriptPubKey so script verification runs cleanly).
    for i in 0..n_txs {
        let mut inputs: Vec<TransactionInput> = Vec::new();
        for inp_idx in 0..2u32 {
            let mut prev_hash = [0u8; 32];
            prev_hash[0..8].copy_from_slice(&seed.to_le_bytes());
            prev_hash[8..16].copy_from_slice(&(i as u64).to_le_bytes());
            prev_hash[16..20].copy_from_slice(&inp_idx.to_le_bytes());
            let prevout = OutPoint {
                hash: prev_hash,
                index: inp_idx,
            };
            utxos.insert(
                prevout,
                Arc::new(UTXO {
                    value: 100_000,
                    script_pubkey: vec![0x51].into(), // OP_TRUE
                    height: 100_000,
                    is_coinbase: false,
                }),
            );
            inputs.push(TransactionInput {
                prevout,
                script_sig: Vec::new(),
                sequence: 0xffff_ffff,
            });
        }
        let mut outputs: Vec<TransactionOutput> = Vec::new();
        for out_idx in 0..2u8 {
            let mut spk = vec![0x76, 0xa9, 0x14];
            spk.extend_from_slice(&[out_idx.wrapping_add(i as u8); 20]);
            spk.extend_from_slice(&[0x88, 0xac]);
            outputs.push(TransactionOutput {
                value: 99_000,
                script_pubkey: spk,
            });
        }
        txs.push(Transaction {
            version: 1,
            inputs: inputs.into(),
            outputs: outputs.into(),
            lock_time: 0,
        });
    }

    let tx_ids: Vec<Hash> = txs
        .iter()
        .map(blvm_consensus::block::calculate_tx_id)
        .collect();
    let merkle_root =
        blvm_consensus::mining::calculate_merkle_root_from_tx_ids(&tx_ids).expect("merkle root");
    let mut block = Block {
        header: BlockHeader {
            version: 4,
            prev_block_hash: [0xaa; 32],
            merkle_root,
            timestamp: 1_430_000_000 + seed * 600,
            bits: 0x207fffff,
            nonce: seed,
        },
        transactions: txs.into_boxed_slice(),
    };
    while !blvm_consensus::pow::check_proof_of_work(&block.header).unwrap_or(false) {
        block.header.nonce += 1;
    }
    let witnesses: Vec<Vec<blvm_consensus::segwit::Witness>> = block
        .transactions
        .iter()
        .map(|tx| vec![Vec::new(); tx.inputs.len()])
        .collect();
    let wire = serialize_block_with_witnesses(&block, &witnesses, false);
    (wire, utxos)
}

#[test]
fn p7_phase_b_synthetic_2015_shaped_blocks_reduce_parse_allocations_by_90pct() {
    const N_BLOCKS: usize = 100;
    const TXS_PER_BLOCK: usize = 200;

    let samples: Vec<(Arc<[u8]>, UtxoSet)> = (0..N_BLOCKS as u64)
        .map(|seed| {
            let (wire, utxos) = make_2015_shaped_block(seed, TXS_PER_BLOCK);
            (Arc::from(wire.into_boxed_slice()), utxos)
        })
        .collect();

    // 1. Measure owned parse (`deserialize_block_with_witnesses` + Arc wrapping).
    let (owned_parsed, owned_parse_allocs, owned_parse_bytes) = measure_allocs(|| {
        let mut out = Vec::with_capacity(N_BLOCKS);
        for (wire, _) in &samples {
            let (blk, wits) = deserialize_block_with_witnesses(wire).expect("owned parse");
            out.push((Arc::new(blk), Arc::new(wits)));
        }
        out
    });

    // 2. Measure FlatBlock zero-copy parse (`FlatBlock::parse` sharing the existing `Arc<[u8]>`).
    let (flat_parsed, flat_parse_allocs, flat_parse_bytes) = measure_allocs(|| {
        let mut out = Vec::with_capacity(N_BLOCKS);
        for (wire, _) in &samples {
            let flat = FlatBlock::parse(Arc::clone(wire)).expect("flat parse");
            out.push(Arc::new(flat));
        }
        out
    });

    let owned_per_blk = owned_parse_allocs as f64 / N_BLOCKS as f64;
    let flat_per_blk = flat_parse_allocs as f64 / N_BLOCKS as f64;
    let parse_reduction_pct = (1.0 - flat_per_blk / owned_per_blk) * 100.0;
    eprintln!(
        "[P7_ALLOC_SYNTH] parse ({N_BLOCKS} blocks x {TXS_PER_BLOCK} txs): owned={owned_per_blk:.1} allocs/blk ({:.1} KiB/blk) vs flat={flat_per_blk:.1} allocs/blk ({:.1} KiB/blk) => reduction={parse_reduction_pct:.2}%",
        owned_parse_bytes as f64 / N_BLOCKS as f64 / 1024.0,
        flat_parse_bytes as f64 / N_BLOCKS as f64 / 1024.0,
    );
    assert!(
        parse_reduction_pct >= 90.0,
        "expected >= 90% parse allocation reduction, got {parse_reduction_pct:.2}%"
    );

    // 3. Also verify both validate identically on a subset through connect_block_ibd_*.
    let ctx = BlockValidationContext::for_network(Network::Regtest);
    for i in 0..5 {
        let height = 20 + i as u64;
        let (owned_res, _, _, _, _) = connect_block_ibd_with_undo(
            &owned_parsed[i].0,
            &owned_parsed[i].1,
            samples[i].1.clone(),
            height,
            &ctx,
            None,
            None,
            Some(Arc::clone(&owned_parsed[i].0)),
            Some(&owned_parsed[i].1),
            None,
            None,
            false,
            false,
        )
        .expect("owned connect");
        let (flat_res, _, _, _, _) = connect_block_ibd_flat_with_undo(
            &flat_parsed[i],
            samples[i].1.clone(),
            height,
            &ctx,
            None,
            None,
            None,
            None,
            false,
            false,
        )
        .expect("flat connect");
        assert_eq!(owned_res, ValidationResult::Valid);
        assert_eq!(flat_res, ValidationResult::Valid);
    }
}

/// Load `xor.dat` (8-byte Bitcoin Core v28+ block file obfuscation key), if present.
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

/// Scan mainnet `blk*.dat` starting around file `start_file` and collect `target_count` genuine
/// 2015-era mainnet blocks (header timestamp in `[2015-01-01, 2016-01-01)`).
fn load_mainnet_2015_blocks(blocks_dir: &Path, target_count: usize) -> Vec<Arc<[u8]>> {
    const TS_2015_START: u32 = 1_420_070_400; // 2015-01-01T00:00:00Z
    const TS_2016_START: u32 = 1_451_606_400; // 2016-01-01T00:00:00Z
    const MAINNET_MAGIC: [u8; 4] = [0xf9, 0xbe, 0xb4, 0xd9];

    let xor_key = load_xor_key(blocks_dir);
    let mut blocks = Vec::with_capacity(target_count);

    // File 220..420 covers early-to-late 2015 on Bitcoin mainnet.
    for file_num in 220u32..450u32 {
        if blocks.len() >= target_count {
            break;
        }
        let path = blocks_dir.join(format!("blk{file_num:05}.dat"));
        let Ok(mut f) = File::open(&path) else {
            continue;
        };
        let file_len = f.metadata().map(|m| m.len()).unwrap_or(0);
        let mut pos = 0u64;
        while pos + 8 <= file_len && blocks.len() < target_count {
            let mut hdr = [0u8; 8];
            if f.read_exact(&mut hdr).is_err() {
                break;
            }
            xor_deobfuscate(&mut hdr, pos, &xor_key);
            pos += 8;
            if hdr[0..4] != MAINNET_MAGIC {
                if hdr[0..4] == [0, 0, 0, 0] {
                    break; // trailing zero padding at end of preallocated blk file
                }
                break;
            }
            let size = u32::from_le_bytes([hdr[4], hdr[5], hdr[6], hdr[7]]) as usize;
            if size < 80 || pos + size as u64 > file_len {
                break;
            }
            let mut raw = vec![0u8; size];
            if f.read_exact(&mut raw).is_err() {
                break;
            }
            xor_deobfuscate(&mut raw, pos, &xor_key);
            pos += size as u64;

            let ts = u32::from_le_bytes([raw[68], raw[69], raw[70], raw[71]]);
            if (TS_2015_START..TS_2016_START).contains(&ts) {
                blocks.push(Arc::from(raw.into_boxed_slice()));
            }
            // Seek safeguard in case of short reads
            let _ = f.seek(SeekFrom::Start(pos));
        }
    }
    blocks
}

#[test]
#[ignore = "requires mainnet blocks dir via BLVM_MAINNET_BLOCKS_DIR=/mnt/bulk/bitcoin/blocks"]
fn p7_phase_b_mainnet_1000_2015_blocks_counting_allocator() {
    let dir_str = std::env::var("BLVM_MAINNET_BLOCKS_DIR")
        .unwrap_or_else(|_| "/mnt/bulk/bitcoin/blocks".to_string());
    let dir = Path::new(&dir_str);
    assert!(
        dir.exists(),
        "BLVM_MAINNET_BLOCKS_DIR does not exist: {}",
        dir.display()
    );

    const N_BLOCKS: usize = 1000;
    let blocks = load_mainnet_2015_blocks(dir, N_BLOCKS);
    assert_eq!(
        blocks.len(),
        N_BLOCKS,
        "expected {N_BLOCKS} 2015-era mainnet blocks from {}",
        dir.display()
    );

    let total_raw_bytes: usize = blocks.iter().map(|b| b.len()).sum();

    // 1. Owned path: deserialize_block_with_witnesses + Arc<Block> + Arc<Vec<Vec<Witness>>>
    //    (exact representation that previously flowed through download → coordinator → feeder → validation).
    let (owned_tx_total, owned_parse_allocs, owned_parse_bytes) = measure_allocs(|| {
        let mut total_txs = 0usize;
        for wire in &blocks {
            let (blk, wits) = deserialize_block_with_witnesses(wire).expect("owned parse");
            let blk = Arc::new(blk);
            let wits = Arc::new(wits);
            total_txs += blk.transactions.len();
            std::hint::black_box((&blk, &wits));
        }
        total_txs
    });

    // 2. View path (`P7` Phase B): FlatBlock::parse(Arc::clone(wire)) + Arc<FlatBlock>
    //    (exact representation that now flows through download → coordinator → feeder → validation).
    let (flat_tx_total, flat_parse_allocs, flat_parse_bytes) = measure_allocs(|| {
        let mut total_txs = 0usize;
        for wire in &blocks {
            let flat = Arc::new(FlatBlock::parse(Arc::clone(wire)).expect("flat parse"));
            total_txs += flat.tx_count();
            std::hint::black_box(&flat);
        }
        total_txs
    });

    assert_eq!(owned_tx_total, flat_tx_total);

    // 3. Also measure parse + txid computation + non-coinbase input key extraction (prefetch + validation prep).
    let (_, owned_prep_allocs, owned_prep_bytes) = measure_allocs(|| {
        let mut tx_ids = Vec::new();
        let mut keys = Vec::new();
        for wire in &blocks {
            let (blk, wits) = deserialize_block_with_witnesses(wire).expect("owned parse");
            let blk = Arc::new(blk);
            let wits = Arc::new(wits);
            let _ = blvm_node::storage::disk_utxo::block_input_keys_and_tx_ids_filtered(
                &blk,
                &mut tx_ids,
                &mut keys,
            );
            std::hint::black_box((&wits, tx_ids.len(), keys.len()));
        }
    });

    let (_, flat_prep_allocs, flat_prep_bytes) = measure_allocs(|| {
        let mut tx_ids = Vec::new();
        let mut keys = Vec::new();
        for wire in &blocks {
            let flat = Arc::new(FlatBlock::parse(Arc::clone(wire)).expect("flat parse"));
            let _ = blvm_node::storage::disk_utxo::flat_block_input_keys_and_tx_ids_filtered(
                &flat,
                &mut tx_ids,
                &mut keys,
            );
            std::hint::black_box((tx_ids.len(), keys.len()));
        }
    });

    let owned_per_blk = owned_parse_allocs as f64 / N_BLOCKS as f64;
    let flat_per_blk = flat_parse_allocs as f64 / N_BLOCKS as f64;
    let parse_reduction = (1.0 - flat_per_blk / owned_per_blk) * 100.0;

    let owned_prep_per_blk = owned_prep_allocs as f64 / N_BLOCKS as f64;
    let flat_prep_per_blk = flat_prep_allocs as f64 / N_BLOCKS as f64;
    let prep_reduction = (1.0 - flat_prep_per_blk / owned_prep_per_blk) * 100.0;

    eprintln!("=== P7 PHASE B COUNTING ALLOCATOR (1,000 MAINNET 2015 BLOCKS) ===");
    eprintln!(
        "Corpus: {N_BLOCKS} blocks, {owned_tx_total} txs (avg {:.1} txs/blk, avg {:.1} KiB wire/blk)",
        owned_tx_total as f64 / N_BLOCKS as f64,
        total_raw_bytes as f64 / N_BLOCKS as f64 / 1024.0
    );
    eprintln!(
        "Block parse:  owned={owned_per_blk:.1} allocs/blk ({:.1} KiB/blk) | flat={flat_per_blk:.1} allocs/blk ({:.1} KiB/blk) | reduction={parse_reduction:.2}%",
        owned_parse_bytes as f64 / N_BLOCKS as f64 / 1024.0,
        flat_parse_bytes as f64 / N_BLOCKS as f64 / 1024.0,
    );
    eprintln!(
        "Parse+txids+keys: owned={owned_prep_per_blk:.1} allocs/blk ({:.1} KiB/blk) | flat={flat_prep_per_blk:.1} allocs/blk ({:.1} KiB/blk) | reduction={prep_reduction:.2}%",
        owned_prep_bytes as f64 / N_BLOCKS as f64 / 1024.0,
        flat_prep_bytes as f64 / N_BLOCKS as f64 / 1024.0,
    );

    assert!(
        parse_reduction >= 90.0,
        "expected >= 90% parse allocation reduction on 1,000 2015-era mainnet blocks, got {parse_reduction:.2}%"
    );
    assert!(
        prep_reduction >= 90.0,
        "expected >= 90% parse+txid+key allocation reduction on 1,000 2015-era mainnet blocks, got {prep_reduction:.2}%"
    );
}
