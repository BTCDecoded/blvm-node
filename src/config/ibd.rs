//! IBD (Initial Block Download), bandwidth protection, background tasks, and replay protection config.

use serde::{Deserialize, Serialize};

/// Process-latched env parse (prod OnceLock / test re-read). Local copy so config
/// does not depend on `parallel_ibd`.
macro_rules! latch_env {
    ($t:ty, $body:block) => {{
        #[cfg(test)]
        {
            $body
        }
        #[cfg(not(test))]
        {
            static CACHED: ::std::sync::OnceLock<$t> = ::std::sync::OnceLock::new();
            *CACHED.get_or_init(|| $body)
        }
    }};
}

/// Gigabytes to bytes. `None` when the product does not fit in `u64`.
pub fn bandwidth_gb_to_bytes(gb: u64) -> Option<u64> {
    gb.checked_mul(1024 * 1024 * 1024)
}

/// IBD bandwidth protection configuration.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IbdProtectionConfig {
    #[serde(default = "default_ibd_max_bandwidth_per_peer_per_day")]
    pub max_bandwidth_per_peer_per_day_gb: u64,

    #[serde(default = "default_ibd_max_bandwidth_per_peer_per_hour")]
    pub max_bandwidth_per_peer_per_hour_gb: u64,

    #[serde(default = "default_ibd_max_bandwidth_per_ip_per_day")]
    pub max_bandwidth_per_ip_per_day_gb: u64,

    #[serde(default = "default_ibd_max_bandwidth_per_ip_per_hour")]
    pub max_bandwidth_per_ip_per_hour_gb: u64,

    #[serde(default = "default_ibd_max_bandwidth_per_subnet_per_day")]
    pub max_bandwidth_per_subnet_per_day_gb: u64,

    #[serde(default = "default_ibd_max_bandwidth_per_subnet_per_hour")]
    pub max_bandwidth_per_subnet_per_hour_gb: u64,

    #[serde(default = "default_ibd_max_concurrent_serving")]
    pub max_concurrent_ibd_serving: usize,

    #[serde(default = "default_ibd_request_cooldown")]
    pub ibd_request_cooldown_seconds: u64,

    #[serde(default = "default_ibd_suspicious_reconnection_threshold")]
    pub suspicious_reconnection_threshold: u32,

    #[serde(default = "default_ibd_reputation_ban_threshold")]
    pub reputation_ban_threshold: i32,

    /// Reputation subtracted once per socket, on its first historical `getdata`.
    #[serde(default = "default_ibd_reputation_penalty")]
    pub reputation_penalty_per_request: i32,

    #[serde(default = "crate::config::default_false")]
    pub enable_emergency_throttle: bool,

    #[serde(default = "default_ibd_emergency_throttle_percent")]
    pub emergency_throttle_percent: u8,
}

fn default_ibd_max_bandwidth_per_peer_per_day() -> u64 {
    50
}
fn default_ibd_max_bandwidth_per_peer_per_hour() -> u64 {
    10
}
fn default_ibd_max_bandwidth_per_ip_per_day() -> u64 {
    100
}
fn default_ibd_max_bandwidth_per_ip_per_hour() -> u64 {
    20
}
fn default_ibd_max_bandwidth_per_subnet_per_day() -> u64 {
    500
}
fn default_ibd_max_bandwidth_per_subnet_per_hour() -> u64 {
    100
}
fn default_ibd_max_concurrent_serving() -> usize {
    3
}
fn default_ibd_request_cooldown() -> u64 {
    3600
}
fn default_ibd_suspicious_reconnection_threshold() -> u32 {
    3
}
fn default_ibd_reputation_ban_threshold() -> i32 {
    -100
}
fn default_ibd_reputation_penalty() -> i32 {
    10
}
fn default_ibd_emergency_throttle_percent() -> u8 {
    50
}

impl Default for IbdProtectionConfig {
    fn default() -> Self {
        Self {
            max_bandwidth_per_peer_per_day_gb: 50,
            max_bandwidth_per_peer_per_hour_gb: 10,
            max_bandwidth_per_ip_per_day_gb: 100,
            max_bandwidth_per_ip_per_hour_gb: 20,
            max_bandwidth_per_subnet_per_day_gb: 500,
            max_bandwidth_per_subnet_per_hour_gb: 100,
            max_concurrent_ibd_serving: 3,
            ibd_request_cooldown_seconds: 3600,
            suspicious_reconnection_threshold: 3,
            reputation_ban_threshold: -100,
            reputation_penalty_per_request: 10,
            enable_emergency_throttle: false,
            emergency_throttle_percent: 50,
        }
    }
}

