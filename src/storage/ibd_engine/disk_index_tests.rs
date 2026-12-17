use super::super::types::{OutputId, OutputKV};
use super::*;
use std::sync::{Mutex, MutexGuard};

fn hot_pin_env_lock() -> MutexGuard<'static, ()> {
    static LOCK: Mutex<()> = Mutex::new(());
    LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

#[serial_test::serial(ibd)]
#[test]
fn disk_fan_in_env_default_and_clamp() {
    // SAFETY: single-threaded test; env restored before exit.
    unsafe {
        std::env::remove_var("BLVM_IBD_DISK_FAN_IN");
        assert_eq!(disk_fan_in_from_env(), 8);
        std::env::set_var("BLVM_IBD_DISK_FAN_IN", "4");
        assert_eq!(disk_fan_in_from_env(), 4);
        std::env::set_var("BLVM_IBD_DISK_FAN_IN", "1");
        assert_eq!(disk_fan_in_from_env(), 2);
        std::env::set_var("BLVM_IBD_DISK_FAN_IN", "99");
        assert_eq!(disk_fan_in_from_env(), 32);
        std::env::remove_var("BLVM_IBD_DISK_FAN_IN");
    }
}

/// dest-bc after M0+M6 fold: 20M chunks at front, remaining megas. Next pair
/// must eat a mega, not re-merge chunk 0 with the newest mega.
#[test]
fn dest_bc_stall_pair_indices_eats_mega_not_front_chunk() {
    let counts = [4usize, 4, 4, 9, 9, 9, 9, 9];
    assert_eq!(stall_pair_indices(&counts, 4), Some((3, 7)));
}

/// dest-bc 144G: old Adds in a tiny front seg, Deletes in the newest mega.
#[test]
fn dest_bc_stall_pair_indices_oldest_add_plus_newest_mega() {
    let counts = [1usize, 1, 1, 9];
    assert_eq!(stall_pair_indices(&counts, 4), Some((0, 3)));
}

/// dest-bc Deletes live in later megas, not the newest 20M spill. Pair both
/// megas — `(1, 3)` would merge a mega with a chunk and leave the spend.
#[test]
fn dest_bc_stall_pair_indices_last_oversized_not_newest_chunk() {
    let counts = [4usize, 9, 9, 4];
    assert_eq!(stall_pair_indices(&counts, 4), Some((1, 2)));
    let front_mega = [9usize, 4, 4, 4];
    assert_eq!(stall_pair_indices(&front_mega, 4), Some((0, 3)));
}

#[test]
fn dest_bc_checkpoint_allcold_write_ok_dest_ba_not_144g() {
    assert!(checkpoint_allcold_write_ok(1, 9, 8, 4));
    assert!(checkpoint_allcold_write_ok(
        5,
        20_000_000 * 5,
        8,
        20_000_000
    ));
    assert!(checkpoint_allcold_write_ok(9, 18, 8, 20_000_000));
    assert!(
        !checkpoint_allcold_write_ok(18, 72, 8, 4),
        "dest-bc leftover 20M chunks must not AllCold-write 144G"
    );
}

#[serial_test::serial(ibd)]
#[test]
fn register_seg_hot_pins_seed_when_eligible() {
    let _guard = hot_pin_env_lock();
    // SAFETY: exclusive via hot_pin_env_lock; env restored before exit.
    unsafe {
        std::env::set_var("BLVM_IBD_HOT_PIN", "1");
        std::env::set_var("BLVM_IBD_HOT_PIN_MIN_ENTRIES", "2");
        std::env::set_var("BLVM_IBD_HOT_PIN_MAX_ENTRIES", "1000");
        std::env::remove_var("BLVM_IBD_HOT_PIN_MAX_SEGS");
    }
    let tmp = tempfile::tempdir().expect("tempdir");
    let (disk, _) = DiskIndex::new_empty(tmp.path()).expect("DiskIndex");
    let k0 = {
        let mut k = [0u8; 36];
        k[0] = 9;
        k
    };
    let k1 = {
        let mut k = [0u8; 36];
        k[0] = 10;
        k
    };
    let entries = vec![
        OutputKV::new_add(k0, 100, 1000),
        OutputKV::new_add(k1, 101, 1001),
    ];
    // Streaming seed path: write without pin, then register_seg installs HotPin.
    let seg = DiskSegment::write_from_slice(tmp.path(), 0, (100, 101), &entries)
        .expect("write_from_slice");
    assert!(!seg.has_hot_body());
    disk.register_seg(seg);
    assert!(disk.segments.read()[0].has_hot_body());

    let keys = [k0, k1];
    let mut ids = [OutputId::MAX, OutputId::MAX];
    disk.batch_query(&keys, &mut ids, 200);
    assert_eq!(ids[0], 1000);
    assert_eq!(ids[1], 1001);

    unsafe {
        std::env::remove_var("BLVM_IBD_HOT_PIN");
        std::env::remove_var("BLVM_IBD_HOT_PIN_MIN_ENTRIES");
        std::env::remove_var("BLVM_IBD_HOT_PIN_MAX_ENTRIES");
    }
    std::mem::forget(tmp);
}

#[serial_test::serial(ibd)]
#[test]
fn compact_skips_hot_pin_seed_prefix() {
    let _guard = hot_pin_env_lock();
    unsafe {
        std::env::set_var("BLVM_IBD_HOT_PIN", "1");
        std::env::set_var("BLVM_IBD_HOT_PIN_MIN_ENTRIES", "2");
        std::env::set_var("BLVM_IBD_HOT_PIN_MAX_ENTRIES", "1000");
        std::env::set_var("BLVM_IBD_HOT_PIN_MAX_SEGS", "2");
        std::env::set_var("BLVM_IBD_DISK_FAN_IN", "3");
        std::env::remove_var("BLVM_IBD_ASYNC_DISK_SPILL");
    }
    let tmp = tempfile::tempdir().expect("tempdir");
    let (disk, _) = DiskIndex::new_empty(tmp.path()).expect("DiskIndex");
    let disk = Arc::new(disk);
    let mk = |b: u8| {
        let mut k = [0u8; 36];
        k[0] = b;
        k
    };
    disk.register_seg(
        DiskSegment::write_from_slice(
            tmp.path(),
            0,
            (1, 1),
            &[
                OutputKV::new_add(mk(1), 1, 10),
                OutputKV::new_add(mk(2), 1, 11),
            ],
        )
        .expect("seed"),
    );
    // MAX_SEGS=2 → seed + newest hot; need ≥3 cold spills → push 4 megas.
    for i in 0u8..4 {
        let b = 10 + i * 2;
        let h = 10 + i32::from(i);
        disk.push_run_no_compact(MemoryRun::build(vec![
            OutputKV::new_add(mk(b), h, 100 + u64::from(i)),
            OutputKV::new_add(mk(b + 1), h, 200 + u64::from(i)),
        ]))
        .expect("spill");
    }
    assert!(
        disk.segments.read()[0].has_hot_body(),
        "seed pinned before compact"
    );
    assert!(
        disk.compactable_count() >= 3,
        "cold={}",
        disk.compactable_count()
    );
    // Bypass min-interval throttle used by compact_oldest_if_needed.
    disk.do_compact_plain().expect("compact");
    let segs = disk.segments.read();
    assert!(segs[0].has_hot_body(), "seed HotPin must survive compact");
    assert!(
        segs.iter().filter(|s| s.has_hot_body()).count() >= 1,
        "at least seed still pinned"
    );
    unsafe {
        std::env::remove_var("BLVM_IBD_HOT_PIN");
        std::env::remove_var("BLVM_IBD_HOT_PIN_MIN_ENTRIES");
        std::env::remove_var("BLVM_IBD_HOT_PIN_MAX_ENTRIES");
        std::env::remove_var("BLVM_IBD_HOT_PIN_MAX_SEGS");
        std::env::remove_var("BLVM_IBD_DISK_FAN_IN");
    }
    std::mem::forget(tmp);
}

#[serial_test::serial(ibd)]
#[test]
fn hot_pin_max_segs2_keeps_seed_and_newest() {
    let _guard = hot_pin_env_lock();
    // SAFETY: exclusive via hot_pin_env_lock; env restored before exit.
    unsafe {
        std::env::set_var("BLVM_IBD_HOT_PIN", "1");
        std::env::set_var("BLVM_IBD_HOT_PIN_MIN_ENTRIES", "2");
        std::env::set_var("BLVM_IBD_HOT_PIN_MAX_ENTRIES", "1000");
        std::env::set_var("BLVM_IBD_HOT_PIN_MAX_SEGS", "2");
    }
    let tmp = tempfile::tempdir().expect("tempdir");
    let (disk, _) = DiskIndex::new_empty(tmp.path()).expect("DiskIndex");
    let disk = Arc::new(disk);
    let mk = |b: u8| {
        let mut k = [0u8; 36];
        k[0] = b;
        k
    };
    let seed = vec![
        OutputKV::new_add(mk(1), 1, 10),
        OutputKV::new_add(mk(2), 1, 11),
    ];
    let seg = DiskSegment::write_from_slice(tmp.path(), 0, (1, 1), &seed).expect("seed write");
    disk.register_seg(seg);
    disk.push_run_no_compact(MemoryRun::build(vec![
        OutputKV::new_add(mk(3), 2, 20),
        OutputKV::new_add(mk(4), 2, 21),
    ]))
    .expect("spill1");
    disk.push_run_no_compact(MemoryRun::build(vec![
        OutputKV::new_add(mk(5), 3, 30),
        OutputKV::new_add(mk(6), 3, 31),
    ]))
    .expect("spill2");
    let segs = disk.segments.read();
    assert_eq!(segs.len(), 3);
    assert!(segs[0].has_hot_body(), "seed must stay pinned");
    assert!(!segs[1].has_hot_body(), "middle spill must be trimmed");
    assert!(segs[2].has_hot_body(), "newest spill must be pinned");
    unsafe {
        std::env::remove_var("BLVM_IBD_HOT_PIN");
        std::env::remove_var("BLVM_IBD_HOT_PIN_MIN_ENTRIES");
        std::env::remove_var("BLVM_IBD_HOT_PIN_MAX_ENTRIES");
        std::env::remove_var("BLVM_IBD_HOT_PIN_MAX_SEGS");
    }
    std::mem::forget(tmp);
}

#[serial_test::serial(ibd)]
#[test]
fn hot_pin_max_segs3_keeps_seed_and_two_newest() {
    let _guard = hot_pin_env_lock();
    unsafe {
        std::env::set_var("BLVM_IBD_HOT_PIN", "1");
        std::env::set_var("BLVM_IBD_HOT_PIN_MIN_ENTRIES", "2");
        std::env::set_var("BLVM_IBD_HOT_PIN_MAX_ENTRIES", "1000");
        std::env::set_var("BLVM_IBD_HOT_PIN_MAX_SEGS", "3");
    }
    let tmp = tempfile::tempdir().expect("tempdir");
    let (disk, _) = DiskIndex::new_empty(tmp.path()).expect("DiskIndex");
    let disk = Arc::new(disk);
    let mk = |b: u8| {
        let mut k = [0u8; 36];
        k[0] = b;
        k
    };
    let seed = vec![
        OutputKV::new_add(mk(1), 1, 10),
        OutputKV::new_add(mk(2), 1, 11),
    ];
    disk.register_seg(DiskSegment::write_from_slice(tmp.path(), 0, (1, 1), &seed).expect("seed"));
    for (i, base) in [(2u8, 20u64), (3, 30), (4, 40)].into_iter().enumerate() {
        let h = (i + 2) as i32;
        disk.push_run_no_compact(MemoryRun::build(vec![
            OutputKV::new_add(mk(base.0), h, base.1),
            OutputKV::new_add(mk(base.0 + 1), h, base.1 + 1),
        ]))
        .expect("spill");
    }
    let segs = disk.segments.read();
    assert_eq!(segs.len(), 4);
    assert!(segs[0].has_hot_body(), "seed");
    assert!(!segs[1].has_hot_body(), "oldest spill trimmed");
    assert!(segs[2].has_hot_body(), "2nd newest");
    assert!(segs[3].has_hot_body(), "newest");
    unsafe {
        std::env::remove_var("BLVM_IBD_HOT_PIN");
        std::env::remove_var("BLVM_IBD_HOT_PIN_MIN_ENTRIES");
        std::env::remove_var("BLVM_IBD_HOT_PIN_MAX_ENTRIES");
        std::env::remove_var("BLVM_IBD_HOT_PIN_MAX_SEGS");
    }
    std::mem::forget(tmp);
}

#[serial_test::serial(ibd)]
#[test]
fn hot_pin_serves_batch_query_and_clears_on_demand() {
    let _guard = hot_pin_env_lock();
    // SAFETY: exclusive via hot_pin_env_lock; env restored before exit.
    unsafe {
        std::env::set_var("BLVM_IBD_HOT_PIN", "1");
        std::env::set_var("BLVM_IBD_HOT_PIN_MIN_ENTRIES", "2");
        std::env::set_var("BLVM_IBD_HOT_PIN_MAX_ENTRIES", "1000");
        std::env::remove_var("BLVM_IBD_HOT_PIN_MAX_SEGS");
    }
    let tmp = tempfile::tempdir().expect("tempdir");
    let (disk, _) = DiskIndex::new_empty(tmp.path()).expect("DiskIndex");
    let disk = Arc::new(disk);
    let k0 = {
        let mut k = [0u8; 36];
        k[0] = 1;
        k
    };
    let k1 = {
        let mut k = [0u8; 36];
        k[0] = 2;
        k
    };
    let run = MemoryRun::build(vec![
        OutputKV::new_add(k0, 10, 100),
        OutputKV::new_add(k1, 11, 101),
    ]);
    disk.push_run_no_compact(run).expect("push");
    assert!(disk.segments.read()[0].has_hot_body());

    let keys = [k0, k1];
    let mut ids = [OutputId::MAX, OutputId::MAX];
    disk.batch_query(&keys, &mut ids, 100);
    assert_eq!(ids[0], 100);
    assert_eq!(ids[1], 101);

    disk.clear_all_hot_pins();
    assert!(!disk.segments.read()[0].has_hot_body());
    // Still correct via pread after pin drop.
    let mut ids2 = [OutputId::MAX, OutputId::MAX];
    disk.batch_query(&keys, &mut ids2, 100);
    assert_eq!(ids2[0], 100);
    assert_eq!(ids2[1], 101);

    unsafe {
        std::env::remove_var("BLVM_IBD_HOT_PIN");
        std::env::remove_var("BLVM_IBD_HOT_PIN_MIN_ENTRIES");
        std::env::remove_var("BLVM_IBD_HOT_PIN_MAX_ENTRIES");
    }
    std::mem::forget(tmp);
}

#[serial_test::serial(ibd)]
#[test]
fn clear_hot_pins_keep_seed_preserves_oldest() {
    let _guard = hot_pin_env_lock();
    unsafe {
        std::env::set_var("BLVM_IBD_HOT_PIN", "1");
        std::env::set_var("BLVM_IBD_HOT_PIN_MIN_ENTRIES", "2");
        std::env::set_var("BLVM_IBD_HOT_PIN_MAX_ENTRIES", "1000");
        std::env::set_var("BLVM_IBD_HOT_PIN_MAX_SEGS", "2");
    }
    let tmp = tempfile::tempdir().expect("tempdir");
    let (disk, _) = DiskIndex::new_empty(tmp.path()).expect("DiskIndex");
    let disk = Arc::new(disk);
    let mk = |b: u8| {
        let mut k = [0u8; 36];
        k[0] = b;
        k
    };
    disk.push_run_no_compact(MemoryRun::build(vec![
        OutputKV::new_add(mk(1), 10, 100),
        OutputKV::new_add(mk(2), 11, 101),
    ]))
    .expect("seed");
    disk.push_run_no_compact(MemoryRun::build(vec![
        OutputKV::new_add(mk(3), 12, 102),
        OutputKV::new_add(mk(4), 13, 103),
    ]))
    .expect("newest");
    disk.clear_hot_pins_keep_seed();
    let segs = disk.segments.read();
    assert!(segs[0].has_hot_body(), "seed survives pressure clear");
    assert!(!segs[1].has_hot_body(), "newest dropped");
    unsafe {
        std::env::remove_var("BLVM_IBD_HOT_PIN");
        std::env::remove_var("BLVM_IBD_HOT_PIN_MIN_ENTRIES");
        std::env::remove_var("BLVM_IBD_HOT_PIN_MAX_ENTRIES");
        std::env::remove_var("BLVM_IBD_HOT_PIN_MAX_SEGS");
    }
    std::mem::forget(tmp);
}

#[serial_test::serial(ibd)]
#[test]
fn hot_pin_max_segs_keeps_prior_mega() {
    let _guard = hot_pin_env_lock();
    // SAFETY: exclusive via hot_pin_env_lock; env restored before exit.
    unsafe {
        std::env::set_var("BLVM_IBD_HOT_PIN", "1");
        std::env::set_var("BLVM_IBD_HOT_PIN_MIN_ENTRIES", "2");
        std::env::set_var("BLVM_IBD_HOT_PIN_MAX_ENTRIES", "1000");
        std::env::set_var("BLVM_IBD_HOT_PIN_MAX_SEGS", "2");
    }
    let tmp = tempfile::tempdir().expect("tempdir");
    let (disk, _) = DiskIndex::new_empty(tmp.path()).expect("DiskIndex");
    let disk = Arc::new(disk);
    let k0 = {
        let mut k = [0u8; 36];
        k[0] = 10;
        k
    };
    let k1 = {
        let mut k = [0u8; 36];
        k[0] = 20;
        k
    };
    let k0b = {
        let mut k = [0u8; 36];
        k[0] = 11;
        k
    };
    let k1b = {
        let mut k = [0u8; 36];
        k[0] = 21;
        k
    };
    disk.push_run_no_compact(MemoryRun::build(vec![
        OutputKV::new_add(k0, 10, 100),
        OutputKV::new_add(k0b, 11, 101),
    ]))
    .expect("push0");
    disk.push_run_no_compact(MemoryRun::build(vec![
        OutputKV::new_add(k1, 20, 200),
        OutputKV::new_add(k1b, 21, 201),
    ]))
    .expect("push1");
    let segs = disk.segments.read();
    assert!(segs[0].has_hot_body(), "prior mega should stay pinned");
    assert!(segs[1].has_hot_body(), "newest mega should be pinned");
    drop(segs);

    // Third pin under max=2: keep seed (oldest) + newest; drop middle.
    let k2 = {
        let mut k = [0u8; 36];
        k[0] = 30;
        k
    };
    let k2b = {
        let mut k = [0u8; 36];
        k[0] = 31;
        k
    };
    disk.push_run_no_compact(MemoryRun::build(vec![
        OutputKV::new_add(k2, 30, 300),
        OutputKV::new_add(k2b, 31, 301),
    ]))
    .expect("push2");
    let segs = disk.segments.read();
    assert!(segs[0].has_hot_body(), "seed/oldest stays pinned");
    assert!(!segs[1].has_hot_body(), "middle spill trimmed");
    assert!(segs[2].has_hot_body(), "newest pinned");

    unsafe {
        std::env::remove_var("BLVM_IBD_HOT_PIN");
        std::env::remove_var("BLVM_IBD_HOT_PIN_MIN_ENTRIES");
        std::env::remove_var("BLVM_IBD_HOT_PIN_MAX_ENTRIES");
        std::env::remove_var("BLVM_IBD_HOT_PIN_MAX_SEGS");
    }
    std::mem::forget(tmp);
}

