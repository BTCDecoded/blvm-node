//! Coordinator / admit / ahead-policy tests extracted from `mod.rs`.
//! Complements `chunk_assigner_tests` (assignment) and `download_tests` (pipe).

use super::*;
use std::collections::VecDeque;

#[serial_test::serial(ibd)]
#[test]
fn a5_tip_admit_tight_aligns_ahead_cap_with_admit() {
    // SAFETY: single-threaded test; env restored before exit.
    unsafe {
        std::env::remove_var("BLVM_IBD_TIP_ADMIT_TIGHT");
        let (_, cap_default) = wan_ahead_policy(true, true, true, 2);
        assert_eq!(
            cap_default,
            wan_bulk_ahead_cap(),
            "bulk + empty feeder keeps the bulk ahead cap"
        );
        std::env::set_var("BLVM_IBD_TIP_ADMIT_TIGHT", "1");
        let (kind, cap) = wan_ahead_policy(true, true, true, 2);
        assert_eq!(kind, "wan_tip_tight");
        assert_eq!(
            cap,
            wan_gap_admit_window(),
            "TIGHT tip-starve ahead must match admit window (A5 KEEP; A6 tip-first REVERT)"
        );
        // Sole + GD_SLOW: do not deepen starve under wan_tip_tight.
        tip_stage::test_seed_getdata_body_ewma(1_500, 32);
        let (kind_sole, cap_sole) = wan_ahead_policy(true, true, true, 1);
        assert_eq!(kind_sole, "wan_bulk_gap_sole");
        assert_eq!(cap_sole, wan_bulk_tip_gap_ahead_cap());
        tip_stage::test_reset_getdata_body_ewma();
        std::env::remove_var("BLVM_IBD_TIP_ADMIT_TIGHT");
    }
}

#[serial_test::serial(ibd)]
#[test]
fn a4_tip_admit_tight_opt_in_ignores_bulk_catchup() {
    // SAFETY: single-threaded test; env restored before exit.
    unsafe {
        // Default (tight off): tip+bulk still selects bulk admit (pre-A4 public DNA).
        std::env::remove_var("BLVM_IBD_TIP_ADMIT_TIGHT");
        assert!(!tip_admit_tight_enabled());
        assert_eq!(
            effective_gap_admit_window(true, true),
            wan_bulk_admit_window(),
            "default tip+bulk must keep bulk admit until public confirm"
        );
        assert_eq!(
            effective_gap_admit_window(true, false),
            wan_gap_admit_window()
        );
        // Opt-in tight: tip crawl ignores bulk (archive fabric KEEP mech).
        std::env::set_var("BLVM_IBD_TIP_ADMIT_TIGHT", "1");
        assert!(tip_admit_tight_enabled());
        assert_eq!(
            effective_gap_admit_window(true, true),
            wan_gap_admit_window(),
            "TIP_ADMIT_TIGHT=1 must ignore bulk catchup"
        );
        std::env::remove_var("BLVM_IBD_TIP_ADMIT_TIGHT");
        // Pre-tip / LOCAL_GAP path unchanged.
        assert_eq!(effective_gap_admit_window(false, true), gap_admit_window());
        assert_eq!(effective_gap_admit_window(false, false), gap_admit_window());
    }
}

#[serial_test::serial(ibd)]
#[test]
fn default_gap_poll_ms_fast_under_or_past_confirmed_bodies() {
    // Live 2026-11-28: resume at 200001 with confirmed=384998 sat on 250 ms because
    // wan_catchup required next_needed > confirmed. Under-confirmed is local refill.
    assert_eq!(default_gap_poll_ms(233_000, 384_998), 50);
    assert_eq!(default_gap_poll_ms(384_998, 384_998), 50);
    assert_eq!(default_gap_poll_ms(400_000, 384_998), 50);
    assert_eq!(
        default_gap_poll_ms(595_000, 0),
        50,
        "genesis WAN sync past bootstrap must use fast 50 ms gap poll"
    );
    assert_eq!(
        default_gap_poll_ms(1, 0),
        250,
        "no body watermark at cold start → keep cold 250 ms park"
    );
}

#[test]
fn sequential_dispatch_allows_continuous_local_replay_when_tip_in_pipeline() {
    // Tip already in feeder/bridge must NOT freeze ahead reorder blocks until feeder hits 0.
    assert_eq!(
        sequential_dispatch_decision(234_336, 234_303, false, true, false, 128),
        SequentialDispatchDecision::Allow,
    );
    assert_eq!(
        sequential_dispatch_decision(234_431, 234_303, false, true, false, 128),
        SequentialDispatchDecision::Allow,
    );
    assert_eq!(
        sequential_dispatch_decision(234_432, 234_303, false, true, false, 128),
        SequentialDispatchDecision::SkipBand,
    );
    // WAN tip crawl stays capped at 32 even when tip is in pipeline.
    assert_eq!(
        sequential_dispatch_decision(234_336, 234_303, false, true, true, 128),
        SequentialDispatchDecision::SkipBand,
    );
    assert_eq!(
        sequential_dispatch_decision(234_335, 234_303, false, true, true, 128),
        SequentialDispatchDecision::Allow,
    );
    // Genuinely missing tip (absent from reorder AND feeder AND bridge) still blocks ahead heights.
    assert_eq!(
        sequential_dispatch_decision(234_304, 234_303, false, false, false, 128),
        SequentialDispatchDecision::SkipTipMissing,
    );
    assert_eq!(
        sequential_dispatch_decision(234_303, 234_303, false, false, false, 128),
        SequentialDispatchDecision::Allow,
    );
}

#[serial_test::serial(ibd)]
#[test]
fn hole_under_sparse_confirmed_does_not_hide_wan_gap() {
    // Live 2026-08-20: confirmed=185817 (binary-search cheese) / contiguous=70669 /
    // hole at 70713. Using confirmed as live_body_tip made wan_gap=false and
    // GetData never armed — new-user IBD must not wait on leftover disk.
    assert_eq!(
        wan_live_body_tip(0, 70669),
        70669,
        "confirmed=0 must not zero a real contiguous range (fixture / genesis spawn)"
    );
    assert_eq!(
        wan_live_body_tip(0, 0),
        0,
        "empty store still has no body tip"
    );
    assert_eq!(wan_live_body_tip(70806, 70669), 70669);
    assert_eq!(wan_live_body_tip(70669, 70669), 70669);
    assert_eq!(
        pull_wan_body_tip_for_hole(70806, 70592),
        70591,
        "local miss under leftover tip must drop warehouse so GetData owns the hole"
    );
    assert_eq!(pull_wan_body_tip_for_hole(0, 70839), 0);
    assert_eq!(pull_wan_body_tip_for_hole(100, 200), 100);
    assert!(should_pull_wan_body_tip_on_inject(
        true, false, 70735, 70713
    ));
    assert!(
        !should_pull_wan_body_tip_on_inject(false, false, 70735, 70713),
        "LOCAL_GAP_FILL=0 is not a disk miss"
    );
    assert!(!should_pull_wan_body_tip_on_inject(
        true, true, 70735, 70713
    ));
    assert_eq!(local_replay_recv_wait_ms(false, 0, 50), None);
    assert_eq!(local_replay_recv_wait_ms(true, 16, 50), Some(5));
    assert_eq!(local_replay_recv_wait_ms(true, 64, 50), Some(50));
    assert_eq!(local_replay_recv_wait_ms(true, 0, 2), Some(2));
    // Single-reader local replay yield gate
    assert!(!should_download_worker_yield_to_local_replay(
        true, true, false, 1, 0, 0, false
    ));
    assert!(!should_download_worker_yield_to_local_replay(
        true, false, false, 200_100, 200_513, 403_653, false
    ));
    assert!(!should_download_worker_yield_to_local_replay(
        true, true, true, 200_100, 200_513, 403_653, false
    ));
    assert!(should_download_worker_yield_to_local_replay(
        true, true, false, 200_513, 200_513, 403_653, false
    ));
    // Mid-batch 1-block lag past wan_body_tip stays yielded while below confirmed boundary
    assert!(should_download_worker_yield_to_local_replay(
        true, true, false, 200_529, 200_528, 403_653, false
    ));
    // Confirmed disk miss at next_needed immediately releases download workers
    assert!(!should_download_worker_yield_to_local_replay(
        true, true, false, 200_529, 200_528, 403_653, true
    ));
    assert!(should_download_worker_yield_to_local_replay(
        true, true, false, 403_589, 403_653, 403_653, false
    ));
    assert!(!should_download_worker_yield_to_local_replay(
        true, true, false, 403_590, 403_653, 403_653, false
    ));
    assert!(leftover_hole_needs_getdata(true, 70713, 70735, 0));
    assert!(
        leftover_hole_needs_getdata(true, 70736, 70735, 0),
        "first height past leftover tip is WAN handoff GetData"
    );
    assert!(
        leftover_hole_needs_getdata(true, 70713, 70735, 1),
        "leftover covering is not a feeder pipeline — still GetData the hole"
    );
    assert!(!leftover_hole_needs_getdata(false, 70713, 70735, 0));
    assert!(
        leftover_trace_watch(true, 70_736, 70_735),
        "leftover_force must TRACE get_work after leftover_HANDOFF"
    );
    assert!(
        leftover_trace_watch(false, 70_736, 70_735),
        "leftover tip+1 is leftover-band even before leftover_force"
    );
    assert!(
        leftover_trace_watch(false, 70_300, 70_735),
        "last leftover 512 heights are leftover-band"
    );
    assert!(
        !leftover_trace_watch(false, 1, 70_735),
        "1→70k must not flood leftover_TRACE (next ≪ leftover tip-512)"
    );
    assert!(
        !leftover_hole_needs_getdata(false, 1, 70735, 0),
        "spawn tip_gap_missing must not GetData (1,1) under leftover cheese"
    );
    assert!(leftover_replay_stall_is_disk_hole(70705, 70735));
    assert!(
        leftover_replay_stall_is_disk_hole(70736, 70735),
        "stall at leftover tip+1 must arm GetData (live 70736 freeze)"
    );
    assert!(
        leftover_replay_stall_is_disk_hole(70736, 172_791),
        "sparse leftover max must still treat 70736 as leftover-stall (live dest)"
    );
    assert!(
        leftover_force_aborts_inflight_stripe(true, 70_735, 70_625, 70_736),
        "leftover stripe 70625–70735 must abort when stall is WAN handoff 70736"
    );
    assert!(leftover_force_aborts_inflight_stripe(
        true, 70_735, 70_625, 70_689
    ));
    assert!(
        !leftover_force_aborts_inflight_stripe(false, 70_735, 70_625, 70_736),
        "leftover_force off — do not abort leftover download"
    );
    assert!(
        !leftover_force_aborts_inflight_stripe(true, 70_735, 70_736, 70_736),
        "WAN handoff chunk 70736+ is the GetData we want — do not abort"
    );
    assert!(
        leftover_force_survives_disk_inject(true, 70_736, 70_735),
        "assigner next=70736 must keep leftover_force (not stale coord val_h=70656)"
    );
    assert!(
        !leftover_force_survives_disk_inject(true, 70_657, 70_735),
        "leftover-band disk inject may still clear leftover_force"
    );
    assert!(!leftover_force_survives_disk_inject(false, 70_736, 70_735));
    assert!(
        leftover_stall_skips_disk_load(70_736, 70_735),
        "WAN handoff must skip leftover heed3 load (live 70736 hang)"
    );
    assert!(
        !stall_may_arm_leftover_force(true),
        "Stage 1: filled store must not FORCE GetData on validation stall"
    );
    assert!(
        stall_may_arm_leftover_force(false),
        "empty store still arms leftover_force (coordinator silent / leftover hole)"
    );
    assert!(
        leftover_stall_skips_disk_load(91_698, 0),
        "genesis TRUE WAN stall must skip heed3 (header without body)"
    );
    assert!(
        leftover_disk_hole_should_inject(0, 2, true, false, false, false),
        "R-223 IBD:1 store=1 feeder=0 reorder_has=0 live_tip=0 must leftover-inject"
    );
    assert!(
        !leftover_disk_hole_should_inject(0, 2, false, false, false, false),
        "empty store + unpublished tip must not leftover-FORCE from height 1"
    );
    assert!(
        leftover_disk_hole_should_inject(70_735, 70_657, false, false, false, false),
        "classic leftover under published cheese tip still injects"
    );
    assert!(
        !leftover_disk_hole_should_inject(0, 2, true, true, false, false),
        "already in reorder — Case B, not re-inject"
    );
    assert!(!leftover_disk_hole_should_inject(
        0, 2, true, false, true, false
    ));
    assert!(!leftover_disk_hole_should_inject(
        0, 2, true, false, false, true
    ));
    assert!(!leftover_disk_hole_should_inject(
        0, 0, true, false, false, false
    ));
    // R-287: args are (injected, tip_in_feeder, flight_tip, stalled_ms, next_needed).
    // OR of two gates — immediate at/above the 248k floor, stall-gated below it.
    assert!(
        leftover_inject_should_feeder(true, false, 0, 0, 249_000),
        "R-273 leftover: at/above the floor promote immediately, no stall wait \
         (R-273 in_reorder_not_feeder 17 vs R-283 350 / R-284 276)"
    );
    assert!(
        leftover_inject_should_feeder(true, false, 0, 0, 248_000),
        "floor is inclusive"
    );
    assert!(
        !leftover_inject_should_feeder(true, false, 0, 0, 40_000),
        "dump advances next_needed every few ms — must not fire below the floor. \
         R-286 dropped the floor and cost 10–50k 1337 vs 3246"
    );
    assert!(!leftover_inject_should_feeder(true, false, 0, 999, 40_000));
    assert!(
        leftover_inject_should_feeder(true, false, 0, 90_000, 176_199),
        "r278a h=176199 froze 90s below the floor — the stall gate must still fire"
    );
    assert!(
        !leftover_inject_should_feeder(true, false, 0, 0, 176_199),
        "same height, no stall — the stall gate must not fire on a healthy band"
    );
    assert!(
        leftover_inject_should_feeder(true, false, 1, 0, 249_000),
        "R-272 300–340k sit: flight_tip=1 must not block store_has emit"
    );
    assert!(!leftover_inject_should_feeder(
        true, true, 0, 90_000, 249_000
    ));
    assert!(!leftover_inject_should_feeder(
        false, false, 0, 90_000, 249_000
    ));
}

#[test]
fn all_local_retake_backs_off_only_off_tip() {
    // R-273 137000→138000: 58 all-local ranges re-taken 185,683× in 60s.
    assert_eq!(
        all_local_retake_backoff_ms(0, 137_534, 137_549, 137_154),
        all_local_retake_backoff_base_ms(),
        "all-local range ahead of a stuck tip must back off"
    );
    assert_eq!(
        all_local_retake_backoff_ms(0, 137_150, 137_165, 137_154),
        0,
        "range covering next_needed must stay re-takeable"
    );
    assert_eq!(
        all_local_retake_backoff_ms(1, 137_534, 137_549, 137_154),
        0,
        "a chunk that fetched a body over the wire is real work"
    );
}

#[serial_test::serial(ibd)]
#[test]
fn tip_stale_cover_rerace_fires_only_on_a_quiet_seated_cover() {
    let th = 300;
    // R-273 p90 22ms / p99 205ms — healthy stages must never re-race.
    assert!(!tip_stale_cover_should_rerace(
        true, 22, th, 1, 2, false, false, false
    ));
    assert!(!tip_stale_cover_should_rerace(
        true, 205, th, 1, 2, false, false, false
    ));
    assert!(
        tip_stale_cover_should_rerace(true, 300, th, 1, 2, false, false, false),
        "quiet seated cover past threshold is the 293s R-273 tail"
    );
    assert!(
        !tip_stale_cover_should_rerace(true, 5_000, th, 0, 2, false, false, false),
        "uncovered H is HOLE_ANY's job, not the re-race"
    );
    assert!(
        !tip_stale_cover_should_rerace(true, 5_000, th, 2, 2, false, false, false),
        "max_covering caps at incumbent + one racer"
    );
    assert!(
        !tip_stale_cover_should_rerace(true, 5_000, th, 1, 2, false, true, false),
        "incumbent must not re-race its own quiet pipe"
    );
    assert!(
        !tip_stale_cover_should_rerace(true, 5_000, th, 1, 2, true, false, false),
        "peer already covering H does not duplicate itself"
    );
    assert!(
        !tip_stale_cover_should_rerace(true, 5_000, th, 1, 2, false, false, true),
        "one racer per height"
    );
    assert!(
        !tip_stale_cover_should_rerace(true, 5_000, 0, 1, 2, false, false, false),
        "threshold 0 disables the re-race"
    );
    assert!(!tip_stale_cover_should_rerace(
        false, 5_000, th, 1, 2, false, false, false
    ));
    assert_eq!(
        tip_stale_cover_rerace_ms(),
        0,
        "R-274 dested 300ms: 3350s vs R-273 1580s. Default stays off."
    );
    IBD_TIP_GAP_MISSING.store(true, Ordering::Relaxed);
    assert!(
        leftover_hole_needs_getdata(true, 91_698, 0, 2),
        "genesis leftover_force must assign (H,H) despite covering=2"
    );
    IBD_TIP_GAP_MISSING.store(false, Ordering::Relaxed);
    assert!(
        !leftover_hole_needs_getdata(true, 91_698, 0, 2),
        "genesis leftover_force must not stay (H,H) after tip lands"
    );
    assert!(
        !leftover_hole_needs_getdata(false, 91_698, 0, 2),
        "do not GetData (1,1) on spawn tip_gap without leftover_force"
    );
    assert!(
        !leftover_stall_skips_disk_load(70_678, 70_735),
        "leftover-band stall still loads disk"
    );
    assert!(
        !leftover_replay_stall_is_disk_hole(70705, 0),
        "no local-replay max — not leftover cheese"
    );
    assert!(!leftover_replay_stall_is_disk_hole(80000, 70735));
    assert!(local_ahead_start_within_window(70_257, 70_001));
    assert!(
        !local_ahead_start_within_window(70_657, 70_001),
        "leftover 70657 is past next+256 — must not assign"
    );
}

/// R-300: stall-gated hedge of next-needed H. N=1 is today's exclusive pipe.
#[serial_test::serial(ibd)]
#[test]
fn r300_tip_hedge_stays_inert_until_h_is_stale_on_a_distinct_delivering_peer() {
    test_tip_hedge_reset();
    unsafe {
        std::env::remove_var("BLVM_IBD_TIP_HEDGE_N");
        std::env::remove_var("BLVM_IBD_TIP_HEDGE_MS");
    }
    assert_eq!(
        tip_hedge_n(),
        1,
        "unset BLVM_IBD_TIP_HEDGE_N must be 1 — R-298 exclusive-H, feature off"
    );
    assert!(
        !tip_hedge_should_fire(1, 10_000, 300, 1, false, false, true, 0),
        "N=1 is today's behavior — never issue a second GetData for H"
    );
    assert!(
        !tip_hedge_should_fire(3, 299, 300, 1, false, false, true, 0),
        "299ms is below the 300ms stall — hedging immediately is a bandwidth tax \
         on the common case where H arrives (R-280 asked H is slow, not unasked)"
    );
    assert!(
        !tip_hedge_should_fire(3, 800, 300, 1, true, false, true, 0),
        "sticky owner is the quiet pipe — a second GetData on that socket is A2/tc172, not a hedge"
    );
    assert!(
        !tip_hedge_should_fire(3, 800, 300, 1, false, true, true, 0),
        "peer already covering H must not duplicate itself"
    );
    assert!(
        !tip_hedge_should_fire(3, 800, 300, 1, false, false, false, 0),
        "pick by delivered bytes, not score — a zero-byte bench peer is the R-289 victim"
    );
    assert!(
        !tip_hedge_should_fire(3, 800, 300, 0, false, false, true, 0),
        "uncovered H is HOLE_ANY, not a hedge"
    );
    assert!(
        tip_hedge_should_fire(3, 800, 300, 1, false, false, true, 0),
        "H outstanding 800ms (R-280 store_absent p50 794ms) + N=3 + distinct \
         delivering peer that does not cover H — this is the hedge"
    );
    assert!(
        !tip_hedge_should_fire(3, 800, 300, 3, false, false, true, 2),
        "N=3 allows 2 extra racers; covering==n or issued==n-1 is the cap"
    );
    test_tip_hedge_reset();
}

#[serial_test::serial(ibd)]
#[test]
fn r259_leftover_w22_floor_is_248k_not_180k() {
    // Dump CHEESE @33 / dest-bc 0–10k 298: cursor ahead must stay W22-delivered.
    assert!(
        leftover_w22_cursor_is_delivered(33, Some(34), false, false, 0),
        "dump warehouse must not requeue on cursor-ahead"
    );
    assert!(!leftover_w22_cursor_lie(33, Some(34), false, false, 0));
    assert!(
        leftover_w22_cursor_is_delivered(3_112, Some(3_113), false, false, 0),
        "R-257 dump lie-shape @3112 must stay W22 (dest-bc 0-10k)"
    );
    assert!(!leftover_w22_cursor_lie(
        179_999,
        Some(180_000),
        false,
        false,
        0
    ));
    // R-258 180k floor dested dump occupancy FAIL (lie 0). Fat 181k stays W22.
    assert!(leftover_w22_cursor_is_delivered(
        181_000,
        Some(181_001),
        false,
        false,
        0
    ));
    assert!(!leftover_w22_cursor_lie(
        181_000,
        Some(181_001),
        false,
        false,
        0
    ));
    assert!(!leftover_w22_cursor_lie(
        195_669,
        Some(195_670),
        false,
        false,
        0
    ));
    assert!(!leftover_w22_cursor_lie(
        248_000,
        Some(248_001),
        false,
        false,
        0
    ));
    // R-245 restore: leftover cursor-ahead stays W22-delivered (R-257–R-261 dested).
    assert!(!leftover_w22_cursor_lie(
        300_000,
        Some(300_001),
        false,
        false,
        0
    ));
    assert!(leftover_w22_cursor_is_delivered(
        300_000,
        Some(300_001),
        false,
        false,
        0
    ));
    assert!(
        !leftover_w22_cursor_lie(248_000, Some(248_001), false, false, 0),
        "R-245 restore: no leftover W22 lie"
    );
    // Seated GetData: keep W22 (W26b / R-235 fat drip).
    assert!(!leftover_w22_cursor_lie(
        300_000,
        Some(300_001),
        false,
        false,
        1
    ));
    assert!(leftover_w22_cursor_is_delivered(
        300_000,
        Some(300_001),
        false,
        false,
        1
    ));
    // Validation already holds H.
    assert!(!leftover_w22_cursor_lie(
        300_000,
        Some(300_001),
        false,
        true,
        0
    ));
    assert!(leftover_w22_cursor_is_delivered(
        300_000,
        Some(300_001),
        false,
        true,
        0
    ));
    // Feeder has H.
    assert!(!leftover_w22_cursor_lie(
        300_000,
        Some(300_001),
        true,
        false,
        0
    ));
    assert!(leftover_w22_cursor_is_delivered(
        300_000,
        Some(300_001),
        true,
        false,
        0
    ));
    // Cursor not ahead: not delivered.
    assert!(!leftover_w22_cursor_is_delivered(
        300_000,
        Some(300_000),
        false,
        false,
        0
    ));
    assert!(!leftover_w22_cursor_lie(
        300_000,
        Some(300_000),
        false,
        false,
        0
    ));
}

#[test]
fn r376_far_ahead_cursor_is_lost_when_tip_is_not_in_feeder() {
    // Resume6: bridge_next 2813397, validation 2813334, pending empty, feeder
    // did not hold the tip. One-ahead stays the W26 pipeline, not a loss.
    assert!(cursor_far_ahead_tip_lost(
        2813334, 2813397, false, false, false
    ));
    assert!(!cursor_far_ahead_tip_lost(
        2813334, 2813335, false, false, false
    ));
    assert!(!cursor_far_ahead_tip_lost(
        2813334, 2813397, true, false, false
    ));
    assert!(!cursor_far_ahead_tip_lost(
        2813334, 2813397, false, true, false
    ));
    assert!(!cursor_far_ahead_tip_lost(
        2813334, 2813397, false, false, true
    ));
}

#[serial_test::serial(ibd)]
#[test]
fn c1f_tip_runway_mode_classifies_tip_hole_ahead() {
    assert_eq!(
        tip_runway_mode(false, 0, 64, 0, false),
        "TIP_HOLE_AHEAD",
        "holes=0 + ahead buffered + tip missing must not look like filled runway"
    );
    assert_eq!(tip_runway_mode(false, 0, 0, 0, false), "EMPTY_TIP");
    assert_eq!(tip_runway_mode(true, 32, 0, 0, false), "FILLED_RUNWAY");
    assert_eq!(tip_runway_mode(true, 8, 20, 12, false), "CHEESE");
    // C1q: tip in feeder + ahead buffered = filled runway (not TIP_HOLE_AHEAD).
    assert_eq!(
        tip_runway_mode(false, 0, 64, 0, true),
        "FILLED_RUNWAY",
        "tip in feeder must not be classified as tip hole"
    );
}

#[serial_test::serial(ibd)]
#[test]
fn cheese_fast_hero_sparse_sit_keep_only() {
    // dest-ab @255073: ≥80 hero + holes=17 + first=+64 + reorder=3.
    assert!(cheese_fast_hero_sparse_sit(
        true,
        17,
        Some(255_137),
        255_073,
        true,
        3
    ));
    // dest-ac FAIL: same cheese, mute preferred — do not pin.
    assert!(!cheese_fast_hero_sparse_sit(
        true,
        17,
        Some(255_137),
        255_073,
        false,
        3
    ));
    // dest-ae FAIL: loose holes≥5 / first≥H+8 with reorder already ≥8
    // (dest-ab starve already owns that) or brief sparse.
    assert!(!cheese_fast_hero_sparse_sit(
        true,
        5,
        Some(457),
        449,
        true,
        3
    ));
    assert!(!cheese_fast_hero_sparse_sit(
        true,
        17,
        Some(255_137),
        255_073,
        true,
        8
    ));
    // Healthy first=H+1, holes=0.
    assert!(!cheese_fast_hero_sparse_sit(
        true,
        0,
        Some(450),
        449,
        true,
        3
    ));
}

#[serial_test::serial(ibd)]
#[test]
fn wan_mute_cheese_fast_leftover_keep_hero_stays_45s() {
    // dest-ag @340221 / dest-ai @244590: mute + holes≥5 + WAN → 15s.
    // dest-ai leftover was 45s when IBD_TIP_GAP_MISSING was false.
    assert_eq!(
        wan_mute_cheese_fast_leftover_wait_secs(true, false, 21),
        Some(15)
    );
    assert_eq!(
        wan_mute_cheese_fast_leftover_wait_secs(true, false, 24),
        Some(15)
    );
    // dest-ab @255073 KEEP hero — do not steal leftover from autopsy pin.
    assert_eq!(
        wan_mute_cheese_fast_leftover_wait_secs(true, true, 17),
        None
    );
    // Healthy holes=0 mute crawl — leftover stays 45s, not 15s storm.
    assert_eq!(
        wan_mute_cheese_fast_leftover_wait_secs(true, false, 0),
        None
    );
}

#[serial_test::serial(ibd)]
#[test]
fn tip_nudge_skips_healthy_handoff_shapes() {
    // True TIP_HOLE_AHEAD / EMPTY_TIP — nudge allowed.
    assert!(tip_nudge_true_body_gap(false, false, false, false));
    // Healthy handoff: tip left reorder into feeder / bridge / validation.
    assert!(
        !tip_nudge_true_body_gap(false, true, false, false),
        "tip in feeder must not TIP_NUDGE"
    );
    assert!(
        !tip_nudge_true_body_gap(false, false, true, false),
        "tip in bridge pending must not TIP_NUDGE"
    );
    assert!(
        !tip_nudge_true_body_gap(false, false, false, true),
        "tip_taken must not TIP_NUDGE (dens: covering thrash)"
    );
    assert!(
        !tip_nudge_true_body_gap(true, false, false, false),
        "tip in reorder needs no nudge"
    );
}

