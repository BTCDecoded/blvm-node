//! Item 6: Differential Reference Model & Property Tests for the IBD UTXO Engine.
//!
//! Tests `SpendSession`, `UtxoIndex`, `DiskIndex`, `RamUtxoHashIndex` (all P9 modes),
//! disk spills, compaction, and ping-pong commit-slot recovery against an independent
//! in-memory reference UTXO set (`RefUtxoModel`) with `MuHash3072` verification after
//! every accepted block, every rejected block, and every close/reopen restart.

#![cfg(feature = "production")]

mod common {
    pub mod ibd_engine_model;
}

use blvm_protocol::OutPoint;
use common::ibd_engine_model::{
    EngineModelHarness, EngineTier, RejectReason, make_block, make_coinbase_tx, make_spend_tx,
    make_txid, run_fuzz_program,
};
use proptest::prelude::*;

/// Explicit test for forward & backward intra-block spends, self-spends, double spends of
/// old & new coins, missing inputs, and coinbase maturity boundaries (`99` vs `100`), across
/// ALL four P9/engine tiers, with spills, compaction, and commit-slot restarts.
#[test]
fn engine_matches_reference_on_all_edge_cases_and_tiers() {
    for tier in EngineTier::ALL {
        let mut h = EngineModelHarness::new(tier).expect("init harness");

        // 1. Mine blocks 1..=100 (coinbase from block 1 is immature at h=100, mature at h=101).
        let (b1, ids1) = make_block(1, vec![make_coinbase_tx(1, 3, true)]);
        assert_eq!(h.apply_block(&b1, &ids1, false), Ok(()));
        let cb1_out0 = OutPoint {
            hash: ids1[0],
            index: 0,
        };
        let cb1_out1 = OutPoint {
            hash: ids1[0],
            index: 1,
        };

        // Attempt spending cb1 at h=2 (age 1 < 100) -> ImmatureCoinbase.
        let (bad_imm, bad_imm_ids) = make_block(
            2,
            vec![
                make_coinbase_tx(2, 1, false),
                make_spend_tx(vec![cb1_out0], 1, 10, false),
            ],
        );
        assert_eq!(
            h.apply_block(&bad_imm, &bad_imm_ids, false),
            Err(RejectReason::ImmatureCoinbase)
        );

        // Advance validly to h=100 (spilling and compacting mid-way).
        for height in 2..=100 {
            let (blk, ids) = make_block(height, vec![make_coinbase_tx(height, 2, false)]);
            assert_eq!(h.apply_block(&blk, &ids, height % 2 == 0), Ok(()));
            if height == 30 || height == 65 {
                h.force_spill();
            }
            if height == 65 {
                h.force_compact();
            }
        }

        // At h=100, cb2 (height 2) has age 98 < 100 -> still immature at h=101 (age 99).
        // Meanwhile cb1 (height 1) at h=101 has age 100 -> MATURE!
        let cb2_op = h
            .model
            .coins
            .iter()
            .find(|(_, c)| c.is_coinbase && c.height == 2)
            .map(|(&(hash, index), _)| OutPoint { hash, index })
            .expect("cb2 coin exists");

        // Reject at h=101: spend cb2 (age 99 < 100) -> ImmatureCoinbase.
        let (bad99, bad99_ids) = make_block(
            101,
            vec![
                make_coinbase_tx(101, 1, false),
                make_spend_tx(vec![cb2_op], 1, 99, false),
            ],
        );
        assert_eq!(
            h.apply_block(&bad99, &bad99_ids, false),
            Err(RejectReason::ImmatureCoinbase)
        );

        // Accept at h=101: spend cb1 (age 100 == COINBASE_MATURITY) + forward intra-block chain!
        let tx1 = make_spend_tx(vec![cb1_out0], 2, 1011, false);
        let (_, tmp1) = make_block(101, vec![make_coinbase_tx(101, 1, false), tx1.clone()]);
        let tx2 = make_spend_tx(
            vec![OutPoint {
                hash: tmp1[1],
                index: 0,
            }],
            2,
            1012,
            false,
        );
        let (_, tmp2) = make_block(
            101,
            vec![make_coinbase_tx(101, 1, false), tx1.clone(), tx2.clone()],
        );
        let tx3 = make_spend_tx(
            vec![
                OutPoint {
                    hash: tmp1[1],
                    index: 1,
                },
                OutPoint {
                    hash: tmp2[2],
                    index: 0,
                },
            ],
            2,
            1013,
            true,
        );
        let (b101, ids101) = make_block(101, vec![make_coinbase_tx(101, 1, false), tx1, tx2, tx3]);
        assert_eq!(h.apply_block(&b101, &ids101, true), Ok(()));

        // Reject at h=102: backward intra-block spend (tx1 spends tx2).
        let tx_prod = make_spend_tx(vec![cb1_out1], 1, 1022, false);
        let placeholder = make_spend_tx(
            vec![OutPoint {
                hash: [0x99; 32],
                index: 0,
            }],
            1,
            1021,
            false,
        );
        let (_, p_ids) = make_block(
            102,
            vec![
                make_coinbase_tx(102, 1, false),
                placeholder,
                tx_prod.clone(),
            ],
        );
        let tx_back = make_spend_tx(
            vec![OutPoint {
                hash: p_ids[2],
                index: 0,
            }],
            1,
            1021,
            false,
        );
        let (b_back, ids_back) =
            make_block(102, vec![make_coinbase_tx(102, 1, false), tx_back, tx_prod]);
        assert_eq!(
            h.apply_block(&b_back, &ids_back, false),
            Err(RejectReason::BackwardOrSelfIntraBlockSpend)
        );

        // Reject at h=102: double spend of old coin (`cb1_out1` spent twice in same block).
        let (b_dso, ids_dso) = make_block(
            102,
            vec![
                make_coinbase_tx(102, 1, false),
                make_spend_tx(vec![cb1_out1], 1, 1023, false),
                make_spend_tx(vec![cb1_out1], 1, 1024, false),
            ],
        );
        assert_eq!(
            h.apply_block(&b_dso, &ids_dso, true),
            Err(RejectReason::DoubleSpendOld)
        );

        // Reject at h=102: double spend of new intra-block coin.
        let t_a = make_spend_tx(vec![cb1_out1], 1, 1025, false);
        let (_, ta_ids) = make_block(102, vec![make_coinbase_tx(102, 1, false), t_a.clone()]);
        let new_op = OutPoint {
            hash: ta_ids[1],
            index: 0,
        };
        let (b_dsn, ids_dsn) = make_block(
            102,
            vec![
                make_coinbase_tx(102, 1, false),
                t_a,
                make_spend_tx(vec![new_op], 1, 1026, false),
                make_spend_tx(vec![new_op], 1, 1027, false),
            ],
        );
        assert_eq!(
            h.apply_block(&b_dsn, &ids_dsn, true),
            Err(RejectReason::DoubleSpendNew)
        );

        // Reject at h=102: missing input (already-spent `cb1_out0` and nonexistent txid).
        let (b_spent, ids_spent) = make_block(
            102,
            vec![
                make_coinbase_tx(102, 1, false),
                make_spend_tx(vec![cb1_out0], 1, 1028, false),
            ],
        );
        assert_eq!(
            h.apply_block(&b_spent, &ids_spent, false),
            Err(RejectReason::MissingInput)
        );
        let (b_miss, ids_miss) = make_block(
            102,
            vec![
                make_coinbase_tx(102, 1, false),
                make_spend_tx(
                    vec![OutPoint {
                        hash: make_txid(999_999, 1),
                        index: 0,
                    }],
                    1,
                    1029,
                    false,
                ),
            ],
        );
        assert_eq!(
            h.apply_block(&b_miss, &ids_miss, true),
            Err(RejectReason::MissingInput)
        );

        // Accept valid block at h=102 after all those rejections, then seal + restart!
        // This specifically tests commit-WAL rollback after rejected blocks (#185/#190).
        let (b102, ids102) = make_block(
            102,
            vec![
                make_coinbase_tx(102, 2, false),
                make_spend_tx(vec![cb1_out1], 2, 1030, false),
            ],
        );
        assert_eq!(h.apply_block(&b102, &ids102, false), Ok(()));
        h.force_spill();
        h.seal_and_restart();

        // Post-restart spend of an output created at h=102 (from disk/WAL/RAM index) + restart again.
        let post_op = OutPoint {
            hash: ids102[1],
            index: 0,
        };
        let (b103, ids103) = make_block(
            103,
            vec![
                make_coinbase_tx(103, 1, false),
                make_spend_tx(vec![post_op], 2, 1031, false),
            ],
        );
        assert_eq!(h.apply_block(&b103, &ids103, true), Ok(()));
        h.force_spill();
        h.force_compact();
        h.seal_and_restart();
    }
}

