// Background watchdog, memory attribution report, and allocator diagnostics (Item 5 stage split).

struct IbdValidationWatchdogGuard {
    shutdown: Arc<std::sync::atomic::AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl Drop for IbdValidationWatchdogGuard {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct ProcStatusReport {
    rss_total_mb: u64,
    anon_mb: u64,
    file_mb: u64,
    vm_swap_mb: u64,
    os_threads: u64,
}

fn parse_proc_status_report(text: &str) -> ProcStatusReport {
    let mut out = ProcStatusReport::default();
    let parse_val = |line: &str| {
        line.split_whitespace()
            .nth(1)
            .and_then(|v| v.parse::<u64>().ok())
            .unwrap_or(0)
    };
    for line in text.lines() {
        if line.starts_with("VmRSS:") {
            out.rss_total_mb = parse_val(line) / 1024;
        } else if line.starts_with("RssAnon:") {
            out.anon_mb = parse_val(line) / 1024;
        } else if line.starts_with("RssFile:") {
            out.file_mb = parse_val(line) / 1024;
        } else if line.starts_with("VmSwap:") {
            out.vm_swap_mb = parse_val(line) / 1024;
        } else if line.starts_with("Threads:") {
            out.os_threads = parse_val(line);
        }
    }
    if out.anon_mb == 0 && out.rss_total_mb > 0 {
        out.anon_mb = out.rss_total_mb.saturating_sub(out.file_mb);
    }
    out
}

#[inline]
fn mem_report_smaps_enabled() -> bool {
    false
}

struct SmapsReport {
    mi_virtual_mb: u64,
    mi_rss_mb: u64,
    top_anon: String,
    mi_region_count: usize,
}

fn parse_smaps_report(text: &str) -> SmapsReport {
    let mut mi_virtual_mb = 0u64;
    let mut mi_rss_mb = 0u64;
    let mut mi_region_count = 0usize;
    let mut in_mi = false;
    let mut regions: Vec<(u64, String)> = Vec::new();
    let mut cur_label = String::new();
    let mut cur_rss = 0u64;
    for line in text.lines() {
        if line.ends_with("[anon:mimalloc]") {
            mi_region_count += 1;
            in_mi = true;
            if let Some(range) = line.split_whitespace().next() {
                let mut parts = range.splitn(2, '-');
                if let (Some(start), Some(end)) = (parts.next(), parts.next()) {
                    let start = usize::from_str_radix(start, 16).unwrap_or(0);
                    let end = usize::from_str_radix(end, 16).unwrap_or(0);
                    mi_virtual_mb += (end.saturating_sub(start) / 1024 / 1024) as u64;
                }
            }
        } else if in_mi {
            if line.starts_with("Rss:")
                && let Some(v) = line
                    .split_whitespace()
                    .nth(1)
                    .and_then(|v| v.parse::<u64>().ok())
            {
                mi_rss_mb += v / 1024;
            }
            if line.starts_with("VmFlags:") {
                in_mi = false;
            }
        }
        if line.starts_with(|c: char| c.is_ascii_hexdigit()) {
            if cur_rss > 100 * 1024 {
                regions.push((cur_rss, cur_label.clone()));
            }
            let parts: Vec<&str> = line.splitn(6, ' ').collect();
            cur_label = parts.last().cloned().unwrap_or("").trim().to_string();
            if cur_label.is_empty() {
                cur_label = "[anon]".to_string();
            }
            cur_rss = 0;
        } else if line.starts_with("Rss:") {
            cur_rss = line
                .split_whitespace()
                .nth(1)
                .and_then(|v| v.parse::<u64>().ok())
                .unwrap_or(0);
        }
    }
    regions.sort_by(|a, b| b.0.cmp(&a.0));
    let top_anon = regions
        .into_iter()
        .take(6)
        .map(|(rss, label)| format!("{}MB:{}", rss / 1024, label))
        .collect::<Vec<_>>()
        .join(", ");
    SmapsReport {
        mi_virtual_mb,
        mi_rss_mb,
        top_anon,
        mi_region_count,
    }
}

/// One heap profile path. A height in the name left a new file on every report (F63).
#[allow(dead_code)]
fn jemalloc_heap_profile_path() -> &'static str {
    "/tmp/blvm_heap.jep"
}

fn check_system_swap_pressure(h: u64) {
    let (anon_now, swap_now) = memory::read_proc_anon_and_swap_mb();
    let total_now = anon_now + swap_now;
    let (swap_total_mb, swap_free_mb) = {
        use std::io::BufRead;
        let mut swap_total_kb = 0u64;
        let mut swap_free_kb = 0u64;
        if let Ok(f) = std::fs::File::open("/proc/meminfo") {
            for line in std::io::BufReader::new(f).lines().map_while(Result::ok) {
                if line.starts_with("SwapTotal:") {
                    swap_total_kb = line
                        .split_whitespace()
                        .nth(1)
                        .and_then(|v| v.parse().ok())
                        .unwrap_or(0);
                } else if line.starts_with("SwapFree:") {
                    swap_free_kb = line
                        .split_whitespace()
                        .nth(1)
                        .and_then(|v| v.parse().ok())
                        .unwrap_or(0);
                }
            }
        }
        (swap_total_kb / 1024, swap_free_kb / 1024)
    };
    let swap_used_mb = swap_total_mb.saturating_sub(swap_free_mb);
    if swap_total_mb >= 4096 && swap_used_mb * 100 / swap_total_mb >= 70 {
        warn!(
            "[IBD_WATCHDOG_SWAP] h={} system swap {}MB/{}MB ({}% used). \
             Process anon={}MB proc_swap={}MB total_anon={}MB. \
             External monitor (ibd-mem-monitor.sh) should kill before OOM.",
            h,
            swap_used_mb,
            swap_total_mb,
            swap_used_mb * 100 / swap_total_mb,
            anon_now,
            swap_now,
            total_now
        );
    }
}

#[cfg(all(feature = "jemalloc", not(test), not(target_os = "windows")))]
fn read_jemalloc_summary_mb() -> (u64, u64, u64, u64) {
    use std::os::raw::c_void;
    unsafe extern "C" {
        fn _rjem_mallctl(
            name: *const std::ffi::c_char,
            oldp: *mut c_void,
            oldlenp: *mut usize,
            newp: *mut c_void,
            newlen: usize,
        ) -> i32;
    }
    unsafe {
        let mut epoch: u64 = 1;
        _rjem_mallctl(
            c"epoch".as_ptr(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut epoch as *mut u64 as *mut c_void,
            std::mem::size_of::<u64>(),
        );
        let mut allocated: usize = 0;
        let mut sz = std::mem::size_of::<usize>();
        _rjem_mallctl(
            c"stats.allocated".as_ptr(),
            &mut allocated as *mut usize as *mut c_void,
            &mut sz,
            std::ptr::null_mut(),
            0,
        );
        let mut active: usize = 0;
        let mut sz = std::mem::size_of::<usize>();
        _rjem_mallctl(
            c"stats.active".as_ptr(),
            &mut active as *mut usize as *mut c_void,
            &mut sz,
            std::ptr::null_mut(),
            0,
        );
        let mut resident: usize = 0;
        let mut sz = std::mem::size_of::<usize>();
        _rjem_mallctl(
            c"stats.resident".as_ptr(),
            &mut resident as *mut usize as *mut c_void,
            &mut sz,
            std::ptr::null_mut(),
            0,
        );
        let mut retained: usize = 0;
        let mut sz = std::mem::size_of::<usize>();
        _rjem_mallctl(
            c"stats.retained".as_ptr(),
            &mut retained as *mut usize as *mut c_void,
            &mut sz,
            std::ptr::null_mut(),
            0,
        );
        (
            allocated as u64 / (1024 * 1024),
            active as u64 / (1024 * 1024),
            resident as u64 / (1024 * 1024),
            retained as u64 / (1024 * 1024),
        )
    }
}

#[cfg(not(all(feature = "jemalloc", not(test), not(target_os = "windows"))))]
fn read_jemalloc_summary_mb() -> (u64, u64, u64, u64) {
    (0, 0, 0, 0)
}

#[cfg(all(feature = "jemalloc", not(test), not(target_os = "windows")))]
fn log_jemalloc_bins(h: u64) {
    use std::os::raw::{c_char, c_void};
    use std::sync::Mutex as StdMutex;
    static JEMALLOC_STATS_BUF: StdMutex<Vec<u8>> = StdMutex::new(Vec::new());
    unsafe extern "C" fn je_stats_cb(opaque: *mut c_void, msg: *const c_char) {
        if msg.is_null() {
            return;
        }
        let bytes = unsafe { std::ffi::CStr::from_ptr(msg).to_bytes() };
        if let Some(ptr) = unsafe { (opaque as *mut Vec<u8>).as_mut() } {
            ptr.extend_from_slice(bytes);
        }
    }
    unsafe extern "C" {
        fn _rjem_malloc_stats_print(
            write_cb: unsafe extern "C" fn(*mut c_void, *const c_char),
            cbopaque: *mut c_void,
            opts: *const c_char,
        );
    }
    static PREV_CURREGS: std::sync::OnceLock<StdMutex<std::collections::HashMap<u64, u64>>> =
        std::sync::OnceLock::new();
    static PREV_HEIGHT: AtomicU64 = AtomicU64::new(0);
    let _ = PREV_CURREGS.get_or_init(|| StdMutex::new(std::collections::HashMap::new()));

    let Ok(mut buf) = JEMALLOC_STATS_BUF.lock() else {
        return;
    };
    buf.clear();
    unsafe {
        _rjem_malloc_stats_print(je_stats_cb, &mut *buf as *mut Vec<u8> as *mut c_void, c"".as_ptr());
    }
    let text = String::from_utf8_lossy(&buf);
    let alloc_line = text
        .lines()
        .find(|l| l.trim_start().starts_with("Allocated:"))
        .map(|l| l.trim().to_string())
        .unwrap_or_default();

    struct BinRow {
        sz: u64,
        alloc: u64,
        curregs: u64,
    }
    let mut bin_rows: Vec<BinRow> = Vec::new();
    let mut in_merged = false;
    let mut in_section = false;
    for line in text.lines() {
        if line.contains("Merged arenas stats") {
            in_merged = true;
            in_section = false;
            continue;
        }
        if in_merged && (line.starts_with("arenas[") || line.starts_with("Arena ")) {
            break;
        }
        if in_merged
            && ((line.contains("bins:") && line.contains("curregs"))
                || (line.contains("large:") && line.contains("curlextents")))
        {
            in_section = true;
            continue;
        }
        if in_merged && in_section && line.trim_start().starts_with("extents:") {
            in_section = false;
            continue;
        }
        if in_merged && in_section {
            let parts: Vec<&str> = line.split_whitespace().collect();
            if parts.len() >= 3
                && parts[0].bytes().all(|b| b.is_ascii_digit())
                && let (Ok(sz), Ok(alloc)) = (parts[0].parse::<u64>(), parts[2].parse::<u64>())
                && sz > 0
                && alloc > 0
            {
                bin_rows.push(BinRow {
                    sz,
                    alloc,
                    curregs: alloc / sz,
                });
            }
        }
    }
    bin_rows.sort_by(|a, b| b.alloc.cmp(&a.alloc));
    let prev_h = PREV_HEIGHT.load(Ordering::Relaxed);
    let blocks_since = h.saturating_sub(prev_h).max(1);
    let mut delta_lines: Vec<String> = Vec::new();
    if let Ok(mut prev_cr) = PREV_CURREGS.get().unwrap().lock() {
        for row in &bin_rows {
            let prev = *prev_cr.get(&row.sz).unwrap_or(&0);
            let delta_objs = row.curregs as i64 - prev as i64;
            let per_blk = delta_objs / blocks_since as i64;
            if delta_objs.abs() > 1000 || row.alloc > 200 * 1024 * 1024 {
                delta_lines.push(format!(
                    "{}B:{}MB/{}obj({:+}/blk)",
                    row.sz,
                    row.alloc / (1024 * 1024),
                    row.curregs,
                    per_blk
                ));
            }
            prev_cr.insert(row.sz, row.curregs);
        }
        PREV_HEIGHT.store(h, Ordering::Relaxed);
    }
    let cur_map: std::collections::HashMap<u64, u64> =
        bin_rows.iter().map(|r| (r.sz, r.curregs)).collect();
    let alloc_map: std::collections::HashMap<u64, u64> =
        bin_rows.iter().map(|r| (r.sz, r.alloc)).collect();
    let c = |k: u64| cur_map.get(&k).copied().unwrap_or(0);
    let a = |k: u64| alloc_map.get(&k).copied().unwrap_or(0) / (1024 * 1024);
    info!(
        "[JEMALLOC_BINS] h={h} since_h={prev_h}(+{blocks_since}blk) {alloc_line} \
         | live_objs: 32B={}({}MB) 48B={}({}MB) 80B={}({}MB) 96B={}({}MB) 112B={}({}MB) \
           128B={}({}MB) 160B={}({}MB) 256B={}({}MB) | BIN_DELTAS(+objs/blk): {}",
        c(32), a(32), c(48), a(48), c(80), a(80), c(96), a(96),
        c(112), a(112), c(128), a(128), c(160), a(160), c(256), a(256),
        if delta_lines.is_empty() { "none".to_string() } else { delta_lines.join(" ") }
    );
}

#[cfg(not(all(feature = "jemalloc", not(test), not(target_os = "windows"))))]
fn log_jemalloc_bins(_h: u64) {}

#[cfg(feature = "mimalloc")]
fn log_mimalloc_stats(h: u64) {
    use std::os::raw::{c_char, c_void};
    use std::sync::Mutex as StdMutex;
    static MI_STATS_BUF: StdMutex<Vec<String>> = StdMutex::new(Vec::new());
    extern "C" fn mi_stats_cb(msg: *const c_char, _arg: *mut c_void) {
        if msg.is_null() {
            return;
        }
        let s = unsafe { std::ffi::CStr::from_ptr(msg).to_string_lossy().into_owned() };
        if let Ok(mut v) = MI_STATS_BUF.lock() {
            v.push(s);
        }
    }
    if let Ok(mut v) = MI_STATS_BUF.lock() {
        v.clear();
    }
    unsafe {
        libmimalloc_sys::mi_stats_print_out(Some(mi_stats_cb), std::ptr::null_mut());
    }
    let parse_mi_current = |text: &str, label: &str, is_bytes: bool| -> u64 {
        text.lines()
            .find(|l| l.trim_start().starts_with(label) && l.contains(':'))
            .and_then(|l| {
                let parts: Vec<&str> = l.split_whitespace().collect();
                let n = parts.get(6)?.parse::<f64>().ok()?;
                let unit = parts.get(7).copied().unwrap_or("");
                let mult: f64 = if is_bytes {
                    match unit {
                        "GiB" | "GB" => 1024.0,
                        "MiB" | "MB" => 1.0,
                        "KiB" | "KB" => 1.0 / 1024.0,
                        _ => 1.0 / (1024.0 * 1024.0),
                    }
                } else {
                    match unit {
                        "K" => 1_000.0,
                        "M" => 1_000_000.0,
                        _ => 1.0,
                    }
                };
                Some((n * mult) as u64)
            })
            .unwrap_or(0)
    };
    let (mi_abandoned_before, mi_pages_before, mi_committed_mb_before) = {
        let v = MI_STATS_BUF.lock().unwrap_or_else(|e| e.into_inner());
        let text = v.concat();
        (
            parse_mi_current(&text, "abandoned", false),
            parse_mi_current(&text, "pages", false),
            parse_mi_current(&text, "committed", true),
        )
    };
    let mi_abandoned_pct = if mi_pages_before > 0 {
        mi_abandoned_before * 100 / mi_pages_before.max(1)
    } else {
        0
    };
    unsafe {
        libmimalloc_sys::mi_collect(true);
    }
    if let Ok(mut v) = MI_STATS_BUF.lock() {
        v.clear();
    }
    unsafe {
        libmimalloc_sys::mi_stats_print_out(Some(mi_stats_cb), std::ptr::null_mut());
    }
    let (mi_abandoned_after, mi_committed_mb_after) = {
        let v = MI_STATS_BUF.lock().unwrap_or_else(|e| e.into_inner());
        let text = v.concat();
        (
            parse_mi_current(&text, "abandoned", false),
            parse_mi_current(&text, "committed", true),
        )
    };
    info!(
        "[MI_COLLECT] h={h} abandoned_before={mi_abandoned_before} ({mi_abandoned_pct}% of {mi_pages_before} pages) \
         committed_before={mi_committed_mb_before}MB → abandoned_after={mi_abandoned_after} committed_after={mi_committed_mb_after}MB"
    );
    if let Ok(v) = MI_STATS_BUF.lock() {
        info!("[MI_STATS] h={h}\n{}", v.concat());
    }
}

#[allow(clippy::too_many_arguments)]
fn emit_watchdog_mem_report(
    h: u64,
    last_height: u64,
    last_change: Instant,
    watchdog_poll_count: u64,
    feeder_state_w: &FeederState,
    staged_w: &Mutex<BTreeMap<u64, Arc<blvm_consensus::block::UtxoDelta>>>,
    utxo_engine_w: Option<&UtxoDatabase>,
    pending_blocks_count_w: &AtomicUsize,
    pending_blocks_bytes_w: &AtomicUsize,
    block_flush_in_flight_w: &AtomicUsize,
) {
    info!(
        "[IBD_WATCHDOG_HEARTBEAT] alive: h={} last_h={} elapsed_since_change={}s poll={}",
        h,
        last_height,
        last_change.elapsed().as_secs(),
        watchdog_poll_count,
    );
    let feeder_n = feeder_state_w.0.try_lock().map(|g| g.0.len()).unwrap_or(usize::MAX);
    let staged_n = staged_w.try_lock().map(|g| g.len()).unwrap_or(usize::MAX);
    let sz_utxo = std::mem::size_of::<UTXO>();
    let sz_arc_utxo = 16 + sz_utxo;
    let pb_count = pending_blocks_count_w.load(Ordering::Relaxed);
    let pb_bytes_mb = pending_blocks_bytes_w.load(Ordering::Relaxed) / (1024 * 1024);
    let feeder_est_kb: u64 = if feeder_n == usize::MAX {
        0
    } else {
        feeder_state_w
            .0
            .try_lock()
            .map(|g| g.2 as u64 / 1024)
            .unwrap_or(feeder_n as u64 * 400)
    };
    let status = parse_proc_status_report(
        &std::fs::read_to_string("/proc/self/status").unwrap_or_default(),
    );
    let smaps = if mem_report_smaps_enabled() {
        parse_smaps_report(&std::fs::read_to_string("/proc/self/smaps").unwrap_or_default())
    } else {
        SmapsReport {
            mi_virtual_mb: 0,
            mi_rss_mb: 0,
            top_anon: "disabled".to_string(),
            mi_region_count: 0,
        }
    };
    let utxos_per_block_est: u64 = if h < 200_000 { 300 } else if h < 400_000 { 1000 } else { 3000 };
    let staged_est_kb = if staged_n == usize::MAX {
        0u64
    } else {
        staged_n as u64 * utxos_per_block_est * 150 / 1024
    };
    let feeder_mb = feeder_est_kb / 1024;
    let staged_mb = staged_est_kb / 1024;
    let accounted_mb = feeder_mb + staged_mb;
    let (engine_in_place, engine_slow, engine_contention) =
        crate::storage::ibd_engine::memory_age::memory_age_append_stats();
    let engine_slow_pct = if engine_in_place + engine_slow > 0 {
        engine_slow * 100 / (engine_in_place + engine_slow)
    } else {
        0
    };
    let engine_contention_pct = if engine_in_place + engine_slow > 0 {
        engine_contention * 100 / (engine_in_place + engine_slow)
    } else {
        0
    };
    let (engine_index_mb, engine_compacter_mb, engine_tail_mb, age_detail, disk_detail, table_file_mb) =
        utxo_engine_w
            .map(|db| {
                let (a, b, c) = db.mem_usage_bytes();
                let (ages, disk) = db.age_detail();
                let file_mb = db.table_file_bytes() / (1024 * 1024);
                (
                    a as u64 / (1024 * 1024),
                    b as u64 / (1024 * 1024),
                    c as u64 / (1024 * 1024),
                    ages,
                    disk,
                    file_mb,
                )
            })
            .unwrap_or((0, 0, 0, vec![], (0, 0), 0));
    let engine_total_mb = engine_index_mb + engine_compacter_mb + engine_tail_mb;
    let accounted_total_mb = accounted_mb + engine_total_mb;
    let total_anon_mb = status.anon_mb + status.vm_swap_mb;
    let age_detail_str = age_detail
        .iter()
        .enumerate()
        .map(|(i, (n_runs, mb))| format!("a{i}:{n_runs}r/{mb}MB"))
        .collect::<Vec<_>>()
        .join(" ");
    let disk_detail_str = format!("disk:{}segs/{}MB", disk_detail.0, disk_detail.1);
    #[cfg(feature = "rayon")]
    let rayon_threads = rayon::current_num_threads() as u64;
    #[cfg(not(feature = "rayon"))]
    let rayon_threads = 0u64;
    let rayon_est_mb = rayon_threads * 60;
    let unexplained_mb = status.anon_mb.saturating_sub(accounted_total_mb);
    let reorder_count = memory::BLOCK_BUFFER_COUNT.load(Ordering::Relaxed);
    let reorder_bytes_mb = memory::BLOCK_BUFFER_BYTES.load(Ordering::Relaxed) / (1024 * 1024);
    let bridge_pending = memory::BRIDGE_PENDING_COUNT.load(Ordering::Relaxed);
    let bridge_est_mb = if reorder_count > 0 {
        bridge_pending * reorder_bytes_mb / reorder_count
    } else {
        bridge_pending * 2
    };
    let gap_flush_on_abort = memory::GAP_FLUSH_ON_ABORT_BLOCKS.load(Ordering::Relaxed);
    let persist_q_count = crate::node::parallel_ibd::persist_lane::queued_count();
    let persist_q_mb = crate::node::parallel_ibd::persist_lane::queued_bytes() / (1024 * 1024);
    let late_q_count = crate::node::parallel_ibd::late_body::queued_count();
    let late_q_mb = crate::node::parallel_ibd::late_body::queued_bytes() / (1024 * 1024);
    let pipeline_buffers_mb = reorder_bytes_mb + bridge_est_mb + persist_q_mb + late_q_mb;
    let adjusted_unexplained_mb = unexplained_mb.saturating_sub(pipeline_buffers_mb);
    let post_rayon_unexplained_mb = adjusted_unexplained_mb.saturating_sub(rayon_est_mb);
    let (je_alloc, je_active, je_res, je_ret) = read_jemalloc_summary_mb();
    log_jemalloc_bins(h);

    let mr_live = crate::storage::ibd_engine::memory_run::MEMORY_RUN_LIVE.load(Ordering::Relaxed);
    let mr_total = crate::storage::ibd_engine::memory_run::MEMORY_RUN_TOTAL.load(Ordering::Relaxed);
    let od_live = crate::storage::ibd_engine::types::OUTPUT_DETAIL_LIVE.load(Ordering::Relaxed);
    let od_total = crate::storage::ibd_engine::types::OUTPUT_DETAIL_CREATED.load(Ordering::Relaxed);
    let bo_live = crate::storage::ibd_engine::table::BLOCK_OUTPUTS_LIVE.load(Ordering::Relaxed);
    let sbs_live = blvm_protocol::types::SBS_SHARED_LIVE.load(Ordering::Relaxed);
    let sbs_total = blvm_protocol::types::SBS_SHARED_TOTAL.load(Ordering::Relaxed);
    let arc_blk_created = blvm_protocol::types::ARC_BLOCK_CREATED.load(Ordering::Relaxed);
    let arc_bh_created = blvm_protocol::types::ARC_BLOCKHEADER_CREATED.load(Ordering::Relaxed);
    let block_live = blvm_protocol::types::BLOCK_LIVE.load(Ordering::Relaxed);
    let large_tx_slice_live = blvm_protocol::types::LARGE_TX_SLICE_LIVE.load(Ordering::Relaxed);
    let large_tx_slice_mb =
        blvm_protocol::types::LARGE_TX_SLICE_BYTES.load(Ordering::Relaxed) / (1024 * 1024);
    let block_flush_inflight = block_flush_in_flight_w.load(Ordering::Relaxed);
    let sample_block_alive = SAMPLE_BLOCK_WEAK
        .get()
        .and_then(|m| m.lock().ok())
        .and_then(|g| g.as_ref().map(|w| w.upgrade().is_some()))
        .unwrap_or(false);
    info!(
        "[MEM_REPORT] h={h} \
         rss={}MB anon={}MB swap={}MB total_anon={}MB file_backed={}MB \
         os_threads={} rayon_threads={rayon_threads} rayon_est=~{rayon_est_mb}MB | \
         mimalloc virtual={}MB rss={}MB dead={}MB regions={} | \
         jemalloc allocated={je_alloc}MB active={je_active}MB resident={je_res}MB retained={je_ret}MB | \
         cache len=0 cap=0 table~0MB arc~0MB | inflight len=0 cap=0 table~0MB arc~0MB | \
         pending=0 ~0MB recently_acc=0 | pending_blocks_flush={pb_count} ~{pb_bytes_mb}MB | \
         reorder={reorder_count} ~{reorder_bytes_mb}MB bridge_pending={bridge_pending} ~{bridge_est_mb}MB \
         persist_q={persist_q_count}(~{persist_q_mb}MB) late_q={late_q_count}(~{late_q_mb}MB) \
         gap_flush_on_abort={gap_flush_on_abort} dl_received={} block_tx_len={} | \
         staged={staged_n} ~{staged_est_kb}KB feeder={feeder_n} ~{feeder_est_kb}KB | \
         engine_append in_place={engine_in_place} slow={engine_slow} slow_pct={engine_slow_pct}% contention={engine_contention} contention_pct={engine_contention_pct}% | \
         ENGINE_MEM index={engine_index_mb}MB compacter_inflight={engine_compacter_mb}MB tail={engine_tail_mb}MB total={engine_total_mb}MB table_file={table_file_mb}MB | \
         AGE_DETAIL {age_detail_str} {disk_detail_str} | sz_kv=0 sz_utxo={sz_utxo} sz_arc_utxo={sz_arc_utxo} | \
         LIVE_COUNTERS MemoryRun={mr_live}(total={mr_total}) OutputDetail={od_live}(total={od_total}) BlockOutputs={bo_live} \
         SBS_Shared_live={sbs_live}(total={sbs_total}) ArcBlock_created={arc_blk_created} ArcBlockHdr_created={arc_bh_created} \
         Block_live={block_live} large_tx_slice={large_tx_slice_live}(~{large_tx_slice_mb}MB) \
         block_flush_inflight={block_flush_inflight} sample_block_{BLOCK_SAMPLE_HEIGHT}_alive={sample_block_alive} | \
         accounted~{accounted_total_mb}MB (index={engine_index_mb}MB compacter={engine_compacter_mb}MB tail={engine_tail_mb}MB pipeline={}MB utxocache={accounted_mb}MB) \
         UNEXPLAINED_ANON={unexplained_mb}MB pipeline_buffers~{pipeline_buffers_mb}MB adjusted_unexplained={adjusted_unexplained_mb}MB (post_rayon={post_rayon_unexplained_mb}MB) | \
         top_regions: {}",
        status.rss_total_mb, status.anon_mb, status.vm_swap_mb, total_anon_mb, status.file_mb,
        status.os_threads, smaps.mi_virtual_mb, smaps.mi_rss_mb,
        smaps.mi_virtual_mb.saturating_sub(smaps.mi_rss_mb), smaps.mi_region_count,
        memory::DOWNLOAD_RECEIVED_BLOCKS.load(Ordering::Relaxed),
        memory::BLOCK_TX_LEN.load(Ordering::Relaxed),
        feeder_mb + staged_mb,
        smaps.top_anon,
    );
    #[cfg(all(feature = "jemalloc", not(test), not(target_os = "windows")))]
    memory::maybe_purge_jemalloc_retained("mem_report");
    memory::maybe_madvise_data_mdb_keep_tail(status.file_mb, "mem_report");
    #[cfg(feature = "mimalloc")]
    log_mimalloc_stats(h);
}

#[allow(clippy::too_many_arguments)]
fn log_watchdog_freeze(
    h: u64,
    frozen_secs: u64,
    max_pending_ops_w: &AtomicUsize,
    staged_count_w: &AtomicUsize,
    block_flush_in_flight_w: &AtomicUsize,
    durability_in_flight_w: &AtomicUsize,
    utxo_flush_handles_w: &Mutex<VecDeque<JoinHandle<Result<blvm_muhash::MuHash3072>>>>,
    staged_w: &Mutex<BTreeMap<u64, Arc<blvm_consensus::block::UtxoDelta>>>,
    feeder_state_w: &FeederState,
) {
    let cap = max_pending_ops_w.load(Ordering::Relaxed);
    let staged_n = staged_count_w.load(Ordering::Relaxed);
    let block_flushes = block_flush_in_flight_w.load(Ordering::Relaxed);
    let dur_inflight = durability_in_flight_w.load(Ordering::Relaxed);
    warn!(
        "[IBD_WATCHDOG] validation frozen at h={} for {}s — \
         pending=0/{} staged={} block_flush={} durability_inflight={} (gathering stats…)",
        h, frozen_secs, cap, staged_n, block_flushes, dur_inflight,
    );
    let utxo_flushes = utxo_flush_handles_w
        .try_lock()
        .map(|g| g.len())
        .unwrap_or(usize::MAX);
    let staged_lo_hi = staged_w
        .try_lock()
        .map(|g| (g.keys().next().copied(), g.keys().next_back().copied(), g.len()))
        .unwrap_or((None, None, usize::MAX));
    let feeder_buf_len = feeder_state_w
        .0
        .try_lock()
        .map(|g| g.0.len())
        .unwrap_or(usize::MAX);
    let any_lock_contended =
        utxo_flushes == usize::MAX || staged_lo_hi.2 == usize::MAX || feeder_buf_len == usize::MAX;
    let suffix = if any_lock_contended {
        " — mutex contended/unavailable (MAX)"
    } else {
        ""
    };
    warn!(
        "[IBD_WATCHDOG] stats: staged_btreemap=(lo={:?},hi={:?},len={}) \
         feeder_buffer={} utxo_flush_in_flight={} cache_entries=0 inflight_insertions=0{}",
        staged_lo_hi.0, staged_lo_hi.1, staged_lo_hi.2, feeder_buf_len, utxo_flushes, suffix,
    );
}

fn spawn_validation_watchdog(state: &ValidationLoopState) -> IbdValidationWatchdogGuard {
    let shutdown = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let shutdown_w = Arc::clone(&shutdown);
    let validation_height = Arc::clone(&state.validation_height);
    let max_pending_ops_w = Arc::clone(&state.max_pending_ops);
    let staged_count_w = Arc::clone(&state.staged_count);
    let utxo_flush_handles_w = Arc::clone(&state.utxo_flush_handles);
    let block_flush_in_flight_w = Arc::clone(&state.block_flush_in_flight);
    let durability_in_flight_w = Arc::clone(&state.durability_in_flight);
    let staged_w = Arc::clone(&state.staged);
    let feeder_state_w = Arc::clone(&state.feeder_state);
    let utxo_engine_w = state.utxo_engine.clone();
    let pending_blocks_count_w = Arc::clone(&state.pending_blocks_count_atomic);
    let pending_blocks_bytes_w = Arc::clone(&state.pending_blocks_bytes_atomic);

    let handle = std::thread::Builder::new()
        .name("ibd-validation-watchdog".into())
        .spawn(move || {
            const POLL: Duration = Duration::from_secs(10);
            const FREEZE_THRESHOLD: Duration = Duration::from_secs(30);
            let mut last_height = validation_height.load(Ordering::Relaxed);
            let mut last_change = Instant::now();
            let mut last_log = Instant::now() - FREEZE_THRESHOLD;
            let mut watchdog_poll_count = 0u64;
            while !shutdown_w.load(Ordering::Relaxed) {
                std::thread::sleep(POLL);
                watchdog_poll_count += 1;
                let h = validation_height.load(Ordering::SeqCst);
                #[cfg(feature = "mimalloc")]
                unsafe {
                    libmimalloc_sys::mi_collect(true);
                }
                memory::purge_jemalloc_arenas();
                check_system_swap_pressure(h);
                if watchdog_poll_count.is_multiple_of(6) {
                    emit_watchdog_mem_report(
                        h,
                        last_height,
                        last_change,
                        watchdog_poll_count,
                        &feeder_state_w,
                        staged_w.as_ref(),
                        utxo_engine_w.as_deref(),
                        pending_blocks_count_w.as_ref(),
                        pending_blocks_bytes_w.as_ref(),
                        block_flush_in_flight_w.as_ref(),
                    );
                }
                if h != last_height {
                    last_height = h;
                    last_change = Instant::now();
                    continue;
                }
                if last_change.elapsed() < FREEZE_THRESHOLD || last_log.elapsed() < FREEZE_THRESHOLD
                {
                    continue;
                }
                last_log = Instant::now();
                log_watchdog_freeze(
                    h,
                    last_change.elapsed().as_secs(),
                    max_pending_ops_w.as_ref(),
                    staged_count_w.as_ref(),
                    block_flush_in_flight_w.as_ref(),
                    durability_in_flight_w.as_ref(),
                    utxo_flush_handles_w.as_ref(),
                    staged_w.as_ref(),
                    &feeder_state_w,
                );
            }
        })
        .expect("spawn ibd-validation-watchdog");

    IbdValidationWatchdogGuard {
        shutdown,
        handle: Some(handle),
    }
}