#[serial_test::serial(ibd)]
#[test]
fn pinned_ibd_peers_skips_archive_dns_seed() {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _g = LOCK.lock().unwrap();
    unsafe {
        std::env::remove_var("BLVM_IBD_PEERS");
        std::env::remove_var("BLVM_IBD_PIN_PEERS");
    }
    assert!(!skip_ibd_archive_dns_seed());
    unsafe {
        std::env::set_var("BLVM_IBD_PEERS", "127.0.0.1:18333");
    }
    assert!(
        !skip_ibd_archive_dns_seed(),
        "one named peer with no connected roster does not skip DNS"
    );
    let connected = vec![
        "127.0.0.1:18333".to_string(),
        "8.8.8.8:8333".to_string(),
        "1.1.1.1:8333".to_string(),
    ];
    assert!(!skip_ibd_archive_dns_seed_for(&connected));
    let alone = vec!["127.0.0.1:18333".to_string()];
    assert!(skip_ibd_archive_dns_seed_for(&alone));
    let two = vec![
        "127.0.0.1:18333".to_string(),
        "127.0.0.1:18334".to_string(),
        "8.8.8.8:8333".to_string(),
    ];
    unsafe {
        std::env::set_var("BLVM_IBD_PEERS", "127.0.0.1:18333,127.0.0.1:18334");
    }
    assert!(skip_ibd_archive_dns_seed_for(&two));
    unsafe {
        std::env::remove_var("BLVM_IBD_PEERS");
    }
}

#[serial_test::serial(ibd)]
#[test]
fn c1f_reorder_contig_runway_counts_from_tip() {
    let mut reorder: std::collections::BTreeMap<u64, SharedBlock> =
        std::collections::BTreeMap::new();
    let tip = 100u64;
    // Tip hole, ahead present — contig=0, ahead=2
    let dummy_block = crate::node::parallel_ibd::types::test_shared_block(BlockHeader {
        version: 1,
        timestamp: 1,
        ..Default::default()
    });
    reorder.insert(tip + 2, dummy_block.clone());
    reorder.insert(tip + 3, dummy_block.clone());
    assert_eq!(reorder_contig_runway(&reorder, tip), 0);
    assert_eq!(reorder_ahead_buffered(&reorder, tip), 2);
    assert_eq!(reorder_first_ahead(&reorder, tip), Some(tip + 2));
    assert_eq!(
        absent_span_until(tip, Some(tip + 2), None),
        tip + 2,
        "reorder's first body still ends the span"
    );
    assert_eq!(
        absent_span_until(97, None, Some(115)),
        115,
        "bridge body ends the span when reorder is empty"
    );
    assert_eq!(
        absent_span_until(97, Some(200), Some(115)),
        115,
        "the nearer held body ends the span"
    );
    assert_eq!(
        absent_span_until(97, Some(100), Some(115)),
        100,
        "a reorder body before the bridge ends the span"
    );
    assert_eq!(
        absent_span_until(97, None, Some(97)),
        98,
        "a bridge body at the tip is not a hole"
    );
    assert_eq!(
        absent_span_until(97, None, None),
        98,
        "nothing held stays a one-height reissue"
    );
    // Fill tip..tip+1 → contiguous through tip+3 (already buffered).
    reorder.insert(tip, dummy_block.clone());
    reorder.insert(tip + 1, dummy_block);
    assert_eq!(reorder_contig_runway(&reorder, tip), 4);
}

/// L2b lands the warehouse in the feeder. Hero hole must walk that have,
/// not stop at H+1 because reorder emptied (R-102 skip max 128, desert 151).
#[serial_test::serial(ibd)]
#[test]
fn r103_have_contig_walks_feeder_not_gap() {
    let mut reorder: std::collections::BTreeMap<u64, SharedBlock> =
        std::collections::BTreeMap::new();
    let dummy_block = crate::node::parallel_ibd::types::test_shared_block(BlockHeader {
        version: 1,
        timestamp: 1,
        ..Default::default()
    });
    let tip = 8254u64;
    // Stripe in feeder only (L2b emit). Gap at tip+2048.
    let feeder: std::collections::BTreeSet<u64> = (tip..tip + 2048).collect();
    assert_eq!(
        have_contig_runway(&reorder, |h| feeder.contains(&h), tip),
        2048
    );
    // Hole in the middle stops the walk. Inflight past the hole is not have.
    let feeder_gap: std::collections::BTreeSet<u64> =
        (tip..tip + 64).chain(tip + 128..tip + 2048).collect();
    assert_eq!(
        have_contig_runway(&reorder, |h| feeder_gap.contains(&h), tip),
        64
    );
    // Union: H in feeder, H+1.. in reorder.
    reorder.insert(tip + 1, dummy_block.clone());
    reorder.insert(tip + 2, dummy_block);
    let feeder_tip: std::collections::BTreeSet<u64> = [tip].into_iter().collect();
    assert_eq!(
        have_contig_runway(&reorder, |h| feeder_tip.contains(&h), tip),
        3
    );
    // first_hole = tip + have; contig runway stays reorder-only (0 here).
    assert_eq!(reorder_contig_runway(&reorder, tip), 0);
}

/// Isolate tests from shell `BLVM_IBD_*` (e.g. left over from manual IBD runs).
fn with_ibd_env_cleared<F: FnOnce()>(f: F) {
    let peers = std::env::var("BLVM_IBD_PEERS").ok();
    let mode = std::env::var("BLVM_IBD_MODE").ok();
    let wan_single = std::env::var("BLVM_IBD_WAN_SINGLE_PEER").ok();
    unsafe {
        std::env::remove_var("BLVM_IBD_PEERS");
        std::env::remove_var("BLVM_IBD_MODE");
        std::env::remove_var("BLVM_IBD_WAN_SINGLE_PEER");
    }
    f();
    unsafe {
        if let Some(v) = peers {
            std::env::set_var("BLVM_IBD_PEERS", v);
        } else {
            std::env::remove_var("BLVM_IBD_PEERS");
        }
        if let Some(v) = mode {
            std::env::set_var("BLVM_IBD_MODE", v);
        } else {
            std::env::remove_var("BLVM_IBD_MODE");
        }
        if let Some(v) = wan_single {
            std::env::set_var("BLVM_IBD_WAN_SINGLE_PEER", v);
        } else {
            std::env::remove_var("BLVM_IBD_WAN_SINGLE_PEER");
        }
    }
}

/// N15: engine admit leaves tx_ids empty; legacy still fills.
#[serial_test::serial(ibd)]
#[test]
fn n15_prepare_coord_dispatch_defers_engine_txids() {
    use blvm_protocol::{Transaction, TransactionOutput};
    let block = Block {
        header: BlockHeader {
            version: 1,
            timestamp: 1,
            ..Default::default()
        },
        transactions: vec![Transaction {
            version: 1,
            inputs: blvm_protocol::tx_inputs![],
            outputs: blvm_protocol::tx_outputs![TransactionOutput {
                value: 50,
                script_pubkey: vec![0x51],
            }],
            lock_time: 0,
        }]
        .into(),
    };
    let flat =
        crate::node::parallel_ibd::types::shared_block_from_owned(&block, &[]).expect("flat");
    let mut tx_ids = vec![[9u8; 32]];
    let mut keys = vec![[1u8; 40]];
    prepare_coord_dispatch_bufs(true, flat.as_ref(), &mut tx_ids, &mut keys);
    assert!(tx_ids.is_empty(), "engine defer: no SHA on admit");
    assert!(keys.is_empty());
    // Validation-side fill matches non-empty hash count.
    flat.compute_tx_ids_into(&mut tx_ids);
    assert_eq!(tx_ids.len(), block.transactions.len());
}

#[serial_test::serial(ibd)]
#[test]
fn phase3_path_promotes_when_tip_ckpt_ready() {
    use crate::storage::ibd_engine::{Phase3Finish, phase3_path};
    assert_eq!(
        phase3_path(957_950, 957_950, 957_950, true),
        Phase3Finish::PromotedAlias
    );
}

#[serial_test::serial(ibd)]
#[test]
fn phase3_path_catchup_when_export_lags_tip() {
    use crate::storage::ibd_engine::{Phase3Finish, phase3_path};
    // Live soak: export_h=880k, tip=957950, nonempty ckpt at 880k.
    assert_eq!(
        phase3_path(880_000, 957_950, 880_000, true),
        Phase3Finish::CatchupThenAlias
    );
}

#[serial_test::serial(ibd)]
#[test]
fn phase3_path_full_when_no_ckpt() {
    use crate::storage::ibd_engine::{Phase3Finish, phase3_path};
    assert_eq!(
        phase3_path(0, 100_000, 0, false),
        Phase3Finish::FullWatermarkExport
    );
}

#[serial_test::serial(ibd)]
#[test]
fn export_isolation_inactive_when_export_not_running() {
    // Regardless of env, isolation cannot be "active" without an in-flight export.
    IBD_CHECKPOINT_EXPORT_ACTIVE.store(false, Ordering::Relaxed);
    assert!(!export_isolation_active());
}

fn engine_gap_export_defer_until_height_cases() {
    // Live zeus: wm=230k, start=230001, RAM replay cap=172791 < start → no defer.
    assert_eq!(
        engine_gap_export_defer_until_height(230_001, 172_791, 957_272),
        0
    );
    // Active local replay window: defer through min(bodies, tip).
    assert_eq!(
        engine_gap_export_defer_until_height(230_001, 657_030, 957_272),
        657_030
    );
    // Fresh start from genesis with RAM cap.
    assert_eq!(
        engine_gap_export_defer_until_height(1, 200_000, 500_000),
        200_000
    );
}

#[serial_test::serial(ibd)]
#[test]
fn bps_scaling_shrinks_interval_when_validation_is_slow() {
    let d = crate::config::ibd::IbdEngineDurabilityConfig {
        checkpoint_interval: None,
        checkpoint_min_interval: 500,
        checkpoint_max_interval: 50_000,
        checkpoint_target_secs: 60,
        muhash_persist_interval: 200,
    };
    // Cheap last export → BPS may shrink for resume tightness.
    let utxo_iv = utxo_scaled_checkpoint_interval(640_068_968, 30.0, &d);
    assert_eq!(utxo_iv, 80_000);
    let slow_cap = bps_scaled_checkpoint_interval_cap(2.0, 60, 500, utxo_iv);
    let mid_cap = bps_scaled_checkpoint_interval_cap(16.0, 60, 500, utxo_iv);
    let fast_cap = bps_scaled_checkpoint_interval_cap(80.0, 60, 500, utxo_iv);
    assert_eq!(
        slow_cap, 500,
        "2 bps × 60s = 120, clamped to min_interval 500"
    );
    assert_eq!(mid_cap, 960, "16 bps × 60s");
    assert_eq!(fast_cap, 4800, "80 bps × 60s");
    assert!(slow_cap < mid_cap && mid_cap < fast_cap && fast_cap < utxo_iv);
    assert_eq!(
        adaptive_checkpoint_interval(640_068_968, 30.0, 16.0, &d),
        960,
        "cheap export + slow BPS → resume-tight interval"
    );
}

#[serial_test::serial(ibd)]
#[test]
fn dest_be_tee_wall_must_not_bps_undercut_interval_to_1k() {
    // dest-be @223k: ~10.6M UTXOs, last wall 13.9s, validation ~20 BPS.
    // Old path: 20 × 60s = 1200 → LAG_EXEMPT every ~1k while compact is 15s.
    let d = crate::config::ibd::IbdEngineDurabilityConfig {
        checkpoint_interval: None,
        checkpoint_min_interval: 500,
        checkpoint_max_interval: 50_000,
        checkpoint_target_secs: 60,
        muhash_persist_interval: 200,
    };
    let iv = adaptive_checkpoint_interval(10_615_659, 13.9, 20.0, &d);
    assert!(
        iv >= 10_000,
        "dest-be 13.9s tee must keep utxo_iv ≥10k, got {iv}"
    );
    // First real 1→1 tee @184k: 2.88M UTXOs, 8.3s wall, ~135 BPS.
    let iv2 = adaptive_checkpoint_interval(2_883_000, 8.3, 135.0, &d);
    assert!(
        iv2 >= 10_000,
        "dest-be 8.3s tee must keep utxo_iv ≥10k, got {iv2}"
    );
    // dest-bc-like no-op compact: sub-2s overlay may still BPS-cap.
    let cheap = adaptive_checkpoint_interval(2_883_000, 0.5, 20.0, &d);
    assert_eq!(
        cheap, 1_200,
        "sub-2s overlay may still BPS-cap to 20×60s, got {cheap}"
    );
}

#[serial_test::serial(ibd)]
#[test]
fn dest_bd_sit_sample_bps_must_not_collapse_interval_to_500() {
    // dest-bd @83k: overlay ~18ms, sit sample bps=5.9, utxo_iv=10000.
    // Old path: 5.9×60s → min_interval 500; LAG_EXEMPT aligned last+500.
    let d = crate::config::ibd::IbdEngineDurabilityConfig {
        checkpoint_interval: None,
        checkpoint_min_interval: 500,
        checkpoint_max_interval: 50_000,
        checkpoint_target_secs: 60,
        muhash_persist_interval: 200,
    };
    let iv = adaptive_checkpoint_interval(1_200_000, 0.018, 5.9, &d);
    assert!(
        iv >= 10_000,
        "dest-bd sit-sample 5.9 BPS overlay must keep utxo_iv ≥10k, got {iv}"
    );
    assert_eq!(
        checkpoint_schedule_interval(500, 10_000, 1_200_000),
        10_000,
        "collapsed 500 must not be the genesis schedule step"
    );
    assert_eq!(
        checkpoint_schedule_interval(960, 80_000, 640_068_968),
        960,
        "640M resume tightness still uses BPS-capped interval"
    );
    assert_eq!(adopt_checkpoint_bps_sample(55.3, 5.9), 55.3);
    assert_eq!(adopt_checkpoint_bps_sample(0.0, 5.9), 5.9);
    assert_eq!(adopt_checkpoint_bps_sample(55.3, 80.0), 80.0);
    // dest-bc-like overlay 20 still replaces a non-burst prev.
    assert_eq!(adopt_checkpoint_bps_sample(55.3, 20.0), 20.0);
}

#[serial_test::serial(ibd)]
#[test]
fn dest_be_high_utxo_tee_wall_must_not_bps_undercut_to_500() {
    // dest-be @345853: crossed 40M UTXOs, last wall ~30s, sample 0.1 BPS
    // during compact → old path min_interval 500 while utxo_iv=50k.
    let d = crate::config::ibd::IbdEngineDurabilityConfig {
        checkpoint_interval: None,
        checkpoint_min_interval: 500,
        checkpoint_max_interval: 50_000,
        checkpoint_target_secs: 60,
        muhash_persist_interval: 200,
    };
    let iv = adaptive_checkpoint_interval(49_170_639, 30.1, 0.1, &d);
    assert_eq!(
        iv, 50_000,
        "≥40M + 30s tee must keep high-UTXO ceiling, got {iv}"
    );
}

#[serial_test::serial(ibd)]
#[test]
fn slice_a_448m_journal_must_shrink_50k_interval_below_allcold_budget() {
    // Slice A: dest-be floor held interval=50000 after 81M @399546. Next dump
    // ingested 447_868_337. 313M TeeScan returned in 19 min; 448M was still
    // grinding at the 20 min disk stop. Shrink the *ceiling*, keep dest-be 10k floor.
    let d = crate::config::ibd::IbdEngineDurabilityConfig {
        checkpoint_interval: None,
        checkpoint_min_interval: 500,
        checkpoint_max_interval: 50_000,
        checkpoint_target_secs: 60,
        muhash_persist_interval: 200,
    };
    let adaptive = adaptive_checkpoint_interval(81_263_724, 1252.0, 19.2, &d);
    assert_eq!(
        adaptive, 50_000,
        "HIGH_UTXO + 21 min tee still *ceilings* at 50k"
    );
    let sched = checkpoint_schedule_interval(adaptive, 50_000, 81_263_724);
    assert_eq!(
        sched, 50_000,
        "schedule step was the dest-be HIGH_UTXO ceiling"
    );
    let floor = d.checkpoint_min_interval.max(DEST_BE_INTERVAL_FLOOR);
    assert_eq!(floor, 10_000);
    assert_eq!(
        journal_scaled_checkpoint_interval(sched, 0, floor),
        50_000,
        "empty journal must not shrink (dest-be high-UTXO path intact)"
    );
    assert_eq!(
        journal_scaled_checkpoint_interval(sched, CHECKPOINT_COMPACT_INPUT_TARGET, floor),
        50_000,
        "at the AllCold budget the 50k ceiling may hold"
    );
    let at_313m = journal_scaled_checkpoint_interval(sched, 313_222_168, floor);
    assert!(
        at_313m < 50_000 && at_313m >= floor,
        "313M (returned TeeScan) must shrink below 50k, got {at_313m}"
    );
    let at_448m = journal_scaled_checkpoint_interval(sched, 447_868_337, floor);
    assert!(
        at_448m < 50_000 && at_448m >= floor,
        "448M (Slice A hang input) must shrink below 50k, got {at_448m}"
    );
    assert!(
        at_448m <= at_313m,
        "larger journal must not lengthen the interval ({at_448m} > {at_313m})"
    );
    assert_eq!(
        journal_scaled_checkpoint_interval(sched, 2_000_000_000, floor),
        floor,
        "unbounded journal clamps to dest-be floor, not dest-bd 500"
    );
    // dest-be sit-sample collapse still blocked when journal is small.
    let iv_sit = adaptive_checkpoint_interval(1_200_000, 0.018, 5.9, &d);
    assert!(iv_sit >= 10_000);
    assert_eq!(
        journal_scaled_checkpoint_interval(iv_sit, 1_000_000, floor),
        iv_sit
    );
}

#[test]
fn checkpoint_interval_respecting_fence_does_not_schedule_below_high_water() {
    // R-376: last export 2_600_000, fence already at 2_760_000, journal 300_206_233
    // scaled the 200_000 cadence to 106_593. That slot (2_706_593) is under the
    // fence, so the exporter waited 31 min for a second step. The soonest legal
    // snapshot is the fence itself.
    let last = 2_600_000;
    let fence = 2_760_000;
    let shrunk = 106_593;
    let iv = checkpoint_interval_respecting_fence(last, shrunk, fence);
    assert_eq!(iv, fence - last);
    let cl = 2_767_249;
    let ckpt = aligned_checkpoint_height(cl, last, iv);
    assert_eq!(ckpt, fence);
    assert!(ckpt >= fence);
    // A cadence that already clears the fence stays put.
    assert_eq!(
        checkpoint_interval_respecting_fence(last, 200_000, fence),
        200_000
    );
    // No finite fence, or the fence is still at the last export: do not widen.
    assert_eq!(
        checkpoint_interval_respecting_fence(last, shrunk, 0),
        shrunk
    );
    assert_eq!(
        checkpoint_interval_respecting_fence(last, shrunk, last),
        shrunk
    );
}

#[serial_test::serial(ibd)]
#[test]
fn w173_expensive_midchain_export_keeps_sparse_interval() {
    // Live W173: TARGET_SECS=300, ~50M UTXOs, 90–208s piggyback walls, tip60~80–100.
    // Old scaler: BASE*25M/count → ~5k, duration scale never fired (175 < 300),
    // BPS min() kept ~5k → 10 full exports in ~26 min.
    let d = crate::config::ibd::IbdEngineDurabilityConfig {
        checkpoint_interval: None,
        checkpoint_min_interval: 500,
        checkpoint_max_interval: 50_000,
        checkpoint_target_secs: 300,
        muhash_persist_interval: 200,
    };
    let utxo_iv = utxo_scaled_checkpoint_interval(50_000_000, 175.0, &d);
    assert_eq!(utxo_iv, 50_000, "≥40M UTXOs → high-UTXO ceiling");
    let adaptive = adaptive_checkpoint_interval(50_000_000, 175.0, 80.0, &d);
    assert_eq!(
        adaptive, 50_000,
        "expensive export must not be undercut by BPS×target (80×300=24k)"
    );
    // Below HIGH threshold: interval grows with UTXO count (never shrinks).
    let early = utxo_scaled_checkpoint_interval(30_000_000, 100.0, &d);
    assert!(
        early >= 20_000,
        "30M UTXOs + 100s export must stay sparse, got {early}"
    );
}

#[serial_test::serial(ibd)]
#[test]
fn w175_restored_midchain_export_wall_counts_expensive() {
    // Live W174: restored last_export_wall_secs=81, utxos≈25.6M, TARGET=300.
    // Threshold was min(target,90)=90 → 81 treated cheap → BPS interval 7890.
    let d = crate::config::ibd::IbdEngineDurabilityConfig {
        checkpoint_interval: None,
        checkpoint_min_interval: 500,
        checkpoint_max_interval: 50_000,
        checkpoint_target_secs: 300,
        muhash_persist_interval: 200,
    };
    assert_eq!(export_cost_scale_threshold_secs(300), 60.0);
    let adaptive = adaptive_checkpoint_interval(25_643_324, 81.0, 26.3, &d);
    assert!(
        adaptive >= 20_000,
        "restored 81s wall must not be BPS-undercut to ~7.8k, got {adaptive}"
    );
}

#[serial_test::serial(ibd)]
#[test]
fn aligned_checkpoint_height_steps_from_last_exported() {
    // Live soak: export_h=880000, 80k global alignment missed 931k; relative 960 iv catches up.
    assert_eq!(aligned_checkpoint_height(931_000, 880_000, 80_000), 880_000);
    // 2026-12-01 true-WAN stop: 195993 blocks into a 200000 interval is still
    // the previous export. Shutdown writes 395993 instead of joining there.
    assert_eq!(
        aligned_checkpoint_height(395_993, 200_000, 200_000),
        200_000
    );
    assert_eq!(aligned_checkpoint_height(931_000, 880_000, 960), 930_880);
    assert_eq!(aligned_checkpoint_height(880_960, 880_000, 960), 880_960);
    assert_eq!(aligned_checkpoint_height(880_959, 880_000, 960), 880_000);
}

#[test]
fn pre_tip_checkpoint_target_triggers_before_phase3() {
    // Mainnet 979k IBD with 200k interval: after 800k export, schedule one pre-tip
    // checkpoint at 964k so Phase 3 only flushes ~15k blocks instead of ~179k.
    assert_eq!(
        pre_tip_checkpoint_target(979_000, 800_000, 200_000),
        Some(964_000)
    );
    // Once exported near tip (within 25k), do not trigger again.
    assert_eq!(pre_tip_checkpoint_target(979_000, 964_000, 200_000), None);
    // Small ranges or small intervals use the normal aligned schedule.
    assert_eq!(pre_tip_checkpoint_target(20_000, 0, 200_000), None);
    assert_eq!(pre_tip_checkpoint_target(979_000, 800_000, 10_000), None);
}

#[test]
fn shutdown_checkpoint_writes_the_validated_height() {
    assert_eq!(
        shutdown_checkpoint_height(395_993, 395_993, 200_000, 403_000, 0),
        Some(395_993)
    );
    // Gap replay skips block writes. A snapshot there does not match the tip.
    assert_eq!(
        shutdown_checkpoint_height(180_000, 179_000, 1, 180_000, 180_000),
        None
    );
    assert_eq!(
        shutdown_checkpoint_height(180_000, 180_000, 1, 180_000, 180_000),
        Some(180_000)
    );
    // Chain tip still at the last export: do not label a height the chain lacks.
    assert_eq!(
        shutdown_checkpoint_height(395_993, 395_993, 200_000, 200_000, 0),
        None
    );
    // Stale contiguous_length ahead of validation: label the validated height.
    assert_eq!(
        shutdown_checkpoint_height(49_716, 5_800, 0, 5_800, 0),
        Some(5_800)
    );
    assert_eq!(
        shutdown_checkpoint_height(200_000, 200_000, 200_000, 403_000, 0),
        None
    );
}

#[serial_test::serial(ibd)]
#[test]
fn shutdown_snapshot_marks_the_engine_dirty_so_the_next_open_reseeds() {
    let dir = tempfile::tempdir().expect("tempdir");
    let data = dir.path().join("mainnet");
    std::fs::create_dir_all(data.join("ibd_engine")).expect("engine dir");
    // SAFETY: serial(ibd) keeps this env change off other tests; restored before exit.
    let previous = std::env::var("BLVM_IBD_ENGINE_PATH").ok();
    unsafe {
        std::env::remove_var("BLVM_IBD_ENGINE_PATH");
    }
    mark_engine_for_reseed_after_shutdown_snapshot(Some(&data));
    let engine = crate::config::ibd::ibd_engine_path(Some(&data));
    let dirty = crate::storage::ibd_engine::engine_dirty_flag_path(&engine);
    assert!(
        dirty.is_file(),
        "shutdown snapshot must leave .dirty so the next open re-seeds"
    );
    unsafe {
        match previous {
            Some(value) => std::env::set_var("BLVM_IBD_ENGINE_PATH", value),
            None => std::env::remove_var("BLVM_IBD_ENGINE_PATH"),
        }
    }
}

#[test]
fn gc_fence_before_validation_is_the_next_checkpoint_not_max() {
    // 2026-11-18 signet: first export labeled 200000 after the engine had
    // already validated 200562. The fence was still i32::MAX, so those spends
    // were discarded before the snapshot.
    assert_eq!(gc_fence_before_validation(0, 200_000), 200_000);
    assert_ne!(gc_fence_before_validation(0, 200_000), i32::MAX);
    // Resume from that export must protect the following interval, not the
    // one already on disk.
    assert_eq!(gc_fence_before_validation(200_000, 200_000), 400_000);
    assert_eq!(gc_fence_before_validation(200_000, 0), 200_000);
}

#[serial_test::serial(ibd)]
#[test]
fn dest_x_vs_persist_180k_export_alignment() {
    // dest-bf…bl: last_exported on the 10k grid after schedule clamp. Catch-up
    // from 110000 at cl=180000 is exactly 180000 (dest-bf first in-band export).
    assert_eq!(aligned_checkpoint_height(180_000, 110_000, 10_000), 180_000);
    assert_eq!(aligned_checkpoint_height(179_999, 110_000, 10_000), 170_000);
    // dest-x: last_exported=30336, live interval 3465 (pre-clamp). Catch-up at
    // cl=180k is 179331, not 180000. First export after the skip was
    // 213981 = 30336 + 53×3465 at engine_height=215563.
    assert_eq!(aligned_checkpoint_height(180_000, 30_336, 3_465), 179_331);
    assert_eq!(aligned_checkpoint_height(215_563, 30_336, 3_465), 213_981);
    // dest-bd offset 10k grid missed 180000 (next 185840). Local max ts 164.
    assert_eq!(aligned_checkpoint_height(180_000, 175_840, 10_000), 175_840);
    assert_eq!(aligned_checkpoint_height(185_840, 175_840, 10_000), 185_840);
}

#[serial_test::serial(ibd)]
#[test]
fn dest_x_burst_bps_defers_export_dest_bi_197_does_not() {
    // dest-x 180–200k ts 247 and dest-bc 741: 30s EMA stays in the burst bin.
    // dest-x 180k IBD print 164.5 is a 1k window; the gate is the EMA.
    assert!(checkpoint_export_defer_for_burst_bps(247.0));
    assert!(checkpoint_export_defer_for_burst_bps(556.0));
    assert!(checkpoint_export_defer_for_burst_bps(200.1));
    assert!(!checkpoint_export_defer_for_burst_bps(200.0));
    // dest-bi @180000 logged bps=197.3 (just under); dest-bf logged 29.6.
    assert!(!checkpoint_export_defer_for_burst_bps(197.3));
    assert!(!checkpoint_export_defer_for_burst_bps(29.6));
}

#[serial_test::serial(ibd)]
#[test]
fn dest_bl_180k_sit_must_not_clear_w75_burst_ema() {
    // dest-bl 178k inst 541 then sit 29.2 used to release 180000. Burst EMA
    // must survive the sit so W75 keeps deferring — dest-x 180–200k
    // export_on=0. dest-bi 197.3 is a real leave-burst and still replaces.
    assert_eq!(aligned_checkpoint_height(180_126, 170_000, 10_000), 180_000);
    assert_eq!(adopt_checkpoint_bps_sample(541.6, 29.2), 541.6);
    assert!(checkpoint_export_defer_for_burst_bps(
        adopt_checkpoint_bps_sample(541.6, 29.2)
    ));
    assert_eq!(adopt_checkpoint_bps_sample(387.0, 29.6), 387.0);
    assert!(checkpoint_export_defer_for_burst_bps(
        adopt_checkpoint_bps_sample(387.0, 29.6)
    ));
    assert_eq!(adopt_checkpoint_bps_sample(247.0, 197.3), 197.3);
    assert!(!checkpoint_export_defer_for_burst_bps(
        adopt_checkpoint_bps_sample(247.0, 197.3)
    ));
}