/// Parallel IBD download configuration.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IbdConfig {
    #[serde(default = "default_ibd_chunk_size")]
    pub chunk_size: u64,

    #[serde(default = "default_ibd_download_timeout")]
    pub download_timeout_secs: u64,

    #[serde(default = "default_ibd_mode")]
    pub mode: String,

    #[serde(default)]
    pub preferred_peers: Vec<String>,

    #[serde(default)]
    pub max_ahead_blocks: Option<u64>,

    #[serde(default)]
    pub memory_only: bool,

    #[serde(default)]
    pub dump_dir: Option<String>,

    #[serde(default)]
    pub snapshot_dir: Option<String>,

    #[serde(default = "default_ibd_yield_interval")]
    pub yield_interval: u64,

    #[serde(default = "default_ibd_eviction")]
    pub eviction: String,

    #[serde(default)]
    pub earliest_first: bool,

    #[serde(default)]
    pub prefetch_workers: Option<usize>,

    #[serde(default)]
    pub prefetch_queue_size: Option<usize>,

    #[serde(default = "default_ibd_utxo_prefetch_lookahead")]
    pub utxo_prefetch_lookahead: u64,

    /// Per-peer GetData window. Env `BLVM_IBD_MAX_BLOCKS_IN_TRANSIT` overrides TOML.
    /// Must stay ≥ `chunk_size`. Mode T bench sets 16; product default is 128.
    #[serde(default = "default_ibd_max_blocks_in_transit")]
    pub max_blocks_in_transit_per_peer: usize,

    #[serde(default = "default_ibd_headers_timeout")]
    pub headers_timeout_secs: u64,

    #[serde(default = "default_ibd_headers_max_failures")]
    pub headers_max_failures: u32,

    /// Old spelling of `workload = "dedicated"`. Ignored when `workload` is `shared`.
    #[serde(default)]
    pub dedicated: bool,

    /// Memory envelope for IBD.
    ///
    /// `auto` classifies from MemAvailable after headers. `shared` keeps the smaller
    /// envelope. `dedicated` asks for the larger envelope and is refused when
    /// MemAvailable is under 70% of MemTotal. `BLVM_IBD_EXCLUSIVE=1` forces the
    /// larger envelope and still loses to swap under 15% free.
    #[serde(default)]
    pub workload: IbdWorkload,

    /// Fixed engine checkpoint interval in blocks. Feeds `ibd_engine_durability_config` only.
    /// `BLVM_IBD_CHECKPOINT_INTERVAL` overrides this. `0` or `adaptive` on that variable
    /// clears the fixed interval. This is not `ParallelIBDConfig.checkpoint_interval`.
    #[serde(default = "default_checkpoint_interval")]
    pub checkpoint_interval: i32,

    /// Adaptive checkpoint lower bound. `BLVM_IBD_CHECKPOINT_MIN_INTERVAL` overrides this.
    #[serde(default = "default_checkpoint_min_interval")]
    pub checkpoint_min_interval: i32,

    /// Adaptive checkpoint upper bound. `BLVM_IBD_CHECKPOINT_MAX_INTERVAL` overrides this.
    #[serde(default = "default_checkpoint_max_interval")]
    pub checkpoint_max_interval: i32,

    /// Target seconds between adaptive checkpoint exports. `BLVM_IBD_CHECKPOINT_TARGET_SECS` overrides this.
    #[serde(default = "default_checkpoint_target_secs")]
    pub checkpoint_target_secs: u64,

    /// Blocks between MuHash persists. `BLVM_IBD_ENGINE_MUHASH_INTERVAL` overrides this.
    #[serde(default = "default_muhash_persist_interval")]
    pub muhash_persist_interval: u64,
}

/// Mode T / archive: listen + answer `getdata`, skip outbound discovery and IBD.
///
/// Env `BLVM_SERVE_ONLY=1` (aliases: `true`/`on`/`yes`). Default **off**.
/// Used by loopback/LAN blvm archive peers so startup does not LAN-scan, DNS-dial,
/// or rewind UTXO watermarks via zero-peer local replay.
pub fn ibd_serve_only() -> bool {
    latch_env!(bool, {
        matches!(
            std::env::var("BLVM_SERVE_ONLY")
                .ok()
                .as_deref()
                .map(str::trim),
            Some("1") | Some("true") | Some("on") | Some("yes")
        )
    })
}

/// Mode T A4: how many block `getdata` loads may run ahead on the blocking pool
/// while sends stay strictly in inventory order.
///
/// - Env `BLVM_GETDATA_SERVE_PIPE` (1..=8) overrides when set.
/// - Else: **4** under `BLVM_SERVE_ONLY=1`, **1** (sequential) otherwise.
///
/// Cap is intentional — historical `BLVM_GETDATA_SERVE_CONCURRENCY=64` full-fanout
/// flooded LMDB and is not wired. Sync-on-async (tc285) stays banned.
pub fn getdata_serve_pipe_depth() -> usize {
    latch_env!(usize, {
        if let Ok(v) = std::env::var("BLVM_GETDATA_SERVE_PIPE")
            && let Ok(n) = v.trim().parse::<usize>()
        {
            return n.clamp(1, 8);
        }
        if ibd_serve_only() { 4 } else { 1 }
    })
}

/// Parallel IBD uses the age-tiered UTXO engine. There is no legacy store opt-out.
pub fn ibd_engine_enabled(_config: Option<&IbdConfig>) -> bool {
    true
}