/// Large block crossing `DIRECT_FROZEN_MIN_ENTRIES` (>= 4,096 entries) so prebuilt frozen
/// `MemoryRun`s, multi-segment spills, compaction, P9 BoundedCache eviction, and commit-slot
/// restarts are all verified against `RefUtxoModel` by MuHash.
#[test]
fn engine_matches_reference_on_large_blocks_and_direct_frozen_path() {
    for tier in [
        EngineTier::Disabled,
        EngineTier::FullShadow,
        EngineTier::BoundedTiny,
    ] {
        let mut h = EngineModelHarness::new(tier).expect("init harness");
        // Keep blocks 1..=100 tiny so every block gets a full-scan MuHash verification in debug CI.
        let (b1, ids1) = make_block(1, vec![make_coinbase_tx(1, 2, false)]);
        assert_eq!(h.apply_block(&b1, &ids1, false), Ok(()));
        for height in 2..=100 {
            let (blk, ids) = make_block(height, vec![make_coinbase_tx(height, 1, false)]);
            assert_eq!(h.apply_block(&blk, &ids, false), Ok(()));
        }

        // Height 101: fan out 2,200 non-coinbase outputs from mature coinbase #1.
        let fanout_tx = make_spend_tx(
            vec![OutPoint {
                hash: ids1[0],
                index: 0,
            }],
            2_200,
            40_000,
            false,
        );
        let (b101, ids101) = make_block(101, vec![make_coinbase_tx(101, 1, false), fanout_tx]);
        assert_eq!(h.apply_block(&b101, &ids101, false), Ok(()));

        // Height 102: dense block spending 2,200 inputs and creating 2,200 outputs (> 4,400 entries ->
        // triggers `prebuilt_accel` / `append_prebuilt_frozen`!).
        let mut txs = vec![make_coinbase_tx(102, 2, false)];
        for vout in 0..2_200u32 {
            txs.push(make_spend_tx(
                vec![OutPoint {
                    hash: ids101[1],
                    index: vout,
                }],
                1,
                50_000 + vout,
                false,
            ));
        }
        let (b102, ids102) = make_block(102, txs);
        assert_eq!(h.apply_block(&b102, &ids102, true), Ok(()));
        h.force_spill();
        h.force_compact();
        h.seal_and_restart();
    }
}