#[serial_test::serial(ibd)]
#[test]
fn apply4_sit_21_8_must_not_clear_w75_burst_ema() {
    // Apply 4: IBD 190000 → export 130s, engine_height=191859, bps=21.8.
    // 181–190k 10k-print was 192; W75 only stays on if the 30s EMA is >200
    // (do not change checkpoint_export_defer_for_burst_bps). Sit 21.8 must
    // not replace that burst EMA — dump on covering=0 was the leak.
    assert_eq!(adopt_checkpoint_bps_sample(247.0, 21.8), 247.0);
    assert!(checkpoint_export_defer_for_burst_bps(
        adopt_checkpoint_bps_sample(247.0, 21.8)
    ));
    // Apply 5 prev ~73 is not burst: sit 20.4 still adopted, dump proceeds.
    assert_eq!(adopt_checkpoint_bps_sample(73.0, 20.4), 20.4);
    assert!(!checkpoint_export_defer_for_burst_bps(
        adopt_checkpoint_bps_sample(73.0, 20.4)
    ));
}

#[serial_test::serial(ibd)]
#[test]
fn apply6_resume_must_not_count_bps_from_height_zero() {
    // Apply 6: export thread origin 0 + resume vh=180000 → first 30s sample
    // 180000/30 ≈6000, sit-keep froze W75. Arm origin at current vh.
    assert_eq!(checkpoint_bps_arm_sample_origin(0, 180_000), Some(180_000));
    assert_eq!(checkpoint_bps_arm_sample_origin(180_000, 180_500), None);
    assert_eq!(checkpoint_bps_arm_sample_origin(0, 0), None);
    let fake = 180_000.0 / 30.0;
    assert!(fake > CHECKPOINT_EXPORT_BURST_BPS);
    assert_eq!(adopt_checkpoint_bps_sample(fake, 21.8), fake);
}

#[serial_test::serial(ibd)]
#[test]
fn checkpoint_export_requires_validation_caught_up() {
    // Live 2026-07-14: CL claimed 49716 while vh was ~5800 — must not export 40000.
    assert!(!checkpoint_export_validation_caught_up(40_000, 5_800));
    assert!(!checkpoint_export_validation_caught_up(40_000, 39_999));
    assert!(checkpoint_export_validation_caught_up(40_000, 40_000));
    assert!(checkpoint_export_validation_caught_up(40_000, 48_702));
    assert!(!checkpoint_export_validation_caught_up(0, 100));
}

#[serial_test::serial(ibd)]
#[test]
fn w75_tip_gap_body_in_pipeline_requires_pending_or_feeder() {
    // Live 344348: bridge_next==tip with pending=0 must fall through to Case C.
    // W78: second arg is tip_in_feeder (bool), not feeder_len.
    assert!(!tip_gap_body_in_pipeline(false, false));
    assert!(tip_gap_body_in_pipeline(true, false));
    assert!(tip_gap_body_in_pipeline(false, true));
    assert!(tip_gap_body_in_pipeline(true, true));
}

#[serial_test::serial(ibd)]
#[test]
fn w78_feeder_len_alone_is_not_in_pipeline() {
    // Live 381335: feeder=46 / gap_missing / bridge_next>>tip — must not short-circuit.
    assert!(
        !tip_gap_body_in_pipeline(false, false),
        "occupancy without tip key must fall through to Case C / TIP_REWIND"
    );
}

#[serial_test::serial(ibd)]
#[test]
fn w79_export_gate_steady_state_ok_and_stall_defers() {
    let _tip = tip_stage::test_tip_atomics_lock();
    // Live genesis→250k: gap_missing+feeder=0 forever under W75 → zero exports.
    // Single test: shared atomics race if split across threads.
    let prev_kill = std::env::var_os("BLVM_PROC_ANON_KILL_MB");
    // SAFETY: test-only env mutation; restored below.
    unsafe {
        std::env::set_var("BLVM_PROC_ANON_KILL_MB", "999999999");
    }
    IBD_TIP_GAP_MISSING.store(true, Ordering::Relaxed);
    IBD_FEEDER_BUFFER_BLOCKS.store(0, Ordering::Relaxed);
    IBD_FEEDER_BUFFER_CAP.store(128, Ordering::Relaxed);
    IBD_VALIDATION_STALL_WALL_MS.store(0, Ordering::Relaxed);
    tip_stage::clear_tip_ahead_soft_freeze();
    tip_stage::mark_needed(9_000_001);
    assert!(
        export_start_gate_allows(),
        "healthy WAN tip crawl must allow periodic checkpoint export"
    );

    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    IBD_VALIDATION_STALL_WALL_MS.store(now_ms, Ordering::Relaxed);
    assert!(!export_start_gate_allows());
    IBD_VALIDATION_STALL_WALL_MS.store(0, Ordering::Relaxed);
    assert!(export_start_gate_allows());

    IBD_TIP_GAP_MISSING.store(false, Ordering::Relaxed);
    IBD_FEEDER_BUFFER_BLOCKS.store(64, Ordering::Relaxed);
    // SAFETY: restore prior test env.
    unsafe {
        match prev_kill {
            Some(v) => std::env::set_var("BLVM_PROC_ANON_KILL_MB", v),
            None => std::env::remove_var("BLVM_PROC_ANON_KILL_MB"),
        }
    }
}

#[serial_test::serial(ibd)]
#[test]
fn w174_export_gate_defers_on_severe_tip_holes() {
    let _tip = tip_stage::test_tip_atomics_lock();
    let prev_kill = std::env::var_os("BLVM_PROC_ANON_KILL_MB");
    unsafe {
        std::env::set_var("BLVM_PROC_ANON_KILL_MB", "999999999");
    }
    IBD_VALIDATION_STALL_WALL_MS.store(0, Ordering::Relaxed);
    tip_stage::clear_tip_ahead_soft_freeze();
    tip_stage::mark_needed(9_000_002);
    // Fresh mark_needed → awaiting≈0 so W176 awaiting≥5 path stays off.
    IBD_TIP_GAP_MISSING.store(true, Ordering::Relaxed);
    IBD_TIP_BRIDGE_HOLES.store(15, Ordering::Relaxed);
    assert!(
        export_start_gate_allows(),
        "holes=15 must still allow export (W176 threshold 16)"
    );
    IBD_TIP_BRIDGE_HOLES.store(16, Ordering::Relaxed);
    assert!(
        !export_start_gate_allows(),
        "holes≥16 + gap_missing must defer export (W176; was 32)"
    );
    IBD_TIP_GAP_MISSING.store(false, Ordering::Relaxed);
    assert!(
        export_start_gate_allows(),
        "holes alone without gap_missing must not defer"
    );
    IBD_TIP_BRIDGE_HOLES.store(0, Ordering::Relaxed);
    unsafe {
        match prev_kill {
            Some(v) => std::env::set_var("BLVM_PROC_ANON_KILL_MB", v),
            None => std::env::remove_var("BLVM_PROC_ANON_KILL_MB"),
        }
    }
}

#[serial_test::serial(ibd)]
#[test]
fn w176_export_gate_defers_when_tip_already_awaiting() {
    let _tip = tip_stage::test_tip_atomics_lock();
    let prev_kill = std::env::var_os("BLVM_PROC_ANON_KILL_MB");
    unsafe {
        std::env::set_var("BLVM_PROC_ANON_KILL_MB", "999999999");
    }
    IBD_VALIDATION_STALL_WALL_MS.store(0, Ordering::Relaxed);
    tip_stage::clear_tip_ahead_soft_freeze();
    tip_stage::mark_needed(9_000_003);
    tip_stage::test_backdate_awaiting_ms(6_000);
    IBD_TIP_GAP_MISSING.store(true, Ordering::Relaxed);
    IBD_TIP_BRIDGE_HOLES.store(0, Ordering::Relaxed);
    assert!(
        !export_start_gate_allows(),
        "gap_missing + awaiting≥5s must defer export (W176)"
    );
    // Body landed → late-body freeze clears; gap_missing false → awaiting gate off.
    tip_stage::mark_body(9_000_003);
    IBD_TIP_GAP_MISSING.store(false, Ordering::Relaxed);
    assert!(
        export_start_gate_allows(),
        "healthy tip (body landed, no gap) must allow export"
    );
    tip_stage::mark_needed(0);
    unsafe {
        match prev_kill {
            Some(v) => std::env::set_var("BLVM_PROC_ANON_KILL_MB", v),
            None => std::env::remove_var("BLVM_PROC_ANON_KILL_MB"),
        }
    }
}

#[serial_test::serial(ibd)]
#[test]
fn w177_export_gate_defers_during_local_body_ahead() {
    let _tip = tip_stage::test_tip_atomics_lock();
    let prev_kill = std::env::var_os("BLVM_PROC_ANON_KILL_MB");
    unsafe {
        std::env::set_var("BLVM_PROC_ANON_KILL_MB", "999999999");
    }
    IBD_VALIDATION_STALL_WALL_MS.store(0, Ordering::Relaxed);
    tip_stage::clear_tip_ahead_soft_freeze();
    IBD_TIP_GAP_MISSING.store(false, Ordering::Relaxed);
    IBD_TIP_BRIDGE_HOLES.store(0, Ordering::Relaxed);
    IBD_LOCAL_BODY_AHEAD.store(true, Ordering::Relaxed);
    assert!(
        !export_start_gate_allows(),
        "local body ahead must defer export (W177 soft-resume)"
    );
    IBD_LOCAL_BODY_AHEAD.store(false, Ordering::Relaxed);
    assert!(
        export_start_gate_allows(),
        "past body tip must allow export when tip healthy"
    );
    unsafe {
        match prev_kill {
            Some(v) => std::env::set_var("BLVM_PROC_ANON_KILL_MB", v),
            None => std::env::remove_var("BLVM_PROC_ANON_KILL_MB"),
        }
    }
}

#[serial_test::serial(ibd)]
#[test]
fn lag_exempt_skips_w176_when_validation_past_interval() {
    let prev_kill = std::env::var_os("BLVM_PROC_ANON_KILL_MB");
    unsafe {
        std::env::set_var("BLVM_PROC_ANON_KILL_MB", "999999999");
    }
    IBD_VALIDATION_STALL_WALL_MS.store(0, Ordering::Relaxed);
    tip_stage::clear_tip_ahead_soft_freeze();
    IBD_TIP_GAP_MISSING.store(true, Ordering::Relaxed);
    IBD_TIP_BRIDGE_HOLES.store(16, Ordering::Relaxed);
    IBD_LOCAL_BODY_AHEAD.store(false, Ordering::Relaxed);
    assert!(
        !export_start_gate_allows(),
        "W176 still defers when not lag-exempt"
    );
    assert!(
        export_start_gate_allows_at(614_973, 594_973, 20_000),
        "vh-last_exported >= interval must skip W176/stall (dest-bc 96s)"
    );
    assert!(
        !export_start_gate_allows_at(351_353, 345_853, 500),
        "collapsed 500-block interval must not LAG_EXEMPT at 5.5k lag"
    );
    assert!(
        export_start_gate_allows_at(365_853, 345_853, 500),
        "20k lag still LAG_EXEMPT when interval collapsed to 500"
    );
    IBD_TIP_GAP_MISSING.store(false, Ordering::Relaxed);
    IBD_TIP_BRIDGE_HOLES.store(0, Ordering::Relaxed);
    unsafe {
        match prev_kill {
            Some(v) => std::env::set_var("BLVM_PROC_ANON_KILL_MB", v),
            None => std::env::remove_var("BLVM_PROC_ANON_KILL_MB"),
        }
    }
}

#[serial_test::serial(ibd)]
#[test]
fn lag_exempt_overrides_critical_pressure() {
    let prev_kill = std::env::var_os("BLVM_PROC_ANON_KILL_MB");
    let prev_force = std::env::var_os("BLVM_IBD_FORCE_PRESSURE");
    unsafe {
        std::env::set_var("BLVM_PROC_ANON_KILL_MB", "999999999");
        std::env::remove_var("BLVM_IBD_FORCE_PRESSURE");
    }
    IBD_VALIDATION_STALL_WALL_MS.store(0, Ordering::Relaxed);
    tip_stage::clear_tip_ahead_soft_freeze();
    IBD_TIP_GAP_MISSING.store(false, Ordering::Relaxed);
    IBD_TIP_BRIDGE_HOLES.store(0, Ordering::Relaxed);
    IBD_LOCAL_BODY_AHEAD.store(false, Ordering::Relaxed);
    memory::publish_ibd_pressure(memory::PressureLevel::Critical);
    assert!(
        !export_start_gate_allows_at(10_000, 0, 10_000),
        "Critical must still refuse when lag is below LAG_EXEMPT_MIN"
    );
    assert!(
        export_start_gate_allows_at(25_000, 0, 10_000),
        "LAG_EXEMPT must start an export even when pressure is Critical"
    );
    memory::publish_ibd_pressure(memory::PressureLevel::None);
    unsafe {
        match prev_kill {
            Some(v) => std::env::set_var("BLVM_PROC_ANON_KILL_MB", v),
            None => std::env::remove_var("BLVM_PROC_ANON_KILL_MB"),
        }
        match prev_force {
            Some(v) => std::env::set_var("BLVM_IBD_FORCE_PRESSURE", v),
            None => std::env::remove_var("BLVM_IBD_FORCE_PRESSURE"),
        }
    }
}

#[serial_test::serial(ibd)]
#[test]
fn ibd_block_flush_opts_default_enables_parallel_serialize() {
    let opts = IbdBlockFlushOpts::default();
    assert!(opts.parallel_serialize);
    assert!(!opts.log_progress);
}

#[serial_test::serial(ibd)]
#[test]
fn ibd_block_flush_opts_shutdown_sync_is_serial_with_progress() {
    let opts = IbdBlockFlushOpts::shutdown_sync();
    assert!(!opts.parallel_serialize);
    assert!(opts.log_progress);
}

#[serial_test::serial(ibd)]
#[test]
fn test_parallel_ibd_config_default() {
    let config = ParallelIBDConfig::default();
    assert!(config.num_workers > 0);
    // chunk_size: 128 default, or BLVM_IBD_CHUNK_SIZE (16-2000) if set
    assert!(
        config.chunk_size >= 16 && config.chunk_size <= 2000,
        "chunk_size={}",
        config.chunk_size
    );
    assert_eq!(config.max_concurrent_per_peer, 64);
}

#[serial_test::serial(ibd)]
#[test]
fn empty_blvm_ibd_peers_env_allows_auto_lan() {
    with_ibd_env_cleared(|| {
        unsafe {
            std::env::set_var("BLVM_IBD_PEERS", "");
        }
        let peers = vec!["192.168.2.100:8333".to_string(), "8.8.8.8:8333".to_string()];
        let config = ParallelIBDConfig::resolve_for_session(None, 0, &peers);
        assert!(
            config.preferred_peers.is_empty(),
            "a detected LAN peer does not become an exclusive download set"
        );
    });
}

#[serial_test::serial(ibd)]
#[test]
fn wan_multi_peer_keeps_all_peers_by_default() {
    let peers = vec!["8.8.8.8:8333".to_string(), "1.1.1.1:8333".to_string()];
    let out = ParallelIBDConfig::collapse_wan_only_download_peers(peers);
    assert_eq!(out.len(), 2);
}

#[serial_test::serial(ibd)]
#[test]
fn collapse_keeps_multi_peer_when_lan_present() {
    let peers = vec!["192.168.1.1:8333".to_string(), "8.8.8.8:8333".to_string()];
    let out = ParallelIBDConfig::collapse_wan_only_download_peers(peers);
    assert_eq!(out.len(), 2);
}

#[serial_test::serial(ibd)]
#[test]
fn resolve_wan_only_keeps_parallel_mode() {
    with_ibd_env_cleared(|| {
        let peers = vec!["8.8.8.8:8333".to_string(), "1.1.1.1:8333".to_string()];
        let config = ParallelIBDConfig::resolve_for_session(None, 100_000, &peers);
        assert_eq!(config.mode, "parallel");
        assert!(config.preferred_peers.is_empty());
        assert_eq!(config.min_peers_for_ibd(), 1);
    });
}

#[serial_test::serial(ibd)]
#[test]
fn resolve_auto_prefers_lan_peers() {
    with_ibd_env_cleared(|| {
        let peers = vec!["192.168.2.100:8333".to_string(), "8.8.8.8:8333".to_string()];
        let config = ParallelIBDConfig::resolve_for_session(None, 100_000, &peers);
        assert!(
            config.preferred_peers.is_empty(),
            "a detected LAN peer stays eligible with the WAN peers"
        );
        assert_eq!(config.min_peers_for_ibd(), 1);
    });
}

#[serial_test::serial(ibd)]
#[test]
fn filter_ibd_download_peers_falls_back_when_none_connected() {
    let preferred = vec!["192.168.1.10:8333".to_string()];
    let connected = vec!["8.8.8.8:8333".to_string(), "1.1.1.1:8333".to_string()];
    let out = super::filter_ibd_download_peers(&preferred, connected.clone());
    assert_eq!(out, connected);
}

#[serial_test::serial(ibd)]
#[test]
fn filter_ibd_download_peers_falls_back_when_only_one_preferred_connected() {
    let preferred = vec![
        "66.45.230.178:8333".to_string(),
        "63.254.176.191:8333".to_string(),
    ];
    let connected = vec![
        "66.45.230.178:8333".to_string(),
        "172.105.25.248:8333".to_string(),
        "99.56.151.125:8333".to_string(),
    ];
    let out = super::filter_ibd_download_peers(&preferred, connected.clone());
    assert_eq!(out, connected);
}

#[serial_test::serial(ibd)]
#[test]
fn filter_ibd_download_peers_matches_host_without_port() {
    let preferred = vec!["192.168.1.10".to_string(), "192.168.1.11".to_string()];
    let connected = vec![
        "192.168.1.10:8333".to_string(),
        "192.168.1.11:8333".to_string(),
        "8.8.8.8:8333".to_string(),
    ];
    let out = super::filter_ibd_download_peers(&preferred, connected);
    assert_eq!(
        out,
        vec![
            "192.168.1.10:8333".to_string(),
            "192.168.1.11:8333".to_string()
        ]
    );
}

#[serial_test::serial(ibd)]
#[test]
fn resolve_fresh_chain_keeps_parallel_mode() {
    with_ibd_env_cleared(|| {
        let peers = vec!["192.168.1.1:8333".to_string()];
        let config = ParallelIBDConfig::resolve_for_session(None, 0, &peers);
        assert_eq!(config.mode, "parallel");
    });
}

#[serial_test::serial(ibd)]
#[test]
fn test_create_chunks() {
    let config = ParallelIBDConfig {
        chunk_size: 100,
        ..Default::default()
    };
    let ibd = ParallelIBD::new(config);
    let peer_ids = vec!["peer1".to_string(), "peer2".to_string()];

    let chunks = ibd.create_chunks(0, 250, &peer_ids, None);

    // Bootstrap chunk is always ≥128 blocks so 99 and 100 are in same chunk (stall fix)
    assert_eq!(chunks.len(), 3); // 0-127, 128-227, 228-250
    assert_eq!(chunks[0].start_height, 0);
    assert_eq!(
        chunks[0].end_height, 127,
        "Bootstrap chunk must include 99 and 100"
    );
    assert_eq!(chunks[1].start_height, 128);
    assert_eq!(chunks[1].end_height, 227);
    assert_eq!(chunks[2].start_height, 228);
    assert_eq!(chunks[2].end_height, 250);

    // Note: With weighted assignment, peer selection depends on scores
    // All peers have equal score (1.0) by default, so they get equal chunks
    // Just verify all chunks have a valid peer assigned
    for chunk in &chunks {
        assert!(
            peer_ids.contains(&chunk.peer_id),
            "Chunk should be assigned to a valid peer, got: {}",
            chunk.peer_id
        );
    }
}

/// Ensures bootstrap chunk includes both block 99 and 100 — prevents stall at 99.
#[serial_test::serial(ibd)]
#[test]
fn test_bootstrap_chunk_includes_99_and_100() {
    let config = ParallelIBDConfig {
        chunk_size: 16, // Small chunk_size would normally put 99/100 in different chunks
        ..Default::default()
    };
    let ibd = ParallelIBD::new(config);
    let peer_ids = vec!["peer1".to_string()];
    let chunks = ibd.create_chunks(0, 500, &peer_ids, None);
    assert!(!chunks.is_empty(), "Must have at least one chunk");
    let bootstrap = &chunks[0];
    assert!(
        bootstrap.end_height >= 100,
        "Bootstrap chunk must include block 100 (end={})",
        bootstrap.end_height
    );
    assert!(
        bootstrap.start_height <= 99,
        "Bootstrap chunk must include block 99 (start={})",
        bootstrap.start_height
    );
}

// Regression: chunk queue must drain in height order (FIFO). Vec::pop would yield highest
// heights first and break sequential validation.

#[serial_test::serial(ibd)]
#[test]
fn test_work_queue_fifo_order_not_lifo() {
    // Queue uses VecDeque::pop_front — lowest-height chunk leaves first.

    // Simulate the work queue as created in sync_parallel
    let chunks: Vec<(u64, u64, Option<String>)> = vec![
        (0u64, 99u64, None),
        (100u64, 199u64, None),
        (200u64, 299u64, None),
        (931000u64, 931099u64, None),
    ];

    let mut work_queue: VecDeque<(u64, u64, Option<String>)> = chunks.into_iter().collect();

    // Verify FIFO order (first chunk in = first chunk out)
    let (s, e, _) = work_queue.pop_front().unwrap();
    assert_eq!((s, e), (0, 99), "First chunk should be (0, 99)");

    let (s, e, _) = work_queue.pop_front().unwrap();
    assert_eq!((s, e), (100, 199), "Second chunk should be (100, 199)");

    let (s, e, _) = work_queue.pop_front().unwrap();
    assert_eq!((s, e), (200, 299), "Third chunk should be (200, 299)");

    let (s, e, _) = work_queue.pop_front().unwrap();
    assert_eq!(
        (s, e),
        (931000, 931099),
        "Fourth chunk should be the high-height chunk"
    );
}

#[serial_test::serial(ibd)]
#[test]
fn test_vec_pop_is_lifo_bug() {
    // Vec::pop takes from the end — wrong order if used as a download work queue.

    let mut vec_queue: Vec<(u64, u64)> = vec![(0, 99), (100, 199), (200, 299)];

    let popped = vec_queue.pop().unwrap();
    assert_eq!(
        popped,
        (200, 299),
        "Vec::pop() returns LAST element (LIFO behavior)"
    );
}

#[serial_test::serial(ibd)]
#[test]
fn test_vecdeque_pop_front_is_fifo_correct() {
    let mut deque_queue: VecDeque<(u64, u64, Option<String>)> =
        VecDeque::from(vec![(0, 99, None), (100, 199, None), (200, 299, None)]);

    let (s, e, _) = deque_queue.pop_front().unwrap();
    assert_eq!(
        (s, e),
        (0, 99),
        "VecDeque::pop_front() returns FIRST element (FIFO behavior)"
    );
}

#[serial_test::serial(ibd)]
#[test]
fn test_failed_chunk_requeue_excludes_failing_peer() {
    // Verify that failed chunks are re-queued with exclude_peer so a DIFFERENT peer retries.
    // Same peer retrying would likely fail again (e.g. disconnected).

    let mut work_queue: VecDeque<(u64, u64, Option<String>)> =
        VecDeque::from(vec![(100, 199, None), (200, 299, None)]);

    // Simulate peer "flaky:8333" failing chunk 0-99 - re-queue with exclude
    work_queue.push_front((0, 99, Some("flaky:8333".to_string())));

    let (start, end, exclude) = work_queue.pop_front().unwrap();
    assert_eq!((start, end), (0, 99));
    assert_eq!(exclude.as_deref(), Some("flaky:8333"));
    // Worker for flaky:8333 would skip this; worker for other peer would take it
}

// ============================================================
// Chunk Creation Order Tests
// ============================================================

#[serial_test::serial(ibd)]
#[test]
fn test_chunks_created_in_ascending_height_order() {
    let config = ParallelIBDConfig {
        chunk_size: 1000,
        ..Default::default()
    };
    let ibd = ParallelIBD::new(config);
    let peer_ids = vec!["peer1".to_string()];

    let chunks = ibd.create_chunks(0, 10000, &peer_ids, None);

    // Verify chunks are in ascending order
    for i in 1..chunks.len() {
        assert!(
            chunks[i].start_height > chunks[i - 1].start_height,
            "Chunk {} start ({}) should be > chunk {} start ({})",
            i,
            chunks[i].start_height,
            i - 1,
            chunks[i - 1].start_height
        );
        assert!(
            chunks[i].start_height == chunks[i - 1].end_height + 1,
            "Chunk {} start ({}) should immediately follow chunk {} end ({})",
            i,
            chunks[i].start_height,
            i - 1,
            chunks[i - 1].end_height
        );
    }

    // First chunk must start at 0
    assert_eq!(
        chunks[0].start_height, 0,
        "First chunk must start at height 0"
    );
}

#[serial_test::serial(ibd)]
#[test]
fn test_create_chunks_covers_full_range() {
    let config = ParallelIBDConfig {
        chunk_size: 500,
        ..Default::default()
    };
    let ibd = ParallelIBD::new(config);
    let peer_ids = vec!["peer1".to_string(), "peer2".to_string()];

    let start = 0u64;
    let end = 935000u64; // Approximate mainnet height
    let chunks = ibd.create_chunks(start, end, &peer_ids, None);

    // First chunk starts at start
    assert_eq!(chunks.first().unwrap().start_height, start);

    // Last chunk ends at or after end
    assert!(chunks.last().unwrap().end_height >= end);

    // No gaps between chunks
    for i in 1..chunks.len() {
        assert_eq!(
            chunks[i].start_height,
            chunks[i - 1].end_height + 1,
            "Gap detected between chunk {} and {}",
            i - 1,
            i
        );
    }
}

// ============================================================
// Checkpoint Tests
// ============================================================

#[serial_test::serial(ibd)]
#[test]
fn test_mainnet_checkpoints_exist() {
    assert_ne!(
        checkpoints::MAINNET_CHECKPOINTS.len(),
        0,
        "Checkpoints should be defined"
    );
}

#[serial_test::serial(ibd)]
#[test]
fn test_mainnet_checkpoints_start_at_genesis() {
    let (height, _hash) = checkpoints::MAINNET_CHECKPOINTS[0];
    assert_eq!(
        height, 0,
        "First checkpoint should be genesis block (height 0)"
    );
}

#[serial_test::serial(ibd)]
#[test]
fn test_mainnet_checkpoints_in_ascending_order() {
    for i in 1..checkpoints::MAINNET_CHECKPOINTS.len() {
        let (prev_height, _) = checkpoints::MAINNET_CHECKPOINTS[i - 1];
        let (curr_height, _) = checkpoints::MAINNET_CHECKPOINTS[i];
        assert!(
            curr_height > prev_height,
            "Checkpoint {} (height {}) should be > checkpoint {} (height {})",
            i,
            curr_height,
            i - 1,
            prev_height
        );
    }
}

#[serial_test::serial(ibd)]
#[test]
fn test_mainnet_genesis_hash() {
    // Verify the genesis block hash is correct
    let (height, hash) = checkpoints::MAINNET_CHECKPOINTS[0];
    assert_eq!(height, 0);

    assert_eq!(
        hash,
        blvm_protocol::GENESIS_BLOCK_HASH_INTERNAL,
        "Genesis block hash should match"
    );
}

// ============================================================
// Configuration Tests
// ============================================================

#[serial_test::serial(ibd)]
#[test]
fn test_config_chunk_size_reasonable() {
    let config = ParallelIBDConfig::default();
    // 16 = Core-like minimum, 128 = default, 2000 = max (BLVM_IBD_CHUNK_SIZE override)
    assert!(
        config.chunk_size >= 16 && config.chunk_size <= 2000,
        "chunk_size={}",
        config.chunk_size
    );
}

#[serial_test::serial(ibd)]
#[test]
fn test_config_timeout_reasonable() {
    let config = ParallelIBDConfig::default();
    // Timeout should accommodate slow peers and large blocks
    assert!(
        config.download_timeout_secs >= 30,
        "Timeout too short for large blocks"
    );
    assert!(
        config.download_timeout_secs <= 300,
        "Timeout too long, will stall on dead peers"
    );
}