/// Engine IBD durability tuning (checkpoint export + incremental MuHash persist).
#[derive(Debug, Clone, Copy)]
pub struct IbdEngineDurabilityConfig {
    /// Fixed checkpoint interval in blocks (`None` = adaptive).
    pub checkpoint_interval: Option<i32>,
    /// Adaptive interval lower bound (blocks between full ckpt exports).
    pub checkpoint_min_interval: i32,
    /// Adaptive interval upper bound.
    pub checkpoint_max_interval: i32,
    /// Target wall time between checkpoint exports when adaptive (seconds). Scales block
    /// interval down when validation BPS is low (`interval ≈ bps × target_secs`, capped by
    /// UTXO/export-cost ceiling). Also scales interval up when a single export exceeds this.
    pub checkpoint_target_secs: u64,
    /// Persist rolling MuHash + validation tip every N blocks (no UTXO snapshot; cheap metadata).
    pub muhash_persist_interval: u64,
}

impl Default for IbdEngineDurabilityConfig {
    fn default() -> Self {
        Self {
            // R-353: fixed sparse cadence is the tree default. R-352 ran
            // `BLVM_IBD_CHECKPOINT_INTERVAL=100000` (exports exactly at 100k/200k/300k,
            // fence follows validation between exports, `[IBD_CKPT_EXIT]` clean) and was the
            // best run on record; every export window still costs validation ~2× view-build
            // for its duration (300k export: 68 s, ~14k blocks inside the scored band).
            // 200k keeps one export per ~200k blocks (Core flushes chainstate far less often
            // during IBD). `BLVM_IBD_CHECKPOINT_INTERVAL=0|adaptive` restores the adaptive
            // schedule (min/max/target_secs below).
            checkpoint_interval: Some(200_000),
            checkpoint_min_interval: 500,
            // Mid-chain piggyback exports are 90–200s @ 30–60M UTXOs (W173). A 10k
            // ceiling forced ~5k-block cadence once UTXO scaling + BPS min() interacted;
            // 50k matches the high-UTXO default and E1 "fewer, longer-spaced" policy.
            checkpoint_max_interval: 50_000,
            checkpoint_target_secs: 60,
            muhash_persist_interval: 200,
        }
    }
}

/// Resolved engine durability knobs: env, then `[ibd]`, then the built-in consts.
pub fn ibd_engine_durability_config(config: Option<&IbdConfig>) -> IbdEngineDurabilityConfig {
    let mut d = IbdEngineDurabilityConfig::default();
    if let Some(config) = config {
        if config.checkpoint_interval > 0 {
            d.checkpoint_interval = Some(config.checkpoint_interval);
        }
        if config.checkpoint_min_interval > 0 {
            d.checkpoint_min_interval = config.checkpoint_min_interval;
        }
        if config.checkpoint_max_interval > 0 {
            d.checkpoint_max_interval = config
                .checkpoint_max_interval
                .max(d.checkpoint_min_interval);
        }
        if config.checkpoint_target_secs > 0 {
            d.checkpoint_target_secs = config.checkpoint_target_secs;
        }
        if config.muhash_persist_interval > 0 {
            d.muhash_persist_interval = config.muhash_persist_interval;
        }
    }
    if let Ok(v) = std::env::var("BLVM_IBD_CHECKPOINT_INTERVAL") {
        let v = v.trim();
        if v == "0" || v.eq_ignore_ascii_case("adaptive") {
            d.checkpoint_interval = None;
        } else if let Ok(n) = v.parse::<i32>()
            && n > 0
        {
            d.checkpoint_interval = Some(n);
        }
    }
    if let Ok(v) = std::env::var("BLVM_IBD_CHECKPOINT_MIN_INTERVAL")
        && let Ok(n) = v.trim().parse::<i32>()
        && n > 0
    {
        d.checkpoint_min_interval = n;
    }
    if let Ok(v) = std::env::var("BLVM_IBD_CHECKPOINT_MAX_INTERVAL")
        && let Ok(n) = v.trim().parse::<i32>()
        && n > 0
    {
        d.checkpoint_max_interval = n.max(d.checkpoint_min_interval);
    }
    if let Ok(v) = std::env::var("BLVM_IBD_CHECKPOINT_TARGET_SECS")
        && let Ok(n) = v.trim().parse::<u64>()
        && n > 0
    {
        d.checkpoint_target_secs = n;
    }
    if let Ok(v) = std::env::var("BLVM_IBD_ENGINE_MUHASH_INTERVAL")
        && let Ok(n) = v.trim().parse::<u64>()
        && n > 0
    {
        d.muhash_persist_interval = n;
    }
    d
}

/// Whether engine IBD folds per-block MuHash in workers.
///
/// Defaults to **off** because engine IBD's Phase 3 export (and periodic checkpoint
/// exports) compute the exact `MuHash3072` directly over the live exported UTXO set
/// and overwrite `ibd_utxo_muhash_running`, while crash-resume resets the running
/// baseline to `export_muhash` anyway. Hashing every historical create+spend per
/// block does ~16× more work than hashing the live UTXO set at export and adds
/// 200-block `muhash_fold_through` barriers to `WallState::Drain`.
///
/// Set `BLVM_IBD_ENGINE_MUHASH=1` (or `BLVM_VERIFY_IBD_UTXO_MUHASH=1`) to enable.
pub fn ibd_engine_muhash_enabled() -> bool {
    match std::env::var("BLVM_IBD_ENGINE_MUHASH") {
        Ok(v) => matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "on" | "yes"
        ),
        Err(_) => std::env::var("BLVM_VERIFY_IBD_UTXO_MUHASH")
            .ok()
            .is_some_and(|v| {
                matches!(
                    v.trim().to_ascii_lowercase().as_str(),
                    "1" | "true" | "on" | "yes"
                )
            }),
    }
}