/// Replay every checked-in seed corpus file in `fuzz/corpus/ibd_engine_model/`.
#[test]
fn replay_checked_in_fuzz_seed_corpus() {
    let corpus_dir =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("fuzz/corpus/ibd_engine_model");
    let entries: Vec<_> = std::fs::read_dir(&corpus_dir)
        .unwrap_or_else(|e| panic!("missing seed corpus dir {}: {e}", corpus_dir.display()))
        .filter_map(Result::ok)
        .filter(|e| e.path().is_file())
        .collect();
    assert!(
        !entries.is_empty(),
        "seed corpus directory {} must not be empty",
        corpus_dir.display()
    );
    for entry in entries {
        let bytes = std::fs::read(entry.path()).expect("read corpus seed");
        run_fuzz_program(&bytes);
    }
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 24,
        max_shrink_iters: 64,
        failure_persistence: None,
        .. ProptestConfig::default()
    })]

    /// Bounded property test running in CI: generates random block sequences (including
    /// forward/backward intra-block spends, double spends of old & new coins, missing inputs,
    /// coinbase maturity, large blocks, spills, compactions, P9 tiers, and commit-slot restarts).
    #[test]
    fn proptest_engine_matches_reference_model(program in prop::collection::vec(any::<u8>(), 8..96)) {
        run_fuzz_program(&program);
    }
}