#[serial_test::serial(ibd)]
#[test]
fn tip_skip_advances_near_effective_end_without_1000_boundary() {
    // Live: tip stuck 957632..957804 with no %1000 in range.
    assert!(should_advance_tip_on_skip_path(957632, 957804));
    assert!(should_advance_tip_on_skip_path(957804, 957804));
    assert!(should_advance_tip_on_skip_path(957000, 957804)); // %1000
    // Far from end and not on 1000 boundary:
    assert!(!should_advance_tip_on_skip_path(900001, 957804));
    assert!(!should_advance_tip_on_skip_path(0, 100));
}

#[serial_test::serial(ibd)]
#[test]
fn tip_follow_extends_when_peer_advances() {
    assert_eq!(
        tip_follow_new_effective_end(957_850, 957_900, 957_900),
        Some(957_900)
    );
    assert_eq!(
        tip_follow_new_effective_end(957_850, 957_900, 957_870),
        Some(957_870)
    );
    assert_eq!(
        tip_follow_new_effective_end(957_900, 957_850, 957_900),
        None
    );
    assert_eq!(
        tip_follow_new_effective_end(957_850, 957_850, 957_900),
        None
    );
}

/// R-238 dump 20–30k: 5s TIP_FOLLOW_TIMEOUT while feeder=0 / FILLED_RUNWAY.
/// Coordinator must not park. dest-bc 0–10k 298 lives.
#[serial_test::serial(ibd)]
#[test]
fn r238_tip_follow_does_not_park_hungry_apply() {
    assert!(!tip_follow_may_block_coord(
        0,
        25_493,
        370_000,
        Some(370_000)
    ));
    assert!(!tip_follow_may_block_coord(
        64,
        25_493,
        370_000,
        Some(370_000)
    ));
    assert!(!tip_follow_may_block_coord(
        689,
        10_000,
        370_000,
        Some(370_000)
    ));
    assert!(!tip_follow_may_block_coord(64, 25_493, 370_000, None));
    assert!(tip_follow_may_block_coord(64, 960_000, 965_000, None));
    assert!(!tip_follow_may_block_coord(0, 960_000, 965_000, None));
}

/// R-240 freeze: last CRAWL @107124 then mute CAP, then coordinator silent.
/// Ready refresh must not call blocking `peer_addresses_for_ibd()`.
#[test]
fn r241_ready_refresh_does_not_use_blocking_peer_scan() {
    let src = super::PARALLEL_IBD_MOD_SRC;
    assert!(
        src.contains("peer_addresses_for_ibd_connected().await"),
        "coordinator ready-refresh must await connected-only scan"
    );
    let refresh = src
        .split("let refresh = async move {")
        .nth(1)
        .expect("ready-refresh future");
    let refresh = refresh
        .split("tokio::time::timeout(Duration::from_millis(250), refresh)")
        .next()
        .unwrap();
    let code: String = refresh
        .lines()
        .filter(|l| !l.trim_start().starts_with("//"))
        .collect();
    assert!(
        !code.contains("peer_addresses_for_ibd()"),
        "block_in_place peer_addresses_for_ibd inside refresh defeats 250ms timeout"
    );
}

/// R-242 freeze: covering hero RST, dispatch `Peer disconnected:` without
/// cancelling pending GetData (handshake path already did). Live path must
/// cancel + `ibd_peer_gone`.
#[test]
fn r243_dispatch_rst_cancels_pending_getdata() {
    let src = include_str!("../../network/network_message_dispatch.rs");
    let handler = src
        .split("async fn handle_peer_disconnected")
        .nth(1)
        .expect("handle_peer_disconnected");
    let handler = handler.split("#[cfg(test)]").next().unwrap();
    assert!(
        handler.contains("cancel_pending_block_requests_for_disconnected_peer"),
        "RST dispatch must drop GetData oneshots (R-242 parked 186264 on dead 3.136)"
    );
    assert!(
        handler.contains("ibd_peer_gone"),
        "RST dispatch must release assigner inflight so walk-promote cannot retitle a corpse"
    );
}

#[serial_test::serial(ibd)]
#[test]
fn emergency_drain_block_rx_admits_gap_height_only() {
    use blvm_protocol::{Block, BlockHeader};
    use std::sync::Arc;

    let (tx, mut rx) = tokio::sync::mpsc::channel(8);
    let block = crate::node::parallel_ibd::types::test_shared_block(BlockHeader::default());
    tx.try_send((100u64, Arc::clone(&block))).unwrap();
    tx.try_send((102u64, Arc::clone(&block))).unwrap();

    let mut reorder: BTreeMap<u64, SharedBlock> = BTreeMap::new();
    let mut total = 0u64;
    assert!(!emergency_drain_block_rx_for_gap(
        &mut rx,
        &mut reorder,
        101,
        16,
        64,
        &mut total,
        0,
        256
    ));
    assert_eq!(reorder.len(), 1);
    assert!(reorder.contains_key(&102));

    assert!(emergency_drain_block_rx_for_gap(
        &mut rx,
        &mut reorder,
        102,
        16,
        64,
        &mut total,
        0,
        256
    ));
    assert!(emergency_gap_admission_unblocked(&reorder, 102, 16));
}

#[serial_test::serial(ibd)]
#[test]
fn emergency_gap_admission_requires_present_height() {
    let mut reorder: BTreeMap<u64, SharedBlock> = BTreeMap::new();
    assert!(!emergency_gap_admission_unblocked(&reorder, 1, 16));
}

#[serial_test::serial(ibd)]
#[test]
fn emergency_gap_admission_requires_buffer_headroom() {
    use blvm_protocol::{Block, BlockHeader};
    use std::sync::Arc;

    let block = crate::node::parallel_ibd::types::test_shared_block(BlockHeader::default());
    let mut reorder: BTreeMap<u64, SharedBlock> = BTreeMap::new();
    for h in 1..=16u64 {
        reorder.insert(h, Arc::clone(&block));
    }
    assert!(!emergency_may_bulk_recv(&reorder, 16));
    assert!(emergency_has_gap_block(&reorder, 1));
    assert!(!emergency_gap_admission_unblocked(&reorder, 1, 16));
}

#[serial_test::serial(ibd)]
#[test]
fn insert_reorder_gap_aware_drops_far_ahead_when_gap_missing() {
    use blvm_protocol::{Block, BlockHeader};
    use std::sync::Arc;

    let block = crate::node::parallel_ibd::types::test_shared_block(BlockHeader::default());
    let mut reorder: BTreeMap<u64, SharedBlock> = BTreeMap::new();
    let next_needed = 100u64;
    let limit = 64usize;
    let window = 16u64;
    // W29: gap_missing always enforces the window (not only at half-full).
    // Near-gap heights within window are admitted.
    for h in (next_needed + 1)..=(next_needed + window) {
        assert!(insert_reorder_gap_aware(
            &mut reorder,
            h,
            Arc::clone(&block),
            next_needed,
            limit,
            window,
            0, // bridge check disabled
        ));
    }
    assert_eq!(reorder.len(), window as usize);
    // Far ahead beyond window must drop even with small buffer (W29 always-throttle).
    assert!(!insert_reorder_gap_aware(
        &mut reorder,
        next_needed + window + 1,
        Arc::clone(&block),
        next_needed,
        limit,
        window,
        0,
    ));
    // Gap height always admitted.
    assert!(insert_reorder_gap_aware(
        &mut reorder,
        next_needed,
        Arc::clone(&block),
        next_needed,
        limit,
        window,
        0,
    ));
    // Once gap present (and bridge not full), far ahead is admitted again.
    assert!(insert_reorder_gap_aware(
        &mut reorder,
        next_needed + window + 50,
        Arc::clone(&block),
        next_needed,
        limit,
        window,
        0,
    ));
}

#[serial_test::serial(ibd)]
#[test]
fn r97_reserved_far_inserts_while_gap_missing() {
    use blvm_protocol::{Block, BlockHeader};
    use std::sync::Arc;

    test_clear_lookahead_reserved();
    let block = crate::node::parallel_ibd::types::test_shared_block(BlockHeader::default());
    let mut reorder: BTreeMap<u64, SharedBlock> = BTreeMap::new();
    let next_needed = 100u64;
    let far = next_needed + 2048;
    publish_lookahead_reserved(vec![(far, far + 2047)]);
    assert!(
        insert_reorder_gap_aware(
            &mut reorder,
            far,
            Arc::clone(&block),
            next_needed,
            64,
            16,
            0,
        ),
        "reserved hole+LEAD must insert while gap_missing"
    );
    test_clear_lookahead_reserved();
    assert!(
        !insert_reorder_gap_aware(
            &mut reorder,
            far + 1,
            Arc::clone(&block),
            next_needed,
            64,
            16,
            0,
        ),
        "unreserved far must still drop"
    );
}

#[serial_test::serial(ibd)]
#[test]
fn r97_evict_skips_reserved_key() {
    use blvm_protocol::{Block, BlockHeader};
    use std::sync::Arc;

    test_clear_lookahead_reserved();
    let block = crate::node::parallel_ibd::types::test_shared_block(BlockHeader::default());
    let mut reorder: BTreeMap<u64, SharedBlock> = BTreeMap::new();
    let next_needed = 100u64;
    let window = 16u64;
    let reserved = next_needed + 50;
    publish_lookahead_reserved(vec![(reserved, reserved)]);
    for h in (next_needed + window + 1)..=(next_needed + 50) {
        reorder.insert(h, Arc::clone(&block));
    }
    let evicted = evict_reorder_gap_pressure(&mut reorder, next_needed, 64, window, 0);
    assert!(evicted > 0);
    assert!(
        reorder.contains_key(&reserved),
        "reserved key must survive evict"
    );
    test_clear_lookahead_reserved();
}

/// Phase 0b.2 request-vs-receive: throttle *new* far-ahead admit; do not
/// clear already-buffered near-gap heights, and tip (`h == next_needed`) still enqueues.
#[serial_test::serial(ibd)]
#[test]
fn admit_throttle_preserves_already_buffered_near_gap() {
    use blvm_protocol::{Block, BlockHeader};
    use std::sync::Arc;

    let block = crate::node::parallel_ibd::types::test_shared_block(BlockHeader::default());
    let mut reorder: BTreeMap<u64, SharedBlock> = BTreeMap::new();
    let next_needed = 100u64;
    let limit = 64usize;
    let window = 16u64;

    // Already-received / buffered near-gap (gap itself still missing → throttle on).
    let buffered: Vec<u64> = ((next_needed + 1)..=(next_needed + 8)).collect();
    for &h in &buffered {
        assert!(insert_reorder_gap_aware(
            &mut reorder,
            h,
            Arc::clone(&block),
            next_needed,
            limit,
            window,
            0,
        ));
    }
    assert_eq!(reorder.len(), buffered.len());

    // New far-ahead assign/admit refused under gap_missing throttle.
    assert!(!insert_reorder_gap_aware(
        &mut reorder,
        next_needed + window + 40,
        Arc::clone(&block),
        next_needed,
        limit,
        window,
        0,
    ));

    // Already-buffered heights must remain (throttle ≠ refuse already-received).
    for &h in &buffered {
        assert!(
            reorder.contains_key(&h),
            "throttle must not clear already-buffered h={h}"
        );
    }
    assert_eq!(reorder.len(), buffered.len());

    // Tip / gap height still enqueues while far-ahead is throttled.
    assert!(insert_reorder_gap_aware(
        &mut reorder,
        next_needed,
        Arc::clone(&block),
        next_needed,
        limit,
        window,
        0,
    ));
    assert!(reorder.contains_key(&next_needed));

    // Dispatch side: tip is never deferred even when WAN tip crawl + gap missing.
    assert!(
        !defer_bridge_ahead_dispatch(
            next_needed,
            next_needed,
            true, // gap_missing
            true, // next_expected_missing
            window,
            true, // wan_tip_crawl
            false,
            false,
        ),
        "tip height must still dispatch while far-ahead is deferred"
    );
    assert!(
        defer_bridge_ahead_dispatch(
            next_needed + 1,
            next_needed,
            true,
            true,
            window,
            true,
            false,
            false,
        ),
        "far-ahead deferred under tip-missing WAN crawl"
    );
}

#[serial_test::serial(ibd)]
#[test]
fn insert_reorder_gap_aware_s2b_drops_when_bridge_full_even_if_gap_present() {
    use blvm_protocol::{Block, BlockHeader};
    use std::sync::Arc;

    let block = crate::node::parallel_ibd::types::test_shared_block(BlockHeader::default());
    let mut reorder: BTreeMap<u64, SharedBlock> = BTreeMap::new();
    let next_needed = 100u64;
    let limit = 64usize;
    let window = 16u64;
    let bridge_max = 512usize;

    // Gap present in reorder.
    reorder.insert(next_needed, Arc::clone(&block));
    // Fill to half capacity with near-gap heights.
    for h in (next_needed + 1)..=(next_needed + 31) {
        assert!(insert_reorder_gap_aware(
            &mut reorder,
            h,
            Arc::clone(&block),
            next_needed,
            limit,
            window,
            bridge_max,
        ));
    }
    assert!(reorder.len() >= limit / 2);

    // Simulate bridge at cap (S2b).
    memory::BRIDGE_PENDING_COUNT.store(bridge_max as u64, Ordering::Relaxed);
    assert!(
        !insert_reorder_gap_aware(
            &mut reorder,
            next_needed + window + 1,
            Arc::clone(&block),
            next_needed,
            limit,
            window,
            bridge_max,
        ),
        "S2b: far-ahead must drop when bridge is full even if gap is present"
    );
    // Gap height still admitted.
    assert!(insert_reorder_gap_aware(
        &mut reorder,
        next_needed,
        Arc::clone(&block),
        next_needed,
        limit,
        window,
        bridge_max,
    ));
    // Near-window still admitted.
    assert!(insert_reorder_gap_aware(
        &mut reorder,
        next_needed + window,
        Arc::clone(&block),
        next_needed,
        limit,
        window,
        bridge_max,
    ));
    memory::BRIDGE_PENDING_COUNT.store(0, Ordering::Relaxed);
}

#[serial_test::serial(ibd)]
#[test]
fn emergency_drain_s2a_uses_coordinator_admit_limit() {
    use blvm_protocol::{Block, BlockHeader};
    use std::sync::Arc;

    let block = crate::node::parallel_ibd::types::test_shared_block(BlockHeader::default());
    let mut reorder: BTreeMap<u64, SharedBlock> = BTreeMap::new();
    let next_needed = 100u64;
    for h in 101..=120u64 {
        reorder.insert(h, Arc::clone(&block));
    }
    assert_eq!(reorder.len(), 20);

    let (tx, mut rx) = tokio::sync::mpsc::channel(4);
    tx.try_send((200u64, Arc::clone(&block))).unwrap();

    let mut total = 0u64;
    // len=20 < half(32) of coordinator admit_limit=64 — far-ahead must admit.
    emergency_drain_block_rx_for_gap(
        &mut rx,
        &mut reorder,
        next_needed,
        16,
        64,
        &mut total,
        0,
        256,
    );
    assert!(
        reorder.contains_key(&200),
        "S2a: far-ahead should admit when reorder is below half of coordinator limit"
    );
}

#[serial_test::serial(ibd)]
#[test]
fn evict_reorder_gap_pressure_prunes_stale_and_far_ahead() {
    use blvm_protocol::{Block, BlockHeader};
    use std::sync::Arc;

    let block = crate::node::parallel_ibd::types::test_shared_block(BlockHeader::default());
    let mut reorder: BTreeMap<u64, SharedBlock> = BTreeMap::new();
    let next_needed = 100u64;
    let limit = 64usize;
    let window = 16u64;

    reorder.insert(90, Arc::clone(&block));
    for h in (next_needed + 1)..=(next_needed + 32) {
        reorder.insert(h, Arc::clone(&block));
    }
    for h in (next_needed + window + 1)..=(next_needed + 50) {
        reorder.insert(h, Arc::clone(&block));
    }
    assert!(reorder.len() >= limit / 2);
    assert!(reorder.contains_key(&90));
    assert!(!reorder.contains_key(&next_needed));

    let evicted = evict_reorder_gap_pressure(&mut reorder, next_needed, limit, window, 0);
    assert!(evicted > 0);
    assert!(
        !reorder.contains_key(&90),
        "stale heights below next_needed pruned"
    );
    assert!(
        !reorder.contains_key(&(next_needed + 50)),
        "far-ahead beyond window evicted"
    );
    assert!(
        reorder.contains_key(&(next_needed + window)),
        "near-window heights preserved"
    );
    assert!(reorder.len() < limit / 2 + window as usize + 1);
}

#[serial_test::serial(ibd)]
#[test]
fn evict_reorder_s2e_deeper_target_when_bridge_full() {
    use blvm_protocol::{Block, BlockHeader};
    use std::sync::Arc;

    let block = crate::node::parallel_ibd::types::test_shared_block(BlockHeader::default());
    let mut reorder: BTreeMap<u64, SharedBlock> = BTreeMap::new();
    let next_needed = 100u64;
    let limit = 2000usize;
    let window = 256u64;
    // Gap present so W29 gap-missing eviction does not fire — isolate S2e bridge_full path.
    reorder.insert(next_needed, Arc::clone(&block));
    // Fill to the old pressure_target (half-64 = 936) with far-ahead heights.
    for h in (next_needed + window + 1)..(next_needed + window + 1 + 936) {
        reorder.insert(h, Arc::clone(&block));
    }
    assert_eq!(reorder.len(), 937);
    // Without bridge_full: at pressure_target → no eviction (gap present).
    assert_eq!(
        evict_reorder_gap_pressure(&mut reorder, next_needed, limit, window, 0),
        0,
        "at half-64 with bridge empty + gap present: no-op"
    );
    // S2e: simulate bridge at cap → deeper target (half/4 = 500).
    memory::BRIDGE_PENDING_COUNT.store(512, Ordering::Relaxed);
    let evicted = evict_reorder_gap_pressure(&mut reorder, next_needed, limit, window, 512);
    memory::BRIDGE_PENDING_COUNT.store(0, Ordering::Relaxed);
    assert!(
        evicted >= 1,
        "S2e must evict when bridge_full even at old pressure_target (evicted={evicted})"
    );
    assert!(
        reorder.len() < 937,
        "reorder must shrink below 937 under bridge_full"
    );
}

#[serial_test::serial(ibd)]
#[test]
fn w29_evict_reorder_to_window_when_gap_missing() {
    use blvm_protocol::{Block, BlockHeader};
    use std::sync::Arc;

    let block = crate::node::parallel_ibd::types::test_shared_block(BlockHeader::default());
    let mut reorder: BTreeMap<u64, SharedBlock> = BTreeMap::new();
    let next_needed = 100u64;
    let window = 64u64;
    // Tip missing; fill far ahead past window (live W28d signature).
    for h in (next_needed + 1)..=(next_needed + 270) {
        reorder.insert(h, Arc::clone(&block));
    }
    assert_eq!(reorder.len(), 270);
    let mut total = 0usize;
    for _ in 0..16 {
        let n = evict_reorder_gap_pressure(&mut reorder, next_needed, 2000, window, 0);
        if n == 0 {
            break;
        }
        total += n;
    }
    assert!(total > 0, "W29 must evict far-ahead while gap_missing");
    let ceiling = next_needed + window;
    assert!(
        reorder.keys().next_back().copied().unwrap_or(0) <= ceiling
            || reorder.len() <= (window as usize) + 8,
        "reorder must shrink toward window (len={}, max={:?})",
        reorder.len(),
        reorder.keys().next_back()
    );
}

#[serial_test::serial(ibd)]
#[test]
fn evict_reorder_gap_pressure_noop_when_gap_present_and_bridge_empty() {
    use blvm_protocol::{Block, BlockHeader};
    use std::sync::Arc;

    let block = crate::node::parallel_ibd::types::test_shared_block(BlockHeader::default());
    let mut reorder: BTreeMap<u64, SharedBlock> = BTreeMap::new();
    let next_needed = 100u64;
    reorder.insert(next_needed, Arc::clone(&block));
    for h in 150..=200u64 {
        reorder.insert(h, Arc::clone(&block));
    }
    let before = reorder.len();
    let evicted = evict_reorder_gap_pressure(&mut reorder, next_needed, 64, 16, 0);
    assert_eq!(evicted, 0);
    assert_eq!(reorder.len(), before);
}

#[serial_test::serial(ibd)]
#[test]
fn defer_bridge_ahead_dispatch_blocks_far_ahead_when_gap_missing() {
    let next = 100u64;
    let window = 16u64;
    assert!(!defer_bridge_ahead_dispatch(
        next, next, true, false, window, false, false, false
    ));
    assert!(defer_bridge_ahead_dispatch(
        next + window + 1,
        next,
        true,
        false,
        window,
        false,
        false,
        false
    ));
    assert!(!defer_bridge_ahead_dispatch(
        next + window + 1,
        next,
        false,
        false,
        window,
        false,
        false,
        false
    ));
}

#[serial_test::serial(ibd)]
#[test]
fn r376_bridge_cursor_dispatches_when_atomic_tip_already_taken() {
    let _lock = tip_stage::test_tip_atomics_lock();
    tip_stage::test_reset_tip_stage();
    // Resume9 12:30Z: atomic tip 2861698 already in the pipeline, bridge cursor
    // 2861731 sitting in reorder, W58 deferring it, validators idle.
    let next = 2_861_698u64;
    let cursor = 2_861_731u64;
    assert!(
        defer_bridge_ahead_dispatch(cursor, next, true, true, 192, true, false, false),
        "W58 still defers the cursor; the allow is a separate gate"
    );
    assert!(!bridge_cursor_dispatch_allowed(cursor, next, Some(cursor)));
    tip_stage::mark_taken_from_feeder(next);
    assert!(bridge_cursor_dispatch_allowed(cursor, next, Some(cursor)));
    assert!(
        !bridge_cursor_dispatch_allowed(cursor + 1, next, Some(cursor)),
        "only the cursor height, not the frontier past it"
    );
    let mut dispatched = rustc_hash::FxHashSet::default();
    dispatched.insert(cursor);
    release_cursor_stuck_in_reorder(&mut dispatched, true, Some(cursor), false, false);
    assert!(!dispatched.contains(&cursor));
    dispatched.insert(cursor);
    release_cursor_stuck_in_reorder(&mut dispatched, true, Some(cursor), true, false);
    assert!(
        dispatched.contains(&cursor),
        "feeder already has the cursor; leave the mark"
    );
    tip_stage::test_reset_tip_stage();
}

#[serial_test::serial(ibd)]
#[test]
fn defer_bridge_ahead_dispatch_tight_band_when_next_expected_missing() {
    let next = 100u64;
    let window = 256u64;
    // Gap height always allowed.
    assert!(!defer_bridge_ahead_dispatch(
        next, next, false, true, window, false, false, false
    ));
    // Inside tight band (≤64) still allowed.
    assert!(!defer_bridge_ahead_dispatch(
        next + 32,
        next,
        false,
        true,
        window,
        false,
        false,
        false
    ));
    // Past tight band deferred even if reorder has the gap.
    assert!(defer_bridge_ahead_dispatch(
        next + 65,
        next,
        false,
        true,
        window,
        false,
        false,
        false
    ));
}

#[serial_test::serial(ibd)]
#[test]
fn defer_bridge_ahead_w17_wan_tip_crawl_defers_all_ahead() {
    let next = 685470u64;
    let window = 256u64;
    // Tip always allowed.
    assert!(!defer_bridge_ahead_dispatch(
        next, next, true, true, window, true, false, false
    ));
    // Tip missing from reorder+bridge → defer all ahead (W17 hole-fill guard).
    assert!(defer_bridge_ahead_dispatch(
        next + 1,
        next,
        true,
        true,
        window,
        true,
        false,
        false
    ));
    assert!(defer_bridge_ahead_dispatch(
        next + 32,
        next,
        true,
        true,
        window,
        true,
        false,
        false
    ));
    // Tip present in reorder → allow contiguous band (W18), defer past band.
    assert!(!defer_bridge_ahead_dispatch(
        next + 32,
        next,
        false,
        false,
        window,
        true,
        false,
        false
    ));
    assert!(defer_bridge_ahead_dispatch(
        next + 65,
        next,
        false,
        false,
        window,
        true,
        false,
        false
    ));
    // Local / non-WAN still allows near-ahead under prior L2 rules.
    assert!(!defer_bridge_ahead_dispatch(
        next + 32,
        next,
        false,
        true,
        window,
        false,
        false,
        false
    ));
}

#[serial_test::serial(ibd)]
#[test]
fn defer_bridge_ahead_w57_never_hole_fill_when_tip_missing() {
    let next = 100u64;
    let window = 256u64;
    // W17/W57: gap + next_expected missing → defer ALL ahead (even feeder-starved).
    assert!(defer_bridge_ahead_dispatch(
        next + 32,
        next,
        true,
        true,
        window,
        true,
        false,
        false
    ));
    assert!(defer_bridge_ahead_dispatch(
        next + 32,
        next,
        true,
        true,
        window,
        true,
        true,
        false
    ));
    // Tip present in reorder (gap_missing=false) — W18 band still allows near-ahead.
    assert!(!defer_bridge_ahead_dispatch(
        next + 32,
        next,
        false,
        true,
        window,
        true,
        true,
        false
    ));
    assert!(defer_bridge_ahead_dispatch(
        next + 65,
        next,
        false,
        true,
        window,
        true,
        true,
        false
    ));
}

#[serial_test::serial(ibd)]
#[test]
fn defer_bridge_ahead_w58_bulk_still_defers_when_tip_missing() {
    let next = 60_000u64;
    let window = 256u64;
    // W58: bulk + tip nowhere → W17 (no hole-fill). Old bulk path allowed tip+32.
    assert!(defer_bridge_ahead_dispatch(
        next + 32,
        next,
        true,
        true,
        window,
        true,
        false,
        true
    ));
    assert!(defer_bridge_ahead_dispatch(
        next + 1,
        next,
        true,
        true,
        window,
        true,
        false,
        true
    ));
    // Tip itself still admitted.
    assert!(!defer_bridge_ahead_dispatch(
        next, next, true, true, window, true, false, true
    ));
    // Bulk + tip present in reorder (gap_missing=false): multi-peer tight band.
    assert!(!defer_bridge_ahead_dispatch(
        next + 32,
        next,
        false,
        true,
        window,
        true,
        false,
        true
    ));
    assert!(defer_bridge_ahead_dispatch(
        next + 65,
        next,
        false,
        true,
        window,
        true,
        false,
        true
    ));
}

/// L2b: W58 still defers reserved farm while apply is in the desert.
#[serial_test::serial(ibd)]
#[test]
fn r102_reserved_far_still_deferred_while_h_missing() {
    test_clear_lookahead_reserved();
    let next = 100u64;
    let farm_a = next + 2048;
    publish_lookahead_reserved(vec![(farm_a, farm_a + 2047)]);
    assert!(
        defer_bridge_ahead_dispatch(farm_a, next, true, true, 192, true, false, true),
        "H missing: reserved hole+LEAD must still W58"
    );
    assert!(
        defer_bridge_ahead_dispatch(farm_a + 1, next, true, true, 192, true, false, true),
        "H missing: rest of reserved stripe still W58"
    );
    test_clear_lookahead_reserved();
}

/// L2b: apply inside held stripe — emit the rest of that stripe (W58 would re-arm).
#[serial_test::serial(ibd)]
#[test]
fn r102_same_stripe_not_deferred_after_first_height_leaves() {
    test_clear_lookahead_reserved();
    let s = 10_241u64;
    let e = 12_288u64;
    publish_lookahead_reserved(vec![(s, e)]);
    // R-101: after s leaves reorder, gap_missing && next_expected_missing.
    assert!(
        !defer_bridge_ahead_dispatch(s + 1, s, true, true, 192, true, false, true),
        "same stripe after tip leaves reorder"
    );
    assert!(
        !defer_bridge_ahead_dispatch(e, s, true, true, 192, true, false, true),
        "same stripe end"
    );
    test_clear_lookahead_reserved();
}

/// L2b: farm B at +LEAD stays W58 while apply is in A.
#[serial_test::serial(ibd)]
#[test]
fn r102_other_reserved_stripe_still_deferred() {
    test_clear_lookahead_reserved();
    let a_s = 10_241u64;
    let a_e = 12_288u64;
    let b_s = a_s + 2048;
    let b_e = b_s + 2047;
    publish_lookahead_reserved(vec![(a_s, a_e), (b_s, b_e)]);
    assert!(
        !defer_bridge_ahead_dispatch(a_e, a_s, true, true, 192, true, false, true),
        "stripe A must emit"
    );
    assert!(
        defer_bridge_ahead_dispatch(b_s, a_s, true, true, 192, true, false, true),
        "stripe B at +LEAD must stay W58"
    );
    assert!(
        defer_bridge_ahead_dispatch(b_s + 64, a_s, true, true, 192, true, false, true),
        "stripe B interior must stay W58"
    );
    test_clear_lookahead_reserved();
}