/// Resolve durable engine export height for IBD resume / engine seed.
///
/// The active ping-pong checkpoint tree is an exact UTXO snapshot **at**
/// `stored_export`. Resuming validation below that height while seeding from
/// the current tree causes immediate `UTXO not found` (outputs spent between
/// the forced tip and `stored_export` are absent from the snapshot).
///
/// `BLVM_IBD_EXPORT_HEIGHT_OVERRIDE` is only honored when it is **≥** the stored
/// export height — the historical recovery case where soft repair rolled
/// metadata *below* checkpoint content. An override **below** stored export is
/// ignored (live 2026-07-12: `OVERRIDE=640000` with `export_h=720000` seeded the
/// 720k set, labeled it 640k, and death-looped on block 640001).
///
/// Returns `(resolved_height, ignored_override)` where `ignored_override` is set
/// when a below-stored override was discarded.
pub fn resolve_engine_export_height(
    stored_export: Option<u64>,
    override_height: Option<u64>,
) -> (Option<u64>, Option<u64>) {
    let stored = stored_export.filter(|&h| h > 0);
    let over = override_height.filter(|&h| h > 0);
    match (stored, over) {
        (Some(eh), Some(oh)) if oh < eh => (Some(eh), Some(oh)),
        (Some(eh), Some(oh)) => (Some(oh.max(eh)), None),
        (Some(eh), None) => (Some(eh), None),
        (None, Some(oh)) => (Some(oh), None),
        (None, None) => (None, None),
    }
}

/// Read `BLVM_IBD_EXPORT_HEIGHT_OVERRIDE` (positive height only).
pub fn export_height_override_from_env() -> Option<u64> {
    std::env::var("BLVM_IBD_EXPORT_HEIGHT_OVERRIDE")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|&h| h > 0)
}

/// Checkpoint interval for engine-mode soft autorepair rollback.
pub fn ibd_engine_checkpoint_interval_for_repair() -> u64 {
    let d = ibd_engine_durability_config(None);
    d.checkpoint_interval
        .map(|n| n as u64)
        .unwrap_or(d.checkpoint_min_interval as u64)
        .max(1)
}

/// Stable on-disk path for the engine flat table (not `/tmp` when `data_dir` is known).
///
/// `BLVM_IBD_ENGINE_PATH` may point to a fast scratch mount outside `data_dir` (for example
/// NVMe while `heed3/` lives on bulk HDD) when given as an explicit absolute file path inside a
/// non-root directory without `..` traversal.
pub fn ibd_engine_path(data_dir: Option<&std::path::Path>) -> std::path::PathBuf {
    let default_path = if let Some(dd) = data_dir {
        dd.join("ibd_engine").join("utxo_table.bin")
    } else {
        std::env::temp_dir().join(format!("blvm_ibd_engine_{}.bin", std::process::id()))
    };
    if let Ok(raw) = std::env::var("BLVM_IBD_ENGINE_PATH") {
        let p = raw.trim();
        if p.is_empty() {
            return default_path;
        }
        let candidate = std::path::PathBuf::from(p);
        let has_parent_dir = candidate
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir));
        let valid_file = candidate.file_name().is_some();
        if !has_parent_dir && valid_file {
            if let Some(root) = data_dir
                && super::path_is_within(root, &candidate)
            {
                return candidate;
            }
            let non_root_parent = candidate.parent().is_some_and(|parent| {
                !parent.as_os_str().is_empty() && parent != std::path::Path::new("/")
            });
            if candidate.is_absolute() && non_root_parent {
                return candidate;
            }
        }
        tracing::warn!(
            "BLVM_IBD_ENGINE_PATH {p} is not a valid absolute engine file path; using {}",
            default_path.display()
        );
        return default_path;
    }
    default_path
}

/// Remove flat UTXO engine artifacts (`utxo_table.bin`, sidecars, commit slots, and `.segs/`)
/// at `engine_path` without touching unrelated files in the parent directory.
pub fn clear_ibd_engine_artifacts(engine_path: &std::path::Path) {
    if engine_path.file_name().is_none() {
        return;
    }
    let _ = std::fs::remove_file(engine_path);
    for suffix in [
        ".contiguous_length",
        ".dirty",
        ".epoch",
        ".commit_a",
        ".commit_b",
        ".commit_wal",
        ".commit_undo",
    ] {
        let mut os = engine_path.as_os_str().to_owned();
        os.push(suffix);
        let _ = std::fs::remove_file(std::path::PathBuf::from(os));
    }
    let mut segs = engine_path.as_os_str().to_owned();
    segs.push(".segs");
    let _ = std::fs::remove_dir_all(std::path::PathBuf::from(segs));
}