#[serial_test::serial(ibd)]
#[test]
fn spill_max_entries_size_splits_into_multiple_segments() {
    let _guard = hot_pin_env_lock();
    unsafe {
        std::env::set_var("BLVM_IBD_SPILL_MAX_ENTRIES", "2");
        std::env::remove_var("BLVM_IBD_ASYNC_DISK_SPILL");
        std::env::set_var("BLVM_IBD_HOT_PIN", "1");
        std::env::set_var("BLVM_IBD_HOT_PIN_MIN_ENTRIES", "1");
        std::env::set_var("BLVM_IBD_HOT_PIN_MAX_ENTRIES", "1000");
    }
    let tmp = tempfile::tempdir().expect("tempdir");
    let (disk, _) = DiskIndex::new_empty(tmp.path()).expect("DiskIndex");
    let disk = Arc::new(disk);
    let mut kvs = Vec::new();
    for i in 0u8..5 {
        let mut k = [0u8; 36];
        k[0] = i + 1;
        kvs.push(OutputKV::new_add(k, 10 + i32::from(i), 100 + u64::from(i)));
    }
    disk.push_run_no_compact(MemoryRun::build(kvs))
        .expect("size-split push");
    assert_eq!(disk.segment_count(), 3, "5 entries @ max=2 → 3 segments");
    let keys: Vec<_> = (0u8..5)
        .map(|i| {
            let mut k = [0u8; 36];
            k[0] = i + 1;
            k
        })
        .collect();
    let mut ids = vec![OutputId::MAX; 5];
    disk.batch_query(&keys, &mut ids, 100);
    for (i, id) in ids.iter().enumerate() {
        assert_eq!(*id, 100 + i as u64);
    }
    unsafe {
        std::env::remove_var("BLVM_IBD_SPILL_MAX_ENTRIES");
        std::env::remove_var("BLVM_IBD_HOT_PIN");
        std::env::remove_var("BLVM_IBD_HOT_PIN_MIN_ENTRIES");
        std::env::remove_var("BLVM_IBD_HOT_PIN_MAX_ENTRIES");
    }
    std::mem::forget(tmp);
}

#[serial_test::serial(ibd)]
#[test]
fn compact_max_entries_default_20m_zero_unlimited() {
    unsafe {
        std::env::remove_var("BLVM_IBD_COMPACT_MAX_ENTRIES");
        assert_eq!(compact_max_entries_from_env(), COMPACT_MAX_ENTRIES_DEFAULT);
        std::env::set_var("BLVM_IBD_COMPACT_MAX_ENTRIES", "");
        assert_eq!(compact_max_entries_from_env(), COMPACT_MAX_ENTRIES_DEFAULT);
        std::env::set_var("BLVM_IBD_COMPACT_MAX_ENTRIES", "0");
        assert_eq!(compact_max_entries_from_env(), 0);
        std::env::set_var("BLVM_IBD_COMPACT_MAX_ENTRIES", "4");
        assert_eq!(compact_max_entries_from_env(), 4);
        std::env::remove_var("BLVM_IBD_COMPACT_MAX_ENTRIES");
    }
}

/// dest-bc 650k: fan-in packed 8 segs into one mega. Cap must split compact output
/// (not HP-M4 spill-split) and still resolve every key.
#[serial_test::serial(ibd)]
#[test]
fn dest_bc_compact_max_splits_fanin_mega_and_resolves() {
    let _guard = hot_pin_env_lock();
    unsafe {
        std::env::remove_var("BLVM_IBD_HOT_PIN");
        std::env::remove_var("BLVM_IBD_ASYNC_DISK_SPILL");
        std::env::set_var("BLVM_IBD_DISK_FAN_IN", "3");
        std::env::set_var("BLVM_IBD_COMPACT_MAX_ENTRIES", "4");
    }
    let tmp = tempfile::tempdir().expect("tempdir");
    let (disk, _) = DiskIndex::new_empty(tmp.path()).expect("DiskIndex");
    let disk = Arc::new(disk);
    let mk = |i: u8| {
        let mut k = [0u8; 36];
        k[0] = i;
        k
    };
    // 3 cold segs × 3 Adds = 9 live entries. fan_in=3 compact → 4+4+1 under cap=4.
    for s in 0u8..3 {
        let entries: Vec<OutputKV> = (0u8..3)
            .map(|j| {
                let i = s * 3 + j + 1;
                OutputKV::new_add(mk(i), 10 + i32::from(i), 1000 + u64::from(i))
            })
            .collect();
        disk.push_run_no_compact(MemoryRun::build(entries))
            .expect("spill");
    }
    assert_eq!(disk.segment_count(), 3);
    disk.do_compact_plain().expect("compact");
    assert_eq!(
        disk.segment_count(),
        3,
        "9 live entries @ compact_max=4 → 3 chunks (dest-bc mega split)"
    );
    let keys: Vec<_> = (1u8..=9).map(mk).collect();
    let mut ids = vec![OutputId::MAX; 9];
    disk.batch_query(&keys, &mut ids, 100);
    for (i, id) in ids.iter().enumerate() {
        assert_eq!(
            *id,
            1001 + i as u64,
            "miss after compact split at {}",
            i + 1
        );
    }

    unsafe {
        std::env::set_var("BLVM_IBD_COMPACT_MAX_ENTRIES", "0");
    }
    for s in 0u8..3 {
        let i = 20 + s;
        disk.push_run_no_compact(MemoryRun::build(vec![OutputKV::new_add(
            mk(i),
            50,
            2000 + u64::from(i),
        )]))
        .expect("spill2");
    }
    disk.do_compact_plain().expect("unlimited compact");
    let n = disk.segment_count();
    assert!(
        n <= 4,
        "unlimited compact must not keep dest-bc-style 3-way split, segs={n}"
    );

    unsafe {
        std::env::remove_var("BLVM_IBD_DISK_FAN_IN");
        std::env::remove_var("BLVM_IBD_COMPACT_MAX_ENTRIES");
    }
    std::mem::forget(tmp);
}

/// dest-bc 660k sat at 7 megas — `fan_in=8` never ran. Oversized cold at
/// compactable ≥4 folds oldest+newest (20M cap), not wait for 8 segs.
#[serial_test::serial(ibd)]
#[test]
fn dest_bc_fanin_stall_compacts_all_cold_below_fan_in() {
    let _guard = hot_pin_env_lock();
    unsafe {
        std::env::remove_var("BLVM_IBD_HOT_PIN");
        std::env::remove_var("BLVM_IBD_ASYNC_DISK_SPILL");
        std::env::remove_var("BLVM_IBD_DISK_FAN_IN"); // default 8 → stall min 4
        std::env::set_var("BLVM_IBD_COMPACT_MAX_ENTRIES", "4");
    }
    let tmp = tempfile::tempdir().expect("tempdir");
    let (disk, _) = DiskIndex::new_empty(tmp.path()).expect("DiskIndex");
    let disk = Arc::new(disk);
    let mk = |i: u8| {
        let mut k = [0u8; 36];
        k[0] = i;
        k
    };
    // dest-bc stall: ≥4 cold segs, one mega. 3 tiny + 9-entry mega.
    for t in 0u8..3 {
        disk.push_run_no_compact(MemoryRun::build(vec![OutputKV::new_add(
            mk(100 + t),
            5,
            50 + u64::from(t),
        )]))
        .expect("tiny");
    }
    let entries: Vec<OutputKV> = (1u8..=9)
        .map(|i| OutputKV::new_add(mk(i), 10, 1000 + u64::from(i)))
        .collect();
    disk.push_run_no_compact(MemoryRun::build(entries))
        .expect("one mega");
    assert_eq!(
        disk.segment_count(),
        4,
        "below fan_in=8 — dest-bc stall shape"
    );
    disk.compact_oldest_if_needed()
        .expect("stall pair compact oversized below fan_in");
    let n = disk.segment_count();
    assert_eq!(
        n, 5,
        "oldest tiny+mega @ cap=4 → 3 chunks + 2 leftover tinies (not take-all to 3)"
    );
    let keys: Vec<_> = (1u8..=9).chain(100u8..=102).map(mk).collect();
    let mut ids = vec![OutputId::MAX; keys.len()];
    disk.batch_query(&keys, &mut ids, 100);
    for i in 0..9 {
        assert_eq!(
            ids[i],
            1001 + i as u64,
            "miss after stall pair at {}",
            i + 1
        );
    }
    for i in 0..3 {
        assert_eq!(ids[9 + i], 50 + i as u64, "tiny miss at {}", i);
    }

    unsafe {
        std::env::set_var("BLVM_IBD_COMPACT_MAX_ENTRIES", "0");
    }
    let tmp2 = tempfile::tempdir().expect("tempdir2");
    let (disk2, _) = DiskIndex::new_empty(tmp2.path()).expect("DiskIndex");
    let disk2 = Arc::new(disk2);
    for t in 0u8..3 {
        disk2
            .push_run_no_compact(MemoryRun::build(vec![OutputKV::new_add(
                mk(100 + t),
                5,
                50 + u64::from(t),
            )]))
            .expect("tiny2");
    }
    disk2
        .push_run_no_compact(MemoryRun::build(
            (1u8..=9)
                .map(|i| OutputKV::new_add(mk(i), 10, 1000 + u64::from(i)))
                .collect(),
        ))
        .expect("unlimited mega");
    disk2.compact_oldest_if_needed().expect("no stall at 0");
    assert_eq!(
        disk2.segment_count(),
        4,
        "COMPACT_MAX=0 must leave dest-bc mega (no stall pair)"
    );

    unsafe {
        std::env::remove_var("BLVM_IBD_COMPACT_MAX_ENTRIES");
    }
    std::mem::forget(tmp);
    std::mem::forget(tmp2);
}

/// HP-M4 REVERT: a lone mega spill at 1–3 segs must not size-split (300–400k tip).
#[serial_test::serial(ibd)]
#[test]
fn dest_bc_lone_mega_spill_must_not_hp_m4_split() {
    let _guard = hot_pin_env_lock();
    unsafe {
        std::env::remove_var("BLVM_IBD_HOT_PIN");
        std::env::remove_var("BLVM_IBD_ASYNC_DISK_SPILL");
        std::env::remove_var("BLVM_IBD_DISK_FAN_IN");
        std::env::set_var("BLVM_IBD_COMPACT_MAX_ENTRIES", "4");
    }
    let tmp = tempfile::tempdir().expect("tempdir");
    let (disk, _) = DiskIndex::new_empty(tmp.path()).expect("DiskIndex");
    let disk = Arc::new(disk);
    let mk = |i: u8| {
        let mut k = [0u8; 36];
        k[0] = i;
        k
    };
    disk.push_run_no_compact(MemoryRun::build(
        (1u8..=9)
            .map(|i| OutputKV::new_add(mk(i), 10, 1000 + u64::from(i)))
            .collect(),
    ))
    .expect("lone mega");
    disk.compact_oldest_if_needed().expect("must no-op");
    assert_eq!(
        disk.segment_count(),
        1,
        "1 cold mega < stall min 4 must not HP-M4 split"
    );
    for t in 0u8..2 {
        disk.push_run_no_compact(MemoryRun::build(vec![OutputKV::new_add(
            mk(50 + t),
            5,
            10 + u64::from(t),
        )]))
        .expect("tiny");
    }
    assert_eq!(disk.segment_count(), 3);
    disk.compact_oldest_if_needed().expect("still no-op at 3");
    assert_eq!(
        disk.segment_count(),
        3,
        "3 cold segs is HP-M4 band, not dest-bc 5–7 stall"
    );
    unsafe {
        std::env::remove_var("BLVM_IBD_COMPACT_MAX_ENTRIES");
    }
    std::mem::forget(tmp);
}

/// dest-bc 144G vs dest-ba 67G: spends of old Adds live in later megas.
/// Stall folds oldest+newest (not take-all of every mega — peak extra is two segs).
#[serial_test::serial(ibd)]
#[test]
fn dest_bc_stall_take_all_gcs_spend_in_later_mega() {
    let _guard = hot_pin_env_lock();
    unsafe {
        std::env::remove_var("BLVM_IBD_HOT_PIN");
        std::env::remove_var("BLVM_IBD_ASYNC_DISK_SPILL");
        std::env::remove_var("BLVM_IBD_DISK_FAN_IN");
        std::env::set_var("BLVM_IBD_COMPACT_MAX_ENTRIES", "4");
    }
    super::super::set_gc_fence(100);
    let tmp = tempfile::tempdir().expect("tempdir");
    let (disk, _) = DiskIndex::new_empty(tmp.path()).expect("DiskIndex");
    let disk = Arc::new(disk);
    let mk = |i: u8| {
        let mut k = [0u8; 36];
        k[0] = i;
        k
    };
    disk.push_run_no_compact(MemoryRun::build(vec![OutputKV::new_add(mk(1), 10, 1000)]))
        .expect("old add");
    for t in 0u8..2 {
        disk.push_run_no_compact(MemoryRun::build(vec![OutputKV::new_add(
            mk(100 + t),
            5,
            50 + u64::from(t),
        )]))
        .expect("tiny");
    }
    let mut later: Vec<OutputKV> = vec![OutputKV::new_delete(mk(1), 50)];
    later.extend((2u8..=9).map(|i| OutputKV::new_add(mk(i), 10, 1000 + u64::from(i))));
    disk.push_run_no_compact(MemoryRun::build(later))
        .expect("later mega with spend");
    assert_eq!(disk.segment_count(), 4);
    let mut pre = [OutputId::MAX];
    disk.batch_query(&[mk(1)], &mut pre, 40);
    assert_eq!(
        pre[0], 1000,
        "Add must resolve before stall pair (before Delete height)"
    );
    disk.compact_oldest_if_needed().expect("stall pair GC");
    let mut post = [OutputId::MAX];
    disk.batch_query(&[mk(1)], &mut post, 40);
    assert_eq!(
        post[0],
        OutputId::MAX,
        "Delete in later mega must GC the dest-bc old Add"
    );
    let keys: Vec<_> = (2u8..=9).chain(100u8..=101).map(mk).collect();
    let mut ids = vec![OutputId::MAX; keys.len()];
    disk.batch_query(&keys, &mut ids, 100);
    for i in 0..8 {
        assert_eq!(ids[i], 1002 + i as u64, "live miss at {}", i + 2);
    }
    assert_eq!(ids[8], 50);
    assert_eq!(ids[9], 51);
    unsafe {
        std::env::remove_var("BLVM_IBD_COMPACT_MAX_ENTRIES");
    }
    super::super::set_gc_fence(i32::MAX);
    std::mem::forget(tmp);
}

/// dest-bc 144G: Delete sits in a later mega; newest is a 20M-shaped chunk.
/// Pairing mega+chunk would miss the spend. Last-oversized pair must GC.
#[serial_test::serial(ibd)]
#[test]
fn dest_bc_stall_pair_gcs_spend_in_later_mega_not_newest_chunk() {
    let _guard = hot_pin_env_lock();
    unsafe {
        std::env::remove_var("BLVM_IBD_HOT_PIN");
        std::env::remove_var("BLVM_IBD_ASYNC_DISK_SPILL");
        std::env::remove_var("BLVM_IBD_DISK_FAN_IN");
        std::env::set_var("BLVM_IBD_COMPACT_MAX_ENTRIES", "4");
    }
    super::super::set_gc_fence(100);
    let tmp = tempfile::tempdir().expect("tempdir");
    let (disk, _) = DiskIndex::new_empty(tmp.path()).expect("DiskIndex");
    let disk = Arc::new(disk);
    let mk = |i: u8| {
        let mut k = [0u8; 36];
        k[0] = i;
        k
    };
    disk.push_run_no_compact(MemoryRun::build(vec![OutputKV::new_add(mk(200), 5, 200)]))
        .expect("tiny front");
    let mega_add: Vec<OutputKV> = std::iter::once(OutputKV::new_add(mk(1), 10, 1000))
        .chain((2u8..=9).map(|i| OutputKV::new_add(mk(i), 10, 1000 + u64::from(i))))
        .collect();
    disk.push_run_no_compact(MemoryRun::build(mega_add))
        .expect("mega with old Add");
    let mega_del: Vec<OutputKV> = std::iter::once(OutputKV::new_delete(mk(1), 50))
        .chain((10u8..=17).map(|i| OutputKV::new_add(mk(i), 10, 1000 + u64::from(i))))
        .collect();
    disk.push_run_no_compact(MemoryRun::build(mega_del))
        .expect("later mega with spend");
    disk.push_run_no_compact(MemoryRun::build(
        (80u8..=82)
            .map(|i| OutputKV::new_add(mk(i), 90, 80 + u64::from(i)))
            .collect(),
    ))
    .expect("newest 20M-shaped chunk");
    assert_eq!(disk.segment_count(), 4);
    let mut pre = [OutputId::MAX];
    disk.batch_query(&[mk(1)], &mut pre, 40);
    assert_eq!(pre[0], 1000, "Add must resolve before pair");
    disk.compact_oldest_if_needed()
        .expect("stall pair last-oversized");
    let mut post = [OutputId::MAX];
    disk.batch_query(&[mk(1)], &mut post, 40);
    assert_eq!(
        post[0],
        OutputId::MAX,
        "Delete in later mega must GC even when newest is a chunk"
    );
    let keys: Vec<_> = (2u8..=17)
        .chain(80u8..=82)
        .chain(std::iter::once(200u8))
        .map(mk)
        .collect();
    let mut ids = vec![OutputId::MAX; keys.len()];
    disk.batch_query(&keys, &mut ids, 100);
    for i in 0..16 {
        assert_eq!(ids[i], 1002 + i as u64, "live miss at {}", i + 2);
    }
    assert_eq!(ids[16], 160);
    assert_eq!(ids[17], 161);
    assert_eq!(ids[18], 162);
    assert_eq!(ids[19], 200);
    unsafe {
        std::env::remove_var("BLVM_IBD_COMPACT_MAX_ENTRIES");
    }
    super::super::set_gc_fence(i32::MAX);
    std::mem::forget(tmp);
}