/// L2b: unreserved far still W58 (HASH_FETCH unset).
#[serial_test::serial(ibd)]
#[test]
fn r102_unreserved_far_still_deferred() {
    test_clear_lookahead_reserved();
    let next = 100u64;
    assert!(
        defer_bridge_ahead_dispatch(next + 8192, next, true, true, 192, true, false, true),
        "unreserved hole+LEAD still W58"
    );
}

#[serial_test::serial(ibd)]
#[test]
fn wan_bulk_catchup_threshold() {
    assert!(!wan_bulk_catchup(0, 60_000));
    assert!(!wan_bulk_catchup(60_100, 60_000)); // only 100 ahead
    assert!(wan_bulk_catchup(70_000, 60_000)); // ≥2048
    assert!(wan_bulk_catchup(900_000, 60_000));
}

#[serial_test::serial(ibd)]
#[test]
fn r305_wide_runway_default_off_clamps_tip_gap_at_2048() {
    unsafe {
        std::env::remove_var("BLVM_IBD_WIDE_RUNWAY");
        std::env::set_var("BLVM_IBD_WAN_BULK_TIP_GAP_AHEAD", "8192");
        assert!(!wide_runway_enabled(), "WIDE_RUNWAY unset must stay off");
        assert_eq!(
            wan_bulk_tip_gap_ahead_cap(),
            2048,
            "R-305: without WIDE_RUNWAY, 8192 env still clamps at today's 2048"
        );
        std::env::remove_var("BLVM_IBD_WAN_BULK_TIP_GAP_AHEAD");
        assert_eq!(
            wan_bulk_tip_gap_ahead_cap(),
            wan_tip_gap_ahead_cap(),
            "unset GAP env still follows tip-gap default"
        );
    }
}

#[serial_test::serial(ibd)]
#[test]
fn r305_wide_runway_on_allows_8192() {
    unsafe {
        std::env::set_var("BLVM_IBD_WIDE_RUNWAY", "1");
        std::env::set_var("BLVM_IBD_WAN_BULK_TIP_GAP_AHEAD", "8192");
        assert!(wide_runway_enabled());
        assert_eq!(
            wan_bulk_tip_gap_ahead_cap(),
            8192,
            "R-305: WIDE_RUNWAY + GAP=8192 must match RUNWAY_SPAN"
        );
        std::env::remove_var("BLVM_IBD_WIDE_RUNWAY");
        std::env::remove_var("BLVM_IBD_WAN_BULK_TIP_GAP_AHEAD");
    }
}

#[serial_test::serial(ibd)]
#[test]
fn bulk_empty_feeder_keeps_the_bulk_ahead_cap() {
    // Non-bulk tip crawl stays on the 256 window. Bulk (headers ≥2048 ahead)
    // keeps wan_bulk_ahead_cap: R-382 clamped 2048→256 for the whole sync
    // because the feeder was empty, and 1–120k was 151s.
    unsafe {
        std::env::remove_var("BLVM_IBD_WIDE_RUNWAY");
        std::env::remove_var("BLVM_IBD_WAN_BULK_TIP_GAP_AHEAD");
        std::env::remove_var("BLVM_IBD_TIP_ADMIT_TIGHT");
    }
    let (kind, cap) = wan_ahead_policy(true, true, true, 2);
    assert_eq!(kind, "wan_bulk_gap");
    assert_eq!(cap, wan_bulk_ahead_cap());
    assert!(
        cap > wan_tip_gap_ahead_cap(),
        "bulk + empty feeder is wider than the 256 tip window"
    );
    let (kind2, cap2) = wan_ahead_policy(false, true, true, 2);
    assert_eq!(kind2, "wan_tip");
    assert_eq!(cap2, wan_bulk_tip_gap_ahead_cap());
    let (kind3, cap3) = wan_ahead_policy(true, false, false, 2);
    assert_eq!(kind3, "wan_bulk");
    assert_eq!(cap3, wan_bulk_ahead_cap());
}

#[serial_test::serial(ibd)]
#[test]
fn reorder_has_feeder_prefetch_band_detects_near_blocks() {
    use blvm_protocol::{Block, BlockHeader};
    use std::sync::Arc;

    let block = crate::node::parallel_ibd::types::test_shared_block(BlockHeader::default());
    let mut reorder: BTreeMap<u64, SharedBlock> = BTreeMap::new();
    let next = 1000u64;
    assert!(!reorder_has_feeder_prefetch_band(&reorder, next, 16));
    reorder.insert(next + 8, Arc::clone(&block));
    assert!(reorder_has_feeder_prefetch_band(&reorder, next, 16));
    reorder.clear();
    reorder.insert(next + 20, Arc::clone(&block));
    assert!(!reorder_has_feeder_prefetch_band(&reorder, next, 16));
}

#[serial_test::serial(ibd)]
#[test]
fn evict_reorder_gap_pressure_runs_when_one_below_half() {
    use blvm_protocol::{Block, BlockHeader};
    use std::sync::Arc;

    let block = crate::node::parallel_ibd::types::test_shared_block(BlockHeader::default());
    let mut reorder: BTreeMap<u64, SharedBlock> = BTreeMap::new();
    let next_needed = 526_335u64;
    let limit = 2000usize;
    let window = 256u64;
    for h in (next_needed + 1)..=(next_needed + 999) {
        reorder.insert(h, Arc::clone(&block));
    }
    assert_eq!(reorder.len(), 999);

    let evicted = evict_reorder_gap_pressure(&mut reorder, next_needed, limit, window, 512);
    assert!(
        evicted > 0,
        "must evict when reorder=999 and gap_missing under production limits"
    );
    assert!(
        reorder.len() < 999,
        "eviction must shrink below treadmill equilibrium, got {}",
        reorder.len()
    );
}

#[serial_test::serial(ibd)]
#[test]
fn evict_reorder_gap_pressure_batch_caps_at_32_per_tick() {
    use blvm_protocol::{Block, BlockHeader};
    use std::sync::Arc;

    let block = crate::node::parallel_ibd::types::test_shared_block(BlockHeader::default());
    let mut reorder: BTreeMap<u64, SharedBlock> = BTreeMap::new();
    let next_needed = 100u64;
    let limit = 128usize;
    let window = 8u64;
    for h in (next_needed + window + 1)..=(next_needed + 200) {
        reorder.insert(h, Arc::clone(&block));
    }
    let before = reorder.len();
    let evicted = evict_reorder_gap_pressure(&mut reorder, next_needed, limit, window, 0);
    assert_eq!(
        evicted, 32,
        "S2d: batch eviction capped at 32 per coordinator tick"
    );
    assert_eq!(reorder.len(), before - 32);
    assert!(reorder.len() >= limit / 2);
}

#[serial_test::serial(ibd)]
#[test]
fn w54_tip_handoff_ignores_feeder_depth_when_tip_stranded() {
    use blvm_protocol::{Block, BlockHeader};
    use rustc_hash::FxHashSet;
    use std::sync::Arc;

    let block = crate::node::parallel_ibd::types::test_shared_block(BlockHeader::default());
    let mut reorder: BTreeMap<u64, SharedBlock> = BTreeMap::new();
    let mut dispatched = FxHashSet::default();
    let next_needed = 428_344u64;
    reorder.insert(next_needed, Arc::clone(&block));

    // Pre-W54: feeder_len > 16 returned None and left tip stranded under soft-resume.
    let out = prepare_coordinator_tip_handoff(
        next_needed,
        false,
        383,
        false,
        &mut reorder,
        &mut dispatched,
        None,
        256,
        512,
        true,
        false,
    );
    assert!(
        out.is_some(),
        "W54: stranded tip must hand off with feeder=383"
    );
    assert!(!reorder.contains_key(&next_needed));
    assert!(dispatched.contains(&next_needed));

    reorder.insert(next_needed, Arc::clone(&block));
    let blocked = prepare_coordinator_tip_handoff(
        next_needed,
        false,
        0,
        false,
        &mut reorder,
        &mut dispatched,
        None,
        256,
        512,
        true,
        true, // already in feeder
    );
    assert!(
        blocked.is_none(),
        "must not re-handoff tip already in feeder"
    );
    assert!(reorder.contains_key(&next_needed));
}

/// R-289 slow-peer rotation clock. Eviction today only fires on hard failure, so the
/// peer draw taken at connect time survives the whole run: R-287 and R-288 are the
/// SAME binary `a7729c9a` and scored dump 3378 vs 907 (3.7x).
#[test]
fn r289_rotate_seeds_clock_before_it_judges_a_cold_mesh() {
    assert!(
        !should_rotate_slow_peer(1_000_000, 0, 30),
        "last_ms=0 is a cold mesh with no CRAWL window yet — seed the clock, \
         do not evict the first peer that happens to be unscored"
    );
    assert!(
        !should_rotate_slow_peer(1_029_999, 1_000_000, 30),
        "29.999s — one rotation per interval"
    );
    assert!(should_rotate_slow_peer(1_030_000, 1_000_000, 30));
    assert!(
        !should_rotate_slow_peer(9_999_999, 1_000_000, 0),
        "BLVM_IBD_PEER_ROTATE_SECS=0 is the off switch (R-273 DNA baseline arm)"
    );
}

/// R-289 evicted 13/13 at recv=0.00 mbps. Those peers were never assigned
/// (R-280 peers_conn 45.0 vs peers_inflight 13.6). Ranking the byte store
/// rotates the bench. R-290 scores only peers with ≥1 assignment in the window.
#[serial_test::serial(ibd)]
#[test]
fn r290_rotate_evicts_worst_seated_not_the_bench() {
    download::test_reset_rotate_state();
    // Seed window: three seated + one bench that already has historical bytes
    // (the R-289 0.00 mbps shape — delivered once, then never asked again).
    download::test_note_assigned("1.1.1.1:8333", 16); // sticky
    download::test_note_download_block_bytes("1.1.1.1:8333", 800_000);
    download::test_note_assigned("3.3.3.3:8333", 16); // will be slow seated
    download::test_note_download_block_bytes("3.3.3.3:8333", 800_000);
    download::test_note_assigned("4.4.4.4:8333", 16); // fast seated
    download::test_note_download_block_bytes("4.4.4.4:8333", 800_000);
    download::test_note_download_block_bytes("2.2.2.2:8333", 50_000); // bench, never assigned
    assert!(
        download::download_rotate_slowest("1.1.1.1:8333", 2).is_none(),
        "first call seeds the window; nobody is judged on a cold mesh"
    );

    // Window 2: sticky + slow + fast get more work. Bench gets ZERO assignments
    // and ZERO new bytes — the R-289 victim shape.
    download::test_note_assigned("1.1.1.1:8333", 16);
    download::test_note_download_block_bytes("1.1.1.1:8333", 800_000);
    download::test_note_assigned("3.3.3.3:8333", 16);
    download::test_note_download_block_bytes("3.3.3.3:8333", 10_000); // poor yield
    download::test_note_assigned("4.4.4.4:8333", 16);
    download::test_note_download_block_bytes("4.4.4.4:8333", 800_000);
    download::test_rotate_backdate_secs(2);

    let v =
        download::download_rotate_slowest("1.1.1.1:8333", 2).expect("three seated ≥ min_scored=2");
    assert_eq!(
        v.peer, "3.3.3.3:8333",
        "R-289 evicted 13/13 at recv=0.00 — those peers were never assigned \
         (R-280 conn 45 inflight 13.6). Victim must be the worst SEATED peer \
         (3.3.3.3 yield 10000/16), not the bench peer 2.2.2.2 (assigned=0) \
         and not sticky 1.1.1.1"
    );
    assert_eq!(
        v.seated, 3,
        "sticky+slow+fast were assigned this window; bench must not count as seated"
    );
    assert!(
        v.bench >= 1,
        "bench= peers with 0 assignment this window (2.2.2.2); got bench={}",
        v.bench
    );
    assert!(
        v.assigned >= 48,
        "assigned= total blocks given this window (3×16); got {}",
        v.assigned
    );
    assert!(
        v.recv_mbps > 0.0,
        "seated slow still delivered some bytes — recv>0 is the R-290 gate vs R-289's all-zero"
    );
}

/// min_scored now counts SEATED peers. Default 8: a 13-seat roster (R-280 inflight
/// 13.6) can meet it; 16 could not without counting the bench.
#[serial_test::serial(ibd)]
#[test]
fn r290_min_scored_counts_seated_not_connected() {
    download::test_reset_rotate_state();
    unsafe {
        std::env::remove_var("BLVM_IBD_PEER_ROTATE_MIN_SCORED");
    }
    assert_eq!(
        ibd_peer_rotate_min_scored(),
        8,
        "default 8: R-280 inflight 13.6; 16 was the connected-mesh floor that \
         forced scoring the bench (R-289 scored 40–43 against min 16)"
    );
    for i in 0..3u16 {
        let p = format!("10.0.0.{i}:8333");
        download::test_note_assigned(&p, 16);
        download::test_note_download_block_bytes(&p, 100_000);
    }
    // 30 bench peers with historical bytes, zero assignments — R-289 would have
    // scored them and met min_scored=16.
    for i in 0..30u16 {
        download::test_note_download_block_bytes(&format!("11.0.0.{i}:8333"), 1_000);
    }
    assert!(download::download_rotate_slowest("-", 8).is_none()); // seed
    for i in 0..3u16 {
        let p = format!("10.0.0.{i}:8333");
        download::test_note_assigned(&p, 16);
        download::test_note_download_block_bytes(&p, 100_000);
    }
    download::test_rotate_backdate_secs(2);
    assert!(
        download::download_rotate_slowest("-", 8).is_none(),
        "3 seated < min_scored=8 — do not evict out of a thin roster, even if \
         30 bench peers would have padded a connected-mesh count to 33"
    );
}

#[serial_test::serial(ibd)]
#[test]
fn rotate_does_not_evict_fast_peers_above_max_mbps() {
    download::test_reset_rotate_state();
    unsafe {
        std::env::remove_var("BLVM_IBD_PEER_ROTATE_MAX_MBPS");
    }
    // Seed 3 seated peers.
    for p in ["10.1.0.1:8333", "10.1.0.2:8333", "10.1.0.3:8333"] {
        download::test_note_assigned(p, 16);
        download::test_note_download_block_bytes(p, 1_000_000);
    }
    assert!(download::download_rotate_slowest("10.1.0.1:8333", 2).is_none());

    // Window 2 (dt=2s): all peers stream well above 8 Mbps (4 MB / 2 s = 16 Mbps,
    // 10 MB / 2 s = 40 Mbps). Even if 10.1.0.2 has a lower db/da yield because it
    // was assigned more blocks near the snapshot boundary, it must NOT be evicted.
    download::test_note_assigned("10.1.0.1:8333", 16);
    download::test_note_download_block_bytes("10.1.0.1:8333", 10_000_000);
    download::test_note_assigned("10.1.0.2:8333", 64);
    download::test_note_download_block_bytes("10.1.0.2:8333", 4_000_000); // ~15.3 Mbps
    download::test_note_assigned("10.1.0.3:8333", 16);
    download::test_note_download_block_bytes("10.1.0.3:8333", 10_000_000);
    download::test_rotate_backdate_secs(2);

    assert!(
        download::download_rotate_slowest("10.1.0.1:8333", 2).is_none(),
        "fast seated peers (>= 8 Mbps) must not be evicted by slow-peer rotation"
    );
}

/// R-291: default depth 1 is current DNA (one stripe per non-sticky). Env 8 is
/// same-peer sequential pipelining, clamped to Core's 16. Sticky/tip path is
/// not this knob (max_in_flight_for / TOP_PEER / sole_tip).
#[serial_test::serial(ibd)]
#[test]
fn r291_peer_depth_default_is_one_and_env_raises() {
    unsafe {
        std::env::remove_var("BLVM_IBD_PEER_DEPTH");
    }
    assert_eq!(
        ibd_peer_depth(),
        1,
        "unset BLVM_IBD_PEER_DEPTH must be 1 — R-288 DNA, a true control vs depth=8"
    );
    unsafe {
        std::env::set_var("BLVM_IBD_PEER_DEPTH", "8");
    }
    assert_eq!(
        ibd_peer_depth(),
        8,
        "R-280 GetData→body 1274ms; depth 1 is a >1s bubble after every stripe. 8 is the treatment."
    );
    unsafe {
        std::env::set_var("BLVM_IBD_PEER_DEPTH", "99");
    }
    assert_eq!(
        ibd_peer_depth(),
        16,
        "clamp to Core MAX_BLOCKS_IN_TRANSIT_PER_PEER=16, not unbounded ahead"
    );
    unsafe {
        std::env::remove_var("BLVM_IBD_PEER_DEPTH");
    }
}

/// R-291 pin is a different env from BLVM_IBD_PEERS (LAN/archive tip-now).
/// PIN skips DNS entirely so A/B shares one peer set.
#[serial_test::serial(ibd)]
#[test]
fn r291_pin_peers_skips_archive_dns_seed() {
    unsafe {
        std::env::remove_var("BLVM_IBD_PEERS");
        std::env::remove_var("BLVM_IBD_PIN_PEERS");
    }
    assert!(
        !skip_ibd_archive_dns_seed(),
        "no pin → DNS seeds still run (fresh lottery every dest)"
    );
    unsafe {
        std::env::set_var("BLVM_IBD_PIN_PEERS", "1.2.3.4:8333,5.6.7.8:8333");
    }
    assert!(
        skip_ibd_archive_dns_seed(),
        "BLVM_IBD_PIN_PEERS must skip DNS or the A/B pair is two different draws"
    );
    assert_eq!(crate::network::ibd_pin_peers().len(), 2);
    unsafe {
        std::env::remove_var("BLVM_IBD_PIN_PEERS");
    }
}

#[test]
fn first_block_of_a_height_one_loop_past_two_hours_is_rejected() {
    use blvm_consensus::constants::MAX_FUTURE_BLOCK_TIME;
    use blvm_protocol::constants::SEQUENCE_FINAL;
    use blvm_protocol::genesis::regtest_genesis;
    use blvm_protocol::{
        BitcoinProtocolEngine, OutPoint, ProtocolVersion, Transaction, TransactionInput,
        TransactionOutput, UtxoSet,
    };
    use std::sync::Arc;

    let genesis = regtest_genesis();
    let dir = tempfile::TempDir::new().unwrap();
    let storage = crate::storage::Storage::new(dir.path()).unwrap();
    storage.chain().initialize(&genesis.header).unwrap();
    let genesis_hash = storage.chain().get_tip_hash().unwrap().unwrap();
    storage
        .blocks()
        .store_header(&genesis_hash, &genesis.header)
        .unwrap();

    let network_time = 1_700_000_000u64;
    let header = blvm_protocol::BlockHeader {
        version: 1,
        prev_block_hash: genesis_hash,
        merkle_root: [1u8; 32],
        timestamp: network_time + MAX_FUTURE_BLOCK_TIME + 1,
        bits: 0x207fffff,
        nonce: 0,
    };
    let block = blvm_protocol::Block {
        header,
        transactions: vec![Transaction {
            version: 1,
            inputs: vec![TransactionInput {
                prevout: OutPoint {
                    hash: [0u8; 32],
                    index: 0xffff_ffff,
                },
                script_sig: vec![1],
                sequence: SEQUENCE_FINAL as u64,
            }]
            .into(),
            outputs: vec![TransactionOutput {
                value: 50_000,
                script_pubkey: vec![0x51],
            }]
            .into(),
            lock_time: 0,
        }]
        .into_boxed_slice(),
    };
    let protocol = BitcoinProtocolEngine::new(ProtocolVersion::Regtest).unwrap();
    let ibd = ParallelIBD::new(ParallelIBDConfig {
        network: blvm_protocol::types::Network::Regtest,
        ..ParallelIBDConfig::default()
    });
    let mut utxo = UtxoSet::default();
    let parents = vec![Arc::new(genesis.header.clone())];
    let err = ibd
        .validate_block_only(
            storage.blocks().as_ref(),
            &protocol,
            &mut utxo,
            None,
            &block,
            None,
            &[],
            None,
            1,
            Some(parents.as_slice()),
            network_time,
            None,
            None,
            None,
            None,
        )
        .unwrap_err();
    assert!(err.to_string().contains("Invalid block header"), "{err}");
}

#[test]
fn bip54_period_boundary_reads_the_parent_timestamps() {
    use blvm_protocol::constants::SEQUENCE_FINAL;
    use blvm_protocol::{
        BitcoinProtocolEngine, OutPoint, ProtocolVersion, Transaction, TransactionInput,
        TransactionOutput, UtxoSet,
    };
    use std::sync::Arc;

    let network_time = 1_700_000_000u64;
    let dir = tempfile::TempDir::new().unwrap();
    let storage = crate::storage::Storage::new(dir.path()).unwrap();
    let parent = blvm_protocol::BlockHeader {
        version: 1,
        prev_block_hash: [0u8; 32],
        merkle_root: [3u8; 32],
        timestamp: network_time - 100,
        bits: 0x207fffff,
        nonce: 1,
    };
    let parent_hash = blvm_consensus::block::block_header_hash(&parent);
    storage
        .blocks()
        .store_header(&parent_hash, &parent)
        .unwrap();
    storage.blocks().store_height(4031, &parent_hash).unwrap();
    let older = blvm_protocol::BlockHeader {
        merkle_root: [4u8; 32],
        timestamp: network_time - 200,
        nonce: 2,
        ..parent
    };
    let older_hash = blvm_consensus::block::block_header_hash(&older);
    storage.blocks().store_header(&older_hash, &older).unwrap();
    storage.blocks().store_height(2017, &older_hash).unwrap();

    let signal = blvm_protocol::BlockHeader {
        version: 1 << 15,
        timestamp: network_time - 100,
        ..parent
    };
    let recent: Vec<Arc<blvm_protocol::BlockHeader>> =
        (0..2016).map(|_| Arc::new(signal.clone())).collect();

    let protocol = BitcoinProtocolEngine::new(ProtocolVersion::Regtest).unwrap();
    let ibd = ParallelIBD::new(ParallelIBDConfig {
        network: blvm_protocol::types::Network::Regtest,
        ..ParallelIBDConfig::default()
    });
    let mut utxo = UtxoSet::default();
    let prime = blvm_protocol::Block {
        header: blvm_protocol::BlockHeader {
            prev_block_hash: parent_hash,
            merkle_root: [1u8; 32],
            timestamp: network_time - 50,
            nonce: 0,
            ..parent
        },
        transactions: vec![Transaction {
            version: 1,
            inputs: vec![TransactionInput {
                prevout: OutPoint {
                    hash: [0u8; 32],
                    index: 0xffff_ffff,
                },
                script_sig: vec![1],
                sequence: SEQUENCE_FINAL as u64,
            }]
            .into(),
            outputs: vec![TransactionOutput {
                value: 50_000,
                script_pubkey: vec![0x51],
            }]
            .into(),
            lock_time: 0,
        }]
        .into(),
    };
    let _ = ibd.validate_block_only(
        storage.blocks().as_ref(),
        &protocol,
        &mut utxo,
        None,
        &prime,
        None,
        &[],
        None,
        2016,
        Some(recent.as_slice()),
        network_time,
        None,
        None,
        None,
        None,
    );

    let block = blvm_protocol::Block {
        header: blvm_protocol::BlockHeader {
            prev_block_hash: parent_hash,
            ..prime.header.clone()
        },
        transactions: prime.transactions.clone(),
    };
    let err = ibd
        .validate_block_only(
            storage.blocks().as_ref(),
            &protocol,
            &mut utxo,
            None,
            &block,
            None,
            &[],
            None,
            4032,
            Some(recent.as_slice()),
            network_time,
            None,
            None,
            None,
            None,
        )
        .unwrap_err();
    assert!(
        err.to_string().contains("BIP90"),
        "boundary timestamps were not read: {err}"
    );
}

#[test]
fn block_whose_prev_is_not_the_active_parent_is_rejected() {
    use blvm_protocol::constants::SEQUENCE_FINAL;
    use blvm_protocol::genesis::regtest_genesis;
    use blvm_protocol::{
        BitcoinProtocolEngine, OutPoint, ProtocolVersion, Transaction, TransactionInput,
        TransactionOutput, UtxoSet,
    };

    let genesis = regtest_genesis();
    let dir = tempfile::TempDir::new().unwrap();
    let storage = crate::storage::Storage::new(dir.path()).unwrap();
    storage.chain().initialize(&genesis.header).unwrap();
    let genesis_hash = storage.chain().get_tip_hash().unwrap().unwrap();
    storage
        .blocks()
        .store_header(&genesis_hash, &genesis.header)
        .unwrap();
    storage.blocks().store_height(0, &genesis_hash).unwrap();

    let network_time = 1_700_000_000u64;
    let header = blvm_protocol::BlockHeader {
        version: 1,
        prev_block_hash: [9u8; 32],
        merkle_root: [1u8; 32],
        timestamp: network_time,
        bits: 0x207fffff,
        nonce: 0,
    };
    let block = blvm_protocol::Block {
        header,
        transactions: vec![Transaction {
            version: 1,
            inputs: vec![TransactionInput {
                prevout: OutPoint {
                    hash: [0u8; 32],
                    index: 0xffff_ffff,
                },
                script_sig: vec![1],
                sequence: SEQUENCE_FINAL as u64,
            }]
            .into(),
            outputs: vec![TransactionOutput {
                value: 50_000,
                script_pubkey: vec![0x51],
            }]
            .into(),
            lock_time: 0,
        }]
        .into_boxed_slice(),
    };
    let protocol = BitcoinProtocolEngine::new(ProtocolVersion::Regtest).unwrap();
    let ibd = ParallelIBD::new(ParallelIBDConfig {
        network: blvm_protocol::types::Network::Regtest,
        ..ParallelIBDConfig::default()
    });
    let mut utxo = UtxoSet::default();
    let err = ibd
        .validate_block_only(
            storage.blocks().as_ref(),
            &protocol,
            &mut utxo,
            None,
            &block,
            None,
            &[],
            None,
            1,
            None,
            network_time,
            None,
            None,
            None,
            None,
        )
        .unwrap_err();
    assert!(
        err.to_string()
            .contains("prev_block_hash does not match parent header hash"),
        "{err}"
    );
    assert!(
        utxo.is_empty(),
        "a block that does not extend the parent must not change the utxo set"
    );
}

#[test]
fn ibd_worker_and_pipeline_env_overrides_stay_inside_the_cap() {
    assert_eq!(clamped_worker_count(Some(10_000), 8), Some(8));
    assert_eq!(clamped_worker_count(None, 8), None);
    assert_eq!(clamped_pipeline_depth(Some(100_000), 8, 16), 64);
    assert_eq!(clamped_pipeline_depth(None, 8, 16), 16);
    assert_eq!(clamped_pipeline_depth(Some(4), 8, 16), 8);
}

#[test]
fn bulk_admit_stays_under_the_ram_reorder_cap() {
    let (admit, reorder) = bound_bulk_windows(100, 2048, 2000);
    assert!(admit < reorder, "reorder must stay above admission");
    assert!(reorder <= 2000);
    assert!(admit + 512 >= reorder || admit + (2000 / 4) >= reorder);
    let (small_admit, small_reorder) = bound_bulk_windows(400, 2048, 64);
    assert!(small_reorder <= 64);
    assert!(small_admit <= small_reorder);
}

#[test]
fn failure_dumps_keep_the_newest_eight_heights() {
    let dir = tempfile::tempdir().unwrap();
    for height in 1..=10 {
        std::fs::create_dir(dir.path().join(format!("height_{height}"))).unwrap();
    }
    ParallelIBD::retain_recent_height_dumps(dir.path(), 8);
    let mut left = Vec::new();
    for entry in std::fs::read_dir(dir.path()).unwrap() {
        left.push(entry.unwrap().file_name().to_string_lossy().into_owned());
    }
    left.sort();
    let mut expect: Vec<_> = (3..=10).map(|height| format!("height_{height}")).collect();
    expect.sort();
    assert_eq!(left, expect);
}