fn default_ibd_chunk_size() -> u64 {
    // 128 blocks per request round-trip. With a single WAN peer and per-peer serial
    // chunk assignment, each round-trip fetches exactly one chunk; raising this from 16
    // cuts RTT overhead 8×. Memory is bounded independently by MemoryGuard::max_ahead_blocks
    // (RAM-adaptive), so this is safe across all hardware tiers.
    128
}
fn default_ibd_download_timeout() -> u64 {
    30
}
fn default_ibd_mode() -> String {
    "parallel".to_string()
}
fn default_ibd_yield_interval() -> u64 {
    1000
}
fn default_ibd_eviction() -> String {
    "fifo".to_string()
}
fn default_ibd_utxo_prefetch_lookahead() -> u64 {
    128
}
fn default_ibd_max_blocks_in_transit() -> usize {
    // Must stay in sync with chunk_size default: the per-peer blocks semaphore must have
    // at least as many permits as blocks in a chunk or workers stall mid-chunk waiting
    // for permits that can never be freed until the chunk completes.
    128
}
fn default_ibd_headers_timeout() -> u64 {
    // Must match IbdConfig::default() — serde `#[serde(default = ...)]` is used when
    // the field is omitted from TOML. A 5s helper vs 30s Default made omitted-field
    // loads silently more aggressive than `IbdConfig::default()`.
    30
}
fn default_ibd_headers_max_failures() -> u32 {
    10
}
fn default_checkpoint_interval() -> i32 {
    200_000
}
fn default_checkpoint_min_interval() -> i32 {
    500
}
fn default_checkpoint_max_interval() -> i32 {
    50_000
}
fn default_checkpoint_target_secs() -> u64 {
    60
}
fn default_muhash_persist_interval() -> u64 {
    200
}

/// `[ibd] workload`. Omitted means [`IbdWorkload::Auto`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum IbdWorkload {
    /// Classify from MemAvailable.
    #[default]
    Auto,
    /// Keep the smaller envelope on a host that runs other work.
    Shared,
    /// Ask for the larger envelope. Refused below 70% MemAvailable.
    Dedicated,
}

/// Resolved file and `BLVM_DEDICATED_NODE` request. `BLVM_IBD_EXCLUSIVE` is applied later.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum IbdMemoryRequest {
    #[default]
    Auto,
    Shared,
    Dedicated,
}

/// `workload = "shared"` wins over `dedicated = true` and `BLVM_DEDICATED_NODE`.
pub fn resolve_ibd_memory_request(config: Option<&IbdConfig>) -> IbdMemoryRequest {
    let workload = config.map(|c| c.workload).unwrap_or_default();
    let dedicated_flag = config.map(|c| c.dedicated).unwrap_or(false);
    let dedicated_env = std::env::var("BLVM_DEDICATED_NODE")
        .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
        .unwrap_or(false);
    match workload {
        IbdWorkload::Shared => IbdMemoryRequest::Shared,
        IbdWorkload::Dedicated => IbdMemoryRequest::Dedicated,
        IbdWorkload::Auto if dedicated_flag || dedicated_env => IbdMemoryRequest::Dedicated,
        IbdWorkload::Auto => IbdMemoryRequest::Auto,
    }
}

impl Default for IbdConfig {
    fn default() -> Self {
        Self {
            chunk_size: 128,
            download_timeout_secs: 30,
            mode: "parallel".to_string(),
            preferred_peers: Vec::new(),
            max_ahead_blocks: None,
            memory_only: false,
            dump_dir: None,
            snapshot_dir: None,
            yield_interval: 1000,
            eviction: "fifo".to_string(),
            earliest_first: false,
            prefetch_workers: None,
            prefetch_queue_size: None,
            utxo_prefetch_lookahead: default_ibd_utxo_prefetch_lookahead(),
            max_blocks_in_transit_per_peer: 128,
            headers_timeout_secs: 30,
            headers_max_failures: 10,
            dedicated: false,
            workload: IbdWorkload::Auto,
            checkpoint_interval: default_checkpoint_interval(),
            checkpoint_min_interval: default_checkpoint_min_interval(),
            checkpoint_max_interval: default_checkpoint_max_interval(),
            checkpoint_target_secs: default_checkpoint_target_secs(),
            muhash_persist_interval: default_muhash_persist_interval(),
        }
    }
}

/// Background task interval configuration.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BackgroundTaskConfig {
    #[serde(default = "default_bg_dos_cleanup_interval")]
    pub dos_cleanup_interval_secs: u64,

    #[serde(default = "default_bg_ban_cleanup_outer_interval")]
    pub ban_cleanup_outer_interval_secs: u64,

    #[serde(default = "default_bg_chain_sync_check_interval")]
    pub chain_sync_check_interval_secs: u64,

    #[serde(default = "default_bg_chain_sync_timeout")]
    pub chain_sync_timeout_secs: u64,

    #[serde(default = "default_bg_peer_eviction_interval")]
    pub peer_eviction_interval_secs: u64,

    #[serde(default = "default_bg_ping_timeout_check_interval")]
    pub ping_timeout_check_interval_secs: u64,

    #[serde(default = "default_bg_ping_interval")]
    pub ping_interval_secs: u64,

    #[serde(default = "default_bg_peer_reconnection_interval")]
    pub peer_reconnection_interval_secs: u64,

    /// How long an unanswered ping may be outstanding before the peer is dropped.
    #[serde(default = "default_bg_ping_timeout")]
    pub ping_timeout_secs: u64,

    /// How long a non-persistent reconnect-queue entry is kept.
    #[serde(default = "default_bg_peer_reconnection_stale")]
    pub peer_reconnection_stale_secs: u64,
}