/// Live IBD calls `compact_oldest_async` after spill, not `compact_oldest_if_needed`.
#[serial_test::serial(ibd)]
#[test]
fn dest_bc_compact_oldest_async_stall_compacts() {
    let _guard = hot_pin_env_lock();
    unsafe {
        std::env::remove_var("BLVM_IBD_HOT_PIN");
        std::env::remove_var("BLVM_IBD_ASYNC_DISK_SPILL");
        std::env::remove_var("BLVM_IBD_DISK_FAN_IN");
        std::env::set_var("BLVM_IBD_COMPACT_MAX_ENTRIES", "4");
    }
    let tmp = tempfile::tempdir().expect("tempdir");
    let (disk, _) = DiskIndex::new_empty(tmp.path()).expect("DiskIndex");
    let disk = Arc::new(disk);
    let mk = |i: u8| {
        let mut k = [0u8; 36];
        k[0] = i;
        k
    };
    for t in 0u8..3 {
        disk.push_run_no_compact(MemoryRun::build(vec![OutputKV::new_add(
            mk(100 + t),
            5,
            50 + u64::from(t),
        )]))
        .expect("tiny");
    }
    disk.push_run_no_compact(MemoryRun::build(
        (1u8..=9)
            .map(|i| OutputKV::new_add(mk(i), 10, 1000 + u64::from(i)))
            .collect(),
    ))
    .expect("mega");
    assert_eq!(disk.segment_count(), 4);
    disk.compact_oldest_async();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    while std::time::Instant::now() < deadline {
        if disk.segment_count() == 5 {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    assert_eq!(
        disk.segment_count(),
        5,
        "async compact must stall-pair dest-bc 4-seg mega (WAN path)"
    );
    let keys: Vec<_> = (1u8..=9).map(mk).collect();
    let mut ids = vec![OutputId::MAX; 9];
    disk.batch_query(&keys, &mut ids, 100);
    for (i, id) in ids.iter().enumerate() {
        assert_eq!(*id, 1001 + i as u64, "async miss at {}", i + 1);
    }
    unsafe {
        std::env::remove_var("BLVM_IBD_COMPACT_MAX_ENTRIES");
    }
    std::mem::forget(tmp);
}

#[serial_test::serial(ibd)]
#[test]
fn async_spill_serves_queries_via_pending_then_registers() {
    let _guard = hot_pin_env_lock();
    unsafe {
        std::env::set_var("BLVM_IBD_ASYNC_DISK_SPILL", "1");
        std::env::set_var("BLVM_IBD_HOT_PIN", "1");
        std::env::set_var("BLVM_IBD_HOT_PIN_MIN_ENTRIES", "2");
        std::env::set_var("BLVM_IBD_HOT_PIN_MAX_ENTRIES", "1000");
    }
    let tmp = tempfile::tempdir().expect("tempdir");
    let (disk, _) = DiskIndex::new_empty(tmp.path()).expect("DiskIndex");
    let disk = Arc::new(disk);
    let k0 = {
        let mut k = [0u8; 36];
        k[0] = 7;
        k
    };
    let k1 = {
        let mut k = [0u8; 36];
        k[0] = 8;
        k
    };
    disk.push_run_no_compact(MemoryRun::build(vec![
        OutputKV::new_add(k0, 10, 100),
        OutputKV::new_add(k1, 11, 101),
    ]))
    .expect("async push");
    // Immediately queryable (pending and/or registered).
    let keys = [k0, k1];
    let mut ids = [OutputId::MAX, OutputId::MAX];
    disk.batch_query(&keys, &mut ids, 100);
    assert_eq!(ids[0], 100);
    assert_eq!(ids[1], 101);
    disk.wait_pending_spills();
    assert_eq!(disk.segment_count(), 1);
    assert!(disk.segments.read()[0].has_hot_body());
    unsafe {
        std::env::remove_var("BLVM_IBD_ASYNC_DISK_SPILL");
        std::env::remove_var("BLVM_IBD_HOT_PIN");
        std::env::remove_var("BLVM_IBD_HOT_PIN_MIN_ENTRIES");
        std::env::remove_var("BLVM_IBD_HOT_PIN_MAX_ENTRIES");
    }
    std::mem::forget(tmp);
}

/// dest-bc 144G take-all would ENOSPC (65G free). 5 tinies + 1 mega: pair
/// oldest+newest, leave the middle tinies. Take-all would merge all 6.
#[serial_test::serial(ibd)]
#[test]
fn dest_bc_stall_pair_leaves_middle_segs() {
    let _guard = hot_pin_env_lock();
    unsafe {
        std::env::remove_var("BLVM_IBD_HOT_PIN");
        std::env::remove_var("BLVM_IBD_ASYNC_DISK_SPILL");
        std::env::remove_var("BLVM_IBD_DISK_FAN_IN");
        std::env::set_var("BLVM_IBD_COMPACT_MAX_ENTRIES", "4");
    }
    let tmp = tempfile::tempdir().expect("tempdir");
    let (disk, _) = DiskIndex::new_empty(tmp.path()).expect("DiskIndex");
    let disk = Arc::new(disk);
    let mk = |i: u8| {
        let mut k = [0u8; 36];
        k[0] = i;
        k
    };
    for t in 0u8..5 {
        disk.push_run_no_compact(MemoryRun::build(vec![OutputKV::new_add(
            mk(100 + t),
            5,
            50 + u64::from(t),
        )]))
        .expect("tiny");
    }
    disk.push_run_no_compact(MemoryRun::build(
        (1u8..=9)
            .map(|i| OutputKV::new_add(mk(i), 10, 1000 + u64::from(i)))
            .collect(),
    ))
    .expect("mega");
    assert_eq!(disk.segment_count(), 6);
    disk.compact_oldest_if_needed().expect("stall pair");
    let n = disk.segment_count();
    assert!(
        n >= 6,
        "take-all of 6 segs → 4 chunks; pair must leave middle tinies, segs={n}"
    );
    let keys: Vec<_> = (1u8..=9).chain(100u8..=104).map(mk).collect();
    let mut ids = vec![OutputId::MAX; keys.len()];
    disk.batch_query(&keys, &mut ids, 100);
    for i in 0..9 {
        assert_eq!(ids[i], 1001 + i as u64);
    }
    for i in 0..5 {
        assert_eq!(ids[9 + i], 50 + i as u64, "middle tiny {} dropped", i);
    }
    unsafe {
        std::env::remove_var("BLVM_IBD_COMPACT_MAX_ENTRIES");
    }
    std::mem::forget(tmp);
}

/// dest-bc 7 megas: loop must drain every >cap file (not stall with leftover megas).
#[serial_test::serial(ibd)]
#[test]
fn dest_bc_four_megas_drain_to_compact_cap() {
    let _guard = hot_pin_env_lock();
    unsafe {
        std::env::remove_var("BLVM_IBD_HOT_PIN");
        std::env::remove_var("BLVM_IBD_ASYNC_DISK_SPILL");
        std::env::remove_var("BLVM_IBD_DISK_FAN_IN");
        std::env::set_var("BLVM_IBD_COMPACT_MAX_ENTRIES", "4");
    }
    let tmp = tempfile::tempdir().expect("tempdir");
    let (disk, _) = DiskIndex::new_empty(tmp.path()).expect("DiskIndex");
    let disk = Arc::new(disk);
    let mk = |i: u8| {
        let mut k = [0u8; 36];
        k[0] = i;
        k
    };
    let mut expect: Vec<([u8; 36], u64)> = Vec::new();
    for s in 0u8..4 {
        let entries: Vec<OutputKV> = (1u8..=9)
            .map(|j| {
                let i = s * 10 + j;
                expect.push((mk(i), 2000 + u64::from(i)));
                OutputKV::new_add(mk(i), 10, 2000 + u64::from(i))
            })
            .collect();
        disk.push_run_no_compact(MemoryRun::build(entries))
            .expect("mega");
    }
    assert_eq!(disk.segment_count(), 4);
    disk.compact_oldest_if_needed().expect("drain megas");
    for s in disk.segments.read().iter() {
        assert!(
            s.entry_count <= 4,
            "leftover dest-bc mega {} entries",
            s.entry_count
        );
    }
    let keys: Vec<_> = expect.iter().map(|(k, _)| *k).collect();
    let mut ids = vec![OutputId::MAX; keys.len()];
    disk.batch_query(&keys, &mut ids, 100);
    for (i, (_, id)) in expect.iter().enumerate() {
        assert_eq!(ids[i], *id, "miss after mega drain at {i}");
    }
    unsafe {
        std::env::remove_var("BLVM_IBD_COMPACT_MAX_ENTRIES");
    }
    std::mem::forget(tmp);
}

/// dest-bc 01:31Z FanIn 8×776M; 20M cap turns that into at-cap chunks. Fan-in
/// of 8×cap with no GC must not rewrite 32× (32 × 160M × 56B during ts 7.4).
#[serial_test::serial(ibd)]
#[test]
fn dest_bc_fanin_at_cap_must_not_rewrite_loop() {
    let _guard = hot_pin_env_lock();
    unsafe {
        std::env::remove_var("BLVM_IBD_HOT_PIN");
        std::env::remove_var("BLVM_IBD_ASYNC_DISK_SPILL");
        std::env::remove_var("BLVM_IBD_DISK_FAN_IN");
        std::env::set_var("BLVM_IBD_COMPACT_MAX_ENTRIES", "4");
    }
    TEST_COMPACT_WRITE_CALLS.store(0, Ordering::Relaxed);
    LAST_COMPACT_FINISH.store(0, Ordering::Relaxed);
    let tmp = tempfile::tempdir().expect("tempdir");
    let (disk, _) = DiskIndex::new_empty(tmp.path()).expect("DiskIndex");
    let disk = Arc::new(disk);
    let mk = |i: u8| {
        let mut k = [0u8; 36];
        k[0] = i;
        k
    };
    for s in 0u8..8 {
        let entries: Vec<OutputKV> = (0u8..4)
            .map(|j| {
                let i = s * 4 + j + 1;
                OutputKV::new_add(mk(i), 10, 3000 + u64::from(i))
            })
            .collect();
        disk.push_run_no_compact(MemoryRun::build(entries))
            .expect("at-cap chunk");
    }
    assert_eq!(disk.segment_count(), 8);
    disk.compact_oldest_if_needed().expect("one fan-in");
    let calls = TEST_COMPACT_WRITE_CALLS.load(Ordering::Relaxed);
    assert!(
        calls <= 2,
        "at-cap fan-in with no GC must not loop 32 rewrites, calls={calls}"
    );
    assert_eq!(disk.segment_count(), 8, "8×4 @ cap=4 stays 8 segs");
    let keys: Vec<_> = (1u8..=32).map(mk).collect();
    let mut ids = vec![OutputId::MAX; 32];
    disk.batch_query(&keys, &mut ids, 100);
    for (i, id) in ids.iter().enumerate() {
        assert_eq!(*id, 3001 + i as u64, "miss after no-op fan-in at {}", i + 1);
    }
    TEST_COMPACT_WRITE_CALLS.store(0, Ordering::Relaxed);
    disk.compact_oldest_if_needed()
        .expect("second kick skipped");
    assert_eq!(
        TEST_COMPACT_WRITE_CALLS.load(Ordering::Relaxed),
        0,
        "fence unchanged after first at-cap pass must not rewrite again"
    );
    unsafe {
        std::env::remove_var("BLVM_IBD_COMPACT_MAX_ENTRIES");
    }
    std::mem::forget(tmp);
}

fn spill_n_adds_at(disk: &Arc<DiskIndex>, start: u8, n: u8, h: i32, id0: u64) {
    let mk = |b: u8| {
        let mut k = [0u8; 36];
        k[0] = b;
        k
    };
    let entries: Vec<OutputKV> = (0..n)
        .map(|j| OutputKV::new_add(mk(start + j), h, id0 + u64::from(j)))
        .collect();
    disk.push_run_no_compact(MemoryRun::build(entries))
        .expect("spill");
}

/// R-268 358k: 5 overlapping segs sat below fan_in=8. dest-bc was 2.
/// Mid-band compact must collapse 5 tiny segs (GC can shrink / count can fall).
#[serial_test::serial(ibd)]
#[test]
fn r268_five_segs_below_fan_in_compact_to_dest_bc_shape() {
    let _guard = hot_pin_env_lock();
    unsafe {
        std::env::remove_var("BLVM_IBD_HOT_PIN");
        std::env::remove_var("BLVM_IBD_ASYNC_DISK_SPILL");
        std::env::remove_var("BLVM_IBD_DISK_FAN_IN");
        std::env::remove_var("BLVM_IBD_COMPACT_MAX_ENTRIES");
    }
    super::super::set_gc_fence(i32::MAX);
    LAST_COMPACT_FINISH.store(0, Ordering::Relaxed);
    TEST_COMPACT_WRITE_CALLS.store(0, Ordering::Relaxed);
    let tmp = tempfile::tempdir().expect("tempdir");
    let (disk, _) = DiskIndex::new_empty(tmp.path()).expect("DiskIndex");
    let disk = Arc::new(disk);
    for s in 0u8..5 {
        spill_n_adds_at(&disk, s * 3 + 1, 3, 10, 6000 + u64::from(s) * 3);
    }
    assert_eq!(disk.segment_count(), 5);
    disk.compact_oldest_if_needed().expect("mid-band compact");
    assert!(
        disk.segment_count() <= 2,
        "5 segs below fan_in=8 must collapse toward dest-bc 358k (≤2), segs={}",
        disk.segment_count()
    );
    let mk = |b: u8| {
        let mut k = [0u8; 36];
        k[0] = b;
        k
    };
    let keys: Vec<_> = (1u8..=15).map(mk).collect();
    let mut ids = vec![OutputId::MAX; keys.len()];
    disk.batch_query(&keys, &mut ids, 100);
    for (i, id) in ids.iter().enumerate() {
        assert_ne!(
            *id,
            OutputId::MAX,
            "key {} dropped by mid-band compact",
            i + 1
        );
    }
    super::super::set_gc_fence(i32::MAX);
    std::mem::forget(tmp);
}

/// HP-M4: 1–3 segs must not fold (stall_split_min = 4 @ fan_in=8).
#[serial_test::serial(ibd)]
#[test]
fn hp_m4_three_segs_do_not_midband_fold() {
    let _guard = hot_pin_env_lock();
    unsafe {
        std::env::remove_var("BLVM_IBD_HOT_PIN");
        std::env::remove_var("BLVM_IBD_ASYNC_DISK_SPILL");
        std::env::remove_var("BLVM_IBD_DISK_FAN_IN");
        std::env::remove_var("BLVM_IBD_COMPACT_MAX_ENTRIES");
    }
    LAST_COMPACT_FINISH.store(0, Ordering::Relaxed);
    let tmp = tempfile::tempdir().expect("tempdir");
    let (disk, _) = DiskIndex::new_empty(tmp.path()).expect("DiskIndex");
    let disk = Arc::new(disk);
    for s in 0u8..3 {
        spill_n_adds_at(&disk, s * 3 + 1, 3, 10, 7000 + u64::from(s) * 3);
    }
    assert_eq!(disk.segment_count(), 3);
    disk.compact_oldest_if_needed().expect("no mid-band at 3");
    assert_eq!(disk.segment_count(), 3, "HP-M4 1–3 stay");
    std::mem::forget(tmp);
}

/// Matching-height 358k: candidates scale with live overlapping segs, not prefix bits.
/// Keys live in every seg at h=100; query `before=50` so they stay unresolved and
/// every seg still emits directory candidates (dest-bc 2 segs / 245 cands vs R-268 5 / 670).
#[serial_test::serial(ibd)]
#[test]
fn matching_height_358k_candidate_fanout() {
    let _guard = hot_pin_env_lock();
    unsafe {
        std::env::remove_var("BLVM_IBD_HOT_PIN");
        std::env::remove_var("BLVM_IBD_ASYNC_DISK_SPILL");
        std::env::remove_var("BLVM_IBD_DISK_FAN_IN");
        std::env::remove_var("BLVM_IBD_COMPACT_MAX_ENTRIES");
    }
    fn key_at(i: u16) -> [u8; 36] {
        let mut k = [0u8; 36];
        k[0] = (i >> 8) as u8;
        k[1] = i as u8;
        k
    }
    fn measure(n_segs: usize) -> (u64, u64, u64) {
        let tmp = tempfile::tempdir().expect("tempdir");
        let (disk, _) = DiskIndex::new_empty(tmp.path()).expect("DiskIndex");
        let disk = Arc::new(disk);
        let n_keys = 64u16;
        for s in 0..n_segs {
            let mut entries: Vec<OutputKV> = (0..n_keys)
                .map(|i| OutputKV::new_add(key_at(i), 100, 10_000 + u64::from(i)))
                .collect();
            // Height window overlap: filler below `before` so the seg is scanned.
            entries.push(OutputKV::new_add(key_at(1000 + s as u16), 10, 1));
            entries.sort_unstable();
            disk.push_run_no_compact(MemoryRun::build(entries))
                .expect("spill");
        }
        assert_eq!(disk.segment_count(), n_segs);
        let keys: Vec<_> = (0..n_keys).map(key_at).collect();
        let mut ids = vec![OutputId::MAX; keys.len()];
        super::super::disk_segment::reset_disk_io_stats();
        disk.batch_query(&keys, &mut ids, 50);
        for id in &ids {
            assert_eq!(
                *id,
                OutputId::MAX,
                "h=100 must stay unresolved at before=50"
            );
        }
        let (_preads, pread_kb, _max, cands, segs) =
            super::super::disk_segment::take_disk_io_stats();
        std::mem::forget(tmp);
        (cands, segs, pread_kb)
    }
    let (c2, s2, kb2) = measure(2);
    let (c5, s5, kb5) = measure(5);
    assert_eq!(s2, 2, "dest-bc 358k segs");
    assert_eq!(s5, 5, "R-268 358k segs");
    assert_eq!(c2, 64 * 2, "cands scale with segs (2)");
    assert_eq!(c5, 64 * 5, "cands scale with segs (5)");
    assert!(
        c5 as f64 / c2 as f64 > 2.0,
        "5-seg fan-out must dominate 2-seg, c2={c2} c5={c5} kb2={kb2} kb5={kb5}"
    );
}

/// 400k apply: fence stuck below journal min_height. First at-cap FanIn must
/// not run (the photocopier). Writes stay 0.
#[serial_test::serial(ibd)]
#[test]
fn fanin_photocopy_skip_when_journal_above_stuck_fence() {
    let _guard = hot_pin_env_lock();
    unsafe {
        std::env::remove_var("BLVM_IBD_HOT_PIN");
        std::env::remove_var("BLVM_IBD_ASYNC_DISK_SPILL");
        std::env::remove_var("BLVM_IBD_DISK_FAN_IN");
        std::env::set_var("BLVM_IBD_COMPACT_MAX_ENTRIES", "4");
    }
    super::super::set_gc_fence(5);
    TEST_COMPACT_WRITE_CALLS.store(0, Ordering::Relaxed);
    LAST_COMPACT_FINISH.store(0, Ordering::Relaxed);
    let tmp = tempfile::tempdir().expect("tempdir");
    let (disk, _) = DiskIndex::new_empty(tmp.path()).expect("DiskIndex");
    let disk = Arc::new(disk);
    for s in 0u8..8 {
        spill_n_adds_at(&disk, s * 4 + 1, 4, 10, 3000 + u64::from(s) * 4);
    }
    assert_eq!(disk.segment_count(), 8);
    disk.compact_oldest_if_needed().expect("skip photocopy");
    assert_eq!(
        TEST_COMPACT_WRITE_CALLS.load(Ordering::Relaxed),
        0,
        "at-cap + min_h>fence must not FanIn"
    );
    assert_eq!(disk.segment_count(), 8);
    super::super::set_gc_fence(i32::MAX);
    unsafe {
        std::env::remove_var("BLVM_IBD_COMPACT_MAX_ENTRIES");
    }
    std::mem::forget(tmp);
}

/// 7×20M + 2.1M remainder: ceil(sum/cap) >= n even though one file is small.
#[serial_test::serial(ibd)]
#[test]
fn fanin_photocopy_skip_remainder_shape() {
    let _guard = hot_pin_env_lock();
    unsafe {
        std::env::remove_var("BLVM_IBD_HOT_PIN");
        std::env::remove_var("BLVM_IBD_ASYNC_DISK_SPILL");
        std::env::remove_var("BLVM_IBD_DISK_FAN_IN");
        std::env::set_var("BLVM_IBD_COMPACT_MAX_ENTRIES", "4");
    }
    super::super::set_gc_fence(5);
    TEST_COMPACT_WRITE_CALLS.store(0, Ordering::Relaxed);
    LAST_COMPACT_FINISH.store(0, Ordering::Relaxed);
    let tmp = tempfile::tempdir().expect("tempdir");
    let (disk, _) = DiskIndex::new_empty(tmp.path()).expect("DiskIndex");
    let disk = Arc::new(disk);
    for s in 0u8..7 {
        spill_n_adds_at(&disk, s * 4 + 1, 4, 10, 4000 + u64::from(s) * 4);
    }
    spill_n_adds_at(&disk, 29, 1, 10, 4028);
    assert_eq!(disk.segment_count(), 8);
    disk.compact_oldest_if_needed()
        .expect("skip remainder photocopy");
    assert_eq!(
        TEST_COMPACT_WRITE_CALLS.load(Ordering::Relaxed),
        0,
        "7×cap + leftover still 8→8 without GC"
    );
    super::super::set_gc_fence(i32::MAX);
    unsafe {
        std::env::remove_var("BLVM_IBD_COMPACT_MAX_ENTRIES");
    }
    std::mem::forget(tmp);
}

/// R-366: oldest 8 at the cap is a photocopy. Young window of smaller segs
/// merges; those oldest entry counts stay. A young window that is also
/// count-neutral still skips.
#[serial_test::serial(ibd)]
#[test]
fn r366_young_fanin_when_oldest_is_photocopy_skip() {
    let _guard = hot_pin_env_lock();
    unsafe {
        std::env::remove_var("BLVM_IBD_HOT_PIN");
        std::env::remove_var("BLVM_IBD_ASYNC_DISK_SPILL");
        std::env::remove_var("BLVM_IBD_DISK_FAN_IN");
        std::env::set_var("BLVM_IBD_COMPACT_MAX_ENTRIES", "4");
    }
    super::super::set_gc_fence(5);
    TEST_COMPACT_WRITE_CALLS.store(0, Ordering::Relaxed);
    LAST_COMPACT_FINISH.store(0, Ordering::Relaxed);
    let tmp = tempfile::tempdir().expect("tempdir");
    let (disk, _) = DiskIndex::new_empty(tmp.path()).expect("DiskIndex");
    let disk = Arc::new(disk);
    for s in 0u8..8 {
        spill_n_adds_at(&disk, s * 4 + 1, 4, 10, 8000 + u64::from(s) * 4);
    }
    for s in 0u8..8 {
        spill_n_adds_at(&disk, 80 + s, 1, 30, 9000 + u64::from(s));
    }
    assert_eq!(disk.segment_count(), 16);
    let (oldest_n, oldest_ptr) = {
        let r = disk.segments.read();
        let n: Vec<usize> = r.iter().take(8).map(|s| s.entry_count).collect();
        let ptr: Vec<usize> = r.iter().take(8).map(|s| Arc::as_ptr(s) as usize).collect();
        (n, ptr)
    };
    assert_eq!(oldest_n, vec![4; 8]);
    disk.compact_oldest_if_needed().expect("young fan-in");
    assert!(
        TEST_COMPACT_WRITE_CALLS.load(Ordering::Relaxed) >= 1,
        "young window below cap must compact"
    );
    assert!(
        disk.segment_count() < 16,
        "young merge must drop segment count, got {}",
        disk.segment_count()
    );
    {
        let r = disk.segments.read();
        let n: Vec<usize> = r.iter().take(8).map(|s| s.entry_count).collect();
        let ptr: Vec<usize> = r.iter().take(8).map(|s| Arc::as_ptr(s) as usize).collect();
        assert_eq!(n, oldest_n, "oldest 8 entry counts must stay");
        assert_eq!(ptr, oldest_ptr, "oldest 8 segments must not be rewritten");
    }
    std::mem::forget(tmp);

    TEST_COMPACT_WRITE_CALLS.store(0, Ordering::Relaxed);
    LAST_COMPACT_FINISH.store(0, Ordering::Relaxed);
    let tmp2 = tempfile::tempdir().expect("tempdir");
    let (disk2, _) = DiskIndex::new_empty(tmp2.path()).expect("DiskIndex");
    let disk2 = Arc::new(disk2);
    for s in 0u8..16 {
        spill_n_adds_at(&disk2, s * 4 + 1, 4, 10, 10000 + u64::from(s) * 4);
    }
    assert_eq!(disk2.segment_count(), 16);
    disk2
        .compact_oldest_if_needed()
        .expect("both windows count-neutral");
    assert_eq!(
        TEST_COMPACT_WRITE_CALLS.load(Ordering::Relaxed),
        0,
        "young window at cap must skip"
    );
    assert_eq!(disk2.segment_count(), 16);
    super::super::set_gc_fence(i32::MAX);
    unsafe {
        std::env::remove_var("BLVM_IBD_COMPACT_MAX_ENTRIES");
    }
    std::mem::forget(tmp2);
}

/// Regression for the 400+ segment write-amplification spiral: when leading at-cap base
/// segments (< fan_in, e.g. 4 x 20M) are followed by >= fan_in young spills, compact the
/// young fan-in window FIRST without rewriting the at-cap base prefix.
#[serial_test::serial(ibd)]
#[test]
fn young_fanin_runs_before_rewriting_partial_at_cap_base_prefix() {
    let _guard = hot_pin_env_lock();
    unsafe {
        std::env::remove_var("BLVM_IBD_HOT_PIN");
        std::env::remove_var("BLVM_IBD_ASYNC_DISK_SPILL");
        std::env::remove_var("BLVM_IBD_DISK_FAN_IN");
        std::env::set_var("BLVM_IBD_COMPACT_MAX_ENTRIES", "4");
    }
    super::super::set_gc_fence(5);
    TEST_COMPACT_WRITE_CALLS.store(0, Ordering::Relaxed);
    LAST_COMPACT_FINISH.store(0, Ordering::Relaxed);
    let tmp = tempfile::tempdir().expect("tempdir");
    let (disk, _) = DiskIndex::new_empty(tmp.path()).expect("DiskIndex");
    let disk = Arc::new(disk);
    // 4 full at-cap base segments + 8 young 1-entry spills (= 12 cold segments).
    for s in 0u8..4 {
        spill_n_adds_at(&disk, s * 4 + 1, 4, 10, 12000 + u64::from(s) * 4);
    }
    for s in 0u8..8 {
        spill_n_adds_at(&disk, 80 + s, 1, 30, 13000 + u64::from(s));
    }
    assert_eq!(disk.segment_count(), 12);
    let base_ptrs: Vec<usize> = {
        let r = disk.segments.read();
        r.iter().take(4).map(|s| Arc::as_ptr(s) as usize).collect()
    };

    // select_cold_fanin_slice must select the 8 young segments (is_young == true) rather than
    // dragging the 4 at-cap base segments into a mixed 4-base + 4-young rewrite.
    let Ok((slice, is_young)) = disk.select_cold_fanin_slice(8, 4) else {
        panic!("expected young fan-in slice behind 4 base segs");
    };
    assert!(
        is_young,
        "must select young window behind leading at-cap base"
    );
    assert_eq!(slice.len(), 8);
    assert!(
        slice.iter().all(|s| s.entry_count == 1),
        "selected slice must be the 8 young spills, not the 4 at-cap base segments"
    );

    disk.compact_oldest_if_needed()
        .expect("compact young behind base");
    {
        let r = disk.segments.read();
        let after_base_ptrs: Vec<usize> =
            r.iter().take(4).map(|s| Arc::as_ptr(s) as usize).collect();
        assert_eq!(
            after_base_ptrs, base_ptrs,
            "4 leading at-cap base segments must not be rewritten while >= fan_in young spills exist"
        );
    }
    assert!(
        disk.segment_count() <= 6,
        "8 young spills must collapse into 2 segments behind the 4 base segments, got {}",
        disk.segment_count()
    );

    super::super::set_gc_fence(i32::MAX);
    unsafe {
        std::env::remove_var("BLVM_IBD_COMPACT_MAX_ENTRIES");
    }
    std::mem::forget(tmp);
}

/// Compact 1/2 shape: 8×3 @ cap=4 → 6 files, count falls, must still run.
#[serial_test::serial(ibd)]
#[test]
fn fanin_below_cap_still_runs_with_stuck_fence() {
    let _guard = hot_pin_env_lock();
    unsafe {
        std::env::remove_var("BLVM_IBD_HOT_PIN");
        std::env::remove_var("BLVM_IBD_ASYNC_DISK_SPILL");
        std::env::remove_var("BLVM_IBD_DISK_FAN_IN");
        std::env::set_var("BLVM_IBD_COMPACT_MAX_ENTRIES", "4");
    }
    super::super::set_gc_fence(5);
    TEST_COMPACT_WRITE_CALLS.store(0, Ordering::Relaxed);
    LAST_COMPACT_FINISH.store(0, Ordering::Relaxed);
    let tmp = tempfile::tempdir().expect("tempdir");
    let (disk, _) = DiskIndex::new_empty(tmp.path()).expect("DiskIndex");
    let disk = Arc::new(disk);
    for s in 0u8..8 {
        spill_n_adds_at(&disk, s * 3 + 1, 3, 10, 5000 + u64::from(s) * 3);
    }
    disk.compact_oldest_if_needed().expect("below-cap fan-in");
    assert!(
        TEST_COMPACT_WRITE_CALLS.load(Ordering::Relaxed) >= 1,
        "8×3 @ cap=4 must still merge (6 out)"
    );
    assert!(
        disk.segment_count() < 8,
        "below-cap fan-in must reduce count, got {}",
        disk.segment_count()
    );
    super::super::set_gc_fence(i32::MAX);
    unsafe {
        std::env::remove_var("BLVM_IBD_COMPACT_MAX_ENTRIES");
    }
    std::mem::forget(tmp);
}

/// Fence advance into the journal: min_h <= fence, last is MIN → FanIn may run.
#[serial_test::serial(ibd)]
#[test]
fn fanin_runs_after_fence_advances_into_journal() {
    let _guard = hot_pin_env_lock();
    unsafe {
        std::env::remove_var("BLVM_IBD_HOT_PIN");
        std::env::remove_var("BLVM_IBD_ASYNC_DISK_SPILL");
        std::env::remove_var("BLVM_IBD_DISK_FAN_IN");
        std::env::set_var("BLVM_IBD_COMPACT_MAX_ENTRIES", "4");
    }
    super::super::set_gc_fence(5);
    TEST_COMPACT_WRITE_CALLS.store(0, Ordering::Relaxed);
    LAST_COMPACT_FINISH.store(0, Ordering::Relaxed);
    let tmp = tempfile::tempdir().expect("tempdir");
    let (disk, _) = DiskIndex::new_empty(tmp.path()).expect("DiskIndex");
    let disk = Arc::new(disk);
    for s in 0u8..8 {
        spill_n_adds_at(&disk, s * 4 + 1, 4, 10, 6000 + u64::from(s) * 4);
    }
    disk.compact_oldest_if_needed().expect("skip");
    assert_eq!(TEST_COMPACT_WRITE_CALLS.load(Ordering::Relaxed), 0);
    super::super::set_gc_fence(20);
    disk.compact_oldest_if_needed()
        .expect("fan-in after fence move");
    assert!(
        TEST_COMPACT_WRITE_CALLS.load(Ordering::Relaxed) >= 1,
        "fence into journal must allow FanIn"
    );
    super::super::set_gc_fence(i32::MAX);
    unsafe {
        std::env::remove_var("BLVM_IBD_COMPACT_MAX_ENTRIES");
    }
    std::mem::forget(tmp);
}

fn spill_two_adds(disk: &Arc<DiskIndex>, b0: u8, h: i32, id0: u64) {
    let mk = |b: u8| {
        let mut k = [0u8; 36];
        k[0] = b;
        k
    };
    disk.push_run_no_compact(MemoryRun::build(vec![
        OutputKV::new_add(mk(b0), h, id0),
        OutputKV::new_add(mk(b0 + 1), h, id0 + 1),
    ]))
    .expect("spill");
}

/// dest-bc: last compact pass no-op'd when cold < fan_in=8. 1-seg must 1→1 tee.
#[serial_test::serial(ibd)]
#[test]
fn checkpoint_sink_tees_one_seg_below_fan_in() {
    let _guard = hot_pin_env_lock();
    unsafe {
        std::env::remove_var("BLVM_IBD_HOT_PIN");
        std::env::remove_var("BLVM_IBD_ASYNC_DISK_SPILL");
        std::env::set_var("BLVM_IBD_DISK_FAN_IN", "8");
    }
    super::super::set_gc_fence(100);
    let tmp = tempfile::tempdir().expect("tempdir");
    let (disk, _) = DiskIndex::new_empty(tmp.path()).expect("DiskIndex");
    let disk = Arc::new(disk);
    spill_two_adds(&disk, 1, 10, 100);
    assert_eq!(disk.segment_count(), 1);
    let seen = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let seen_cb = std::sync::Arc::clone(&seen);
    let (tee, segs) = disk
        .compact_for_checkpoint_sync_with_sink(
            50,
            Some(move |kv: OutputKV| {
                if kv.is_add() {
                    seen_cb.fetch_add(1, Ordering::Relaxed);
                }
                Ok(())
            }),
        )
        .expect("sink");
    assert_eq!(segs, 1, "one cold seg at start");
    assert_eq!(tee, 2, "1→1 tee must visit both Adds");
    assert_eq!(seen.load(Ordering::Relaxed), 2);
    unsafe {
        std::env::remove_var("BLVM_IBD_DISK_FAN_IN");
    }
    super::super::set_gc_fence(i32::MAX);
    std::mem::forget(tmp);
}

/// dest-bc leftover after a good 8-seg export: 2 cold segs < fan_in=8 must still tee.
#[serial_test::serial(ibd)]
#[test]
fn checkpoint_sink_tees_two_segs_below_fan_in() {
    let _guard = hot_pin_env_lock();
    unsafe {
        std::env::remove_var("BLVM_IBD_HOT_PIN");
        std::env::remove_var("BLVM_IBD_ASYNC_DISK_SPILL");
        std::env::set_var("BLVM_IBD_DISK_FAN_IN", "8");
    }
    super::super::set_gc_fence(100);
    let tmp = tempfile::tempdir().expect("tempdir");
    let (disk, _) = DiskIndex::new_empty(tmp.path()).expect("DiskIndex");
    let disk = Arc::new(disk);
    spill_two_adds(&disk, 1, 10, 100);
    spill_two_adds(&disk, 10, 20, 200);
    assert_eq!(disk.segment_count(), 2);
    let seen = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let seen_cb = std::sync::Arc::clone(&seen);
    let (tee, segs) = disk
        .compact_for_checkpoint_sync_with_sink(
            50,
            Some(move |kv: OutputKV| {
                if kv.is_add() {
                    seen_cb.fetch_add(1, Ordering::Relaxed);
                }
                Ok(())
            }),
        )
        .expect("sink");
    assert_eq!(segs, 2);
    assert_eq!(tee, 4, "2-seg last pass must merge and tee all Adds");
    assert_eq!(seen.load(Ordering::Relaxed), 4);
    unsafe {
        std::env::remove_var("BLVM_IBD_DISK_FAN_IN");
    }
    super::super::set_gc_fence(i32::MAX);
    std::mem::forget(tmp);
}

/// dest-bc leftover after a good fan-in: 9 cold segs → 1 plain 8-way merge + 2 left.
/// Last pass must take_all_cold (not wait for fan_in=8) or persist is overlay-only.
#[serial_test::serial(ibd)]
#[test]
fn checkpoint_sink_tees_nine_segs_leftover_after_fan_in() {
    let _guard = hot_pin_env_lock();
    unsafe {
        std::env::remove_var("BLVM_IBD_HOT_PIN");
        std::env::remove_var("BLVM_IBD_ASYNC_DISK_SPILL");
        std::env::set_var("BLVM_IBD_DISK_FAN_IN", "8");
    }
    super::super::set_gc_fence(100);
    let tmp = tempfile::tempdir().expect("tempdir");
    let (disk, _) = DiskIndex::new_empty(tmp.path()).expect("DiskIndex");
    let disk = Arc::new(disk);
    for i in 0..9u8 {
        spill_two_adds(
            &disk,
            1 + i * 10,
            10 + i32::from(i) * 10,
            100 + u64::from(i) * 100,
        );
    }
    assert_eq!(disk.segment_count(), 9);
    let seen = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let seen_cb = std::sync::Arc::clone(&seen);
    let (tee, segs) = disk
        .compact_for_checkpoint_sync_with_sink(
            200,
            Some(move |kv: OutputKV| {
                if kv.is_add() {
                    seen_cb.fetch_add(1, Ordering::Relaxed);
                }
                Ok(())
            }),
        )
        .expect("sink");
    assert_eq!(segs, 9, "nine cold segs at start (8 fan-in + leftover)");
    assert_eq!(tee, 18, "leftover after fan-in must still tee every Add");
    assert_eq!(seen.load(Ordering::Relaxed), 18);
    unsafe {
        std::env::remove_var("BLVM_IBD_DISK_FAN_IN");
    }
    super::super::set_gc_fence(i32::MAX);
    std::mem::forget(tmp);
}

/// dest-bc 8×300M AllCold/FanIn would ENOSPC (144G extra). Checkpoint must
/// pair-drain (peak two megas) then tee-scan leftover chunks.
#[serial_test::serial(ibd)]
#[test]
fn dest_bc_checkpoint_must_not_allcold_eight_megas() {
    let _guard = hot_pin_env_lock();
    unsafe {
        std::env::remove_var("BLVM_IBD_HOT_PIN");
        std::env::remove_var("BLVM_IBD_ASYNC_DISK_SPILL");
        std::env::remove_var("BLVM_IBD_DISK_FAN_IN");
        std::env::set_var("BLVM_IBD_COMPACT_MAX_ENTRIES", "4");
    }
    super::super::set_gc_fence(100);
    TEST_MAX_COMPACT_WRITE_INPUT.store(0, Ordering::Relaxed);
    let tmp = tempfile::tempdir().expect("tempdir");
    let (disk, _) = DiskIndex::new_empty(tmp.path()).expect("DiskIndex");
    let disk = Arc::new(disk);
    let mk = |i: u8| {
        let mut k = [0u8; 36];
        k[0] = i;
        k
    };
    let mut expect = 0usize;
    for s in 0u8..8 {
        let entries: Vec<OutputKV> = (1u8..=9)
            .map(|j| {
                expect += 1;
                OutputKV::new_add(mk(s * 10 + j), 10, 2000 + u64::from(s * 10 + j))
            })
            .collect();
        disk.push_run_no_compact(MemoryRun::build(entries))
            .expect("mega");
    }
    assert_eq!(disk.segment_count(), 8);
    let seen = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let seen_cb = std::sync::Arc::clone(&seen);
    let (tee, segs) = disk
        .compact_for_checkpoint_sync_with_sink(
            50,
            Some(move |kv: OutputKV| {
                if kv.is_add() {
                    seen_cb.fetch_add(1, Ordering::Relaxed);
                }
                Ok(())
            }),
        )
        .expect("sink");
    assert_eq!(segs, 8);
    assert_eq!(tee, expect as u64, "tee-scan must visit every dest-bc Add");
    assert_eq!(seen.load(Ordering::Relaxed), expect);
    let peak = TEST_MAX_COMPACT_WRITE_INPUT.load(Ordering::Relaxed);
    assert!(
        peak <= 18,
        "checkpoint write must be a stall pair (2×9), not 8-way/AllCold 72, peak={peak}"
    );
    for s in disk.segments.read().iter() {
        assert!(
            s.entry_count <= 4,
            "pair drain must split dest-bc megas, leftover {}",
            s.entry_count
        );
    }
    unsafe {
        std::env::remove_var("BLVM_IBD_COMPACT_MAX_ENTRIES");
    }
    super::super::set_gc_fence(i32::MAX);
    std::mem::forget(tmp);
}

/// dest-bc pair of old Adds vs newest Deletes can tee 0. Drain must keep
/// eating middle megas (`wrote==0` used to stop).
#[serial_test::serial(ibd)]
#[test]
fn dest_bc_checkpoint_drain_continues_after_pair_gcs_all_adds() {
    let _guard = hot_pin_env_lock();
    unsafe {
        std::env::remove_var("BLVM_IBD_HOT_PIN");
        std::env::remove_var("BLVM_IBD_ASYNC_DISK_SPILL");
        std::env::remove_var("BLVM_IBD_DISK_FAN_IN");
        std::env::set_var("BLVM_IBD_COMPACT_MAX_ENTRIES", "4");
    }
    super::super::set_gc_fence(100);
    let tmp = tempfile::tempdir().expect("tempdir");
    let (disk, _) = DiskIndex::new_empty(tmp.path()).expect("DiskIndex");
    let disk = Arc::new(disk);
    let mk = |i: u8| {
        let mut k = [0u8; 36];
        k[0] = i;
        k
    };
    disk.push_run_no_compact(MemoryRun::build(
        (1u8..=9)
            .map(|i| OutputKV::new_add(mk(i), 10, 1000 + u64::from(i)))
            .collect(),
    ))
    .expect("old adds mega");
    for s in 1u8..=2 {
        disk.push_run_no_compact(MemoryRun::build(
            (1u8..=9)
                .map(|j| {
                    let i = s * 10 + j;
                    OutputKV::new_add(mk(i), 10, 2000 + u64::from(i))
                })
                .collect(),
        ))
        .expect("middle mega");
    }
    disk.push_run_no_compact(MemoryRun::build(
        (1u8..=9).map(|i| OutputKV::new_delete(mk(i), 50)).collect(),
    ))
    .expect("newest deletes mega");
    assert_eq!(disk.segment_count(), 4);
    let seen = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let seen_cb = std::sync::Arc::clone(&seen);
    let (tee, _) = disk
        .compact_for_checkpoint_sync_with_sink(
            50,
            Some(move |kv: OutputKV| {
                if kv.is_add() {
                    seen_cb.fetch_add(1, Ordering::Relaxed);
                }
                Ok(())
            }),
        )
        .expect("sink");
    assert_eq!(tee, 18, "spent keys 1-9 GC; middle 18 Adds must still tee");
    assert_eq!(seen.load(Ordering::Relaxed), 18);
    for s in disk.segments.read().iter() {
        assert!(
            s.entry_count <= 4,
            "middle dest-bc megas must drain after a 0-tee pair, leftover {}",
            s.entry_count
        );
    }
    let mut spent = [OutputId::MAX];
    disk.batch_query(&[mk(1)], &mut spent, 40);
    assert_eq!(spent[0], OutputId::MAX, "GCed Add must stay spent");
    unsafe {
        std::env::remove_var("BLVM_IBD_COMPACT_MAX_ENTRIES");
    }
    super::super::set_gc_fence(i32::MAX);
    std::mem::forget(tmp);
}

/// dest-ba 650k shape: `n_segs` × 20M (or `BLVM_IBD_SYNTH_SEG_ENTRIES`) on disk,
/// then `batch_query` dest-ba cand counts. This is the KEEP **measurement**, not a
/// stall-pair unit. `#[ignore]` — ~9 G artifact, not CI.
///
/// Gauge: dest-ba 650k `preads=240` / `disk_ms=8` at 244 cands; dest-ba 660k
/// `preads=2138` / `disk_ms=33` at 2219 cands. Falsify if preads ≫ cands after
/// blooms (union FPR from extra segs) or KiB/pread ≫ dest-ba ~33 at 20M.
#[serial_test::serial(ibd)]
#[ignore]
#[test]
fn dest_ba_shape_synthetic_pread_budget() {
    let _guard = hot_pin_env_lock();
    unsafe {
        std::env::remove_var("BLVM_IBD_HOT_PIN");
        std::env::remove_var("BLVM_IBD_ASYNC_DISK_SPILL");
        std::env::remove_var("BLVM_IBD_SPILL_MAX_ENTRIES");
        std::env::remove_var("BLVM_IBD_DISK_FAN_IN");
    }
    let per_seg: usize = std::env::var("BLVM_IBD_SYNTH_SEG_ENTRIES")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(20_000_000);
    let n_segs: usize = std::env::var("BLVM_IBD_SYNTH_N_SEGS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(8);
    let tmp = tempfile::Builder::new()
        .prefix("diskindex-synth-")
        .tempdir()
        .expect("tempdir");
    let (disk, _) = DiskIndex::new_empty(tmp.path()).expect("DiskIndex");
    let disk = Arc::new(disk);
    let mk = |i: u64| {
        let mut k = [0u8; 36];
        // Spread into the directory prefix (first 18–20 bits). Sequential
        // u64-in-low-bytes put every dest-ba-sized key in bucket 0 and F19
        // coalesced the whole 20M file (1 GiB/pread) — not dest-ba's layout.
        let mixed = i.wrapping_mul(0x9E37_79B9_7F4A_7C15);
        k[..8].copy_from_slice(&mixed.to_be_bytes());
        k
    };
    let t_write = std::time::Instant::now();
    for s in 0..n_segs {
        let base = (s as u64) * (per_seg as u64);
        let mut entries: Vec<OutputKV> = (0..per_seg as u64)
            .map(|j| OutputKV::new_add(mk(base + j), 100, base + j + 1))
            .collect();
        entries.sort_unstable();
        disk.push_run_no_compact(MemoryRun::build_presorted(entries))
            .expect("spill");
        eprintln!(
            "synth wrote seg {}/{} entries={} segs_on_disk={}",
            s + 1,
            n_segs,
            per_seg,
            disk.segment_count()
        );
    }
    let write_s = t_write.elapsed().as_secs_f64();
    assert_eq!(
        disk.segment_count(),
        n_segs,
        "must not compact during spill"
    );
    let ram = disk.bloom_bytes_total();
    let bits = super::super::memory_run::directory_prefix_bits(per_seg);
    let bucket = per_seg / (1usize << bits);
    let kb_bucket = bucket * OutputKV::SIZE / 1024;
    eprintln!(
        "synth_index segs={} per_seg={} write_s={:.1} ram_miB={:.1} prefix_bits={} kb_per_bucket={}",
        n_segs,
        per_seg,
        write_s,
        ram as f64 / (1024.0 * 1024.0),
        bits,
        kb_bucket
    );

    let query = |label: &str, keys: Vec<[u8; 36]>| {
        let n = keys.len();
        let mut ids = vec![OutputId::MAX; n];
        super::super::disk_segment::reset_disk_io_stats();
        let t0 = std::time::Instant::now();
        disk.batch_query(&keys, &mut ids, 10_000);
        let ms = t0.elapsed().as_secs_f64() * 1000.0;
        let (preads, pread_kb, max_kb, cands, segs) =
            super::super::disk_segment::take_disk_io_stats();
        let hits = ids.iter().filter(|id| **id != OutputId::MAX).count();
        let kib_per = if preads > 0 {
            pread_kb as f64 / preads as f64
        } else {
            0.0
        };
        eprintln!(
            "synth_query {label} keys={n} hits={hits} disk_ms={ms:.1} preads={preads} cands={cands} segs={segs} pread_kb={pread_kb} max_pread_kb={max_kb} kib/pread={kib_per:.1}"
        );
        (preads, cands, ms)
    };

    // dest-ba 650k cand count: keys that live in the newest seg (best case).
    let newest_base = ((n_segs - 1) as u64) * (per_seg as u64);
    let k244: Vec<_> = (0..244u64).map(|j| mk(newest_base + j)).collect();
    let (p244, c244, ms244) = query("244_newest", k244);
    let k2219: Vec<_> = (0..2219u64).map(|j| mk(newest_base + j)).collect();
    let (p2219, c2219, ms2219) = query("2219_newest", k2219);
    // Oldest-seg hits: newest-to-oldest walk; blooms should skip 7 segs.
    let k_old: Vec<_> = (0..244u64).map(mk).collect();
    let (p_old, c_old, ms_old) = query("244_oldest", k_old);
    // Total misses: union FPR across n_segs.
    let miss_base = (n_segs as u64) * (per_seg as u64) + 1_000_000;
    let k_miss: Vec<_> = (0..244u64).map(|j| mk(miss_base + j)).collect();
    let (p_miss, c_miss, ms_miss) = query("244_miss", k_miss);

    eprintln!(
        "synth_vs_dest_ba 650k_preads_gauge=240 got_244_newest={p244} cands={c244} disk_ms={ms244:.1}"
    );
    eprintln!(
        "synth_vs_dest_ba 660k_preads_gauge=2138 got_2219_newest={p2219} cands={c2219} disk_ms={ms2219:.1}"
    );
    eprintln!(
        "synth_fpr oldest_preads={p_old} oldest_cands={c_old} miss_preads={p_miss} miss_cands={c_miss} oldest_ms={ms_old:.1} miss_ms={ms_miss:.1}"
    );

    // Blooms must keep miss preads ≪ n_segs × keys (otherwise 20M cap without GC is net negative).
    assert!(
        p_miss < 244 * n_segs as u64 / 4,
        "union FPR too high: miss preads={p_miss} vs 8×244"
    );
    assert!(p244 > 0 && p2219 > 0, "expected disk preads on hits");
    drop(tmp);
}

/// One large segment at the count-policy file size (70–150M). Prefix 20 must
/// hold bucket cost vs dest-bc 776M @ prefix 16 (251 KiB, 6374 preads).
/// `#[ignore]` — ~4.5 GiB artifact. Keys are prefix-sorted so the directory
/// spreads (sequential low-bytes would pack bucket 0).
#[serial_test::serial(ibd)]
#[ignore]
#[test]
fn prefix20_large_seg_pread_budget() {
    let _guard = hot_pin_env_lock();
    unsafe {
        std::env::remove_var("BLVM_IBD_HOT_PIN");
        std::env::remove_var("BLVM_IBD_DISK_MMAP");
        std::env::remove_var("BLVM_IBD_ASYNC_DISK_SPILL");
        std::env::remove_var("BLVM_IBD_DISK_FAN_IN");
    }
    let n: usize = std::env::var("BLVM_IBD_SYNTH_SEG_ENTRIES")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(80_000_000);
    let buckets = 1usize << super::super::memory_run::DIRECTORY_PREFIX_BITS_MAX;
    let per_bucket = n.div_ceil(buckets).max(1);
    let mk = |i: u64| {
        let mut k = [0u8; 36];
        let p = i / per_bucket as u64;
        let rem = i % per_bucket as u64;
        k[0] = (p >> 12) as u8;
        k[1] = (p >> 4) as u8;
        k[2] = ((p & 0xF) << 4) as u8;
        k[3] = rem as u8;
        k
    };
    let tmp = tempfile::Builder::new()
        .prefix("prefix20-large-")
        .tempdir()
        .expect("tempdir");
    let t_write = std::time::Instant::now();
    let iter = (0..n as u64).map(|i| OutputKV::new_add(mk(i), 100, i + 1));
    let seg = super::super::disk_segment::DiskSegment::write_from_iter(tmp.path(), 0, n, iter)
        .expect("write 80M");
    let write_s = t_write.elapsed().as_secs_f64();
    let bits = super::super::memory_run::directory_prefix_bits(seg.entry_count);
    let bucket = seg.entry_count / (1usize << bits);
    let kib_bucket = bucket * OutputKV::SIZE / 1024;
    eprintln!(
        "prefix20_seg entries={} write_s={:.1} prefix_bits={} entries/bucket={} kib/bucket={} file_mib={:.1}",
        seg.entry_count,
        write_s,
        bits,
        bucket,
        kib_bucket,
        (seg.entry_count * OutputKV::SIZE) as f64 / (1024.0 * 1024.0)
    );

    let query = |label: &str, keys: Vec<[u8; 36]>| {
        let n = keys.len();
        let mut ids = vec![OutputId::MAX; n];
        super::super::disk_segment::reset_disk_io_stats();
        let t0 = std::time::Instant::now();
        seg.batch_lookup(&keys, &mut ids, 0, 10_000)
            .expect("lookup");
        let ms = t0.elapsed().as_secs_f64() * 1000.0;
        let (preads, pread_kb, max_kb, cands, segs) =
            super::super::disk_segment::take_disk_io_stats();
        let hits = ids.iter().filter(|id| **id != OutputId::MAX).count();
        let kib_per = if preads > 0 {
            pread_kb as f64 / preads as f64
        } else {
            0.0
        };
        eprintln!(
            "prefix20_query {label} keys={n} hits={hits} disk_ms={ms:.1} preads={preads} \
                 cands={cands} segs={segs} pread_kb={pread_kb} max_pread_kb={max_kb} kib/pread={kib_per:.1}"
        );
        (preads, cands, ms, kib_per)
    };

    let k244: Vec<_> = (0..244u64).map(|j| mk(j * (n as u64 / 244))).collect();
    let (p244, c244, ms244, kib244) = query("244_spread", k244);
    let k2219: Vec<_> = (0..2219u64).map(|j| mk(j * (n as u64 / 2219))).collect();
    let (p2219, c2219, ms2219, kib2219) = query("2219_spread", k2219);
    // High prefix 0xFF.. is past the 80M span (p < 2^20-1). Do not use
    // mk(n+…) — that wraps the 20-bit prefix and collides with live keys.
    let k_miss: Vec<_> = (0..244u64)
        .map(|j| {
            let mut k = [0xFFu8; 36];
            k[35] = j as u8;
            k
        })
        .collect();
    let (p_miss, c_miss, ms_miss, _) = query("244_miss", k_miss);

    eprintln!(
        "prefix20_vs_dest_bc dest_bc=251KiB/6374preads got_kib/bucket={kib_bucket} \
             244_preads={p244} cands={c244} disk_ms={ms244:.1} kib/pread={kib244:.1} \
             2219_preads={p2219} cands={c2219} disk_ms={ms2219:.1} kib/pread={kib2219:.1} \
             miss_preads={p_miss} miss_cands={c_miss} miss_ms={ms_miss:.1}"
    );
    assert_eq!(bits, 20, "80M must saturate prefix 20");
    assert!(
        kib_bucket <= 16,
        "prefix 20 must hold dest-ba-class buckets, got {kib_bucket} KiB"
    );
    assert!(p244 > 0 && p2219 > 0, "expected disk preads on hits");
    assert!(
        p_miss < 32,
        "bloom should skip almost all misses, preads={p_miss}"
    );
    drop(tmp);
}

#[serial_test::serial(ibd)]
#[test]
fn checkpoint_compacts_hot_pinned_adds_against_cold_deletes() {
    let _guard = hot_pin_env_lock();
    unsafe {
        std::env::set_var("BLVM_IBD_HOT_PIN", "1");
        std::env::set_var("BLVM_IBD_HOT_PIN_MIN_ENTRIES", "2");
        std::env::set_var("BLVM_IBD_HOT_PIN_MAX_ENTRIES", "1000");
        std::env::remove_var("BLVM_IBD_HOT_PIN_MAX_SEGS");
        std::env::remove_var("BLVM_IBD_ASYNC_DISK_SPILL");
        std::env::set_var("BLVM_IBD_DISK_FAN_IN", "8");
        std::env::set_var("BLVM_IBD_COMPACT_MAX_ENTRIES", "100");
    }
    super::super::set_gc_fence(100);
    let tmp = tempfile::tempdir().expect("tempdir");
    let (disk, _) = DiskIndex::new_empty(tmp.path()).expect("DiskIndex");
    let disk = Arc::new(disk);
    let mk = |i: u8| {
        let mut k = [0u8; 36];
        k[0] = i;
        k
    };
    // Segment 0 (hot-pinned): Adds for keys 1..=10 at h=10.
    disk.push_run_no_compact(MemoryRun::build(
        (1u8..=10)
            .map(|i| OutputKV::new_add(mk(i), 10, 1000 + u64::from(i)))
            .collect(),
    ))
    .expect("adds");
    assert!(disk.segments.read()[0].has_hot_body());

    // Segment 1 (cold): Deletes for keys 1..=8 at h=50.
    disk.push_run_no_compact(MemoryRun::build(
        (1u8..=8).map(|i| OutputKV::new_delete(mk(i), 50)).collect(),
    ))
    .expect("deletes");
    assert_eq!(disk.segment_count(), 2);

    let seen = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let seen_cb = std::sync::Arc::clone(&seen);
    let (tee, _) = disk
        .compact_for_checkpoint_sync_with_sink(
            50,
            Some(move |kv: OutputKV| {
                if kv.is_add() {
                    seen_cb.fetch_add(1, Ordering::Relaxed);
                }
                Ok(())
            }),
        )
        .expect("checkpoint compact with hot pin");

    assert_eq!(tee, 2, "only unspent keys 9 and 10 must tee");
    assert_eq!(seen.load(Ordering::Relaxed), 2);
    assert_eq!(
        disk.segment_count(),
        1,
        "hot-pinned Adds + cold Deletes must collapse into 1 compacted segment"
    );
    assert_eq!(
        disk.segments.read()[0].entry_count,
        2,
        "spent keys 1..=8 must be GC'd out of disk segments"
    );

    unsafe {
        std::env::remove_var("BLVM_IBD_HOT_PIN");
        std::env::remove_var("BLVM_IBD_HOT_PIN_MIN_ENTRIES");
        std::env::remove_var("BLVM_IBD_HOT_PIN_MAX_ENTRIES");
        std::env::remove_var("BLVM_IBD_DISK_FAN_IN");
        std::env::remove_var("BLVM_IBD_COMPACT_MAX_ENTRIES");
    }
    super::super::set_gc_fence(i32::MAX);
    std::mem::forget(tmp);
}

#[serial_test::serial(ibd)]
#[test]
fn compacted_disjoint_chunks_prune_out_of_range_segments_on_lookup() {
    let _guard = hot_pin_env_lock();
    unsafe {
        std::env::remove_var("BLVM_IBD_HOT_PIN");
        std::env::set_var("BLVM_IBD_DISK_FAN_IN", "2");
        std::env::set_var("BLVM_IBD_COMPACT_MAX_ENTRIES", "10");
    }
    super::super::set_gc_fence(100);
    LAST_COMPACT_FINISH.store(0, Ordering::Relaxed);
    let tmp = tempfile::tempdir().expect("tempdir");
    let (disk, _) = DiskIndex::new_empty(tmp.path()).expect("DiskIndex");
    let disk = Arc::new(disk);
    let mk = |i: u8| {
        let mut k = [0u8; 36];
        k[0] = i;
        k
    };
    // Two spills totaling 40 distinct keys -> compaction splits into 4 disjoint 10-entry chunks:
    // [0..10), [10..20), [20..30), [30..40).
    disk.push_run_no_compact(MemoryRun::build(
        (0u8..20)
            .map(|i| OutputKV::new_add(mk(i * 2), 10, 100 + u64::from(i)))
            .collect(),
    ))
    .expect("spill 0");
    disk.push_run_no_compact(MemoryRun::build(
        (0u8..20)
            .map(|i| OutputKV::new_add(mk(i * 2 + 1), 20, 200 + u64::from(i)))
            .collect(),
    ))
    .expect("spill 1");
    disk.compact_oldest_if_needed().expect("compact");
    assert_eq!(disk.segment_count(), 4, "40 entries / cap 10 = 4 chunks");

    // Lookup a single key in chunk 0: key_range must skip chunks 1, 2, 3 completely.
    let keys = [mk(2)];
    let mut ids = [OutputId::MAX];
    disk.batch_query(&keys, &mut ids, 100);
    assert_eq!(ids[0], 101);
    let (_, _, _, _, segs_touched) = super::super::disk_segment::take_disk_io_stats();
    assert_eq!(
        segs_touched, 1,
        "only the single matching disjoint chunk may be touched (got segs={segs_touched})"
    );

    // Reopen from disk and confirm key_range is restored identically.
    let (reopened, _) = DiskIndex::new(tmp.path()).expect("reopen");
    assert_eq!(reopened.segment_count(), 4);
    let keys2 = [mk(39)];
    let mut ids2 = [OutputId::MAX];
    reopened.batch_query(&keys2, &mut ids2, 100);
    assert_eq!(ids2[0], 219);
    let (_, _, _, _, segs_touched2) = super::super::disk_segment::take_disk_io_stats();
    assert_eq!(
        segs_touched2, 1,
        "reopened segments must preserve key_range pruning (got segs={segs_touched2})"
    );

    unsafe {
        std::env::remove_var("BLVM_IBD_DISK_FAN_IN");
        std::env::remove_var("BLVM_IBD_COMPACT_MAX_ENTRIES");
    }
    super::super::set_gc_fence(i32::MAX);
    std::mem::forget(tmp);
}

#[serial_test::serial(ibd)]
#[test]
fn background_cold_compaction_does_not_evict_newer_hot_view_ram() {
    let _guard = hot_pin_env_lock();
    unsafe {
        std::env::remove_var("BLVM_IBD_HOT_PIN");
        std::env::set_var("BLVM_IBD_DISK_FAN_IN", "2");
        std::env::set_var("BLVM_IBD_COMPACT_MAX_ENTRIES", "100");
    }
    super::super::set_gc_fence(1000);
    LAST_COMPACT_FINISH.store(0, Ordering::Relaxed);
    let tmp = tempfile::tempdir().expect("tempdir");
    let (disk, _) = DiskIndex::new_empty(tmp.path()).expect("DiskIndex");
    let disk = Arc::new(disk);
    let mk_run = |base: u8, h: i32| {
        let mut entries = Vec::new();
        for i in 0..10u8 {
            let mut k = [0u8; 36];
            k[0] = base;
            k[1] = i;
            entries.push(OutputKV::new_add(
                k,
                h,
                u64::from(base) * 100 + u64::from(i),
            ));
        }
        MemoryRun::build(entries)
    };
    // Budget fits exactly 2 segments (20 entries): base seg[0] + newest spill.
    disk.cache_segments_in_ram(20 * OutputKV::SIZE);
    disk.push_run_no_compact(mk_run(1, 100)).unwrap();
    disk.push_run_no_compact(mk_run(2, 200)).unwrap();
    disk.push_run_no_compact(mk_run(3, 300)).unwrap();
    disk.push_run_no_compact(mk_run(4, 400)).unwrap();
    // Now seg[0] (base) and seg[3] (newest) are hot; seg[1] and seg[2] are cold.
    // Compacting cold [1..=2] produces a 20-entry segment; because budget is already full
    // with base + newest, background compaction must NOT evict newest seg[3] to pin it.
    disk.compact_oldest_if_needed().unwrap();
    let segs = disk.segments.read();
    assert_eq!(segs.len(), 3);
    assert!(segs[0].has_hot_body(), "base seg[0] must stay hot");
    assert!(
        !segs[1].has_hot_body(),
        "background compacted cold seg must stay cold when view RAM is already full"
    );
    assert!(
        segs[2].has_hot_body(),
        "newer hot spill must NOT be evicted by background cold compaction"
    );

    unsafe {
        std::env::remove_var("BLVM_IBD_DISK_FAN_IN");
        std::env::remove_var("BLVM_IBD_COMPACT_MAX_ENTRIES");
    }
    super::super::set_gc_fence(i32::MAX);
    std::mem::forget(tmp);
}

#[serial_test::serial(ibd)]
#[test]
fn hot_pinned_run_compacts_gcs_spent_pairs_and_stays_hot() {
    let _guard = hot_pin_env_lock();
    unsafe {
        std::env::remove_var("BLVM_IBD_HOT_PIN");
        std::env::set_var("BLVM_IBD_DISK_FAN_IN", "3");
        std::env::set_var("BLVM_IBD_COMPACT_MAX_ENTRIES", "100");
    }
    super::super::set_gc_fence(500);
    LAST_COMPACT_FINISH.store(0, Ordering::Relaxed);
    let tmp = tempfile::tempdir().expect("tempdir");
    let (disk, _) = DiskIndex::new_empty(tmp.path()).expect("DiskIndex");
    let disk = Arc::new(disk);
    // Budget fits all 3 initial hot segments (30 entries total).
    disk.cache_segments_in_ram(30 * OutputKV::SIZE);

    let mk_key = |i: u8| {
        let mut k = [0u8; 36];
        k[0] = 0xAA;
        k[1] = i;
        k
    };
    // Seg 0: Add keys 0..10 at height 100.
    let mut e0 = Vec::new();
    for i in 0..10u8 {
        e0.push(OutputKV::new_add(mk_key(i), 100, u64::from(i) + 1));
    }
    // Seg 1: Delete keys 0..8 at height 200 (8 spent pairs below gc_fence=500!) + Add 10..12.
    let mut e1 = Vec::new();
    for i in 0..8u8 {
        e1.push(OutputKV::new_delete(mk_key(i), 200));
    }
    for i in 10..12u8 {
        e1.push(OutputKV::new_add(mk_key(i), 200, u64::from(i) + 1));
    }
    // Seg 2: Add keys 20..30 at height 300.
    let mut e2 = Vec::new();
    for i in 0..10u8 {
        e2.push(OutputKV::new_add(
            mk_key(i + 20),
            300,
            u64::from(i + 20) + 1,
        ));
    }
    disk.push_run_no_compact(MemoryRun::build(e0)).unwrap();
    disk.push_run_no_compact(MemoryRun::build(e1)).unwrap();
    disk.push_run_no_compact(MemoryRun::build(e2)).unwrap();
    assert_eq!(disk.segment_count(), 3);
    assert!(
        disk.segments.read().iter().all(|s| s.has_hot_body()),
        "all 3 segments must start hot-pinned in view RAM"
    );

    // Compacting the 3 hot segments must merge them into 1 hot-pinned segment and GC
    // all 8 spent Add+Delete pairs (30 entries -> 14 live Adds).
    disk.compact_oldest_if_needed().unwrap();
    let segs = disk.segments.read();
    assert_eq!(segs.len(), 1, "3 hot segments must compact into 1");
    assert!(
        segs[0].has_hot_body(),
        "compacted hot segment must stay hot-pinned in view RAM"
    );
    assert_eq!(
        segs[0].entry_count, 14,
        "8 spent Add+Delete pairs below gc_fence must be GC'd (30 - 16 = 14)"
    );
    drop(segs);

    // Verify lookups still return exact live vs spent answers.
    let keys = [mk_key(0), mk_key(8), mk_key(10), mk_key(25)];
    let mut ids = [OutputId::MAX; 4];
    disk.batch_query(&keys, &mut ids, 400);
    assert_eq!(ids[0], OutputId::MAX, "spent key 0 must be absent");
    assert_eq!(ids[1], 9, "unspent key 8 must resolve");
    assert_eq!(ids[2], 11, "unspent key 10 must resolve");
    assert_eq!(ids[3], 26, "unspent key 25 must resolve");

    unsafe {
        std::env::remove_var("BLVM_IBD_DISK_FAN_IN");
        std::env::remove_var("BLVM_IBD_COMPACT_MAX_ENTRIES");
    }
    super::super::set_gc_fence(i32::MAX);
    std::mem::forget(tmp);
}

#[serial_test::serial(ibd)]
#[test]
fn budget_pressured_hot_run_compacts_leading_full_base_and_repromotes_cold() {
    let _guard = hot_pin_env_lock();
    unsafe {
        std::env::remove_var("BLVM_IBD_HOT_PIN");
        std::env::set_var("BLVM_IBD_DISK_FAN_IN", "3");
        std::env::set_var("BLVM_IBD_COMPACT_MAX_ENTRIES", "10");
    }
    super::super::set_gc_fence(500);
    LAST_COMPACT_FINISH.store(0, Ordering::Relaxed);
    let tmp = tempfile::tempdir().expect("tempdir");
    let (disk, _) = DiskIndex::new_empty(tmp.path()).expect("DiskIndex");
    let disk = Arc::new(disk);
    // Budget holds 26 entries; 3 hot segments totaling 24 entries = 92% >= 75% pressure.
    disk.cache_segments_in_ram(26 * OutputKV::SIZE);

    let mk_key = |i: u8| {
        let mut k = [0u8; 36];
        k[0] = 0xBB;
        k[1] = i;
        k
    };
    // Seg 0: near-full base segment (10 entries == cap=10, >= 75% full_thresh).
    let mut e0 = Vec::new();
    for i in 0..10u8 {
        e0.push(OutputKV::new_add(mk_key(i), 100, u64::from(i) + 1));
    }
    // Seg 1: 8 Deletes cancelling 0..8 below gc_fence=500.
    let mut e1 = Vec::new();
    for i in 0..8u8 {
        e1.push(OutputKV::new_delete(mk_key(i), 200));
    }
    // Seg 2: 6 Adds (total hot = 24 entries >= 75% of 26 budget).
    let mut e2 = Vec::new();
    for i in 20..26u8 {
        e2.push(OutputKV::new_add(mk_key(i), 300, u64::from(i) + 1));
    }
    disk.push_run_no_compact(MemoryRun::build(e0)).unwrap();
    disk.push_run_no_compact(MemoryRun::build(e1)).unwrap();
    disk.push_run_no_compact(MemoryRun::build(e2)).unwrap();

    // Without budget_pressure, leading_full=1 with run_len=3 < fan_in+4=7 would skip.
    // With budget_pressure (>=75%), oldest_hot_run_start must select run_start=0 and GC.
    assert!(
        disk.hot_compact_ready(3, 10),
        "budget-pressured hot run must compact leading full base before FIFO eviction"
    );
    disk.compact_oldest_if_needed().unwrap();
    let segs = disk.segments.read();
    assert_eq!(
        segs.len(),
        1,
        "GC'd 8 pairs: 24 -> 8 live entries fits in 1 segment"
    );
    assert_eq!(segs[0].entry_count, 8);
    assert!(
        segs[0].has_hot_body(),
        "compacted segment must remain hot-pinned"
    );
    drop(segs);

    unsafe {
        std::env::remove_var("BLVM_IBD_DISK_FAN_IN");
        std::env::remove_var("BLVM_IBD_COMPACT_MAX_ENTRIES");
    }
    super::super::set_gc_fence(i32::MAX);
    std::mem::forget(tmp);
}

/// Regression test for live h=814k DiskIndex compaction starvation:
/// When an intervening hot-pinned segment splits cold segments into
/// `[COLD_0..1 (at cap, photocopy-skipped), HOT_2, COLD_3..6 (4 small spills)]`,
/// `compact_oldest_if_needed` MUST compact the trailing cold run `[COLD_3..6]`
/// instead of returning a 0ms no-op on the leading 2-segment cold run.
#[serial_test::serial(ibd)]
#[test]
fn orphaned_cold_run_behind_hot_segment_compacts_instead_of_stalling() {
    let _guard = hot_pin_env_lock();
    unsafe {
        std::env::remove_var("BLVM_IBD_HOT_PIN");
        std::env::remove_var("BLVM_IBD_ASYNC_DISK_SPILL");
        std::env::set_var("BLVM_IBD_DISK_FAN_IN", "4");
        std::env::set_var("BLVM_IBD_COMPACT_MAX_ENTRIES", "10");
    }
    super::super::set_gc_fence(5);
    TEST_COMPACT_WRITE_CALLS.store(0, Ordering::Relaxed);
    LAST_COMPACT_FINISH.store(0, Ordering::Relaxed);

    let tmp = tempfile::tempdir().expect("tempdir");
    let (disk, _) = DiskIndex::new_empty(tmp.path()).expect("DiskIndex");
    let disk = Arc::new(disk);

    // Leading cold run: 2 at-cap segments (10 entries each, above fence=5 -> photocopy skip).
    for s in 0..2u8 {
        spill_n_adds_at(
            &disk,
            s * 10 + 1,
            10,
            100 + i32::from(s),
            1000 + u64::from(s) * 10,
        );
    }
    // Intervening hot-pinned segment in the middle.
    spill_n_adds_at(&disk, 40, 2, 110, 2000);
    {
        let r = disk.segments.read();
        let mid = &r[2];
        let entries = mid.load_all_entries().expect("load mid");
        mid.attach_hot_pin(entries);
    }
    // Trailing cold run: 4 small spills (2 entries each -> 8 entries <= cap=10 -> 1 segment).
    for s in 0..4u8 {
        spill_n_adds_at(
            &disk,
            60 + s * 4,
            2,
            120 + i32::from(s),
            3000 + u64::from(s) * 4,
        );
    }
    assert_eq!(disk.segment_count(), 7);

    let (lead_ptrs, hot_ptr) = {
        let r = disk.segments.read();
        (
            vec![Arc::as_ptr(&r[0]) as usize, Arc::as_ptr(&r[1]) as usize],
            Arc::as_ptr(&r[2]) as usize,
        )
    };

    disk.compact_oldest_if_needed()
        .expect("trailing cold run must compact");
    assert!(
        TEST_COMPACT_WRITE_CALLS.load(Ordering::Relaxed) >= 1,
        "trailing cold run behind hot segment must execute compaction"
    );
    assert_eq!(
        disk.segment_count(),
        4,
        "expected [2 leading cold, 1 hot, 1 merged trailing cold], got {}",
        disk.segment_count()
    );
    {
        let r = disk.segments.read();
        assert_eq!(Arc::as_ptr(&r[0]) as usize, lead_ptrs[0]);
        assert_eq!(Arc::as_ptr(&r[1]) as usize, lead_ptrs[1]);
        assert_eq!(Arc::as_ptr(&r[2]) as usize, hot_ptr);
        assert!(
            r[2].has_hot_body(),
            "intervening hot segment must stay intact"
        );
        assert_eq!(
            r[3].entry_count, 8,
            "4×2 trailing cold spills merged to 1×8"
        );
    }

    // Verify all keys from all 3 regions still resolve accurately.
    let mut keys = Vec::new();
    for &b in &[1u8, 11, 40, 60, 64, 68, 72] {
        let mut k = [0u8; 36];
        k[0] = b;
        keys.push(k);
    }
    let mut ids = vec![OutputId::MAX; keys.len()];
    disk.batch_query(&keys, &mut ids, i32::MAX);
    assert!(
        ids.iter().all(|&id| id != OutputId::MAX),
        "all keys across leading, hot, and compacted trailing runs must resolve: {ids:?}"
    );

    unsafe {
        std::env::remove_var("BLVM_IBD_DISK_FAN_IN");
        std::env::remove_var("BLVM_IBD_COMPACT_MAX_ENTRIES");
    }
    super::super::set_gc_fence(i32::MAX);
    std::mem::forget(tmp);
}

/// Regression test for live h=830k–978k zero-GC hot-run photocopy loop:
/// When `leading_full >= fan_in` (all base chunks at cap, disjoint key ranges) and
/// view RAM is under budget pressure, `OldestHotRun` MUST include the young Delete
/// segments together with the leading base chunks instead of compacting `r[0..fan_in]`
/// with 0 young segments (`GC'd 0`).
#[serial_test::serial(ibd)]
#[test]
fn budget_pressured_hot_run_with_many_full_bases_includes_young_deletes_instead_of_photocopying() {
    let _guard = hot_pin_env_lock();
    unsafe {
        std::env::remove_var("BLVM_IBD_HOT_PIN");
        std::env::set_var("BLVM_IBD_DISK_FAN_IN", "3");
        std::env::set_var("BLVM_IBD_COMPACT_MAX_ENTRIES", "10");
    }
    super::super::set_gc_fence(500);
    LAST_COMPACT_FINISH.store(0, Ordering::Relaxed);
    let tmp = tempfile::tempdir().expect("tempdir");
    let (disk, _) = DiskIndex::new_empty(tmp.path()).expect("DiskIndex");
    let disk = Arc::new(disk);
    // Budget holds 60 entries; 4 full base segs (40) + 2 young delete segs (14) = 54 >= 75%.
    disk.cache_segments_in_ram(60 * OutputKV::SIZE);

    let mk_key = |bucket: u8, i: u8| {
        let mut k = [0u8; 36];
        k[0] = bucket;
        k[1] = i;
        k
    };
    // 4 disjoint full base segments (leading_full = 4 > fan_in = 3).
    for b in 0..4u8 {
        let mut e = Vec::new();
        for i in 0..10u8 {
            e.push(OutputKV::new_add(
                mk_key(b, i),
                100,
                u64::from(b) * 10 + u64::from(i) + 1,
            ));
        }
        disk.push_run_no_compact(MemoryRun::build(e)).unwrap();
    }
    // 2 young segments cancelling 7 Adds in base 0 and 7 Adds in base 1.
    let mut del0 = Vec::new();
    for i in 0..7u8 {
        del0.push(OutputKV::new_delete(mk_key(0, i), 200));
    }
    let mut del1 = Vec::new();
    for i in 0..7u8 {
        del1.push(OutputKV::new_delete(mk_key(1, i), 250));
    }
    disk.push_run_no_compact(MemoryRun::build(del0)).unwrap();
    disk.push_run_no_compact(MemoryRun::build(del1)).unwrap();

    assert!(
        disk.hot_compact_ready(3, 10),
        "leading_full >= fan_in with young Deletes under pressure must compact"
    );
    disk.compact_oldest_if_needed().unwrap();
    let total_entries: usize = disk.segments.read().iter().map(|s| s.entry_count).sum();
    assert_eq!(
        total_entries, 26,
        "all 14 spent pairs must GC (40 Adds - 14 Deletes = 26 live, not 54)"
    );
    // With only full base chunks and 0 young segments left, hot_compact_ready must be false.
    assert!(
        !disk.hot_compact_ready(3, 10),
        "must not photocopy all-full base segments with zero young Delete segments"
    );

    unsafe {
        std::env::remove_var("BLVM_IBD_DISK_FAN_IN");
        std::env::remove_var("BLVM_IBD_COMPACT_MAX_ENTRIES");
    }
    super::super::set_gc_fence(i32::MAX);
    std::mem::forget(tmp);
}

#[serial_test::serial(ibd)]
#[test]
fn hot_run_skips_disjoint_tail_and_zero_gc_repack() {
    let _g = hot_pin_env_lock();
    unsafe {
        std::env::remove_var("BLVM_IBD_HOT_PIN");
        std::env::set_var("BLVM_IBD_DISK_FAN_IN", "4");
        std::env::set_var("BLVM_IBD_COMPACT_MAX_ENTRIES", "10");
    }
    super::super::set_gc_fence(500);
    LAST_COMPACT_FINISH.store(0, Ordering::Relaxed);
    let tmp = tempfile::tempdir().expect("tempdir");
    let (disk, _) = DiskIndex::new_empty(tmp.path()).expect("DiskIndex");
    let disk = Arc::new(disk);
    disk.cache_segments_in_ram(10_000 * OutputKV::SIZE);

    let mk_key = |bucket: u8, i: u8| {
        let mut k = [0u8; 36];
        k[0] = bucket;
        k[1] = i;
        k
    };
    // Key-split base generation: [10, 10, 5] (third segment is a `< full_thresh`
    // strictly key-disjoint tail chunk).
    for (b, cnt) in [(0u8, 10u8), (1u8, 10u8), (2u8, 5u8)] {
        let mut e = Vec::new();
        for i in 0..cnt {
            e.push(OutputKV::new_add(
                mk_key(b, i),
                100,
                u64::from(b) * 100 + u64::from(i) + 1,
            ));
        }
        disk.push_run_no_compact(MemoryRun::build(e)).unwrap();
    }
    // Add 3 young spills (< fan_in=4). Previously the 5-entry tail was counted as young,
    // making young_len=4 and falsely triggering compaction of [tail, young0, young1, young2].
    for s in 0..3u8 {
        let mut e = Vec::new();
        for i in 0..8u8 {
            e.push(OutputKV::new_add(
                mk_key(0, 50 + s * 10 + i),
                200 + i32::from(s),
                1000 + u64::from(s) * 10 + u64::from(i),
            ));
        }
        disk.push_run_no_compact(MemoryRun::build(e)).unwrap();
    }
    {
        let r = disk.segments.read();
        assert_eq!(
            DiskIndex::oldest_hot_run_range(&r, 4, 10, false),
            None,
            "disjoint <full_thresh tail chunk must count with leading base chunks"
        );
    }

    // Add 1 more 8-entry young spill (4 young spills = 32 entries -> 4 chunks, fence stuck):
    // entries >= 3 * cap (32 >= 30) and out_chunks * 2 > n_in (8 > 4) with stuck fence -> skip.
    let mut e = Vec::new();
    for i in 0..8u8 {
        e.push(OutputKV::new_add(
            mk_key(0, 90 + i),
            205,
            2000 + u64::from(i),
        ));
    }
    disk.push_run_no_compact(MemoryRun::build(e)).unwrap();
    disk.last_fanin_gc_fence.store(500, Ordering::Release);
    assert!(
        disk.hot_run_photocopy_skip(4, 10).is_some(),
        "0-GC large-segment repack (out_chunks * 2 > n_in, fence stuck, !pressured) must skip"
    );

    unsafe {
        std::env::remove_var("BLVM_IBD_DISK_FAN_IN");
        std::env::remove_var("BLVM_IBD_COMPACT_MAX_ENTRIES");
    }
    super::super::set_gc_fence(i32::MAX);
    std::mem::forget(tmp);
}

#[test]
#[serial_test::serial(ibd)]
fn wave21_shutdown_and_checkpoint_waiting_yield_background_compaction() {
    let _guard = hot_pin_env_lock();
    let tmp = tempfile::tempdir().unwrap();
    let (disk, _) = DiskIndex::new(tmp.path()).unwrap();
    let mk_key = |seg: u8, i: u8| {
        let mut k = [0u8; 36];
        k[0] = seg;
        k[1] = i;
        k
    };
    // Push 10 small segments (above default fan_in=8).
    for s in 0..10u8 {
        let entries: Vec<OutputKV> = (0..4u8)
            .map(|i| {
                OutputKV::new_add(
                    mk_key(s, i),
                    100 + i32::from(s),
                    u64::from(s) * 10 + u64::from(i) + 1,
                )
            })
            .collect();
        disk.push_run_no_compact_sync(MemoryRun::build(entries))
            .unwrap();
    }
    assert_eq!(disk.segment_count(), 10);

    // While a checkpoint export is waiting, background multi-pass compaction must yield immediately.
    disk.checkpoint_waiting.store(true, Ordering::Release);
    assert_eq!(disk.run_fanin_and_stall_split().unwrap(), (0, 0));
    assert_eq!(disk.segment_count(), 10);
    disk.checkpoint_waiting.store(false, Ordering::Release);

    // Once IBD shutdown is requested, background compaction must also yield immediately.
    disk.request_shutdown();
    assert_eq!(disk.run_fanin_and_stall_split().unwrap(), (0, 0));
    disk.compact_oldest_if_needed().unwrap();
    assert_eq!(disk.segment_count(), 10);

    std::mem::forget(tmp);
}

#[test]
#[serial_test::serial(ibd)]
fn wave21_shutdown_checkpoint_export_uses_teescan_without_rewriting_or_hotpinning() {
    let _guard = hot_pin_env_lock();
    super::super::set_gc_fence(500);
    let tmp = tempfile::tempdir().unwrap();
    let (disk, _) = DiskIndex::new(tmp.path()).unwrap();

    let mk_key = |id: u8| {
        let mut k = [0u8; 36];
        k[0] = id;
        k
    };
    // Seg 0: Add keys 1, 2 at h=100
    disk.push_run_no_compact_sync(MemoryRun::build(vec![
        OutputKV::new_add(mk_key(1), 100, 11),
        OutputKV::new_add(mk_key(2), 100, 22),
    ]))
    .unwrap();
    // Seg 1: Add key 3 at h=200, Delete key 2 at h=250
    disk.push_run_no_compact_sync(MemoryRun::build(vec![
        OutputKV::new_delete(mk_key(2), 250),
        OutputKV::new_add(mk_key(3), 200, 33),
    ]))
    .unwrap();
    // Seg 2: Add key 4 at h=300
    disk.push_run_no_compact_sync(MemoryRun::build(vec![OutputKV::new_add(
        mk_key(4),
        300,
        44,
    )]))
    .unwrap();

    // Enable view-RAM budget after pushing cold segments: shutdown export must not hot-pin them.
    disk.view_ram_budget_bytes
        .store(64 * 1024 * 1024, Ordering::Release);
    for seg in disk.segments.read().iter() {
        assert!(!seg.has_hot_body());
    }
    let idx_before = disk.next_idx.load(Ordering::Acquire);
    let segs_before = disk.segment_count();

    disk.request_shutdown();
    let mut seen: Vec<u8> = Vec::new();
    let (tee_count, _cold) = disk
        .compact_for_checkpoint_sync_with_sink(
            500,
            Some(|kv: OutputKV| {
                seen.push(kv.key[0]);
                Ok(())
            }),
        )
        .unwrap();

    seen.sort();
    assert_eq!(tee_count, 3);
    assert_eq!(
        seen,
        vec![1, 3, 4],
        "TeeScan must emit exact live Adds at ckpt=500"
    );
    assert_eq!(
        disk.next_idx.load(Ordering::Acquire),
        idx_before,
        "shutdown TeeScan must not write throwaway disk segments"
    );
    assert_eq!(disk.segment_count(), segs_before);
    for seg in disk.segments.read().iter() {
        assert!(
            !seg.has_hot_body(),
            "shutdown export must not hot-pin cold segments back into RAM"
        );
    }
    assert!(
        !disk.checkpoint_waiting.load(Ordering::Acquire),
        "CheckpointWaitingGuard must clear checkpoint_waiting on return"
    );

    super::super::set_gc_fence(i32::MAX);
    std::mem::forget(tmp);
}

#[test]
#[serial_test::serial(ibd)]
fn p3_batch_query_indexed_matches_oracle_across_hot_cold_and_pending_spills() {
    use super::super::types::OUTPUT_ID_DELETED;
    use std::collections::HashMap;

    let _guard = hot_pin_env_lock();

    // Deterministic xorshift64 PRNG so every CI run tests the exact same rich corpus.
    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> u64 {
            let mut x = self.0;
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            self.0 = x;
            x
        }
        fn gen_range(&mut self, n: usize) -> usize {
            (self.next() as usize) % n
        }
    }

    let tmp = tempfile::tempdir().unwrap();
    let (disk, _) = DiskIndex::new(tmp.path()).unwrap();
    let mut rng = Rng(0x5033_1bd0_cafe_babe);

    let key_for = |id: u32| -> [u8; 36] {
        let mut k = [0u8; 36];
        // Mix bytes across the 32-byte txid so bloom + directory buckets spread realistically.
        let mut v = (id as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15);
        for chunk in k[..32].chunks_exact_mut(8) {
            v = v.wrapping_mul(0xbf58_476d_1ce4_e5b9).rotate_left(27);
            chunk.copy_from_slice(&v.to_le_bytes());
        }
        k[32..36].copy_from_slice(&id.to_le_bytes());
        k
    };

    const NUM_KEYS: usize = 2_000;
    let universe: Vec<[u8; 36]> = (0..NUM_KEYS as u32).map(key_for).collect();

    // Oracle records every layer oldest-to-newest: layer -> key -> latest visible entry (< before).
    // Each segment / pending run is non-overlapping in height strictly increasing across layers.
    let mut layer_entries: Vec<Vec<OutputKV>> = Vec::new();
    // 8 disk segments with mixed cold/hot layout to exercise:
    //   - contiguous cold runs of >= 2 (batch_lookup_cold_multi_rev_indexed)
    //   - hot-pinned segments (batch_lookup_hot_indexed, both n <= 16 and n > 16 prefetch ring)
    //   - single cold segment (batch_lookup_indexed)
    let hot_flags = [false, false, false, true, false, false, true, false];
    let mut next_oid: u64 = 100;

    for (seg_idx, &want_hot) in hot_flags.iter().enumerate() {
        disk.view_ram_budget_bytes.store(
            if want_hot { 64 * 1024 * 1024 } else { 0 },
            Ordering::Release,
        );
        let base_h = (seg_idx as i32) * 100 + 1;
        let mut kvs: Vec<OutputKV> = Vec::with_capacity(600);
        for _ in 0..500 {
            let k = universe[rng.gen_range(NUM_KEYS)];
            let h = base_h + (rng.gen_range(90) as i32);
            let roll = rng.gen_range(10);
            if roll < 6 {
                next_oid += 1;
                kvs.push(OutputKV::new_add(k, h, next_oid));
            } else if roll < 9 {
                kvs.push(OutputKV::new_delete(k, h));
            } else {
                // Same-height Add + Delete pair (cancels at that height).
                next_oid += 1;
                kvs.push(OutputKV::new_add(k, h, next_oid));
                kvs.push(OutputKV::new_delete(k, h));
            }
        }
        let run = MemoryRun::build(kvs);
        layer_entries.push(run.entries.clone());
        disk.push_run_no_compact_sync(run).unwrap();
    }

    // Verify our mixed cold/hot segment layout actually took effect.
    {
        let segs = disk.segments.read();
        assert_eq!(segs.len(), hot_flags.len());
        for (seg, &want_hot) in segs.iter().zip(hot_flags.iter()) {
            assert_eq!(seg.has_hot_body(), want_hot);
        }
    }

    // Add 2 pending async spills (newest layers, queried before disk segments).
    for spill_idx in 0..2 {
        let base_h = 900 + spill_idx * 100;
        let mut kvs = Vec::with_capacity(150);
        for _ in 0..120 {
            let k = universe[rng.gen_range(NUM_KEYS)];
            let h = base_h + (rng.gen_range(80) as i32);
            if rng.gen_range(2) == 0 {
                next_oid += 1;
                kvs.push(OutputKV::new_add(k, h, next_oid));
            } else {
                kvs.push(OutputKV::new_delete(k, h));
            }
        }
        let run = MemoryRun::build(kvs);
        layer_entries.push(run.entries.clone());
        disk.pending_spills.write().push(Arc::new(run));
    }

    // Oracle helper: exact newest-to-oldest lookup across all layers for a single key,
    // matching `MemoryRun::scan_slice` / `resolve_key_in_slice` (including same-height
    // Add+Delete cancellation continuing to older entries).
    let oracle_lookup = |key: &[u8; 36], before: i32| -> OutputId {
        for layer in layer_entries.iter().rev() {
            let pos = layer.partition_point(|e| e.key < *key);
            let mut i = pos;
            while i < layer.len() && layer[i].key == *key {
                let e = &layer[i];
                if e.height() >= before {
                    i += 1;
                    continue;
                }
                if e.is_add() {
                    if let Some(n) = layer.get(i + 1)
                        && n.key == e.key
                        && n.height() == e.height()
                        && n.is_delete()
                    {
                        i += 2;
                        continue;
                    }
                    return e.id;
                } else if e.is_delete() {
                    return OutputId::MAX;
                }
                break;
            }
        }
        OutputId::MAX
    };

    // Test multiple batch sizes (covering n <= 16 and n > 16 hot prefetch ring) and `before` bounds.
    let batch_sizes = [8usize, 16, 64, 512, 2400];
    let before_bounds = [50i32, 350, 750, 950, i32::MAX];

    for &before in &before_bounds {
        let mut oracle_cache: HashMap<[u8; 36], OutputId> = HashMap::new();
        for &batch_size in &batch_sizes {
            let mut keys: Vec<[u8; 36]> = Vec::with_capacity(batch_size);
            let mut init_ids: Vec<OutputId> = Vec::with_capacity(batch_size);
            for _ in 0..batch_size {
                let k = if rng.gen_range(10) == 0 {
                    // 10% keys never inserted anywhere.
                    key_for(100_000 + rng.gen_range(50_000) as u32)
                } else {
                    universe[rng.gen_range(NUM_KEYS)]
                };
                keys.push(k);
                // Simulate memory-age pre-resolution: 25% pre-resolved real id, 10% OUTPUT_ID_DELETED,
                // 65% OutputId::MAX (unresolved -> must be queried on disk).
                let roll = rng.gen_range(20);
                let init = if roll < 5 {
                    9_000_000 + (rng.next() & 0xffff)
                } else if roll < 7 {
                    OUTPUT_ID_DELETED
                } else {
                    OutputId::MAX
                };
                init_ids.push(init);
            }

            // Expected ids from oracle.
            let expected: Vec<OutputId> = keys
                .iter()
                .zip(init_ids.iter())
                .map(|(k, &init)| {
                    if init == OUTPUT_ID_DELETED {
                        OutputId::MAX
                    } else if init != OutputId::MAX {
                        init
                    } else {
                        *oracle_cache
                            .entry(*k)
                            .or_insert_with(|| oracle_lookup(k, before))
                    }
                })
                .collect();

            // Path A: DiskIndex::batch_query_indexed with explicit unresolved list.
            let mut ids_indexed = init_ids.clone();
            let mut unresolved: Vec<usize> = ids_indexed
                .iter()
                .enumerate()
                .filter_map(|(i, &id)| (id == OutputId::MAX).then_some(i))
                .collect();
            disk.batch_query_indexed(&keys, &mut ids_indexed, &mut unresolved, before);
            assert_eq!(
                ids_indexed, expected,
                "batch_query_indexed mismatch (before={before}, batch_size={batch_size})"
            );
            // Every index remaining in `unresolved` MUST still be OutputId::MAX.
            for &u in &unresolved {
                assert_eq!(ids_indexed[u], OutputId::MAX);
            }

            // Path B: DiskIndex::batch_query wrapper must match identically.
            let mut ids_wrapper = init_ids.clone();
            disk.batch_query(&keys, &mut ids_wrapper, before);
            assert_eq!(
                ids_wrapper, expected,
                "batch_query wrapper mismatch (before={before}, batch_size={batch_size})"
            );
        }
    }
}

/// P3 before/after release benchmark: 38 disk segments × 200k entries (7.6M entries,
/// ~360 MB Bloom filters exceeding L3, mirroring M1 850k–900k mainnet `segs = 38.7`)
/// with 5,000 keys/block across hot, mixed (8 hot + 30 cold), cold (`io_uring`), and
/// all-resolved-in-memory cases.
///
/// Run with:
/// `cargo test --release --lib --features production p3_bench_disk_lookup_loop -- --ignored --nocapture`
#[serial_test::serial(ibd)]
#[ignore]
#[test]
fn p3_bench_disk_lookup_loop() {
    use std::time::Instant;

    struct Lcg(u64);
    impl Lcg {
        fn next(&mut self) -> u64 {
            self.0 = self
                .0
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            self.0
        }
        fn gen_range(&mut self, n: usize) -> usize {
            ((self.next() >> 16) as usize) % n
        }
    }

    fn key_for(seed: u64) -> [u8; 36] {
        let mut k = [0u8; 36];
        let mut x = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15);
        for chunk in k.chunks_exact_mut(4) {
            x ^= x >> 12;
            x ^= x << 25;
            x ^= x >> 27;
            let v = x.wrapping_mul(0x2545_f491_4f6c_dd1d) as u32;
            chunk.copy_from_slice(&v.to_le_bytes());
        }
        k
    }

    const NUM_SEGS: usize = 38;
    const ENTRIES_PER_SEG: usize = 200_000;
    const BATCH_KEYS: usize = 5_000;

    let _guard = hot_pin_env_lock();
    unsafe {
        std::env::remove_var("BLVM_IBD_HOT_PIN");
    }

    let tmp_root = std::path::Path::new("/mnt/data/tmp");
    let tmp = if tmp_root.is_dir() {
        tempfile::tempdir_in(tmp_root).expect("tempdir_in /mnt/data/tmp")
    } else {
        tempfile::tempdir().expect("tempdir")
    };

    // Build deterministic key pool for each segment so we can construct realistic batches.
    let mut seg_sample_keys: Vec<Vec<[u8; 36]>> = Vec::with_capacity(NUM_SEGS);
    let mut seg_runs: Vec<Vec<OutputKV>> = Vec::with_capacity(NUM_SEGS);
    let t_build = Instant::now();
    for s in 0..NUM_SEGS {
        let mut kvs = Vec::with_capacity(ENTRIES_PER_SEG);
        let mut samples = Vec::with_capacity(2_000);
        let base_h = (s as i32) * 1000 + 1;
        let base_id = (s as u64) * 1_000_000 + 1;
        for i in 0..ENTRIES_PER_SEG {
            let seed = (s as u64) * 10_000_000 + (i as u64) + 1;
            let k = key_for(seed);
            if i % 100 == 0 {
                samples.push(k);
            }
            kvs.push(OutputKV::new_add(
                k,
                base_h + (i % 900) as i32,
                base_id + i as u64,
            ));
        }
        seg_sample_keys.push(samples);
        seg_runs.push(kvs);
    }
    eprintln!(
        "[P3_BENCH] generated {} segs x {} entries in {:.2}s",
        NUM_SEGS,
        ENTRIES_PER_SEG,
        t_build.elapsed().as_secs_f64()
    );

    // Build 120 deterministic block batches (5,000 keys/block):
    // 80% pre-resolved (memory-age hits), 16% distributed across the 38 disk segments
    // (weighted slightly toward newer segments, plus older base segments), 4% misses.
    let mut rng = Lcg(0x33_0000_BEEF_CAFE_u64);
    let num_blocks = 120usize;
    let mut blocks_keys: Vec<Vec<[u8; 36]>> = Vec::with_capacity(num_blocks);
    let mut blocks_init_80mem: Vec<Vec<OutputId>> = Vec::with_capacity(num_blocks);
    let mut blocks_init_50mem: Vec<Vec<OutputId>> = Vec::with_capacity(num_blocks);
    let mut blocks_init_100mem: Vec<Vec<OutputId>> = Vec::with_capacity(num_blocks);

    for b in 0..num_blocks {
        let mut keys = Vec::with_capacity(BATCH_KEYS);
        let mut init80 = Vec::with_capacity(BATCH_KEYS);
        let mut init50 = Vec::with_capacity(BATCH_KEYS);
        let mut init100 = Vec::with_capacity(BATCH_KEYS);
        for j in 0..BATCH_KEYS {
            let roll = rng.gen_range(100);
            let k = if roll < 96 {
                let s = rng.gen_range(NUM_SEGS);
                let samp = &seg_sample_keys[s];
                samp[rng.gen_range(samp.len())]
            } else {
                key_for(900_000_000 + (b * BATCH_KEYS + j) as u64)
            };
            keys.push(k);
            let r80 = rng.gen_range(100);
            init80.push(if r80 < 80 {
                77_000_000 + (j as u64)
            } else {
                OutputId::MAX
            });
            init50.push(if r80 < 50 {
                77_000_000 + (j as u64)
            } else {
                OutputId::MAX
            });
            init100.push(77_000_000 + (j as u64));
        }
        blocks_keys.push(keys);
        blocks_init_80mem.push(init80);
        blocks_init_50mem.push(init50);
        blocks_init_100mem.push(init100);
    }

    // Build one DiskIndex on disk with all 38 segments (initially all cold).
    let (disk, _) = DiskIndex::new_empty(tmp.path()).expect("DiskIndex");
    let disk = Arc::new(disk);
    disk.view_ram_budget_bytes.store(0, Ordering::Release);
    let t_write = Instant::now();
    for kvs in seg_runs {
        disk.push_run_no_compact_sync(MemoryRun::build(kvs))
            .expect("push seg");
    }
    eprintln!(
        "[P3_BENCH] wrote {} segments to {} in {:.2}s",
        NUM_SEGS,
        tmp.path().display(),
        t_write.elapsed().as_secs_f64()
    );

    let run_case = |label: &str, inits: &[Vec<OutputId>], reps: usize| {
        // Warmup 10 blocks
        for b in 0..10 {
            let mut ids = inits[b].clone();
            disk.batch_query(&blocks_keys[b], &mut ids, i32::MAX);
        }
        let mut checksum: u64 = 0;
        let t0 = Instant::now();
        let total_blocks = reps * num_blocks;
        for _ in 0..reps {
            for b in 0..num_blocks {
                let mut ids = inits[b].clone();
                disk.batch_query(&blocks_keys[b], &mut ids, i32::MAX);
                for &id in &ids {
                    checksum = checksum.wrapping_add(id.wrapping_mul(0x9e37_79b9_7f4a_7c15));
                }
            }
        }
        let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
        eprintln!(
            "[P3_BENCH] {:<32} {:>7.3} ms/blk  (total {:>7.1} ms over {:>4} blks, cksum={:#018x})",
            label,
            elapsed_ms / total_blocks as f64,
            elapsed_ms,
            total_blocks,
            checksum
        );
    };

    // Case 1: All 38 cold segments (io_uring multi-segment wave)
    run_case("all_cold_38seg_80mem_20disk", &blocks_init_80mem, 1);
    run_case("all_cold_38seg_50mem_50disk", &blocks_init_50mem, 1);
    run_case("all_cold_38seg_100mem_0disk", &blocks_init_100mem, 5);

    // Case 2: Mixed 8 hot-pinned (newest 8) + 30 cold segments
    {
        let segs = disk.segments.read();
        for seg in segs.iter().skip(NUM_SEGS - 8) {
            seg.attach_hot_body_from_disk().expect("pin hot");
        }
    }
    run_case("mixed_8hot_30cold_80mem_20disk", &blocks_init_80mem, 1);
    run_case("mixed_8hot_30cold_50mem_50disk", &blocks_init_50mem, 1);

    // Case 3: All 38 hot-pinned segments (pure RAM)
    {
        let segs = disk.segments.read();
        for seg in segs.iter().take(NUM_SEGS - 8) {
            seg.attach_hot_body_from_disk().expect("pin hot");
        }
    }
    run_case("all_hot_38seg_80mem_20disk", &blocks_init_80mem, 2);
    run_case("all_hot_38seg_50mem_50disk", &blocks_init_50mem, 2);
    run_case("all_hot_38seg_100mem_0disk", &blocks_init_100mem, 5);
}

#[test]
fn p2_async_spill_env_defaults_on_and_honors_opt_out() {
    assert!(parse_async_disk_spill_env(None, true));
    assert!(parse_async_disk_spill_env(Some("1"), true));
    assert!(parse_async_disk_spill_env(Some("true"), true));
    assert!(!parse_async_disk_spill_env(Some("0"), true));
    assert!(!parse_async_disk_spill_env(Some("false"), true));
    assert!(!parse_async_disk_spill_env(Some("off"), true));
    assert_eq!(spill_writer_threads_for_cpus(2, None), 1);
    assert_eq!(spill_writer_threads_for_cpus(4, None), 2);
    assert_eq!(spill_writer_threads_for_cpus(16, None), 2);
    assert_eq!(spill_writer_threads_for_cpus(16, Some("4")), 4);
    assert_eq!(spill_writer_threads_for_cpus(16, Some("99")), 4);
    assert_eq!(spill_writer_threads_for_cpus(16, Some("0")), 1);
}

#[serial_test::serial(ibd)]
#[test]
fn p2_dedicated_spill_writer_pool_concurrent_writes_preserve_height_order() {
    let _guard = hot_pin_env_lock();
    crate::node::parallel_ibd::memory::reset_ibd_pressure_on_session_end();
    unsafe {
        std::env::set_var("BLVM_IBD_ASYNC_DISK_SPILL", "1");
        std::env::set_var("BLVM_IBD_SPILL_WRITER_THREADS", "2");
    }
    let tmp = tempfile::tempdir().expect("tempdir");
    let (disk, _) = DiskIndex::new_empty(tmp.path()).expect("DiskIndex");
    let disk = Arc::new(disk);
    // Prevent background midband compaction from merging the 6 cold test segments
    // before we assert their exact count and height order.
    disk.checkpoint_waiting.store(true, Ordering::Release);

    // First spill is large (slow write), second is tiny (fast write) and deletes key[0] from first:
    // even if worker 1 finishes before worker 0, sorted insertion must keep oldest-to-newest order!
    let mut shared_key = [0u8; 36];
    shared_key[0] = 0xAA;
    let mut big_entries = Vec::with_capacity(4_096);
    big_entries.push(OutputKV::new_add(shared_key, 10, 1000));
    for i in 1u32..4_096 {
        let mut k = [0u8; 36];
        k[0..4].copy_from_slice(&i.to_be_bytes());
        big_entries.push(OutputKV::new_add(
            k,
            10 + (i % 5) as i32,
            1000 + u64::from(i),
        ));
    }
    let mut kept_key = [0u8; 36];
    kept_key[0] = 0xBB;

    disk.push_run_no_compact(MemoryRun::build(big_entries))
        .expect("enqueue big spill 1");
    disk.push_run_no_compact(MemoryRun::build(vec![
        OutputKV::new_delete(shared_key, 25),
        OutputKV::new_add(kept_key, 25, 2500),
    ]))
    .expect("enqueue small spill 2");
    for s in 3i32..=6 {
        let mut k = [0u8; 36];
        k[0] = 0xC0 + s as u8;
        disk.push_run_no_compact(MemoryRun::build(vec![OutputKV::new_add(
            k,
            s * 10,
            s as u64 * 100,
        )]))
        .expect("enqueue spill");
    }

    // Queryable immediately while in-flight on the dedicated spill pool.
    let mut keys = [shared_key, kept_key];
    keys.sort_unstable();
    let mut ids = [OutputId::MAX; 2];
    disk.batch_query(&keys, &mut ids, 100);
    let kept_pos = keys.iter().position(|k| *k == kept_key).unwrap();
    let dead_pos = 1 - kept_pos;
    assert_eq!(ids[kept_pos], 2500);
    assert_eq!(
        ids[dead_pos],
        OutputId::MAX,
        "newer delete must shadow older add"
    );

    disk.wait_pending_spills();
    assert_eq!(disk.segment_count(), 6);
    // Segments must be strictly oldest-to-newest by max height.
    {
        let segs = disk.segments.read();
        for win in segs.windows(2) {
            assert!(
                win[0].height_range().1 <= win[1].height_range().1,
                "segments out of height order: {:?} vs {:?}",
                win[0].height_range(),
                win[1].height_range()
            );
        }
    }
    // Re-query after registration to confirm Delete still shadows Add on disk.
    let mut ids2 = [OutputId::MAX; 2];
    disk.batch_query(&keys, &mut ids2, 100);
    assert_eq!(ids2[kept_pos], 2500);
    assert_eq!(ids2[dead_pos], OutputId::MAX);

    unsafe {
        std::env::remove_var("BLVM_IBD_ASYNC_DISK_SPILL");
        std::env::remove_var("BLVM_IBD_SPILL_WRITER_THREADS");
    }
    crate::node::parallel_ibd::memory::reset_ibd_pressure_on_session_end();
    std::mem::forget(tmp);
}