#[test]
fn a_dead_export_scratch_dir_is_removed_and_a_live_one_stays() {
    let dir = tempfile::tempdir().unwrap();
    let dead = dir.path().join("blvm-export-e4-10-4294967294");
    let live = dir
        .path()
        .join(format!("blvm-export-e4-10-{}", std::process::id()));
    std::fs::create_dir(&dead).unwrap();
    std::fs::create_dir(&live).unwrap();
    std::fs::write(dead.join("run"), b"x").unwrap();
    let dead_spill = dir.path().join("blvm-export-e3c-10-4294967294.bin");
    let dead_run = dir
        .path()
        .join("blvm-export-e3c-off-10-00001-4294967294.bin");
    let live_spill = dir
        .path()
        .join(format!("blvm-export-e3c-10-{}.bin", std::process::id()));
    std::fs::write(&dead_spill, b"s").unwrap();
    std::fs::write(&dead_run, b"r").unwrap();
    std::fs::write(&live_spill, b"l").unwrap();
    crate::storage::ibd_engine::sweep_dead_export_scratch(dir.path());
    assert!(!dead.exists());
    assert!(live.exists());
    assert!(!dead_spill.exists());
    assert!(!dead_run.exists());
    assert!(live_spill.exists());
}

#[test]
fn a_missing_peer_semaphore_is_reported_before_prefetch() {
    use super::missing_peer_semaphore;
    let peers = vec!["a".to_string(), "b".to_string()];
    assert_eq!(missing_peer_semaphore(&peers, |id| id == "a"), Some("b"));
    assert_eq!(missing_peer_semaphore(&peers, |_| true), None);
}

#[test]
fn handoff_does_not_wait_when_the_bridge_is_busy() {
    assert!(
        handoff_skips_when_bridge_busy(true),
        "a busy bridge must not sit in front of fast-forward"
    );
    assert!(
        !handoff_skips_when_bridge_busy(false),
        "a free bridge still fast-forwards"
    );
}

#[test]
fn crawl_sample_does_not_block_dispatch_when_a_lock_is_busy() {
    assert!(
        crawl_sample_blocks_dispatch(true),
        "a busy crawl lock must not sit in front of fast-forward"
    );
    assert!(
        !crawl_sample_blocks_dispatch(false),
        "a free sample still runs"
    );
}

#[test]
fn case_c_does_not_start_a_second_disk_read_in_the_same_pass() {
    assert!(
        !case_c_after_pipeline_inject(true),
        "a pipeline run already loaded; dispatch it before another read"
    );
    assert!(
        case_c_after_pipeline_inject(false),
        "no pipeline read this pass, so the tip inject still runs"
    );
}

#[test]
fn bridge_pending_max_cannot_exceed_the_reorder_limit() {
    use super::clamped_bridge_pending_max;
    assert_eq!(clamped_bridge_pending_max(Some("1000000"), 256), 256);
    assert_eq!(clamped_bridge_pending_max(Some("32"), 256), 32);
    assert_eq!(clamped_bridge_pending_max(Some("16"), 256), 256);
    assert_eq!(clamped_bridge_pending_max(None, 64), 128);
    assert_eq!(clamped_bridge_pending_max(None, 2000), 512);
    assert_eq!(clamped_bridge_pending_max(None, 200), 200);
}

#[test]
fn absent_tip_dispatch_reissue_skips_blocks_in_pipeline_or_channel() {
    use super::should_reissue_absent_tip_dispatch;
    assert!(should_reissue_absent_tip_dispatch(
        false, false, false, false, true
    ));
    assert!(!should_reissue_absent_tip_dispatch(
        true, false, false, false, true
    ));
    assert!(!should_reissue_absent_tip_dispatch(
        false, true, false, false, true
    ));
    assert!(!should_reissue_absent_tip_dispatch(
        false, false, true, false, true
    ));
    assert!(!should_reissue_absent_tip_dispatch(
        false, false, false, true, true
    ));
    assert!(!should_reissue_absent_tip_dispatch(
        false, false, false, false, false
    ));
}

#[test]
fn deferred_flush_never_rewinds_chain_tip_backwards() {
    use super::should_advance_tip_on_flush;
    assert!(should_advance_tip_on_flush(0, 1));
    assert!(should_advance_tip_on_flush(961_641, 978_774));
    assert!(!should_advance_tip_on_flush(978_774, 978_774));
    assert!(!should_advance_tip_on_flush(978_774, 961_641));
}

#[test]
fn wave18_evict_reorder_memory_pressure_preserves_tip_runway() {
    use blvm_protocol::{Block, BlockHeader};
    let blk: SharedBlock =
        crate::node::parallel_ibd::types::test_shared_block(BlockHeader::default());
    let mut reorder: BTreeMap<u64, SharedBlock> = BTreeMap::new();
    let next_needed = 850_000u64;
    // Populate stale (< next_needed), protected tip runway [0..=32], and far-ahead [33..=119].
    for h in (next_needed - 5)..(next_needed + 120) {
        reorder.insert(h, Arc::clone(&blk));
    }
    let evicted1 = evict_reorder_memory_pressure(&mut reorder, next_needed, 64);
    assert!(evicted1 > 0);
    // Stale heights below next_needed must be gone.
    for h in (next_needed - 5)..next_needed {
        assert!(!reorder.contains_key(&h));
    }
    // Drain down to cap (batch limit is 64/call); tip runway [next_needed..=next_needed+32] stays intact.
    let _ = evict_reorder_memory_pressure(&mut reorder, next_needed, 64);
    assert_eq!(reorder.len(), 64);
    for h in next_needed..=(next_needed + 32) {
        assert!(
            reorder.contains_key(&h),
            "tip runway h={h} must be protected"
        );
    }
    // Even if cap < 33, protected runway [next_needed..=next_needed+32] is never evicted.
    let _ = evict_reorder_memory_pressure(&mut reorder, next_needed, 10);
    assert_eq!(reorder.len(), 33);
    for h in next_needed..=(next_needed + 32) {
        assert!(
            reorder.contains_key(&h),
            "tip runway h={h} must survive tight cap"
        );
    }
}

#[cfg(feature = "production")]
#[allow(deprecated)]
mod intra_block_spend_c1_tests {
    use super::*;
    use crate::storage::ibd_engine::{
        SpendSession, SpendSessionLookup, UtxoDatabase, session_fill_coinbase_utxos,
        session_fill_utxo_set, session_lookup_matches_fill,
    };
    use blvm_consensus::block::{block_header_hash, calculate_tx_id};
    use blvm_consensus::mining::calculate_merkle_root;
    use blvm_consensus::pow::check_proof_of_work;
    use blvm_protocol::constants::SEQUENCE_FINAL;
    use blvm_protocol::{
        BitcoinProtocolEngine, Block, BlockHeader, OutPoint, ProtocolVersion, Transaction,
        TransactionInput, TransactionOutput, UtxoSet,
    };
    use std::sync::Arc;

    fn make_coinbase(height: u8, value: i64, script_pubkey: Vec<u8>) -> Transaction {
        Transaction {
            version: 1,
            inputs: vec![TransactionInput {
                prevout: OutPoint {
                    hash: [0u8; 32],
                    index: 0xffff_ffff,
                },
                // Valid BIP34 height push (>= 2 bytes)
                script_sig: vec![0x01, height],
                sequence: SEQUENCE_FINAL as u64,
            }]
            .into(),
            outputs: vec![TransactionOutput {
                value,
                script_pubkey,
            }]
            .into(),
            lock_time: 0,
        }
    }

    fn make_spend(prev_hash: [u8; 32], prev_vout: u32, value: i64, lock_time: u64) -> Transaction {
        Transaction {
            version: 1,
            inputs: vec![TransactionInput {
                prevout: OutPoint {
                    hash: prev_hash,
                    index: prev_vout,
                },
                // OP_TRUE output needs empty script_sig to leave true on stack
                script_sig: vec![],
                sequence: SEQUENCE_FINAL as u64,
            }]
            .into(),
            outputs: vec![TransactionOutput {
                value,
                script_pubkey: vec![0x51], // OP_TRUE
            }]
            .into(),
            lock_time,
        }
    }

    fn mine_regtest_block(
        prev_block_hash: [u8; 32],
        timestamp: u64,
        transactions: Vec<Transaction>,
        merkle_root_override: Option<[u8; 32]>,
    ) -> Block {
        let merkle_root = merkle_root_override
            .unwrap_or_else(|| calculate_merkle_root(&transactions).expect("merkle root"));
        let mut header = BlockHeader {
            version: 4,
            prev_block_hash,
            merkle_root,
            timestamp,
            bits: 0x207fffff,
            nonce: 0,
        };
        while !check_proof_of_work(&header).unwrap_or(false) {
            header.nonce += 1;
        }
        Block {
            header,
            transactions: transactions.into_boxed_slice(),
        }
    }

    /// Build a regtest harness with a mature coinbase output at height 1 (`OP_TRUE`, 10_000 sat)
    /// and a 101-header ancestor chain (heights 0..=100) ready for validating height 101.
    struct C1Harness {
        _dir: tempfile::TempDir,
        storage: crate::storage::Storage,
        db: Arc<UtxoDatabase>,
        ibd: ParallelIBD,
        protocol: BitcoinProtocolEngine,
        parents: Vec<Arc<BlockHeader>>,
        parent_hash: [u8; 32],
        mature_coinbase_txid: [u8; 32],
        network_time: u64,
    }

    impl C1Harness {
        fn new() -> Self {
            let dir = tempfile::TempDir::new().unwrap();
            let storage = crate::storage::Storage::new(dir.path()).unwrap();
            let db_path = dir.path().join("utxo_table.bin");
            let db = Arc::new(UtxoDatabase::open(&db_path, 0).unwrap());
            let network_time = 1_700_000_000u64;

            // Height 1: mature coinbase funded with OP_TRUE (10_000 sat).
            let cb1 = make_coinbase(1, 10_000, vec![0x51]);
            let mature_coinbase_txid = calculate_tx_id(&cb1);
            let block1 = mine_regtest_block([0u8; 32], network_time - 10_000, vec![cb1], None);
            let _pin1 = db.append(&block1, &[mature_coinbase_txid], 1).unwrap();

            // Build ancestor header chain for heights 0..=100 (satisfies difficulty + MTP + prev_block_hash).
            let mut parents: Vec<Arc<BlockHeader>> = Vec::with_capacity(101);
            let mut prev_hash = [0u8; 32];
            for h in 0u64..=100 {
                let hdr = BlockHeader {
                    version: 4,
                    prev_block_hash: prev_hash,
                    merkle_root: [h as u8; 32],
                    timestamp: network_time - (101 - h) * 600,
                    bits: 0x207fffff,
                    nonce: 0,
                };
                prev_hash = block_header_hash(&hdr);
                storage.blocks().store_header(&prev_hash, &hdr).unwrap();
                storage.blocks().store_height(h, &prev_hash).unwrap();
                parents.push(Arc::new(hdr));
            }
            let parent_hash = prev_hash;

            let protocol = BitcoinProtocolEngine::new(ProtocolVersion::Regtest).unwrap();
            let ibd = ParallelIBD::new(ParallelIBDConfig {
                network: blvm_protocol::types::Network::Regtest,
                ..ParallelIBDConfig::default()
            });
            Self {
                _dir: dir,
                storage,
                db,
                ibd,
                protocol,
                parents,
                parent_hash,
                mature_coinbase_txid,
                network_time,
            }
        }

        fn validate_both_paths(
            &self,
            block: &Block,
            tx_ids: &[[u8; 32]],
        ) -> (anyhow::Result<()>, anyhow::Result<()>, SpendSession) {
            let partial = SpendSession::append(Arc::clone(&self.db), block, tx_ids, 101).unwrap();
            let session = partial.complete().unwrap();
            assert!(
                session_lookup_matches_fill(&session),
                "SpendSessionLookup must match session_fill_utxo_set"
            );

            let block_arc = Arc::new(block.clone());
            let witnesses: Vec<Vec<blvm_protocol::segwit::Witness>> = block
                .transactions
                .iter()
                .map(|tx| vec![vec![]; tx.inputs.len()])
                .collect();
            let witnesses_arc = Arc::new(witnesses);

            // Path A: production SpendSessionLookup path.
            let lookup = SpendSessionLookup(&session);
            let mut utxo_lookup = UtxoSet::default();
            session_fill_coinbase_utxos(&session, &mut utxo_lookup);
            let res_lookup = self
                .ibd
                .validate_block_only(
                    self.storage.blocks().as_ref(),
                    &self.protocol,
                    &mut utxo_lookup,
                    None,
                    block,
                    Some(Arc::clone(&block_arc)),
                    witnesses_arc.as_slice(),
                    Some(&witnesses_arc),
                    101,
                    Some(self.parents.as_slice()),
                    self.network_time,
                    Some(tx_ids),
                    None,
                    Some(&lookup),
                    None,
                )
                .map(|_| ());

            // Path B: explicit HashMap fill reference path (tests equivalence).
            let mut utxo_fill = UtxoSet::default();
            session_fill_utxo_set(&session, &mut utxo_fill);
            let res_fill = self
                .ibd
                .validate_block_only(
                    self.storage.blocks().as_ref(),
                    &self.protocol,
                    &mut utxo_fill,
                    None,
                    block,
                    Some(block_arc),
                    witnesses_arc.as_slice(),
                    Some(&witnesses_arc),
                    101,
                    Some(self.parents.as_slice()),
                    self.network_time,
                    Some(tx_ids),
                    None,
                    None,
                    None,
                )
                .map(|_| ());

            (res_lookup, res_fill, session)
        }
    }

    #[test]
    fn ibd_rejects_forward_intra_block_spend() {
        let h = C1Harness::new();
        let cb = make_coinbase(101, 50_000, vec![0x51]);
        // tx2 spends mature coinbase from height 1 and creates tx2:0.
        let tx2 = make_spend(h.mature_coinbase_txid, 0, 9_500, 0);
        let tx2_id = calculate_tx_id(&tx2);
        // tx1 appears BEFORE tx2 in the block yet tries to spend tx2:0.
        let tx1 = make_spend(tx2_id, 0, 9_000, 0);
        let tx_ids = vec![calculate_tx_id(&cb), calculate_tx_id(&tx1), tx2_id];
        let block = mine_regtest_block(
            h.parent_hash,
            h.network_time - 300,
            vec![cb, tx1, tx2],
            None,
        );

        let (res_lookup, res_fill, _) = h.validate_both_paths(&block, &tx_ids);
        let err_lookup = res_lookup
            .expect_err("lookup path MUST reject forward intra-block spend (tx1 spending tx2:0)");
        let err_fill = res_fill
            .expect_err("fill path MUST reject forward intra-block spend (tx1 spending tx2:0)");
        assert!(
            err_lookup
                .to_string()
                .contains("UTXO not found for input 0")
                && err_lookup.to_string().contains("tx_idx=1"),
            "unexpected lookup error: {err_lookup}"
        );
        assert!(
            err_fill.to_string().contains("UTXO not found for input 0")
                && err_fill.to_string().contains("tx_idx=1"),
            "unexpected fill error: {err_fill}"
        );
    }

    #[test]
    fn ibd_rejects_self_spending_transaction() {
        let h = C1Harness::new();
        let cb = make_coinbase(101, 50_000, vec![0x51]);
        let synthetic_tx1_id = [0xAA; 32];
        // tx1 spends its own output (synthetic_tx1_id:0).
        let tx1 = make_spend(synthetic_tx1_id, 0, 9_000, 0);
        let cb_id = calculate_tx_id(&cb);
        let tx_ids = vec![cb_id, synthetic_tx1_id];
        // Compute merkle root over the synthetic tx_ids so pre-input checks pass.
        let merkle = {
            use sha2::{Digest, Sha256};
            let mut combined = [0u8; 64];
            combined[..32].copy_from_slice(&cb_id);
            combined[32..].copy_from_slice(&synthetic_tx1_id);
            let h1 = Sha256::digest(combined);
            let h2 = Sha256::digest(h1);
            let mut out = [0u8; 32];
            out.copy_from_slice(&h2);
            out
        };
        let block = mine_regtest_block(
            h.parent_hash,
            h.network_time - 300,
            vec![cb, tx1],
            Some(merkle),
        );

        let (res_lookup, res_fill, _) = h.validate_both_paths(&block, &tx_ids);
        let err_lookup =
            res_lookup.expect_err("lookup path MUST reject transaction spending its own output");
        let err_fill =
            res_fill.expect_err("fill path MUST reject transaction spending its own output");
        assert!(
            err_lookup
                .to_string()
                .contains("UTXO not found for input 0")
                && err_lookup.to_string().contains("tx_idx=1"),
            "unexpected lookup error: {err_lookup}"
        );
        assert!(
            err_fill.to_string().contains("UTXO not found for input 0")
                && err_fill.to_string().contains("tx_idx=1"),
            "unexpected fill error: {err_fill}"
        );
    }

    #[test]
    fn ibd_rejects_forward_plus_backward_double_spend_of_intra_block_output() {
        let h = C1Harness::new();
        let cb = make_coinbase(101, 50_000, vec![0x51]);
        // tx2 creates tx2:0; BOTH tx1 (before tx2) and tx3 (after tx2) spend tx2:0.
        let tx2 = make_spend(h.mature_coinbase_txid, 0, 9_500, 0);
        let tx2_id = calculate_tx_id(&tx2);
        let tx1 = make_spend(tx2_id, 0, 9_000, 1);
        let tx3 = make_spend(tx2_id, 0, 8_500, 2);
        let tx_ids = vec![
            calculate_tx_id(&cb),
            calculate_tx_id(&tx1),
            tx2_id,
            calculate_tx_id(&tx3),
        ];
        let block = mine_regtest_block(
            h.parent_hash,
            h.network_time - 300,
            vec![cb, tx1, tx2, tx3],
            None,
        );

        let (res_lookup, res_fill, _) = h.validate_both_paths(&block, &tx_ids);
        let err_lookup =
            res_lookup.expect_err("lookup path MUST reject forward+backward double spend of tx2:0");
        let err_fill =
            res_fill.expect_err("fill path MUST reject forward+backward double spend of tx2:0");
        assert!(
            err_lookup
                .to_string()
                .contains("UTXO not found for input 0")
                && err_lookup.to_string().contains("tx_idx=1"),
            "unexpected lookup error: {err_lookup}"
        );
        assert!(
            err_fill.to_string().contains("UTXO not found for input 0")
                && err_fill.to_string().contains("tx_idx=1"),
            "unexpected fill error: {err_fill}"
        );
    }

    #[test]
    fn ibd_rejects_backward_intra_block_double_spend() {
        let h = C1Harness::new();
        let cb = make_coinbase(101, 50_000, vec![0x51]);
        // tx1 creates tx1:0; BOTH tx2 and tx3 (both after tx1) try to spend tx1:0.
        let tx1 = make_spend(h.mature_coinbase_txid, 0, 9_500, 0);
        let tx1_id = calculate_tx_id(&tx1);
        let tx2 = make_spend(tx1_id, 0, 9_000, 1);
        let tx3 = make_spend(tx1_id, 0, 8_500, 2);
        let tx_ids = vec![
            calculate_tx_id(&cb),
            tx1_id,
            calculate_tx_id(&tx2),
            calculate_tx_id(&tx3),
        ];
        let block = mine_regtest_block(
            h.parent_hash,
            h.network_time - 300,
            vec![cb, tx1, tx2, tx3],
            None,
        );

        let (res_lookup, res_fill, _) = h.validate_both_paths(&block, &tx_ids);
        let err_lookup = res_lookup
            .expect_err("lookup path MUST reject double spend of earlier intra-block output tx1:0");
        let err_fill = res_fill
            .expect_err("fill path MUST reject double spend of earlier intra-block output tx1:0");
        assert!(
            err_lookup
                .to_string()
                .contains("UTXO not found for input 0")
                && err_lookup.to_string().contains("tx_idx=3"),
            "unexpected lookup error: {err_lookup}"
        );
        assert!(
            err_fill.to_string().contains("UTXO not found for input 0")
                && err_fill.to_string().contains("tx_idx=3"),
            "unexpected fill error: {err_fill}"
        );
    }

    #[test]
    fn ibd_accepts_valid_backward_intra_block_spend_and_drops_spent_add() {
        let h = C1Harness::new();
        let cb = make_coinbase(101, 50_000, vec![0x51]);
        let tx1 = make_spend(h.mature_coinbase_txid, 0, 9_500, 0);
        let tx1_id = calculate_tx_id(&tx1);
        let tx2 = make_spend(tx1_id, 0, 9_000, 0);
        let tx2_id = calculate_tx_id(&tx2);
        let tx_ids = vec![calculate_tx_id(&cb), tx1_id, tx2_id];
        let block = mine_regtest_block(
            h.parent_hash,
            h.network_time - 300,
            vec![cb, tx1, tx2],
            None,
        );

        let (res_lookup, res_fill, session) = h.validate_both_paths(&block, &tx_ids);
        res_lookup.expect("lookup path must accept valid backward intra-block spend");
        res_fill.expect("fill path must accept valid backward intra-block spend");

        // tx1:0 was created and spent in block 101, so it must NOT leak into UtxoDatabase
        // as an unspent UTXO at height 102, whereas tx2:0 MUST be present.
        let tx1_key = crate::storage::ibd_engine::outpoint_to_output_key(&OutPoint {
            hash: tx1_id,
            index: 0,
        });
        let tx2_key = crate::storage::ibd_engine::outpoint_to_output_key(&OutPoint {
            hash: tx2_id,
            index: 0,
        });
        let mut keys = [tx1_key, tx2_key];
        keys.sort_unstable();
        let mut ids = [crate::storage::ibd_engine::OutputId::MAX; 2];
        h.db.query(&keys, &mut ids, 102);
        let tx1_pos = keys.iter().position(|k| k == &tx1_key).unwrap();
        let tx2_pos = keys.iter().position(|k| k == &tx2_key).unwrap();
        assert_eq!(
            ids[tx1_pos],
            crate::storage::ibd_engine::OutputId::MAX,
            "intra-block-spent tx1:0 must not remain in UtxoDatabase"
        );
        assert_ne!(
            ids[tx2_pos],
            crate::storage::ibd_engine::OutputId::MAX,
            "unspent tx2:0 must be present in UtxoDatabase"
        );
        assert!(
            session.local_spends.contains_key(&tx1_key),
            "local_spends must retain valid intra-block spend for MuHash cancellation"
        );
    }

    #[test]
    fn deleted_live_entry_sets_repair_and_does_not_mark_invalid() {
        use crate::node::parallel_ibd::should_mark_block_invalid;
        use crate::storage::ibd_autorepair::{
            apply_missing_input_policy, ibd_utxo_repair_flag_present,
            validation_error_suggests_utxo_repair,
        };
        use crate::storage::ibd_engine::outpoint_to_output_key;

        let h = C1Harness::new();
        let key = outpoint_to_output_key(&OutPoint {
            hash: h.mature_coinbase_txid,
            index: 0,
        });
        let before = h.db.live_set_muhash_bytes().expect("muhash before punch");
        assert!(
            h.db.test_forget_live_add(&key),
            "the live coinbase Add must be removed"
        );
        assert!(
            !h.db.has_live_add_before(&key, 101),
            "punched coin must not resolve"
        );
        let integrity_ok = h.db.sealed_commit_matches_files() && h.db.live_muhash_matches(&before);
        assert!(
            !integrity_ok,
            "deleting a live entry must fail the MuHash integrity check"
        );

        let cb = make_coinbase(101, 50_000, vec![0x51]);
        let spend = make_spend(h.mature_coinbase_txid, 0, 9_000, 0);
        let tx_ids = vec![calculate_tx_id(&cb), calculate_tx_id(&spend)];
        let block = mine_regtest_block(h.parent_hash, h.network_time - 300, vec![cb, spend], None);
        let (res_lookup, _, _) = h.validate_both_paths(&block, &tx_ids);
        let err = res_lookup.expect_err("a valid spend of a punched coin must miss");
        assert!(
            err.to_string().contains("UTXO not found for input"),
            "unexpected error: {err:#}"
        );

        let hash = block_header_hash(&block.header);
        let data_dir = h.storage.data_dir();
        let decided = apply_missing_input_policy(
            err,
            &hash,
            data_dir.as_deref(),
            crate::storage::ibd_autorepair::MissingInputFacts {
                live_add: Some(false),
                bypass_found: false,
                same_block_prior_spend: false,
                integrity_ok,
                muhash_corroborated: false,
            },
        );
        assert!(
            validation_error_suggests_utxo_repair(&decided),
            "torn engine must still request repair"
        );
        assert!(
            !should_mark_block_invalid(&decided),
            "torn engine must not mark the block invalid"
        );
        crate::storage::ibd_autorepair::set_ibd_utxo_repair_flag(data_dir.as_deref().unwrap())
            .unwrap();
        assert!(ibd_utxo_repair_flag_present(data_dir.as_deref().unwrap()));
        assert!(
            !h.storage.chain().is_invalid(&hash).unwrap(),
            "block must stay unmarked"
        );
    }

    #[test]
    fn second_missing_input_after_clean_repair_is_invalid() {
        use crate::node::parallel_ibd::{ConsensusBlockInvalid, should_mark_block_invalid};
        use crate::storage::ibd_autorepair::{
            apply_missing_input_policy, clear_ibd_utxo_repair_flag, set_ibd_utxo_repair_flag,
            validation_error_suggests_utxo_repair,
        };

        let dir = tempfile::TempDir::new().unwrap();
        let hash = [0x42u8; 32];
        let miss = || {
            anyhow::Error::new(ConsensusBlockInvalid {
                height: 101,
                reason: "UTXO not found for input 0 (prevout 00112233445566778899aabbccddeeff00112233445566778899aabbccddeeff:0 tx_idx=1)".into(),
            })
        };
        let facts = crate::storage::ibd_autorepair::MissingInputFacts {
            live_add: Some(false),
            bypass_found: false,
            same_block_prior_spend: false,
            integrity_ok: false,
            muhash_corroborated: false,
        };
        let first = apply_missing_input_policy(miss(), &hash, Some(dir.path()), facts);
        assert!(validation_error_suggests_utxo_repair(&first));
        assert!(!should_mark_block_invalid(&first));
        set_ibd_utxo_repair_flag(dir.path()).unwrap();
        clear_ibd_utxo_repair_flag(dir.path()).unwrap();

        let second = apply_missing_input_policy(
            miss(),
            &hash,
            Some(dir.path()),
            crate::storage::ibd_autorepair::MissingInputFacts {
                live_add: Some(false),
                bypass_found: false,
                same_block_prior_spend: false,
                integrity_ok: false,
                muhash_corroborated: false,
            },
        );
        assert!(
            !validation_error_suggests_utxo_repair(&second),
            "a second miss after a clean repair must not repair again"
        );
        assert!(
            should_mark_block_invalid(&second),
            "a second miss after a clean repair must mark the block invalid"
        );
    }
}

#[cfg(feature = "production")]
mod invalid_block_marking_c2_tests {
    use super::*;
    use crate::node::parallel_ibd::chunk_assigner::ChunkAssigner;
    use crate::node::parallel_ibd::feeder::new_feeder_state;
    use crate::node::parallel_ibd::memory::MemoryGuard;
    use crate::node::parallel_ibd::validation_loop::{ValidationParams, run_validation_loop};
    use crate::storage::Storage;
    use crate::storage::ibd_engine::UtxoDatabase;
    use blvm_protocol::constants::SEQUENCE_FINAL;
    use blvm_protocol::types::{
        Block, BlockHeader, Hash, OutPoint, Transaction, TransactionInput, TransactionOutput,
        UtxoSet, Witness,
    };
    use blvm_protocol::{BitcoinProtocolEngine, ProtocolVersion};
    use std::sync::Arc;
    use std::sync::atomic::AtomicU64;

    fn regtest_coinbase(height: u64, tag: u8, script_pubkey: Vec<u8>) -> Transaction {
        let mut sig = blvm_consensus::bip_validation::encode_bip34_coinbase_script(height);
        sig.push(tag);
        Transaction {
            version: 1,
            inputs: vec![TransactionInput {
                prevout: OutPoint {
                    hash: [0u8; 32],
                    index: 0xffff_ffff,
                },
                script_sig: sig,
                sequence: SEQUENCE_FINAL as u64,
            }]
            .into(),
            outputs: vec![TransactionOutput {
                value: 5_000_000_000,
                script_pubkey,
            }]
            .into(),
            lock_time: 0,
        }
    }