fn default_bg_dos_cleanup_interval() -> u64 {
    300
}
fn default_bg_ban_cleanup_outer_interval() -> u64 {
    300
}
fn default_bg_chain_sync_check_interval() -> u64 {
    60
}
fn default_bg_chain_sync_timeout() -> u64 {
    1200
}
fn default_bg_peer_eviction_interval() -> u64 {
    300
}
fn default_bg_ping_timeout_check_interval() -> u64 {
    30
}
fn default_bg_ping_interval() -> u64 {
    120
}
fn default_bg_peer_reconnection_interval() -> u64 {
    10
}
fn default_bg_ping_timeout() -> u64 {
    1200
}
fn default_bg_peer_reconnection_stale() -> u64 {
    3600
}

impl Default for BackgroundTaskConfig {
    fn default() -> Self {
        Self {
            dos_cleanup_interval_secs: 300,
            ban_cleanup_outer_interval_secs: 300,
            chain_sync_check_interval_secs: 60,
            chain_sync_timeout_secs: 1200,
            peer_eviction_interval_secs: 300,
            ping_timeout_check_interval_secs: 30,
            ping_interval_secs: 120,
            peer_reconnection_interval_secs: 10,
            ping_timeout_secs: 1200,
            peer_reconnection_stale_secs: 3600,
        }
    }
}

/// Replay protection configuration for custom protocol messages.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReplayProtectionConfig {
    #[serde(default = "default_replay_cleanup_interval")]
    pub cleanup_interval_secs: u64,

    #[serde(default = "default_replay_message_id_expiration")]
    pub message_id_expiration_secs: u64,

    #[serde(default = "default_replay_request_id_expiration")]
    pub request_id_expiration_secs: u64,

    #[serde(default = "default_replay_future_tolerance")]
    pub future_tolerance_secs: u64,
}

fn default_replay_cleanup_interval() -> u64 {
    300
}
fn default_replay_message_id_expiration() -> u64 {
    3600
}
fn default_replay_request_id_expiration() -> u64 {
    300
}
fn default_replay_future_tolerance() -> u64 {
    300
}

impl Default for ReplayProtectionConfig {
    fn default() -> Self {
        Self {
            cleanup_interval_secs: 300,
            message_id_expiration_secs: 3600,
            request_id_expiration_secs: 300,
            future_tolerance_secs: 300,
        }
    }
}

#[cfg(test)]
mod ibd_engine_config_tests {
    use super::*;

    fn with_env<F: FnOnce()>(key: &str, val: Option<&str>, f: F) {
        let _ibd_guard = crate::ibd_test_lock::guard();
        let prev = std::env::var(key).ok();
        unsafe {
            match val {
                Some(v) => std::env::set_var(key, v),
                None => std::env::remove_var(key),
            }
        }
        f();
        unsafe {
            match prev {
                Some(v) => std::env::set_var(key, v),
                None => std::env::remove_var(key),
            }
        }
    }

    #[serial_test::serial(ibd)]
    #[test]
    fn ibd_serve_only_env() {
        with_env("BLVM_SERVE_ONLY", None, || {
            assert!(!ibd_serve_only());
        });
        with_env("BLVM_SERVE_ONLY", Some("1"), || {
            assert!(ibd_serve_only());
        });
        with_env("BLVM_SERVE_ONLY", Some("true"), || {
            assert!(ibd_serve_only());
        });
        with_env("BLVM_SERVE_ONLY", Some("0"), || {
            assert!(!ibd_serve_only());
        });
    }

    #[serial_test::serial(ibd)]
    #[test]
    fn getdata_serve_pipe_depth_serve_only_and_cap() {
        with_env("BLVM_GETDATA_SERVE_PIPE", None, || {
            with_env("BLVM_SERVE_ONLY", None, || {
                assert_eq!(getdata_serve_pipe_depth(), 1);
            });
            with_env("BLVM_SERVE_ONLY", Some("1"), || {
                assert_eq!(getdata_serve_pipe_depth(), 4);
            });
        });
        with_env("BLVM_GETDATA_SERVE_PIPE", Some("2"), || {
            assert_eq!(getdata_serve_pipe_depth(), 2);
        });
        with_env("BLVM_GETDATA_SERVE_PIPE", Some("64"), || {
            assert_eq!(
                getdata_serve_pipe_depth(),
                8,
                "A4 cap — never honor 64 fanout"
            );
        });
    }

    #[serial_test::serial(ibd)]
    #[test]
    fn workload_shared_beats_the_old_dedicated_flag() {
        with_env("BLVM_DEDICATED_NODE", None, || {
            let auto: IbdConfig = toml::from_str("workload = \"auto\"\n").unwrap();
            assert_eq!(
                resolve_ibd_memory_request(Some(&auto)),
                IbdMemoryRequest::Auto
            );
            let old: IbdConfig = toml::from_str("dedicated = true\n").unwrap();
            assert_eq!(
                resolve_ibd_memory_request(Some(&old)),
                IbdMemoryRequest::Dedicated
            );
            let shared: IbdConfig =
                toml::from_str("workload = \"shared\"\ndedicated = true\n").unwrap();
            assert_eq!(
                resolve_ibd_memory_request(Some(&shared)),
                IbdMemoryRequest::Shared
            );
        });
        with_env("BLVM_DEDICATED_NODE", Some("1"), || {
            let auto = IbdConfig::default();
            assert_eq!(
                resolve_ibd_memory_request(Some(&auto)),
                IbdMemoryRequest::Dedicated
            );
            let shared: IbdConfig = toml::from_str("workload = \"shared\"\n").unwrap();
            assert_eq!(
                resolve_ibd_memory_request(Some(&shared)),
                IbdMemoryRequest::Shared
            );
        });
    }

    #[serial_test::serial(ibd)]
    #[test]
    fn ibd_engine_is_always_on() {
        assert!(ibd_engine_enabled(None));
        with_env("BLVM_IBD_ENGINE", Some("0"), || {
            assert!(ibd_engine_enabled(Some(&IbdConfig::default())));
        });
        let parsed: IbdConfig = toml::from_str("utxo_engine = false\n").unwrap();
        assert!(ibd_engine_enabled(Some(&parsed)));
    }

    #[serial_test::serial(ibd)]
    #[test]
    fn ibd_engine_durability_defaults() {
        with_env("BLVM_IBD_CHECKPOINT_MIN_INTERVAL", None, || {
            with_env("BLVM_IBD_CHECKPOINT_INTERVAL", None, || {
                let d = ibd_engine_durability_config(None);
                // R-353: sparse fixed cadence is the default (R-352 100k proven; 200k promoted).
                assert_eq!(d.checkpoint_interval, Some(200_000));
                assert_eq!(d.checkpoint_min_interval, 500);
                assert_eq!(d.muhash_persist_interval, 200);
            });
        });
    }

    #[serial_test::serial(ibd)]
    #[test]
    fn r353_checkpoint_interval_zero_or_adaptive_restores_adaptive() {
        with_env("BLVM_IBD_CHECKPOINT_INTERVAL", Some("0"), || {
            assert_eq!(ibd_engine_durability_config(None).checkpoint_interval, None);
        });
        with_env("BLVM_IBD_CHECKPOINT_INTERVAL", Some("adaptive"), || {
            assert_eq!(ibd_engine_durability_config(None).checkpoint_interval, None);
        });
        with_env("BLVM_IBD_CHECKPOINT_INTERVAL", Some("garbage"), || {
            // Unparseable value keeps the tree default.
            assert_eq!(
                ibd_engine_durability_config(None).checkpoint_interval,
                Some(200_000)
            );
        });
    }

    #[serial_test::serial(ibd)]
    #[test]
    fn ibd_engine_durability_env_overrides() {
        with_env("BLVM_IBD_CHECKPOINT_INTERVAL", Some("200"), || {
            with_env("BLVM_IBD_ENGINE_MUHASH_INTERVAL", Some("100"), || {
                let d = ibd_engine_durability_config(None);
                assert_eq!(d.checkpoint_interval, Some(200));
                assert_eq!(d.muhash_persist_interval, 100);
            });
        });
    }

    #[serial_test::serial(ibd)]
    #[test]
    fn ibd_engine_muhash_defaults_off_and_honors_opt_in() {
        with_env("BLVM_IBD_ENGINE_MUHASH", None, || {
            with_env("BLVM_VERIFY_IBD_UTXO_MUHASH", None, || {
                assert!(!ibd_engine_muhash_enabled());
            });
            with_env("BLVM_VERIFY_IBD_UTXO_MUHASH", Some("1"), || {
                assert!(ibd_engine_muhash_enabled());
            });
        });
        with_env("BLVM_IBD_ENGINE_MUHASH", Some("1"), || {
            assert!(ibd_engine_muhash_enabled());
        });
        with_env("BLVM_IBD_ENGINE_MUHASH", Some("0"), || {
            with_env("BLVM_VERIFY_IBD_UTXO_MUHASH", Some("1"), || {
                assert!(!ibd_engine_muhash_enabled());
            });
        });
    }

    #[test]
    fn missing_ibd_table_uses_thirty_seconds_and_lookahead_128() {
        let defaults = IbdConfig::default();
        assert_eq!(defaults.headers_timeout_secs, default_ibd_headers_timeout());
        assert_eq!(defaults.headers_timeout_secs, 30);
        assert_eq!(
            defaults.utxo_prefetch_lookahead,
            default_ibd_utxo_prefetch_lookahead()
        );
        assert_eq!(defaults.utxo_prefetch_lookahead, 128);
        assert_eq!(0usize.clamp(1, 512), 1);
        assert_eq!(10_000usize.clamp(1, 512), 512);
    }

    #[serial_test::serial(ibd)]
    #[test]
    fn file_checkpoint_interval_then_env() {
        let file: IbdConfig = toml::from_str(
            r#"
            checkpoint_interval = 100000
            "#,
        )
        .expect("[ibd] checkpoint_interval");
        with_env("BLVM_IBD_CHECKPOINT_INTERVAL", None, || {
            assert_eq!(
                ibd_engine_durability_config(Some(&file)).checkpoint_interval,
                Some(100_000)
            );
        });
        with_env("BLVM_IBD_CHECKPOINT_INTERVAL", Some("50000"), || {
            assert_eq!(
                ibd_engine_durability_config(Some(&file)).checkpoint_interval,
                Some(50_000)
            );
        });
        with_env("BLVM_IBD_CHECKPOINT_INTERVAL", Some("0"), || {
            assert_eq!(
                ibd_engine_durability_config(Some(&file)).checkpoint_interval,
                None
            );
        });
    }