    fn mine_regtest_block(
        prev_hash: Hash,
        timestamp: u64,
        transactions: Vec<Transaction>,
    ) -> (Block, Hash) {
        let merkle_root =
            blvm_consensus::mining::calculate_merkle_root(&transactions).expect("merkle root");
        let mut header = BlockHeader {
            version: 4,
            prev_block_hash: prev_hash,
            merkle_root,
            timestamp,
            bits: 0x207fffff,
            nonce: 0,
        };
        while !blvm_consensus::pow::check_proof_of_work(&header).unwrap_or(false) {
            header.nonce = header.nonce.wrapping_add(1);
        }
        let hash = blvm_consensus::block::block_header_hash(&header);
        (
            Block {
                header,
                transactions: transactions.into_boxed_slice(),
            },
            hash,
        )
    }

    fn build_script_invalid_fixture_chain() -> (
        Block,
        Hash,
        Vec<(u64, Block, Hash)>,
        (Block, Hash),
        (Block, Hash),
        (Block, Hash),
    ) {
        let genesis = blvm_protocol::genesis::regtest_genesis();
        let genesis_hash = blvm_consensus::block::block_header_hash(&genesis.header);
        let base_ts = genesis.header.timestamp + 60;

        let mut valid_blocks: Vec<(u64, Block, Hash)> = Vec::with_capacity(100);
        let mut prev_hash = genesis_hash;
        let mut height1_cb_txid = [0u8; 32];

        for h in 1..=100u64 {
            // Height 1 creates an OP_FALSE (0x00) output so any spend of it is script-invalid.
            let spk = if h == 1 { vec![0x00] } else { vec![0x51] };
            let cb = regtest_coinbase(h, 0, spk);
            if h == 1 {
                height1_cb_txid = blvm_consensus::block::calculate_tx_id(&cb);
            }
            let (blk, hash) = mine_regtest_block(prev_hash, base_ts + h * 10, vec![cb]);
            valid_blocks.push((h, blk, hash));
            prev_hash = hash;
        }

        // Height 101 (bad): spends height-1's mature OP_FALSE output -> fails script verification.
        let bad_spend = Transaction {
            version: 1,
            inputs: vec![TransactionInput {
                prevout: OutPoint {
                    hash: height1_cb_txid,
                    index: 0,
                },
                script_sig: vec![],
                sequence: SEQUENCE_FINAL as u64,
            }]
            .into(),
            outputs: vec![TransactionOutput {
                value: 4_999_999_000,
                script_pubkey: vec![0x51],
            }]
            .into(),
            lock_time: 0,
        };
        let bad_cb_101 = regtest_coinbase(101, 0xba, vec![0x51]);
        let (bad_101, bad_101_hash) =
            mine_regtest_block(prev_hash, base_ts + 101 * 10, vec![bad_cb_101, bad_spend]);

        // Height 102 (bad descendant): makes 101_bad -> 102_bad the most-work header chain.
        let bad_cb_102 = regtest_coinbase(102, 0xbb, vec![0x51]);
        let (bad_102, bad_102_hash) =
            mine_regtest_block(bad_101_hash, base_ts + 102 * 10, vec![bad_cb_102]);

        // Height 101 (good alternate): valid coinbase-only block extending height 100.
        let good_cb_101 = regtest_coinbase(101, 0x01, vec![0x51]);
        let (good_101, good_101_hash) =
            mine_regtest_block(prev_hash, base_ts + 101 * 10 + 1, vec![good_cb_101]);

        (
            genesis,
            genesis_hash,
            valid_blocks,
            (bad_101, bad_101_hash),
            (bad_102, bad_102_hash),
            (good_101, good_101_hash),
        )
    }

    fn run_loop_over_blocks(
        storage: Arc<Storage>,
        engine_path: &std::path::Path,
        start_height: u64,
        end_height: u64,
        blocks_to_feed: &[(u64, Block)],
        fresh_commit: bool,
    ) -> anyhow::Result<()> {
        crate::node::parallel_ibd::local_block::reset_disk_loaded_for_test();
        let blockstore = storage.blocks();
        let protocol = Arc::new(BitcoinProtocolEngine::new(ProtocolVersion::Regtest)?);
        let parallel_ibd = Arc::new(ParallelIBD::new(ParallelIBDConfig {
            network: blvm_protocol::types::Network::Regtest,
            ..ParallelIBDConfig::default()
        }));
        let feeder_state = new_feeder_state();
        {
            let mut g = feeder_state.0.lock();
            for (h, blk) in blocks_to_feed {
                let witnesses: Vec<Vec<Witness>> = blk
                    .transactions
                    .iter()
                    .map(|tx| vec![Vec::new(); tx.inputs.len()])
                    .collect();
                let flat =
                    crate::node::parallel_ibd::types::shared_block_from_owned(blk, &witnesses)?;
                let item = (flat, Vec::new(), Vec::new(), 1024usize);
                g.0.insert(*h, item);
            }
            g.1 = true; // Channel closed after pre-loading all test blocks.
        }
        let utxo_engine = Some(Arc::new(if fresh_commit {
            UtxoDatabase::open_with_commit_mode(engine_path, 4096, true)?
        } else {
            UtxoDatabase::open(engine_path, 4096)?
        }));
        let validation_height = Arc::new(AtomicU64::new(start_height.saturating_sub(1)));
        let assigner = Arc::new(ChunkAssigner::new(
            vec![(start_height, end_height)],
            vec!["local-test".into()],
            Arc::clone(&validation_height),
            end_height,
            true,
        ));
        let (stall_tx, _stall_rx) = tokio::sync::broadcast::channel(16);
        let params = ValidationParams {
            feeder_state,
            blockstore,
            storage,
            parallel_ibd,
            protocol,
            utxo_mutex: Arc::new(std::sync::Mutex::new(UtxoSet::default())),
            effective_end_live: Arc::new(AtomicU64::new(end_height)),
            start_height,
            validation_height,
            mem_guard: MemoryGuard::new(),
            max_ahead_live: Arc::new(AtomicU64::new(64)),
            nominal_max_ahead: 64,
            utxo_nominal_max_entries: 100_000,
            utxo_prefetch_lookahead: 4,
            stall_tx,
            utxo_engine,
            checkpoint_tx: None,
            local_replay_max_height: 0,
            engine_gap_export_defer_until: None,
            assigner,
        };
        run_validation_loop(params)
    }

    #[test]
    fn ibd_marks_script_invalid_block_stops_at_h_minus_1_and_does_not_loop() {
        let dir = tempfile::TempDir::new().unwrap();
        let storage = Arc::new(Storage::new(dir.path()).unwrap());
        let (
            genesis,
            genesis_hash,
            valid_blocks,
            (bad_101, bad_101_hash),
            (bad_102, bad_102_hash),
            _,
        ) = build_script_invalid_fixture_chain();

        storage.chain().initialize(&genesis.header).unwrap();
        storage
            .blocks()
            .store_header(&genesis_hash, &genesis.header)
            .unwrap();
        storage.blocks().store_height(0, &genesis_hash).unwrap();

        let mut feed: Vec<(u64, Block)> = Vec::new();
        for (h, blk, hash) in &valid_blocks {
            storage.blocks().store_header(hash, &blk.header).unwrap();
            storage.blocks().store_height(*h, hash).unwrap();
            feed.push((*h, blk.clone()));
        }
        storage
            .blocks()
            .store_header(&bad_101_hash, &bad_101.header)
            .unwrap();
        storage.blocks().store_height(101, &bad_101_hash).unwrap();
        storage
            .blocks()
            .store_header(&bad_102_hash, &bad_102.header)
            .unwrap();
        storage.blocks().store_height(102, &bad_102_hash).unwrap();
        feed.push((101, bad_101.clone()));
        feed.push((102, bad_102.clone()));

        let engine_path = dir.path().join("ibd_engine").join("utxo.db");
        std::fs::create_dir_all(engine_path.parent().unwrap()).unwrap();

        let err = run_loop_over_blocks(Arc::clone(&storage), &engine_path, 1, 102, &feed, false)
            .expect_err("script-invalid block at height 101 must fail IBD validation");
        assert!(
            err.to_string().contains("height 101"),
            "unexpected error: {err:#}"
        );

        // Tip must stop cleanly at h - 1 = 100.
        assert_eq!(storage.chain().get_height().unwrap(), Some(100));
        // Filters cover the valid blocks only, even though the loop failed.
        assert!(
            storage
                .blocks()
                .get_filter_header(&valid_blocks[99].2)
                .unwrap()
                .is_some()
        );
        assert!(
            storage
                .blocks()
                .get_filter(&bad_101_hash)
                .unwrap()
                .is_none()
        );
        assert_eq!(
            storage.chain().get_tip_hash().unwrap(),
            Some(valid_blocks[99].2)
        );
        // Script-invalid block at height 101 MUST be marked invalid so catch-up does not loop.
        assert!(
            storage.chain().is_invalid(&bad_101_hash).unwrap(),
            "script-invalid block at height 101 was NOT marked invalid"
        );
        // Must NOT trip local UTXO autorepair flag for a consensus-invalid block.
        assert!(
            !crate::storage::ibd_autorepair::ibd_utxo_repair_flag_present(dir.path()),
            "consensus script failure must not request UTXO autorepair"
        );
        // Next height after tip (101) is marked invalid -> catch-up / startup will NOT loop.
        let next_hash = storage.blocks().get_hash_by_height(101).unwrap().unwrap();
        assert!(storage.chain().is_invalid(&next_hash).unwrap());
    }

    #[test]
    fn ibd_moves_to_alternate_header_chain_when_most_work_block_is_script_invalid() {
        let dir = tempfile::TempDir::new().unwrap();
        let storage = Arc::new(Storage::new(dir.path()).unwrap());
        let (
            genesis,
            genesis_hash,
            valid_blocks,
            (bad_101, bad_101_hash),
            (bad_102, bad_102_hash),
            (good_101, good_101_hash),
        ) = build_script_invalid_fixture_chain();

        storage.chain().initialize(&genesis.header).unwrap();
        storage
            .blocks()
            .store_header(&genesis_hash, &genesis.header)
            .unwrap();
        storage.blocks().store_height(0, &genesis_hash).unwrap();

        let mut feed: Vec<(u64, Block)> = Vec::new();
        for (h, blk, hash) in &valid_blocks {
            storage.blocks().store_header(hash, &blk.header).unwrap();
            storage.blocks().store_height(*h, hash).unwrap();
            feed.push((*h, blk.clone()));
        }
        // Most-work header chain (101_bad -> 102_bad) currently occupies height_index[101..=102].
        storage
            .blocks()
            .store_header(&bad_101_hash, &bad_101.header)
            .unwrap();
        storage.blocks().store_height(101, &bad_101_hash).unwrap();
        storage
            .blocks()
            .store_header(&bad_102_hash, &bad_102.header)
            .unwrap();
        storage.blocks().store_height(102, &bad_102_hash).unwrap();
        // Alternate valid header chain (101_good) is also present in headers + hash_to_height.
        storage
            .blocks()
            .store_header(&good_101_hash, &good_101.header)
            .unwrap();
        storage
            .blocks()
            .store_hash_height(101, &good_101_hash)
            .unwrap();

        feed.push((101, bad_101.clone()));
        feed.push((102, bad_102.clone()));

        let engine_path = dir.path().join("ibd_engine").join("utxo.db");
        std::fs::create_dir_all(engine_path.parent().unwrap()).unwrap();

        let _err = run_loop_over_blocks(Arc::clone(&storage), &engine_path, 1, 102, &feed, false)
            .expect_err("script-invalid block at height 101 must fail");

        assert_eq!(storage.chain().get_height().unwrap(), Some(100));
        assert!(storage.chain().is_invalid(&bad_101_hash).unwrap());

        // Active height_index MUST have switched to the valid alternate chain (good_101)
        // and cleared stale height 102 from the invalid branch.
        assert_eq!(
            storage.blocks().get_hash_by_height(101).unwrap(),
            Some(good_101_hash),
            "height_index[101] must switch to valid alternate header"
        );
        assert_eq!(
            storage.blocks().get_hash_by_height(102).unwrap(),
            None,
            "stale descendant height_index[102] of invalid chain must be cleared"
        );

        // Next IBD pass from height 101 validates good_101 cleanly and reaches tip = good_101.
        run_loop_over_blocks(
            Arc::clone(&storage),
            &engine_path,
            101,
            101,
            &[(101, good_101.clone())],
            false,
        )
        .expect("alternate valid chain at height 101 must validate cleanly");
        assert_eq!(storage.chain().get_height().unwrap(), Some(101));
        assert_eq!(storage.chain().get_tip_hash().unwrap(), Some(good_101_hash));
    }

    #[test]
    fn should_mark_block_invalid_distinguishes_consensus_from_local_errors() {
        use crate::node::parallel_ibd::{ConsensusBlockInvalid, should_mark_block_invalid};
        use crate::storage::ibd_autorepair::DOUBLE_SPEND_OF_CONNECTED_BLOCK;

        // Genuine consensus failures MUST mark the block invalid.
        let script_err = anyhow::Error::new(ConsensusBlockInvalid {
            height: 101,
            reason: "Script verification failed for tx 1 input 0".to_string(),
        });
        assert!(should_mark_block_invalid(&script_err));

        let bip30_err = anyhow::Error::new(ConsensusBlockInvalid {
            height: 101,
            reason: "BIP30: duplicate transaction id".to_string(),
        });
        assert!(should_mark_block_invalid(&bip30_err));

        let ecdsa_err = anyhow::Error::new(ConsensusBlockInvalid {
            height: 101,
            reason: "ECDSA wave: signature verification failed".to_string(),
        });
        assert!(should_mark_block_invalid(&ecdsa_err));

        let double_spend_err = anyhow::Error::new(ConsensusBlockInvalid {
            height: 101,
            reason: "UTXO not found for input 0 (prevout 0000:0 tx_idx=1)".to_string(),
        })
        .context(DOUBLE_SPEND_OF_CONNECTED_BLOCK);
        assert!(should_mark_block_invalid(&double_spend_err));

        // Local / I/O / engine / snapshot / stale-body failures MUST NOT mark the block invalid.
        let engine_err = anyhow::anyhow!("SpendSession::append failed at height 101: disk full");
        assert!(!should_mark_block_invalid(&engine_err));

        let phase2_err = anyhow::anyhow!("IBD engine Phase 2 failed at height 101: io error");
        assert!(!should_mark_block_invalid(&phase2_err));

        let io_err = anyhow::Error::new(std::io::Error::other("ENOSPC"));
        assert!(!should_mark_block_invalid(&io_err));

        let wave_disc = anyhow::anyhow!("ECDSA wave disconnected");
        assert!(!should_mark_block_invalid(&wave_disc));

        let unverified_utxo_miss = anyhow::Error::new(ConsensusBlockInvalid {
            height: 101,
            reason: "UTXO not found for input 0 (prevout 0000:0 tx_idx=1)".to_string(),
        });
        assert!(!should_mark_block_invalid(&unverified_utxo_miss));

        let missing_ancestor = anyhow::Error::new(ConsensusBlockInvalid {
            height: 101,
            reason: "missing ancestor header at height 50".to_string(),
        });
        assert!(!should_mark_block_invalid(&missing_ancestor));

        let bad_prev = anyhow::Error::new(ConsensusBlockInvalid {
            height: 101,
            reason: "prev_block_hash does not match parent".to_string(),
        });
        assert!(!should_mark_block_invalid(&bad_prev));

        // Identity / malleation: reject the bytes, do not poison the header hash.
        for reason in [
            "Block merkle root does not match transactions",
            "block merkle root does not match transactions",
            "Duplicate transaction detected (CVE-2012-2459)",
            "Invalid witness commitment in coinbase transaction",
            "unexpected witness data",
        ] {
            let identity_err = anyhow::Error::new(ConsensusBlockInvalid {
                height: 101,
                reason: reason.to_string(),
            });
            assert!(
                !should_mark_block_invalid(&identity_err),
                "identity failure must not mark the header invalid: {reason}"
            );
        }
    }

    #[test]
    fn should_mark_block_invalid_ignores_unavailable_lock_time() {
        use crate::node::parallel_ibd::{ConsensusBlockInvalid, should_mark_block_invalid};
        let invalid = |reason: &str| {
            anyhow::Error::new(ConsensusBlockInvalid {
                height: 500_000,
                reason: reason.to_string(),
            })
        };
        assert!(!should_mark_block_invalid(&invalid(
            "relative lock time unavailable for transaction 1"
        )));
        assert!(should_mark_block_invalid(&invalid(
            "relative lock not satisfied for transaction 1"
        )));
        let local = anyhow::Error::new(blvm_consensus::ConsensusError::ContextUnavailable(
            "no header".into(),
        ));
        assert!(!should_mark_block_invalid(&local));
        assert!(!should_mark_block_invalid(&local.context("worker")));
    }

    #[test]
    fn context_lookup_retries_stop_at_the_limit() {
        use crate::node::parallel_ibd::{
            CONTEXT_LOOKUP_FAILURE_LIMIT, ConsensusBlockInvalid, ContextLookupRetries,
        };
        let legacy = anyhow::Error::new(ConsensusBlockInvalid {
            height: 500_000,
            reason: "relative lock time unavailable for transaction 1".to_string(),
        });
        let strict = anyhow::Error::new(blvm_consensus::ConsensusError::ContextUnavailable(
            "no header".into(),
        ));
        let retries = ContextLookupRetries::new();
        assert!(!retries.record_failure(&legacy));
        retries.reset();
        assert!(!retries.record_failure(&anyhow::anyhow!("all IBD peers disconnected")));
        for n in 1..CONTEXT_LOOKUP_FAILURE_LIMIT {
            let err = if n % 2 == 0 { &legacy } else { &strict };
            assert!(!retries.record_failure(err));
        }
        assert!(retries.record_failure(&strict));
        assert!(retries.exhausted());
        retries.reset();
        assert!(!retries.exhausted());
    }

    #[test]
    fn handle_consensus_invalid_block_picks_heaviest_valid_alternate_chain_and_ignores_invalid_forks()
     {
        use crate::node::parallel_ibd::headers::handle_consensus_invalid_block;

        let dir = tempfile::TempDir::new().unwrap();
        let storage = Arc::new(Storage::new(dir.path()).unwrap());
        let genesis = blvm_protocol::genesis::regtest_genesis();
        let genesis_hash = blvm_consensus::block::block_header_hash(&genesis.header);
        storage.chain().initialize(&genesis.header).unwrap();
        storage
            .blocks()
            .store_header(&genesis_hash, &genesis.header)
            .unwrap();
        storage.blocks().store_height(0, &genesis_hash).unwrap();

        let base_ts = genesis.header.timestamp + 60;
        let (bad_1, bad_1_hash) = mine_regtest_block(
            genesis_hash,
            base_ts,
            vec![regtest_coinbase(1, 0x10, vec![0x51])],
        );
        let (bad_2, bad_2_hash) = mine_regtest_block(
            bad_1_hash,
            base_ts + 10,
            vec![regtest_coinbase(2, 0x11, vec![0x51])],
        );
        let (bad_3, bad_3_hash) = mine_regtest_block(
            bad_2_hash,
            base_ts + 20,
            vec![regtest_coinbase(3, 0x12, vec![0x51])],
        );

        // Shorter valid alternate (1 block).
        let (alt_short_1, alt_short_1_hash) = mine_regtest_block(
            genesis_hash,
            base_ts + 1,
            vec![regtest_coinbase(1, 0x20, vec![0x51])],
        );

        // Heavier valid alternate (2 blocks).
        let (alt_heavy_1, alt_heavy_1_hash) = mine_regtest_block(
            genesis_hash,
            base_ts + 2,
            vec![regtest_coinbase(1, 0x30, vec![0x51])],
        );
        let (alt_heavy_2, alt_heavy_2_hash) = mine_regtest_block(
            alt_heavy_1_hash,
            base_ts + 12,
            vec![regtest_coinbase(2, 0x31, vec![0x51])],
        );

        // Active height_index holds bad_1 -> bad_2 -> bad_3.
        storage
            .blocks()
            .store_header(&bad_1_hash, &bad_1.header)
            .unwrap();
        storage.blocks().store_height(1, &bad_1_hash).unwrap();
        storage
            .blocks()
            .store_header(&bad_2_hash, &bad_2.header)
            .unwrap();
        storage.blocks().store_height(2, &bad_2_hash).unwrap();
        storage
            .blocks()
            .store_header(&bad_3_hash, &bad_3.header)
            .unwrap();
        storage.blocks().store_height(3, &bad_3_hash).unwrap();

        // Store both alternates in headers + hash_to_height.
        storage
            .blocks()
            .store_header(&alt_short_1_hash, &alt_short_1.header)
            .unwrap();
        storage
            .blocks()
            .store_hash_height(1, &alt_short_1_hash)
            .unwrap();
        storage
            .blocks()
            .store_header(&alt_heavy_1_hash, &alt_heavy_1.header)
            .unwrap();
        storage
            .blocks()
            .store_hash_height(1, &alt_heavy_1_hash)
            .unwrap();
        storage
            .blocks()
            .store_header(&alt_heavy_2_hash, &alt_heavy_2.header)
            .unwrap();
        storage
            .blocks()
            .store_hash_height(2, &alt_heavy_2_hash)
            .unwrap();

        // Invalidate bad_1 -> must pick heavier valid alternate (alt_heavy_1 -> alt_heavy_2) and clear height 3.
        let switched =
            handle_consensus_invalid_block(&storage, storage.blocks().as_ref(), 1, &bad_1_hash)
                .unwrap();
        assert_eq!(switched, Some(2));
        assert!(storage.chain().is_invalid(&bad_1_hash).unwrap());
        assert_eq!(
            storage.blocks().get_hash_by_height(1).unwrap(),
            Some(alt_heavy_1_hash)
        );
        assert_eq!(
            storage.blocks().get_hash_by_height(2).unwrap(),
            Some(alt_heavy_2_hash)
        );
        assert_eq!(storage.blocks().get_hash_by_height(3).unwrap(), None);

        // Now invalidate alt_heavy_1 -> must fall back to remaining valid alternate alt_short_1 and clear height 2.
        let switched2 = handle_consensus_invalid_block(
            &storage,
            storage.blocks().as_ref(),
            1,
            &alt_heavy_1_hash,
        )
        .unwrap();
        assert_eq!(switched2, Some(1));
        assert!(storage.chain().is_invalid(&alt_heavy_1_hash).unwrap());
        assert_eq!(
            storage.blocks().get_hash_by_height(1).unwrap(),
            Some(alt_short_1_hash)
        );
        assert_eq!(storage.blocks().get_hash_by_height(2).unwrap(), None);

        // Invalidate the last valid alternate -> returns None and leaves alt_short_1 marked invalid at height 1.
        let switched3 = handle_consensus_invalid_block(
            &storage,
            storage.blocks().as_ref(),
            1,
            &alt_short_1_hash,
        )
        .unwrap();
        assert_eq!(switched3, None);
        assert!(storage.chain().is_invalid(&alt_short_1_hash).unwrap());
        assert_eq!(
            storage.blocks().get_hash_by_height(1).unwrap(),
            Some(alt_short_1_hash)
        );
    }

    fn spend_of(prev: Hash, vout: u32, value: i64) -> Transaction {
        Transaction {
            version: 1,
            inputs: vec![TransactionInput {
                prevout: OutPoint {
                    hash: prev,
                    index: vout,
                },
                script_sig: vec![],
                sequence: SEQUENCE_FINAL as u64,
            }]
            .into(),
            outputs: vec![TransactionOutput {
                value,
                script_pubkey: vec![0x51],
            }]
            .into(),
            lock_time: 0,
        }
    }

    fn store_regtest_chain(
        storage: &Storage,
        genesis: &Block,
        genesis_hash: Hash,
        blocks: &[(u64, Block, Hash)],
    ) -> Vec<(u64, Block)> {
        storage.chain().initialize(&genesis.header).unwrap();
        storage
            .blocks()
            .store_header(&genesis_hash, &genesis.header)
            .unwrap();
        storage.blocks().store_height(0, &genesis_hash).unwrap();
        let mut feed = Vec::new();
        for (h, blk, hash) in blocks {
            storage.blocks().store_header(hash, &blk.header).unwrap();
            storage.blocks().store_height(*h, hash).unwrap();
            feed.push((*h, blk.clone()));
        }
        feed
    }

    fn coinbase_chain(
        n: u64,
        height1_spk: Vec<u8>,
    ) -> (Block, Hash, Vec<(u64, Block, Hash)>, Hash) {
        let genesis = blvm_protocol::genesis::regtest_genesis();
        let genesis_hash = blvm_consensus::block::block_header_hash(&genesis.header);
        let base_ts = genesis.header.timestamp + 60;
        let mut blocks = Vec::new();
        let mut prev = genesis_hash;
        let mut height1_txid = [0u8; 32];
        for h in 1..=n {
            let spk = if h == 1 {
                height1_spk.clone()
            } else {
                vec![0x51]
            };
            let cb = regtest_coinbase(h, h as u8, spk);
            if h == 1 {
                height1_txid = blvm_consensus::block::calculate_tx_id(&cb);
            }
            let (blk, hash) = mine_regtest_block(prev, base_ts + h * 10, vec![cb]);
            prev = hash;
            blocks.push((h, blk, hash));
        }
        (genesis, genesis_hash, blocks, height1_txid)
    }

    #[test]
    fn missing_input_of_unknown_txid_repairs_when_no_muhash_ran() {
        let dir = tempfile::TempDir::new().unwrap();
        let storage = Arc::new(Storage::new(dir.path()).unwrap());
        let (genesis, genesis_hash, valid, _) = coinbase_chain(100, vec![0x51]);
        let prev = valid[99].2;
        let base_ts = genesis.header.timestamp + 60;
        let never = [0x11u8; 32];
        let bad_cb = regtest_coinbase(101, 0xab, vec![0x51]);
        let bad_spend = spend_of(never, 0, 4_999_999_000);
        let (bad_101, bad_101_hash) =
            mine_regtest_block(prev, base_ts + 1010, vec![bad_cb, bad_spend]);
        let (bad_102, bad_102_hash) = mine_regtest_block(
            bad_101_hash,
            base_ts + 1020,
            vec![regtest_coinbase(102, 0xac, vec![0x51])],
        );
        let (good_101, good_101_hash) = mine_regtest_block(
            prev,
            base_ts + 1011,
            vec![regtest_coinbase(101, 0x01, vec![0x51])],
        );

        let mut feed = store_regtest_chain(&storage, &genesis, genesis_hash, &valid);
        storage
            .blocks()
            .store_header(&bad_101_hash, &bad_101.header)
            .unwrap();
        storage.blocks().store_height(101, &bad_101_hash).unwrap();
        storage
            .blocks()
            .store_header(&bad_102_hash, &bad_102.header)
            .unwrap();
        storage.blocks().store_height(102, &bad_102_hash).unwrap();
        storage
            .blocks()
            .store_header(&good_101_hash, &good_101.header)
            .unwrap();
        storage
            .blocks()
            .store_hash_height(101, &good_101_hash)
            .unwrap();
        feed.push((101, bad_101));
        feed.push((102, bad_102));

        let engine_path = dir.path().join("ibd_engine").join("utxo.db");
        std::fs::create_dir_all(engine_path.parent().unwrap()).unwrap();
        let err = run_loop_over_blocks(Arc::clone(&storage), &engine_path, 1, 102, &feed, true)
            .expect_err("spend of a txid that never existed must fail");
        assert!(
            !format!("{err:#}").contains("consensus-invalid missing input"),
            "the fold is off, so the first miss repairs: {err:#}"
        );
        assert!(
            !storage.chain().is_invalid(&bad_101_hash).unwrap(),
            "a first miss without a MuHash check must not mark the block"
        );
        assert!(
            crate::storage::ibd_autorepair::ibd_utxo_repair_flag_present(dir.path()),
            "an unknown prevout without a MuHash check requests repair"
        );
    }

    #[test]
    fn forward_spend_block_repairs_when_no_muhash_ran() {
        let dir = tempfile::TempDir::new().unwrap();
        let storage = Arc::new(Storage::new(dir.path()).unwrap());
        let (genesis, genesis_hash, valid, height1_txid) = coinbase_chain(100, vec![0x51]);
        let prev = valid[99].2;
        let base_ts = genesis.header.timestamp + 60;
        let cb = regtest_coinbase(101, 0x11, vec![0x51]);
        let tx2 = spend_of(height1_txid, 0, 4_999_999_000);
        let tx2_id = blvm_consensus::block::calculate_tx_id(&tx2);
        let tx1 = spend_of(tx2_id, 0, 4_999_998_000);
        let (bad_101, bad_101_hash) = mine_regtest_block(prev, base_ts + 1010, vec![cb, tx1, tx2]);
        let (good_101, good_101_hash) = mine_regtest_block(
            prev,
            base_ts + 1011,
            vec![regtest_coinbase(101, 0x01, vec![0x51])],
        );
        let mut feed = store_regtest_chain(&storage, &genesis, genesis_hash, &valid);
        storage
            .blocks()
            .store_header(&bad_101_hash, &bad_101.header)
            .unwrap();
        storage.blocks().store_height(101, &bad_101_hash).unwrap();
        storage
            .blocks()
            .store_header(&good_101_hash, &good_101.header)
            .unwrap();
        storage
            .blocks()
            .store_hash_height(101, &good_101_hash)
            .unwrap();
        feed.push((101, bad_101));

        let engine_path = dir.path().join("ibd_engine").join("utxo.db");
        std::fs::create_dir_all(engine_path.parent().unwrap()).unwrap();
        let err = run_loop_over_blocks(Arc::clone(&storage), &engine_path, 1, 101, &feed, true)
            .expect_err("forward intra-block spend must fail");
        assert!(
            !format!("{err:#}").contains("consensus-invalid missing input"),
            "the fold is off, so the first miss repairs: {err:#}"
        );
        assert!(
            err.to_string().contains("tx_idx=1") || format!("{err:#}").contains("tx_idx=1"),
            "C1 forward spend must be the failing input: {err:#}"
        );
        assert!(!storage.chain().is_invalid(&bad_101_hash).unwrap());
        assert!(crate::storage::ibd_autorepair::ibd_utxo_repair_flag_present(dir.path()));
    }

    #[test]
    #[serial_test::serial(ibd)]
    fn ibd_indexes_filters_on_both_storage_paths() {
        let dir = tempfile::TempDir::new().unwrap();
        let storage = Arc::new(Storage::new(dir.path()).unwrap());
        let (genesis, genesis_hash, mut chain, height1_txid) = coinbase_chain(100, vec![0x51]);
        let (blk, hash) = mine_regtest_block(
            chain[99].2,
            genesis.header.timestamp + 1070,
            vec![
                regtest_coinbase(101, 0x21, vec![0x52]),
                spend_of(height1_txid, 0, 4_999_999_000),
            ],
        );
        let expected =
            blvm_protocol::bip158::build_block_filter(&hash, &blk.transactions, &[vec![0x51]])
                .unwrap();
        chain.push((101, blk, hash));

        // The flush path: two earlier coins and a same-block spend in one block.
        let txid = blvm_consensus::block::calculate_tx_id;
        let with_script = |mut tx: Transaction, script: u8| {
            tx.outputs[0].script_pubkey = vec![script];
            tx
        };
        let parent = with_script(
            spend_of(txid(&chain[100].1.transactions[1]), 0, 4_999_998_000),
            0x53,
        );
        let mut child = with_script(spend_of(txid(&parent), 0, 9_999_997_000), 0x54);
        let other = spend_of(txid(&chain[1].1.transactions[0]), 0, 0).inputs[0].clone();
        child.inputs = vec![child.inputs[0].clone(), other].into();
        let (next, next_hash) = mine_regtest_block(
            hash,
            genesis.header.timestamp + 1080,
            vec![regtest_coinbase(102, 0x22, vec![0x55]), parent, child],
        );
        let next_expected = blvm_protocol::bip158::build_block_filter(
            &next_hash,
            &next.transactions,
            &[vec![0x51]],
        )
        .unwrap();
        chain.push((102, next, next_hash));
        let feed = store_regtest_chain(&storage, &genesis, genesis_hash, &chain);
        // Bodies already on disk take the skip path.
        for (h, blk, _) in &chain {
            if h % 2 == 1 {
                storage.blocks().store_block(blk).unwrap();
            }
        }
        let engine_path = dir.path().join("ibd_engine").join("utxo.db");
        std::fs::create_dir_all(engine_path.parent().unwrap()).unwrap();
        run_loop_over_blocks(Arc::clone(&storage), &engine_path, 1, 102, &feed, true).unwrap();

        for (h, _, hash) in &chain {
            assert!(
                storage.blocks().get_filter(hash).unwrap().is_some(),
                "body {h}"
            );
            assert!(
                storage.blocks().get_filter_header(hash).unwrap().is_some(),
                "header {h}"
            );
        }
        let (_, stored) = storage.blocks().get_filter(&hash).unwrap().unwrap();
        assert_eq!(&stored, expected.filter_data.as_ref());
        let (_, stored) = storage.blocks().get_filter(&next_hash).unwrap().unwrap();
        assert_eq!(&stored, next_expected.filter_data.as_ref());
        let tip = crate::storage::basic_filter_index::indexed_tip(&storage)
            .unwrap()
            .unwrap();
        assert_eq!((tip.height, tip.hash), (102, next_hash));
    }

    #[test]
    #[serial_test::serial(ibd)]
    fn spend_of_coin_already_spent_by_parent_stays_invalid() {
        let dir = tempfile::TempDir::new().unwrap();
        let storage = Arc::new(Storage::new(dir.path()).unwrap());
        let (genesis, genesis_hash, valid, height1_txid) = coinbase_chain(100, vec![0x51]);
        let prev = valid[99].2;
        let base_ts = genesis.header.timestamp + 60;
        let (blk_101, hash_101) = mine_regtest_block(
            prev,
            base_ts + 1010,
            vec![
                regtest_coinbase(101, 0x21, vec![0x51]),
                spend_of(height1_txid, 0, 4_999_999_000),
            ],
        );
        let (blk_102, hash_102) = mine_regtest_block(
            hash_101,
            base_ts + 1020,
            vec![
                regtest_coinbase(102, 0x22, vec![0x51]),
                spend_of(height1_txid, 0, 4_999_998_000),
            ],
        );
        let mut feed = store_regtest_chain(&storage, &genesis, genesis_hash, &valid);
        storage
            .blocks()
            .store_header(&hash_101, &blk_101.header)
            .unwrap();
        storage.blocks().store_height(101, &hash_101).unwrap();
        storage
            .blocks()
            .store_header(&hash_102, &blk_102.header)
            .unwrap();
        storage.blocks().store_height(102, &hash_102).unwrap();
        feed.push((101, blk_101));
        feed.push((102, blk_102));

        let engine_path = dir.path().join("ibd_engine").join("utxo.db");
        std::fs::create_dir_all(engine_path.parent().unwrap()).unwrap();
        let err = run_loop_over_blocks(Arc::clone(&storage), &engine_path, 1, 102, &feed, false)
            .expect_err("second spend of a connected coin must fail");
        assert!(
            format!("{err:#}")
                .contains(crate::storage::ibd_autorepair::DOUBLE_SPEND_OF_CONNECTED_BLOCK),
            "existing connected-block double-spend path must still fire: {err:#}"
        );
        assert!(storage.chain().is_invalid(&hash_102).unwrap());
        assert!(!crate::storage::ibd_autorepair::ibd_utxo_repair_flag_present(dir.path()));
        assert_eq!(storage.chain().get_height().unwrap(), Some(101));
    }

    #[test]
    fn old_coin_intra_block_double_spend_marks_invalid_without_repair() {
        let dir = tempfile::TempDir::new().unwrap();
        let storage = Arc::new(Storage::new(dir.path()).unwrap());
        let (genesis, genesis_hash, valid, height1_txid) = coinbase_chain(100, vec![0x51]);
        let prev = valid[99].2;
        let base_ts = genesis.header.timestamp + 60;
        let (bad_101, bad_101_hash) = mine_regtest_block(
            prev,
            base_ts + 1010,
            vec![
                regtest_coinbase(101, 0x31, vec![0x51]),
                spend_of(height1_txid, 0, 4_999_999_000),
                spend_of(height1_txid, 0, 4_999_998_000),
            ],
        );
        let mut feed = store_regtest_chain(&storage, &genesis, genesis_hash, &valid);
        storage
            .blocks()
            .store_header(&bad_101_hash, &bad_101.header)
            .unwrap();
        storage.blocks().store_height(101, &bad_101_hash).unwrap();
        feed.push((101, bad_101));

        let engine_path = dir.path().join("ibd_engine").join("utxo.db");
        std::fs::create_dir_all(engine_path.parent().unwrap()).unwrap();
        let err = run_loop_over_blocks(Arc::clone(&storage), &engine_path, 1, 101, &feed, false)
            .expect_err("two spends of one old coin in one block must fail");
        assert!(
            storage.chain().is_invalid(&bad_101_hash).unwrap(),
            "the block must be marked invalid, not retried: {err:#}"
        );
        assert!(
            !crate::storage::ibd_autorepair::ibd_utxo_repair_flag_present(dir.path()),
            "an intra-block double spend must not request repair: {err:#}"
        );
        assert!(
            format!("{err:#}")
                .contains(crate::storage::ibd_autorepair::INTRA_BLOCK_DOUBLE_SPEND_OLD_OUTPUT),
            "unexpected error: {err:#}"
        );
    }

    fn one_coin_engine(dir: &std::path::Path) -> (UtxoDatabase, [u8; 32]) {
        let path = dir.join("utxo_table.bin");
        let db = UtxoDatabase::open_with_commit_mode(&path, 64, true).unwrap();
        let genesis = blvm_protocol::genesis::regtest_genesis();
        let genesis_hash = blvm_consensus::block::block_header_hash(&genesis.header);
        let cb = regtest_coinbase(1, 1, vec![0x51]);
        let txid = blvm_consensus::block::calculate_tx_id(&cb);
        let (block, _) = mine_regtest_block(genesis_hash, genesis.header.timestamp + 60, vec![cb]);
        db.append(&block, &[txid], 1).unwrap();
        (db, txid)
    }

    /// A restart resumes the coins from the sealed commit, so the fold resumes from that
    /// commit too, not from the periodic chain-info save at another height.
    #[test]
    fn resume_takes_the_muhash_sealed_with_the_coins() {
        use crate::storage::ibd_utxo_muhash::resume_ibd_muhash;

        let dir = tempfile::TempDir::new().unwrap();
        let storage = crate::storage::Storage::new(&dir.path().join("chain")).unwrap();
        let (db, _txid) = one_coin_engine(dir.path());
        let sealed = db.live_set_muhash_bytes().unwrap();
        db.note_seal_muhash(&sealed);
        db.seal_commit(db.contiguous_length(), [1u8; 32], b"undo")
            .unwrap();

        let mut saved_elsewhere = blvm_muhash::MuHash3072::new();
        saved_elsewhere.insert_mut(&[7u8; 40]);
        storage
            .chain()
            .persist_ibd_utxo_muhash_running_only(&saved_elsewhere.serialize_running_state())
            .unwrap();

        let start = db.contiguous_length() as u64 + 1;
        let resumed = resume_ibd_muhash(storage.chain(), Some(&db), start)
            .unwrap()
            .expect("the sealed commit carries a MuHash");
        assert_eq!(
            resumed.serialize_running_state().as_slice(),
            sealed.as_slice()
        );
        assert!(
            resume_ibd_muhash(storage.chain(), Some(&db), start + 1)
                .unwrap()
                .is_none(),
            "a session that does not start right after the seal has no MuHash to resume"
        );
    }

    #[test]
    fn fast_path_miss_of_a_held_coin_requests_repair() {
        use crate::node::parallel_ibd::{ConsensusBlockInvalid, should_mark_block_invalid};
        use crate::storage::ibd_autorepair::{
            MissingInputFacts, apply_missing_input_policy, set_ibd_utxo_repair_flag,
            validation_error_suggests_utxo_repair,
        };
        use crate::storage::ibd_engine::outpoint_to_output_key;

        let dir = tempfile::TempDir::new().unwrap();
        let (db, txid) = one_coin_engine(dir.path());
        let key = outpoint_to_output_key(&OutPoint {
            hash: txid,
            index: 0,
        });
        assert!(db.has_live_add_before(&key, 2));
        db.test_force_fast_path_miss();
        assert!(!db.has_live_add_before(&key, 2));
        assert!(db.has_live_add_bypass(&key, 2));
        assert_eq!(db.missing_input_lookup_path(), "ram_index");
        let err = anyhow::Error::new(ConsensusBlockInvalid {
            height: 2,
            reason: format!(
                "UTXO not found for input 0 (prevout {}:0 tx_idx=1)",
                hex::encode(txid)
            ),
        });
        let decided = apply_missing_input_policy(
            err,
            &[9u8; 32],
            Some(dir.path()),
            MissingInputFacts {
                live_add: Some(false),
                bypass_found: true,
                same_block_prior_spend: false,
                integrity_ok: db.missing_input_engine_intact(None),
                muhash_corroborated: false,
            },
        );
        assert!(
            validation_error_suggests_utxo_repair(&decided),
            "a lookup miss must request repair: {decided:#}"
        );
        assert!(!should_mark_block_invalid(&decided));
        set_ibd_utxo_repair_flag(dir.path()).unwrap();
        assert!(crate::storage::ibd_autorepair::ibd_utxo_repair_flag_present(dir.path()));
    }

    #[test]
    fn spill_after_seal_marks_unknown_spend_invalid() {
        use crate::node::parallel_ibd::{ConsensusBlockInvalid, should_mark_block_invalid};
        use crate::storage::ibd_autorepair::{
            MissingInputFacts, apply_missing_input_policy, validation_error_suggests_utxo_repair,
        };
        let dir = tempfile::TempDir::new().unwrap();
        let (db, _) = one_coin_engine(dir.path());
        let sealed = db.live_set_muhash_bytes().unwrap();
        db.note_seal_muhash(&sealed);
        db.seal_commit(1, [0u8; 32], b"undo").unwrap();
        let spilled = db.test_flush_memory_to_disk().unwrap();
        assert!(
            spilled > 0,
            "the spill must write the memory age to a new segment"
        );
        assert!(
            db.sealed_commit_matches_files(),
            "a segment written after the seal is not corruption"
        );
        assert!(
            db.missing_input_muhash_corroborated(None),
            "the sealed MuHash still matches after the coins spill to a new segment"
        );
        let err = anyhow::Error::new(ConsensusBlockInvalid {
            height: 2,
            reason: "UTXO not found for input 0 (prevout 1111111111111111111111111111111111111111111111111111111111111111:0 tx_idx=1)".into(),
        });
        let integrity_ok = db.missing_input_engine_intact(None);
        assert!(integrity_ok);
        let decided = apply_missing_input_policy(
            err,
            &[3u8; 32],
            Some(dir.path()),
            MissingInputFacts {
                live_add: Some(false),
                bypass_found: false,
                same_block_prior_spend: false,
                integrity_ok,
                muhash_corroborated: true,
            },
        );
        assert!(should_mark_block_invalid(&decided), "{decided:#}");
        assert!(!validation_error_suggests_utxo_repair(&decided));
    }

    #[test]
    fn dropped_memory_add_is_not_marked_invalid() {
        use crate::node::parallel_ibd::{ConsensusBlockInvalid, should_mark_block_invalid};
        use crate::storage::ibd_autorepair::{
            MissingInputFacts, apply_missing_input_policy, validation_error_suggests_utxo_repair,
        };
        use crate::storage::ibd_engine::outpoint_to_output_key;

        let dir = tempfile::TempDir::new().unwrap();
        let (db, txid) = one_coin_engine(dir.path());
        let path = dir.path().join("utxo_table.bin");
        let key = outpoint_to_output_key(&OutPoint {
            hash: txid,
            index: 0,
        });
        let before = db.live_set_muhash_bytes().unwrap();
        db.note_seal_muhash(&before);
        db.seal_commit(db.contiguous_length(), [1u8; 32], b"undo")
            .unwrap();
        match crate::storage::ibd_engine::commit::load_slot(&path).unwrap() {
            crate::storage::ibd_engine::commit::SlotLoad::Record(rec) => {
                assert_eq!(rec.height, db.contiguous_length());
                assert!(rec.muhash.is_some(), "the seal worker stores the fold");
            }
            crate::storage::ibd_engine::commit::SlotLoad::Absent => {
                panic!("seal_commit did not publish")
            }
        }
        assert!(db.missing_input_engine_intact(None));
        assert!(db.missing_input_muhash_corroborated(None));
        assert!(db.test_forget_live_add(&key));
        assert!(!db.has_live_add_bypass(&key, db.contiguous_length() + 1));
        assert!(
            db.sealed_commit_matches_files(),
            "forgetting an index entry must not change the sealed files"
        );
        assert!(
            !db.missing_input_engine_intact(None),
            "the sealed MuHash must see the lost Add"
        );
        assert!(!db.missing_input_muhash_corroborated(None));
        let err = anyhow::Error::new(ConsensusBlockInvalid {
            height: 2,
            reason: format!(
                "UTXO not found for input 0 (prevout {}:0 tx_idx=1)",
                hex::encode(txid)
            ),
        });
        let decided = apply_missing_input_policy(
            err,
            &[4u8; 32],
            Some(dir.path()),
            MissingInputFacts {
                live_add: Some(false),
                bypass_found: false,
                same_block_prior_spend: false,
                integrity_ok: false,
                muhash_corroborated: false,
            },
        );
        assert!(validation_error_suggests_utxo_repair(&decided));
        assert!(!should_mark_block_invalid(&decided));
    }

    #[test]
    fn fold_off_past_seal_dropped_add_repairs_then_backstop_marks() {
        use crate::node::parallel_ibd::{ConsensusBlockInvalid, should_mark_block_invalid};
        use crate::storage::ibd_autorepair::{
            MissingInputFacts, apply_missing_input_policy, clear_ibd_utxo_repair_flag,
            set_ibd_utxo_repair_flag, validation_error_suggests_utxo_repair,
        };
        use crate::storage::ibd_engine::outpoint_to_output_key;

        let dir = tempfile::TempDir::new().unwrap();
        let (db, txid) = one_coin_engine(dir.path());
        db.seal_commit(1, [9u8; 32], b"").unwrap();
        let cb = regtest_coinbase(2, 2, vec![0x51]);
        let txid2 = blvm_consensus::block::calculate_tx_id(&cb);
        let (block2, _) = mine_regtest_block([9u8; 32], 1_700_000_000, vec![cb]);
        db.append(&block2, &[txid2], 2).unwrap();
        assert!(
            db.contiguous_length() > 1,
            "the engine must move past the seal"
        );
        let key = outpoint_to_output_key(&OutPoint {
            hash: txid,
            index: 0,
        });
        assert!(db.test_forget_live_add(&key));
        assert!(!db.has_live_add_bypass(&key, db.contiguous_length() + 1));
        assert!(db.sealed_commit_matches_files());
        let integrity_ok = db.missing_input_engine_intact(None);
        assert!(
            integrity_ok,
            "file integrity passes when the fold is off and the Add lived only in memory"
        );
        assert!(
            !db.missing_input_muhash_corroborated(None),
            "no MuHash check ran"
        );
        let hash = [0xABu8; 32];
        let miss = || {
            anyhow::Error::new(ConsensusBlockInvalid {
                height: 3,
                reason: format!(
                    "UTXO not found for input 0 (prevout {}:0 tx_idx=1)",
                    hex::encode(txid)
                ),
            })
        };
        let facts = MissingInputFacts {
            live_add: Some(false),
            bypass_found: false,
            same_block_prior_spend: false,
            integrity_ok,
            muhash_corroborated: false,
        };
        let first = apply_missing_input_policy(miss(), &hash, Some(dir.path()), facts);
        assert!(
            validation_error_suggests_utxo_repair(&first),
            "without a MuHash check the first miss must repair, not mark: {first:#}"
        );
        assert!(!should_mark_block_invalid(&first));
        set_ibd_utxo_repair_flag(dir.path()).unwrap();
        clear_ibd_utxo_repair_flag(dir.path()).unwrap();
        let second = apply_missing_input_policy(
            miss(),
            &hash,
            Some(dir.path()),
            MissingInputFacts {
                live_add: Some(false),
                bypass_found: false,
                same_block_prior_spend: false,
                integrity_ok,
                muhash_corroborated: false,
            },
        );
        assert!(
            should_mark_block_invalid(&second),
            "the same hash after a clean repair is invalid: {second:#}"
        );
        assert!(!validation_error_suggests_utxo_repair(&second));
    }

    #[test]
    fn truncated_sealed_segment_fails_the_file_check() {
        use crate::storage::ibd_engine::commit::{self, SlotLoad};

        let dir = tempfile::TempDir::new().unwrap();
        let (db, _) = one_coin_engine(dir.path());
        db.test_spill_new_segment().unwrap();
        db.seal_commit(1, [2u8; 32], b"undo").unwrap();
        let path = dir.path().join("utxo_table.bin");
        let rec = match commit::load_slot(&path).unwrap() {
            SlotLoad::Record(rec) => rec,
            SlotLoad::Absent => panic!("seal did not publish"),
        };
        assert_eq!(rec.segments.len(), rec.segment_lens.len());
        assert!(!rec.segments.is_empty());
        assert!(db.sealed_commit_matches_files());
        let seg_path = {
            let mut seg = path.into_os_string();
            seg.push(".segs");
            std::path::PathBuf::from(seg).join(&rec.segments[0])
        };
        let recorded = rec.segment_lens[0];
        assert!(recorded > 0);
        let file = std::fs::OpenOptions::new()
            .write(true)
            .open(&seg_path)
            .unwrap();
        file.set_len(recorded - 1).unwrap();
        assert!(
            !db.sealed_commit_matches_files(),
            "a truncated sealed segment is not intact"
        );
    }

    #[test]
    fn unreadable_segment_metadata_fails_the_seal_and_keeps_the_previous_slot() {
        use std::os::unix::fs::PermissionsExt;

        use crate::storage::ibd_engine::commit::{self, SlotLoad};

        let dir = tempfile::TempDir::new().unwrap();
        let (db, _) = one_coin_engine(dir.path());
        db.test_spill_new_segment().unwrap();
        db.seal_commit(1, [1u8; 32], b"undo").unwrap();
        let path = dir.path().join("utxo_table.bin");
        let first = match commit::load_slot(&path).unwrap() {
            SlotLoad::Record(rec) => rec,
            SlotLoad::Absent => panic!("first seal did not publish"),
        };
        assert_eq!(first.height, 1);
        assert!(!first.segments.is_empty());

        let genesis = blvm_protocol::genesis::regtest_genesis();
        let genesis_hash = blvm_consensus::block::block_header_hash(&genesis.header);
        let cb = regtest_coinbase(2, 1, vec![0x51]);
        let txid = blvm_consensus::block::calculate_tx_id(&cb);
        let (block, _) = mine_regtest_block(genesis_hash, genesis.header.timestamp + 120, vec![cb]);
        db.append(&block, &[txid], 2).unwrap();

        let seg_dir = {
            let mut seg = path.clone().into_os_string();
            seg.push(".segs");
            std::path::PathBuf::from(seg)
        };
        let previous_mode = std::fs::metadata(&seg_dir).unwrap().permissions();
        struct RestoreMode<'a>(&'a std::path::Path, std::fs::Permissions);
        impl Drop for RestoreMode<'_> {
            fn drop(&mut self) {
                let _ = std::fs::set_permissions(self.0, self.1.clone());
            }
        }
        std::fs::set_permissions(&seg_dir, std::fs::Permissions::from_mode(0)).unwrap();
        let _restore = RestoreMode(&seg_dir, previous_mode);

        let err = db
            .seal_commit(2, [3u8; 32], b"undo-2")
            .expect_err("a failed segment stat must fail the seal");
        assert!(
            format!("{err:#}").contains("seal segment"),
            "unexpected seal error: {err:#}"
        );
        drop(_restore);
        match commit::load_slot(&path).unwrap() {
            SlotLoad::Record(rec) => {
                assert_eq!(rec.generation, first.generation);
                assert_eq!(rec.height, first.height);
                assert_eq!(rec.segments, first.segments);
            }
            SlotLoad::Absent => panic!("failed seal dropped the earlier commit record"),
        }
    }
}

#[serial_test::serial(ibd)]
#[test]
fn background_session_does_not_replace_or_clear_the_live_assigner() {
    use crate::node::parallel_ibd::chunk_assigner::ChunkAssigner;
    use std::sync::Arc;

    let live = Arc::new(ChunkAssigner::new(
        vec![(1, 2)],
        vec!["live".into()],
        Arc::new(std::sync::atomic::AtomicU64::new(0)),
        1,
        true,
    ));
    live.set_header_tip(42);
    let background = Arc::new(ChunkAssigner::new(
        vec![(1, 2)],
        vec!["background".into()],
        Arc::new(std::sync::atomic::AtomicU64::new(0)),
        1,
        true,
    ));
    background.set_header_tip(7);

    clear_live_assigner();
    publish_session_assigner(true, &live);
    assert_eq!(live_header_tip(), 42);
    publish_session_assigner(false, &background);
    assert_eq!(live_header_tip(), 42);
    retire_session_assigner(false);
    assert_eq!(live_header_tip(), 42);
    retire_session_assigner(true);
    assert_eq!(live_header_tip(), 0);
}

#[test]
fn background_parallel_ibd_does_not_claim_the_live_session() {
    let ibd = ParallelIBD::new(ParallelIBDConfig::default()).with_live_session(false);
    assert!(!ibd.live_session());
    let live = ParallelIBD::new(ParallelIBDConfig::default());
    assert!(live.live_session());
}

#[serial_test::serial(ibd)]
#[test]
fn background_session_id_is_independent_of_the_live_ibd_session() {
    let live_before = PARALLEL_IBD_SESSION_ID.load(Ordering::Acquire);
    let background = BACKGROUND_IBD_SESSION_ID.fetch_add(1, Ordering::AcqRel) + 1;
    PARALLEL_IBD_SESSION_ID.fetch_add(1, Ordering::AcqRel);
    assert_eq!(
        BACKGROUND_IBD_SESSION_ID.load(Ordering::Acquire),
        background
    );
    PARALLEL_IBD_SESSION_ID.store(live_before, Ordering::Release);
}

#[serial_test::serial(ibd)]
#[test]
fn ibd_flush_records_the_witnessed_bit_for_every_chunk() {
    use crate::storage::database::DatabaseBackend;
    assert_ibd_flush_records_bits(DatabaseBackend::Heed3);
    #[cfg(feature = "rocksdb")]
    assert_ibd_flush_records_bits(DatabaseBackend::RocksDB);
    #[cfg(feature = "redb")]
    assert_ibd_flush_records_bits(DatabaseBackend::Redb);
}

fn assert_ibd_flush_records_bits(backend: crate::storage::database::DatabaseBackend) {
    use crate::storage::database::{Database, create_database};
    use blvm_protocol::{OutPoint, Transaction, TransactionInput, TransactionOutput};

    let dir = tempfile::tempdir().unwrap();
    let db: Arc<dyn Database> = Arc::from(create_database(dir.path(), backend, None).unwrap());
    let store = crate::storage::blockstore::BlockStore::new(Arc::clone(&db)).unwrap();
    let mut pending = Vec::new();
    let mut expected = Vec::new();
    // 52 blocks cross the 50-block chunk boundary.
    for height in 1..=52u64 {
        let block = Block {
            header: BlockHeader {
                version: 1,
                timestamp: 1_600_000_000 + height,
                nonce: height,
                ..Default::default()
            },
            transactions: vec![Transaction {
                version: 1,
                inputs: blvm_protocol::tx_inputs![TransactionInput {
                    prevout: OutPoint {
                        hash: [3; 32],
                        index: 0,
                    },
                    sequence: 0xffff_ffff,
                    script_sig: vec![1, 2, 3],
                }],
                outputs: blvm_protocol::tx_outputs![TransactionOutput {
                    value: 50,
                    script_pubkey: vec![0x51],
                }],
                lock_time: 0,
            }]
            .into(),
        };
        let filled = height % 2 == 0;
        let witnesses = if filled {
            vec![vec![vec![vec![0xab]]]]
        } else {
            Vec::new()
        };
        let flat = crate::node::parallel_ibd::types::shared_block_from_owned(&block, &witnesses)
            .expect("flat");
        expected.push((store.get_block_hash(&block), filled));
        pending.push((
            flat,
            height,
            blvm_consensus::reorganization::BlockUndoLog::new(),
        ));
    }
    pending.reverse();
    ParallelIBD::do_flush_to_storage(&store, None, pending, IbdBlockFlushOpts::default()).unwrap();
    let bits = db.open_tree("block_witnessed").unwrap();
    for (hash, filled) in expected {
        assert!(store.has_block_body(&hash).unwrap());
        assert_eq!(
            bits.get(hash.as_slice()).unwrap(),
            Some(vec![u8::from(filled)])
        );
    }
}