    #[serial_test::serial(ibd)]
    #[test]
    fn chunk_size_env_beats_file_and_only_env_is_clamped() {
        let file = IbdConfig {
            chunk_size: 64,
            checkpoint_interval: 100_000,
            ..IbdConfig::default()
        };
        let download = crate::node::parallel_ibd::ParallelIBDConfig::from_config;
        with_env("BLVM_IBD_CHUNK_SIZE", None, || {
            let resolved = download(Some(&file));
            assert_eq!(resolved.chunk_size, 64);
            assert_eq!(resolved.checkpoint_interval, 10_000);
        });
        with_env("BLVM_IBD_CHUNK_SIZE", Some("80"), || {
            assert_eq!(download(Some(&file)).chunk_size, 80);
        });
        let unclamped = IbdConfig {
            chunk_size: 8,
            ..IbdConfig::default()
        };
        with_env("BLVM_IBD_CHUNK_SIZE", None, || {
            assert_eq!(download(Some(&unclamped)).chunk_size, 8);
        });
        with_env("BLVM_IBD_CHUNK_SIZE", Some("8"), || {
            assert_eq!(download(Some(&unclamped)).chunk_size, 16);
        });
    }

    #[serial_test::serial(ibd)]
    #[test]
    fn ibd_engine_path_uses_data_dir() {
        with_env("BLVM_IBD_ENGINE_PATH", None, || {
            let p = ibd_engine_path(Some(std::path::Path::new("/data/mainnet")));
            assert_eq!(
                p,
                std::path::PathBuf::from("/data/mainnet/ibd_engine/utxo_table.bin")
            );
        });
    }

    #[serial_test::serial(ibd)]
    #[test]
    fn ibd_engine_path_allows_explicit_external_mount_and_rejects_traversal() {
        with_env(
            "BLVM_IBD_ENGINE_PATH",
            Some("/mnt/nvme/blvm-engine/utxo_table.bin"),
            || {
                let p = ibd_engine_path(Some(std::path::Path::new("/mnt/hdd/mainnet")));
                assert_eq!(
                    p,
                    std::path::PathBuf::from("/mnt/nvme/blvm-engine/utxo_table.bin")
                );
            },
        );
        with_env(
            "BLVM_IBD_ENGINE_PATH",
            Some("/mnt/nvme/../etc/utxo_table.bin"),
            || {
                let p = ibd_engine_path(Some(std::path::Path::new("/mnt/hdd/mainnet")));
                assert_eq!(
                    p,
                    std::path::PathBuf::from("/mnt/hdd/mainnet/ibd_engine/utxo_table.bin")
                );
            },
        );
        with_env("BLVM_IBD_ENGINE_PATH", Some("/utxo_table.bin"), || {
            let p = ibd_engine_path(Some(std::path::Path::new("/mnt/hdd/mainnet")));
            assert_eq!(
                p,
                std::path::PathBuf::from("/mnt/hdd/mainnet/ibd_engine/utxo_table.bin")
            );
        });
    }

    #[serial_test::serial(ibd)]
    #[test]
    fn resolve_export_ignores_override_below_stored() {
        // Live poison: stale shell OVERRIDE=640000 while durable ckpt is at 720000.
        let (h, ignored) = resolve_engine_export_height(Some(720_000), Some(640_000));
        assert_eq!(h, Some(720_000));
        assert_eq!(ignored, Some(640_000));
    }

    #[serial_test::serial(ibd)]
    #[test]
    fn resolve_export_honors_override_at_or_above_stored() {
        // Pin when metadata matches ckpt content.
        let (h, ignored) = resolve_engine_export_height(Some(640_000), Some(640_000));
        assert_eq!(h, Some(640_000));
        assert_eq!(ignored, None);
        // Historical recovery: metadata rolled below ckpt content.
        let (h, ignored) = resolve_engine_export_height(Some(639_500), Some(640_000));
        assert_eq!(h, Some(640_000));
        assert_eq!(ignored, None);
    }

    #[serial_test::serial(ibd)]
    #[test]
    fn resolve_export_override_only_when_no_stored() {
        let (h, ignored) = resolve_engine_export_height(None, Some(640_000));
        assert_eq!(h, Some(640_000));
        assert_eq!(ignored, None);
        let (h, ignored) = resolve_engine_export_height(Some(0), Some(640_000));
        assert_eq!(h, Some(640_000));
        assert_eq!(ignored, None);
    }

    #[test]
    fn old_ban_cleanup_interval_is_ignored_and_outer_stays_300() {
        let key = format!("ban_cleanup_{}", "interval_secs");
        let cfg: BackgroundTaskConfig = toml::from_str(&format!("{key} = 1\n")).unwrap();
        assert_eq!(cfg.ban_cleanup_outer_interval_secs, 300);
    }
}
