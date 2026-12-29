//! heed3 (LMDB mdb.master3) storage backend.
//!
//! Uses LMDB MVCC: many concurrent read transactions (`RoTxn`) without blocking writers,
//! and a single writer at a time. `WithoutTls` read transactions are `Send` so IBD
//! validation workers can load UTXOs in parallel.

use super::{BatchWriter, Database, KNOWN_TREE_NAMES, Tree};
use anyhow::{Context, Result};
use blvm_storage_fence::heed3::types::Bytes;
use blvm_storage_fence::heed3::{
    Database as HeedDatabase, Env, EnvFlags, EnvOpenOptions, FlagSetMode, PutFlags, WithoutTls,
};
use parking_lot::{Condvar, Mutex, RwLock};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};

type ByteDb = HeedDatabase<Bytes, Bytes>;
type HeedEnv = Env<WithoutTls>;

static NEXT_MAP_TXN_GATE: AtomicU64 = AtomicU64::new(1);

thread_local! {
    static HELD_MAP_TXN_GATES: std::cell::RefCell<Vec<u64>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

struct MapTxnGateInner {
    blocked: bool,
    txns: usize,
}

/// Counts LMDB transactions on one environment so `mdb_env_set_mapsize` can run
/// only while that count is zero. heed does not check this; a live reader holds
/// pointers into the mapping that `resize` unmaps.
struct MapTxnGate {
    id: u64,
    inner: Mutex<MapTxnGateInner>,
    cv: Condvar,
}

struct MapTxnPermit {
    gate: Arc<MapTxnGate>,
    nested: bool,
}

struct MapResizeUnblock<'a> {
    gate: &'a MapTxnGate,
}

impl Drop for MapResizeUnblock<'_> {
    fn drop(&mut self) {
        self.gate.inner.lock().blocked = false;
        self.gate.cv.notify_all();
    }
}

impl Drop for MapTxnPermit {
    fn drop(&mut self) {
        let id = self.gate.id;
        HELD_MAP_TXN_GATES.with(|held| {
            let mut stack = held.borrow_mut();
            if let Some(pos) = stack.iter().rposition(|held_id| *held_id == id) {
                stack.remove(pos);
            }
        });
        if self.nested {
            return;
        }
        let mut guard = self.gate.inner.lock();
        guard.txns = guard.txns.saturating_sub(1);
        if guard.txns == 0 {
            self.gate.cv.notify_all();
        }
    }
}

impl MapTxnGate {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            id: NEXT_MAP_TXN_GATE.fetch_add(1, Ordering::Relaxed),
            inner: Mutex::new(MapTxnGateInner {
                blocked: false,
                txns: 0,
            }),
            cv: Condvar::new(),
        })
    }

    fn enter(self: &Arc<Self>) -> MapTxnPermit {
        let nested = HELD_MAP_TXN_GATES.with(|held| held.borrow().contains(&self.id));
        if nested {
            HELD_MAP_TXN_GATES.with(|held| held.borrow_mut().push(self.id));
            return MapTxnPermit {
                gate: Arc::clone(self),
                nested: true,
            };
        }
        {
            let mut guard = self.inner.lock();
            while guard.blocked {
                self.cv.wait(&mut guard);
            }
            guard.txns += 1;
        }
        HELD_MAP_TXN_GATES.with(|held| held.borrow_mut().push(self.id));
        MapTxnPermit {
            gate: Arc::clone(self),
            nested: false,
        }
    }

    /// `write_lock` is acquired first so a writer cannot open a transaction between
    /// the wait and `mdb_env_set_mapsize`. The closure must not open a transaction.
    fn exclusive<R>(&self, write_lock: &Mutex<()>, f: impl FnOnce() -> Result<R>) -> Result<R> {
        if HELD_MAP_TXN_GATES.with(|held| held.borrow().contains(&self.id)) {
            anyhow::bail!("heed3 map resize called while this thread holds an LMDB transaction");
        }
        let _write = write_lock.lock();
        {
            let mut guard = self.inner.lock();
            guard.blocked = true;
            while guard.txns != 0 {
                self.cv.wait(&mut guard);
            }
        }
        let _unblock = MapResizeUnblock { gate: self };
        f()
    }
}

/// A read transaction that keeps its gate permit until the LMDB transaction ends.
/// Field order is drop order: the transaction ends, then the permit is released.
pub struct Heed3ReadTxn<'a> {
    txn: blvm_storage_fence::heed3::RoTxn<'a, WithoutTls>,
    _permit: MapTxnPermit,
}

impl<'a> std::ops::Deref for Heed3ReadTxn<'a> {
    type Target = blvm_storage_fence::heed3::RoTxn<'a, WithoutTls>;

    fn deref(&self) -> &Self::Target {
        &self.txn
    }
}

/// Live resize is required when the free map cannot hold another copy of `data.mdb`.
/// The 128 GiB headroom is reserved at open. Restoring it after the file grows by
/// one block remaps the whole environment.
fn live_map_resize_needed(map_mb: u64, file_mb: u64) -> bool {
    file_mb > 0 && map_mb.saturating_sub(file_mb) < file_mb
}

/// Release LMDB `data.mdb` mmap pages from the process's RSS after each fdatasync.
///
/// Release file-backed RSS from a specific LMDB `data.mdb` mmap via `madvise(MADV_DONTNEED)`.
///
/// `posix_fadvise(DONTNEED)` is NOT sufficient for mmap'd files — the kernel ignores it for
/// pages reachable through live mmap VAs. `madvise(MADV_DONTNEED)` drops the physical backing
/// of those virtual pages; LMDB re-faults them from disk on next access (safe after fdatasync).
///
/// This function targets ONLY the data.mdb belonging to `env_path`, identified by matching
/// the full pathname in `/proc/self/maps`. It never touches other LMDB environments.
///
/// Design note — why we stopped evicting the main chain store:
///   The old implementation used virtual-size heuristics (< 512 GiB = IBD UTXO store,
///   ≥ 512 GiB = main chain) and evicted both with FORCE_DUAL_MADVISE=1. That caused
///   the block-storage write thread (which writes to the main chain heed3 at every block
///   flush) to re-fault every B-tree node it touched — producing 43-second IBD_BLOCK_FLUSH
///   stalls at h>300k. Those stalls filled the durability channel, forced RSS to 47-49 GB,
///   and eventually disconnected the durability thread (restart from watermark).
///   Now each flush_to_disk() call is scoped to the store it was called on, so the main
///   chain heed3 pages stay warm and block flushes remain fast (<1 s).
#[cfg(all(target_os = "linux", feature = "libc"))]
fn rss_kb() -> u64 {
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|s| {
            s.lines()
                .find(|l| l.starts_with("VmRSS:"))
                .and_then(|l| l.split_whitespace().nth(1))
                .and_then(|v| v.parse::<u64>().ok())
        })
        .unwrap_or(0)
}

/// Shared implementation for `lmdb_madvise_dontneed` (post-fdatasync at checkpoints).
/// Per-ADD-batch noflush madvise was removed: it evicted ~10 GB and refaulted
/// (adds_ms 1.0–1.7s). Checkpoint-only is the KEEP cadence.
#[cfg(all(target_os = "linux", feature = "libc"))]
fn lmdb_madvise_for_path(env_path: &Path) {
    use std::io::BufRead;
    // Resolve the full canonical path so symlinks don't confuse the maps match.
    let data_mdb = env_path.join("data.mdb");
    let target = std::fs::canonicalize(&data_mdb).unwrap_or(data_mdb);
    let target_str = target.to_string_lossy().into_owned();

    let rss_before = rss_kb();
    let Ok(maps) = std::fs::File::open("/proc/self/maps") else {
        return;
    };
    let mut evicted_ranges: usize = 0;
    let mut evicted_bytes: usize = 0;
    for line in std::io::BufReader::new(maps).lines().map_while(Result::ok) {
        // Format: "addr_start-addr_end perms offset dev ino pathname"
        // Only match the exact target path.
        if !line.ends_with(target_str.as_str()) {
            continue;
        }
        let Some(range) = line.split_whitespace().next() else {
            continue;
        };
        let mut parts = range.splitn(2, '-');
        let (Some(s), Some(e)) = (parts.next(), parts.next()) else {
            continue;
        };
        let (Ok(start), Ok(end)) = (usize::from_str_radix(s, 16), usize::from_str_radix(e, 16))
        else {
            continue;
        };
        if end <= start {
            continue;
        }
        unsafe {
            libc::madvise(start as *mut libc::c_void, end - start, libc::MADV_DONTNEED);
        }
        evicted_ranges += 1;
        evicted_bytes += end - start;
    }
    let rss_after = rss_kb();
    let freed_mb = rss_before.saturating_sub(rss_after) / 1024;
    let mapped_gb = evicted_bytes / (1024 * 1024 * 1024);
    tracing::info!(
        "[MADVISE] dontneed {} range(s) ({} GiB virtual) for {:?}: \
         rss {}MB → {}MB (freed {}MB)",
        evicted_ranges,
        mapped_gb,
        target.file_name().unwrap_or_default(),
        rss_before / 1024,
        rss_after / 1024,
        freed_mb,
    );
}

/// Returns MemAvailable from /proc/meminfo in kilobytes, or 0 on failure.
#[cfg(all(target_os = "linux", feature = "libc"))]
fn mem_available_kb() -> u64 {
    std::fs::read_to_string("/proc/meminfo")
        .ok()
        .and_then(|s| {
            s.lines()
                .find(|l| l.starts_with("MemAvailable:"))
                .and_then(|l| l.split_whitespace().nth(1))
                .and_then(|v| v.parse::<u64>().ok())
        })
        .unwrap_or(0)
}

/// Called from `flush_to_disk()` — after fdatasync, conditionally evict this env's data.mdb pages.
///
/// Only evicts when MemAvailable is below a threshold (default 12 GB). Below that threshold,
/// the kernel manages page eviction naturally — UTXO B-tree pages that are referenced by
/// validation workers will stay warm and re-faults are avoided. Above the threshold the
/// UTXO store's file-backed RSS (3–8 GB at h=300–400k) is not threatening; evicting and
/// immediately re-faulting the same pages wastes 10–20ms of validation time per checkpoint.
///
/// The threshold is tunable via BLVM_IBD_MADVISE_THRESHOLD_GB (default 12).
fn lmdb_madvise_dontneed(env_path: &Path) {
    #[cfg(all(target_os = "linux", feature = "libc"))]
    {
        let threshold_gb: u64 = std::env::var("BLVM_IBD_MADVISE_THRESHOLD_GB")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(12);
        let avail_kb = mem_available_kb();
        let avail_gb = avail_kb / (1024 * 1024);
        if avail_gb >= threshold_gb {
            tracing::debug!(
                "[MADVISE] skip (MemAvailable={}GB >= threshold={}GB)",
                avail_gb,
                threshold_gb
            );
            return;
        }
        tracing::info!(
            "[MADVISE] threshold triggered (MemAvailable={}GB < {}GB), evicting {:?}",
            avail_gb,
            threshold_gb,
            env_path.file_name().unwrap_or_default()
        );
        lmdb_madvise_for_path(env_path);
    }
    #[cfg(not(all(target_os = "linux", feature = "libc")))]
    let _ = env_path;
}

/// Streaming LMDB iterator: pulls keys in batches (O(batch) memory, not full tree).
const HEED3_ITER_BATCH: usize = 4096;

struct Heed3TreeIter {
    env: Arc<HeedEnv>,
    txn_gate: Arc<MapTxnGate>,
    db: ByteDb,
    resume_after: Option<Vec<u8>>,
    buffer: std::vec::IntoIter<Result<(Vec<u8>, Vec<u8>)>>,
    exhausted: bool,
}

impl Heed3TreeIter {
    fn new(env: Arc<HeedEnv>, txn_gate: Arc<MapTxnGate>, db: ByteDb) -> Self {
        Self {
            env,
            txn_gate,
            db,
            resume_after: None,
            buffer: Vec::new().into_iter(),
            exhausted: false,
        }
    }

    fn refill(&mut self) -> Result<()> {
        if self.exhausted {
            return Ok(());
        }
        let _permit = self.txn_gate.enter();
        let rtxn = self.env.read_txn()?;
        let mut batch = Vec::with_capacity(HEED3_ITER_BATCH);
        let resume_after = self.resume_after.clone();

        if let Some(after) = resume_after {
            use std::ops::Bound;
            let range = (Bound::Excluded(after.as_slice()), Bound::Unbounded);
            for item in self.db.range(&rtxn, &range)?.take(HEED3_ITER_BATCH) {
                let (k, v) = item?;
                let key = k.to_vec();
                self.resume_after = Some(key.clone());
                batch.push(Ok((key, v.to_vec())));
            }
        } else {
            for item in self.db.iter(&rtxn)?.take(HEED3_ITER_BATCH) {
                let (k, v) = item?;
                let key = k.to_vec();
                self.resume_after = Some(key.clone());
                batch.push(Ok((key, v.to_vec())));
            }
        }

        if batch.len() < HEED3_ITER_BATCH {
            self.exhausted = true;
        }
        self.buffer = batch.into_iter();
        Ok(())
    }
}

impl Iterator for Heed3TreeIter {
    type Item = Result<(Vec<u8>, Vec<u8>)>;

    fn next(&mut self) -> Option<Self::Item> {
        if let Some(item) = self.buffer.next() {
            return Some(item);
        }
        if self.exhausted {
            return None;
        }
        match self.refill() {
            Err(e) => {
                self.exhausted = true;
                Some(Err(e))
            }
            Ok(()) => self.buffer.next(),
        }
    }
}

/// heed3 / LMDB environment + pre-opened named sub-DBs (one per tree).
pub struct Heed3Database {
    env: Arc<HeedEnv>,
    /// LMDB allows one write txn per environment; serialize writers.
    write_lock: Arc<Mutex<()>>,
    txn_gate: Arc<MapTxnGate>,
    trees: HashMap<String, ByteDb>,
    data_path: PathBuf,
}

impl Heed3Database {
    /// Open the LMDB environment for normal (post-IBD) operation.
    pub fn new<P: AsRef<Path>>(
        data_dir: P,
        storage_config: Option<&crate::config::StorageConfig>,
    ) -> Result<Self> {
        Self::new_inner(data_dir, storage_config, false, None)
    }

    /// Open the LMDB environment in IBD mode: `MDB_NOSYNC` is set so every commit skips
    /// `fdatasync`. This drops per-commit durability to zero, but IBD does not need it —
    /// blocks can be re-downloaded on crash and the UTXO state is protected by the explicit
    /// `flush_disk()` → `force_sync()` calls at each UTXO watermark boundary.
    ///
    /// Without `MDB_NOSYNC` a 400-block IBD flush spawns ~160 write transactions (blocks,
    /// chain index, undo logs), each calling `fdatasync`. At 200 ms/fsync on an NVMe under
    /// IBD write pressure that is ~32 s per flush cycle, causing the `IBD_WATCHDOG` stalls.
    /// With `MDB_NOSYNC` the same cycle takes ≤ 1 s.
    pub fn new_for_ibd<P: AsRef<Path>>(
        data_dir: P,
        storage_config: Option<&crate::config::StorageConfig>,
    ) -> Result<Self> {
        Self::new_inner(data_dir, storage_config, true, None)
    }

    /// Like `new_for_ibd` but with an explicit LMDB map size (in MiB), bypassing the env-var.
    /// Used by `create_ibd_utxo_standalone_db` to open a fresh UTXO-only environment without
    /// mutating process-global env variables (which is unsafe in Rust 2024).
    pub fn new_for_ibd_with_map_size_mb<P: AsRef<Path>>(
        data_dir: P,
        storage_config: Option<&crate::config::StorageConfig>,
        map_size_mb: usize,
    ) -> Result<Self> {
        Self::new_inner(data_dir, storage_config, true, Some(map_size_mb))
    }

    fn new_inner<P: AsRef<Path>>(
        data_dir: P,
        storage_config: Option<&crate::config::StorageConfig>,
        ibd_nosync: bool,
        map_size_mb_override: Option<usize>,
    ) -> Result<Self> {
        let heed_cfg = storage_config.and_then(|s| s.heed3.as_ref());
        let dbcache_mb: usize = std::env::var("BLVM_DBCACHE_MB")
            .ok()
            .and_then(|s| s.parse().ok())
            .or_else(|| storage_config.map(|s| s.dbcache_mb))
            .unwrap_or(450);

        let map_size_mb: usize = resolve_heed3_map_size_mb(
            data_dir.as_ref(),
            storage_config,
            map_size_mb_override,
            dbcache_mb,
        );

        let max_readers: u32 = std::env::var("BLVM_HEED3_MAX_READERS")
            .ok()
            .and_then(|s| s.parse().ok())
            .or_else(|| heed_cfg.and_then(|c| c.max_readers))
            .unwrap_or(512);

        let max_dbs: u32 = std::env::var("BLVM_HEED3_MAX_DBS")
            .ok()
            .and_then(|s| s.parse().ok())
            .or_else(|| heed_cfg.and_then(|c| c.max_dbs))
            .unwrap_or_else(|| (KNOWN_TREE_NAMES.len() as u32).saturating_add(8));

        let data_path = data_dir.as_ref().join("heed3");
        std::fs::create_dir_all(&data_path)?;

        let map_size = map_size_mb.saturating_mul(1024).saturating_mul(1024);

        tracing::info!(
            "[HEED3] opening LMDB at {:?} map_size={} MB max_readers={} max_dbs={} nosync={} nordahead=true",
            data_path,
            map_size_mb,
            max_readers,
            max_dbs,
            ibd_nosync,
        );

        let mut options = EnvOpenOptions::new().read_txn_without_tls();
        // Random B-tree faults in a block database larger than RAM. The kernel
        // default readahead (8 MiB on this host) fills the rotational queue on
        // each 4 KiB miss. MDB_NORDAHEAD is posix_madvise(MADV_RANDOM) at mmap.
        // It does not change durability or what a read returns.
        unsafe {
            options.flags(EnvFlags::NO_READ_AHEAD);
        }
        if ibd_nosync {
            // SAFETY: MDB_NOSYNC | MDB_NOMETASYNC for IBD. Safe because:
            // 1. Blocks can be re-downloaded on crash (no durability required).
            // 2. UTXO state uses explicit flush_disk() / force_sync() at watermark boundaries.
            // 3. MDB_NOMETASYNC skips the per-commit meta-page sync in addition to MDB_NOSYNC's
            //    data-page skip. Eliminates the last per-commit fdatasync call, further reducing
            //    commit latency for the high-frequency UTXO flush path. On crash the meta page
            //    may be stale; LMDB recovers by scanning backwards through valid meta pages, or
            //    the node restarts IBD from the last durable watermark checkpoint.
            //
            // MDB_WRITEMAP is intentionally NOT set here: with WRITEMAP, LMDB writes B-tree
            // pages directly through its mmap, making those pages impossible to evict via
            // posix_fadvise(DONTNEED) (the kernel ignores fadvise on mmap'd pages). Without
            // WRITEMAP, write() calls produce normal file-backed pages that become clean after
            // fdatasync and can then be evicted by fadvise, keeping RSS bounded during IBD.
            // The extra kernel copy overhead of pwrite() vs mmap-write is negligible compared
            // to the LMDB B-tree traversal cost (~2-6s per checkpoint batch).
            unsafe {
                options.flags(EnvFlags::NO_SYNC | EnvFlags::NO_META_SYNC);
            }
        }
        let env = unsafe {
            options
                .map_size(map_size)
                .max_readers(max_readers)
                .max_dbs(max_dbs)
                .open(&data_path)
                .context("heed3 EnvOpenOptions::open failed")?
        };
        let env = Arc::new(env);

        // Warn if the existing data.mdb is already near the map limit.  When LMDB
        // approaches its map size its page-reclamation scan becomes O(map_size) and
        // write transactions freeze rather than returning MDB_MAP_FULL promptly.
        {
            let mdb_path = data_path.join("data.mdb");
            if let Ok(meta) = std::fs::metadata(&mdb_path) {
                let file_mb = meta.len() / (1024 * 1024);
                let pct = (file_mb as f64 / map_size_mb as f64 * 100.0) as u64;
                if pct >= 80 {
                    tracing::warn!(
                        "[HEED3] data.mdb is {}% of the LMDB map limit ({}/{} MB). \
                         LMDB writes will freeze when the map is exhausted. \
                         Set a larger map via BLVM_HEED3_MAP_SIZE_MB or [storage.heed3] map_size_mb.",
                        pct,
                        file_mb,
                        map_size_mb,
                    );
                }
            }
        }

        let mut trees = HashMap::new();
        {
            let mut wtxn = env.write_txn().context("heed3 initial write_txn failed")?;
            for name in KNOWN_TREE_NAMES {
                let db = env
                    .create_database(&mut wtxn, Some(name))
                    .with_context(|| format!("heed3 create_database({name}) failed"))?;
                trees.insert((*name).to_string(), db);
            }
            wtxn.commit()
                .context("heed3 initial write_txn commit failed")?;
        }

        Ok(Self {
            env,
            write_lock: Arc::new(Mutex::new(())),
            txn_gate: MapTxnGate::new(),
            trees,
            data_path,
        })
    }

    pub fn data_path(&self) -> &Path {
        &self.data_path
    }

    /// Grow the LMDB map when a second copy of `data.mdb` does not fit in the free map.
    ///
    /// `headroom_mb` is the size added when a grow does run (the open-time cushion,
    /// default 128 GiB). It is not re-checked on every call: restoring that cushion
    /// after the file grows by one block remaps the whole environment.
    ///
    /// `mdb_env_set_mapsize` unmaps the environment. The resize waits until this
    /// process has no transaction on it. heed does not check that.
    ///
    /// Live 2026-07-13: Phase 3 piggyback export hit `MDB_MAP_FULL` with map=1 TiB at
    /// 99.998% full; warn-only sink kept compact running for 11h.
    /// Live 2026-11-19: a 21 MB shortfall of the 128 GiB cushion remapped a 198 GiB
    /// map while a reader was in it (`SEGV_MAPERR`).
    pub fn ensure_map_headroom_mb(&self, headroom_mb: usize) -> Result<()> {
        let info = self.env.info();
        let map_bytes = info.map_size;
        let map_mb = (map_bytes / (1024 * 1024)) as u64;
        let mdb_path = self.data_path.join("data.mdb");
        let file_mb = std::fs::metadata(&mdb_path)
            .map(|m| m.len() / (1024 * 1024))
            .unwrap_or(0);
        let free_in_map = map_mb.saturating_sub(file_mb);
        if !live_map_resize_needed(map_mb, file_mb) {
            tracing::info!(
                "[HEED3] map resize skipped: file={} MB map={} MB free_in_map={} MB \
                 (free map holds another copy of the file; requested headroom={} MB)",
                file_mb,
                map_mb,
                free_in_map,
                headroom_mb
            );
            return Ok(());
        }
        let target_mb = (file_mb as usize)
            .saturating_add(headroom_mb)
            .min(4 * 1024 * 1024);
        if (target_mb as u64) <= map_mb {
            return Ok(());
        }
        let page = {
            #[cfg(all(target_os = "linux", feature = "libc"))]
            {
                let p = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
                if p > 0 { p as usize } else { 4096usize }
            }
            #[cfg(not(all(target_os = "linux", feature = "libc")))]
            {
                4096usize
            }
        };
        let mut target_bytes = target_mb.saturating_mul(1024).saturating_mul(1024);
        // mdb_env_set_mapsize requires a multiple of the system page size.
        target_bytes = target_bytes.div_ceil(page) * page;
        tracing::warn!(
            "[HEED3] growing LMDB map {} MB → {} MB (file={} MB, need headroom={} MB)",
            map_mb,
            target_bytes / (1024 * 1024),
            file_mb,
            headroom_mb
        );
        self.txn_gate.exclusive(&self.write_lock, || {
            // SAFETY: exclusive waits until this process has no LMDB transaction,
            // then holds the write lock so no new one starts.
            unsafe {
                self.env
                    .resize(target_bytes)
                    .context("heed3 Env::resize failed")?;
            }
            Ok(())
        })
    }

    fn tree_db(&self, name: &str) -> Result<ByteDb> {
        self.trees
            .get(name)
            .copied()
            .ok_or_else(|| anyhow::anyhow!("Unknown heed3 tree name: {name}"))
    }

    /// One LMDB write transaction for all blockstore sub-DBs + recent headers (IBD flush).
    pub(crate) fn write_ibd_blockstore_flush_no_wal(
        &self,
        flush_order: &[usize],
        heights: &[u64],
        block_hashes: &[blvm_protocol::Hash],
        block_data: &[Vec<u8>],
        header_data: &[std::sync::Arc<Vec<u8>>],
        witness_blobs: &[Option<Vec<u8>>],
        metadata_blobs: &[Vec<u8>],
        witnessed: &[bool],
        recent_entries: &[(u64, Vec<u8>)],
    ) -> Result<()> {
        use crate::storage::blockstore::block_height_row_key;

        let db_blocks = self.tree_db("blocks")?;
        let db_headers = self.tree_db("headers")?;
        let db_witnesses = self.tree_db("witnesses")?;
        let db_height = self.tree_db("height_index")?;
        let db_h2h = self.tree_db("hash_to_height")?;
        let db_meta = self.tree_db("block_metadata")?;
        let db_witnessed = self.tree_db("block_witnessed")?;
        let db_recent = self.tree_db("recent_headers")?;

        let _guard = self.write_lock.lock();
        let _permit = self.txn_gate.enter();
        let mut wtxn = self.env.write_txn()?;

        for &i in flush_order {
            let height = heights[i];
            let key = block_height_row_key(height, &block_hashes[i]);
            db_blocks.put(&mut wtxn, key.as_slice(), block_data[i].as_slice())?;
            db_headers.put(&mut wtxn, key.as_slice(), header_data[i].as_slice())?;
            if let Some(w) = witness_blobs[i].as_ref() {
                db_witnesses.put(&mut wtxn, key.as_slice(), w.as_slice())?;
            }
            let height_key = height.to_be_bytes();
            db_height.put(&mut wtxn, &height_key, block_hashes[i].as_slice())?;
            db_h2h.put(&mut wtxn, block_hashes[i].as_slice(), &height_key)?;
            db_meta.put(&mut wtxn, key.as_slice(), metadata_blobs[i].as_slice())?;
            db_witnessed.put(
                &mut wtxn,
                block_hashes[i].as_slice(),
                &[u8::from(witnessed[i])],
            )?;
        }

        for &(height, ref header_bytes) in recent_entries {
            let height_bytes = height.to_be_bytes();
            db_recent.put(&mut wtxn, &height_bytes, header_bytes.as_slice())?;
            if height > 11 {
                let rm = (height - 12).to_be_bytes();
                db_recent.delete(&mut wtxn, &rm)?;
            }
        }

        wtxn.commit()?;
        Ok(())
    }
}

fn disk_based_map_size_mb(disk_free_mb: u64) -> usize {
    if disk_free_mb > 0 {
        // 70% of free space, in MiB
        let target = (disk_free_mb * 70 / 100) as usize;
        // 48 GiB min, 4 TiB max
        target.clamp(48 * 1024, 4 * 1024 * 1024)
    } else {
        // A failed probe uses the same 48 GiB floor as a small positive reading.
        48 * 1024
    }
}

/// Resolve LMDB map size: explicit override > env > config > auto-tune from free disk.
/// Always applies `data.mdb + 128 GiB` headroom when resuming an existing store.
fn resolve_heed3_map_size_mb(
    data_dir: &std::path::Path,
    storage_config: Option<&crate::config::StorageConfig>,
    map_size_mb_override: Option<usize>,
    dbcache_mb: usize,
) -> usize {
    if let Some(mb) = map_size_mb_override {
        tracing::info!(
            "[HEED3] map_size {} MB from caller override (auto-tune skipped)",
            mb
        );
        return explicit_map_size_mb(mb, Some(data_dir));
    }
    if let Some(mb) = std::env::var("BLVM_HEED3_MAP_SIZE_MB")
        .ok()
        .and_then(|s| s.parse().ok())
    {
        tracing::info!(
            "[HEED3] map_size {} MB from BLVM_HEED3_MAP_SIZE_MB (auto-tune skipped)",
            mb
        );
        return explicit_map_size_mb(mb, Some(data_dir));
    }
    if let Some(mb) = storage_config
        .and_then(|s| s.heed3.as_ref())
        .and_then(|c| c.map_size_mb)
    {
        tracing::info!(
            "[HEED3] map_size {} MB from [storage.heed3] map_size_mb (auto-tune skipped)",
            mb
        );
        return explicit_map_size_mb(mb, Some(data_dir));
    }

    let disk_free_mb = disk_free_mb_for_path(Some(data_dir));
    let disk_based = disk_based_map_size_mb(disk_free_mb);
    let final_mb = apply_existing_mdb_headroom(disk_based, Some(data_dir));
    let _ = dbcache_mb; // kept for API compatibility
    tracing::info!(
        "[HEED3] map_size auto-tuned to {} MB (70% of {} MB free on {:?}; disk_based={} MB; \
         +data.mdb+128GiB headroom when present)",
        final_mb,
        disk_free_mb,
        data_dir,
        disk_based
    );
    final_mb
}

fn map_size_mb_default(dbcache_mb: usize, data_dir: Option<&std::path::Path>) -> usize {
    let disk_free_mb = disk_free_mb_for_path(data_dir);
    let disk_based = disk_based_map_size_mb(disk_free_mb);
    let _ = dbcache_mb; // kept for API compatibility
    apply_existing_mdb_headroom(disk_based, data_dir)
}

/// Raise `map_size_mb` to at least `data.mdb` size + headroom (default **128 GiB**,
/// capped at 4 TiB).
///
/// Env:
/// - `BLVM_HEED3_MDB_HEADROOM_MB` — override headroom (MiB) when HARD is unset.
/// - `BLVM_HEED3_MAP_SIZE_HARD=1` — skip the **128 GiB** auto-raise (wan-bench: that
///   alone turned a 64 GiB cap into ~data.mdb+128 GiB VmSize). Still ensures a **min**
///   headroom above the on-disk file so we never open at 99% full → `MDB_MAP_FULL`
///   mid-IBD (live 2026-07-14: HARD=1 + map=64 GiB + data.mdb=64 GiB → CATCH_UP restart
///   from stale `synced_tip`).
/// - `BLVM_HEED3_MDB_MIN_HEADROOM_MB` — min free map when HARD=1 (default **32768** = 32 GiB).
///
/// An explicit map is the requested size. A larger on-disk file raises it to
/// that file's size. The 128 GiB headroom stays on the auto-tune path.
fn explicit_map_size_mb(map_size_mb: usize, data_dir: Option<&std::path::Path>) -> usize {
    let Some(dir) = data_dir else {
        return map_size_mb;
    };
    let mdb = dir.join("heed3").join("data.mdb");
    let Ok(meta) = std::fs::metadata(&mdb) else {
        return map_size_mb;
    };
    let file_mb = (meta.len() / (1024 * 1024)) as usize;
    map_size_mb.max(file_mb)
}

fn apply_existing_mdb_headroom(map_size_mb: usize, data_dir: Option<&std::path::Path>) -> usize {
    let Some(dir) = data_dir else {
        return map_size_mb;
    };
    let mdb = dir.join("heed3").join("data.mdb");
    let Ok(meta) = std::fs::metadata(&mdb) else {
        return map_size_mb;
    };
    let file_mb = (meta.len() / (1024 * 1024)) as usize;
    let hard = std::env::var("BLVM_HEED3_MAP_SIZE_HARD")
        .ok()
        .is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"));
    let headroom_mb: usize = if hard {
        std::env::var("BLVM_HEED3_MDB_MIN_HEADROOM_MB")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(32 * 1024)
    } else {
        std::env::var("BLVM_HEED3_MDB_HEADROOM_MB")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(128 * 1024)
    };
    let need = file_mb.saturating_add(headroom_mb);
    let raised = map_size_mb.max(need).min(4 * 1024 * 1024);
    if raised > map_size_mb {
        if hard {
            tracing::warn!(
                "[HEED3] HARD cap {} MB < data.mdb={} MB + min_headroom={} MB — raising to {} MB \
                 (avoids open-at-full MDB_MAP_FULL; set BLVM_HEED3_MDB_MIN_HEADROOM_MB to tune)",
                map_size_mb,
                file_mb,
                headroom_mb,
                raised
            );
        } else {
            tracing::warn!(
                "[HEED3] raising map_size {} MB → {} MB (data.mdb={} MB + {} MB headroom; \
                 set BLVM_HEED3_MAP_SIZE_HARD=1 to keep a tight cap + min headroom only)",
                map_size_mb,
                raised,
                file_mb,
                headroom_mb
            );
        }
    }
    raised
}

/// Pure helper for tests: required map size given file size + free disk.
#[cfg(test)]
pub(crate) fn map_size_mb_for_existing_file(file_mb: usize, free_mb: u64) -> usize {
    let disk_based = disk_based_map_size_mb(free_mb);
    let need = file_mb.saturating_add(128 * 1024);
    disk_based.max(need).min(4 * 1024 * 1024)
}

/// Available disk space in MiB for the filesystem containing `path`
/// (or "." if `path` is None). A path that does not exist yet is stated through
/// the nearest existing parent. A failed stat returns 0, and the caller uses
/// the 48 GiB floor.
///
/// Uses `statvfs(2)` on Linux/Unix (via the `libc` crate which is a default feature).
fn disk_free_mb_for_path(path: Option<&std::path::Path>) -> u64 {
    #[cfg(all(target_os = "linux", feature = "libc"))]
    {
        use std::ffi::CString;
        use std::mem::MaybeUninit;
        use std::path::PathBuf;
        let mut candidate = path
            .map(|p| p.to_path_buf())
            .unwrap_or_else(|| PathBuf::from("."));
        while !candidate.as_os_str().is_empty() && !candidate.exists() {
            if !candidate.pop() {
                break;
            }
        }
        if candidate.as_os_str().is_empty() {
            candidate = PathBuf::from(".");
        }
        let raw_path = candidate.as_os_str().as_encoded_bytes();
        let c_path = match CString::new(raw_path) {
            Ok(s) => s,
            Err(_) => return 0,
        };
        let mut st: MaybeUninit<libc::statvfs64> = MaybeUninit::uninit();
        // SAFETY: `st` is immediately initialised by `statvfs64` on rc == 0.
        let rc = unsafe { libc::statvfs64(c_path.as_ptr(), st.as_mut_ptr()) };
        if rc == 0 {
            // SAFETY: rc == 0 guarantees the struct was fully written.
            let st = unsafe { st.assume_init() };
            // f_bavail: blocks available to unprivileged callers; f_frsize: fragment size.
            let free_bytes = st.f_bavail.saturating_mul(st.f_frsize);
            return free_bytes / (1024 * 1024);
        }
        0
    }
    #[cfg(not(all(target_os = "linux", feature = "libc")))]
    {
        let _ = path;
        0
    }
}

impl Database for Heed3Database {
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }

    fn open_tree(&self, name: &str) -> Result<Box<dyn Tree>> {
        if super::is_removed_module_tree(name) {
            return Err(anyhow::anyhow!(
                "Module storage has been removed. Use blvm_sdk::module::open_module_db."
            ));
        }
        let db = self.tree_db(name)?;
        Ok(Box::new(Heed3Tree {
            env: Arc::clone(&self.env),
            write_lock: Arc::clone(&self.write_lock),
            txn_gate: Arc::clone(&self.txn_gate),
            db,
            name: name.to_string(),
            pread_cache: OnceLock::new(),
        }))
    }

    fn flush(&self) -> Result<()> {
        self.env.force_sync().context("heed3 force_sync failed")?;
        Ok(())
    }

    fn storage_root_path(&self) -> Option<std::path::PathBuf> {
        // data_path = <root>/heed3; parent = <root>
        self.data_path.parent().map(|p| p.to_path_buf())
    }

    fn db_file_size_mb(&self) -> u64 {
        // data.mdb lives directly under data_path (which is already <root>/heed3/).
        let mdb = self.data_path.join("data.mdb");
        std::fs::metadata(&mdb)
            .map(|m| m.len() / (1024 * 1024))
            .unwrap_or(0)
    }

    fn set_ibd_nosync(&self, enable: bool) -> crate::storage::database::Result<()> {
        let mode = if enable {
            FlagSetMode::Enable
        } else {
            FlagSetMode::Disable
        };
        // SAFETY: these flags only affect durability guarantees, not memory safety.
        unsafe { self.env.set_flags(EnvFlags::NO_SYNC, mode) }
            .context("heed3 set_flags(NO_SYNC) failed")?;
        unsafe { self.env.set_flags(EnvFlags::NO_META_SYNC, mode) }
            .context("heed3 set_flags(NO_META_SYNC) failed")?;
        if !enable {
            // Sync everything that was written without fsync.
            self.env
                .force_sync()
                .context("heed3 force_sync (after nosync disable) failed")?;
        }
        Ok(())
    }
}

pub struct Heed3Tree {
    env: Arc<HeedEnv>,
    write_lock: Arc<Mutex<()>>,
    txn_gate: Arc<MapTxnGate>,
    db: ByteDb,
    name: String,
    pread_cache: OnceLock<Option<Arc<DataMdbPread>>>,
}

/// Cached read-only `data.mdb` file descriptor + `/proc/self/maps` VMA table so
/// bulk range copies (`copy_key_range`) and background prefetch (`willneed_key_ranges_sorted_bounded`)
/// can translate LMDB mmap pointers to exact `data.mdb` file offsets and perform
/// parallel `pread` / `posix_fadvise(WILLNEED)` without taking `MADV_RANDOM` 4 KiB
/// page faults or contending on `mm->mmap_lock`.
struct DataMdbPread {
    #[cfg(target_os = "linux")]
    file: std::fs::File,
    #[cfg(target_os = "linux")]
    canonical_path: String,
    #[cfg(target_os = "linux")]
    vmas: RwLock<Vec<(usize, usize, u64)>>,
}

#[cfg(any(target_os = "linux", test))]
fn parse_proc_maps_vmas_for_path<R: std::io::BufRead>(
    reader: R,
    target_path: &str,
) -> Vec<(usize, usize, u64)> {
    use std::io::BufRead;
    let mut vmas = Vec::new();
    for line in reader.lines().map_while(Result::ok) {
        // Format: "addr_start-addr_end perms offset dev inode   pathname"
        let trimmed = line.trim_end();
        let mut parts = trimmed.split_whitespace();
        let Some(range_tok) = parts.next() else {
            continue;
        };
        let Some(perms_tok) = parts.next() else {
            continue;
        };
        let Some(offset_tok) = parts.next() else {
            continue;
        };
        let Some(_dev_tok) = parts.next() else {
            continue;
        };
        let Some(inode_tok) = parts.next() else {
            continue;
        };
        if !perms_tok.starts_with('r') {
            continue;
        }
        // Locate pathname after the 5th field (inode), preserving spaces in paths.
        let inode_ptr = inode_tok.as_ptr() as usize;
        let line_ptr = trimmed.as_ptr() as usize;
        let after_inode = inode_ptr
            .saturating_sub(line_ptr)
            .saturating_add(inode_tok.len());
        if after_inode >= trimmed.len() {
            continue;
        }
        let path_part = trimmed[after_inode..].trim_start();
        if path_part != target_path {
            continue;
        }
        let mut range_parts = range_tok.splitn(2, '-');
        let (Some(s), Some(e)) = (range_parts.next(), range_parts.next()) else {
            continue;
        };
        let (Ok(start), Ok(end), Ok(file_off)) = (
            usize::from_str_radix(s, 16),
            usize::from_str_radix(e, 16),
            u64::from_str_radix(offset_tok, 16),
        ) else {
            continue;
        };
        if end > start {
            vmas.push((start, end, file_off));
        }
    }
    vmas
}

#[cfg(target_os = "linux")]
impl DataMdbPread {
    fn open(env_path: &Path) -> Option<Arc<Self>> {
        let data_mdb = env_path.join("data.mdb");
        let file = std::fs::File::open(&data_mdb).ok()?;
        let canonical = std::fs::canonicalize(&data_mdb).unwrap_or(data_mdb);
        let canonical_path = canonical.to_string_lossy().into_owned();
        let vmas = Self::load_vmas(&canonical_path);
        Some(Arc::new(Self {
            file,
            canonical_path,
            vmas: RwLock::new(vmas),
        }))
    }

    fn load_vmas(canonical_path: &str) -> Vec<(usize, usize, u64)> {
        let Ok(maps) = std::fs::File::open("/proc/self/maps") else {
            return Vec::new();
        };
        parse_proc_maps_vmas_for_path(std::io::BufReader::new(maps), canonical_path)
    }

    #[inline]
    fn lookup_in(vmas: &[(usize, usize, u64)], addr: usize, len: usize) -> Option<u64> {
        let end = addr.checked_add(len)?;
        for &(vma_start, vma_end, vma_off) in vmas {
            if addr >= vma_start && end <= vma_end {
                return vma_off.checked_add((addr - vma_start) as u64);
            }
        }
        None
    }

    fn ptr_len_to_file_offset(&self, addr: usize, len: usize) -> Option<u64> {
        {
            let guard = self.vmas.read();
            if let Some(off) = Self::lookup_in(&guard, addr, len) {
                return Some(off);
            }
        }
        // VMA miss (first call before mmap populated or after `ensure_map_headroom_mb` remap):
        // refresh once from `/proc/self/maps`.
        let fresh = Self::load_vmas(&self.canonical_path);
        let found = Self::lookup_in(&fresh, addr, len);
        *self.vmas.write() = fresh;
        found
    }
}

#[cfg(target_os = "linux")]
fn copy_range_pread_enabled() -> bool {
    !matches!(
        std::env::var("BLVM_HEED3_COPY_RANGE_PREAD").as_deref(),
        Ok("0") | Ok("false") | Ok("FALSE") | Ok("off") | Ok("no")
    )
}

#[cfg(target_os = "linux")]
fn copy_range_dontneed_enabled() -> bool {
    !matches!(
        std::env::var("BLVM_HEED3_COPY_RANGE_DONTNEED").as_deref(),
        Ok("0") | Ok("false") | Ok("FALSE") | Ok("off") | Ok("no")
    )
}

#[cfg(target_os = "linux")]
fn os_page_size() -> u64 {
    static PAGE_SIZE: OnceLock<u64> = OnceLock::new();
    *PAGE_SIZE.get_or_init(|| {
        let ps = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
        if ps >= 4096 && (ps as u64).is_power_of_two() {
            ps as u64
        } else {
            4096
        }
    })
}

/// Strictly interior page-aligned `(page_start, byte_len)` inside `[off, off + len)`.
///
/// Skipping both the leading partial page (which holds LMDB's 16-byte `MDB_page` overflow
/// header) and any trailing partial page guarantees `POSIX_FADV_DONTNEED` only evicts pure
/// consumed overflow payload pages and never touches LMDB B-tree metadata or adjacent rows.
#[cfg(target_os = "linux")]
#[inline]
fn interior_page_span(off: u64, len: usize, page_size: u64) -> Option<(u64, u64)> {
    debug_assert!(page_size.is_power_of_two() && page_size >= 4096);
    let mask = page_size - 1;
    let end = off.checked_add(len as u64)?;
    let page_start = off.checked_add(mask)? & !mask;
    let page_end = end & !mask;
    (page_end > page_start).then_some((page_start, page_end - page_start))
}

#[cfg(target_os = "linux")]
fn evict_interior_pages_after_pread(file: &std::fs::File, sorted_off_len: &[(u64, usize)]) {
    use std::os::fd::AsRawFd;

    let page_size = os_page_size();
    let fd = file.as_raw_fd();
    let mut cur: Option<(u64, u64)> = None; // (start, end)
    for &(off, len) in sorted_off_len {
        let Some((ps, plen)) = interior_page_span(off, len, page_size) else {
            continue;
        };
        let pe = ps + plen;
        match cur {
            Some((cs, ce)) if ps <= ce => {
                cur = Some((cs, ce.max(pe)));
            }
            Some((cs, ce)) => {
                // SAFETY: `posix_fadvise(POSIX_FADV_DONTNEED)` is advisory on a valid open fd.
                unsafe {
                    libc::posix_fadvise(
                        fd,
                        cs as libc::off_t,
                        (ce - cs) as libc::off_t,
                        libc::POSIX_FADV_DONTNEED,
                    );
                }
                cur = Some((ps, pe));
            }
            None => {
                cur = Some((ps, pe));
            }
        }
    }
    if let Some((cs, ce)) = cur {
        // SAFETY: `posix_fadvise(POSIX_FADV_DONTNEED)` is advisory on a valid open fd.
        unsafe {
            libc::posix_fadvise(
                fd,
                cs as libc::off_t,
                (ce - cs) as libc::off_t,
                libc::POSIX_FADV_DONTNEED,
            );
        }
    }
}

/// One put or delete inside [`Heed3Tree::commit_shared`].
pub struct SharedWrite<'a> {
    pub tree: &'a Heed3Tree,
    pub key: &'a [u8],
    pub value: Option<&'a [u8]>,
}

#[cfg(test)]
thread_local! {
    static ABORT_THREE_PUTS_BEFORE_COMMIT: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

#[cfg(test)]
pub fn abort_next_three_put_commit(abort: bool) {
    ABORT_THREE_PUTS_BEFORE_COMMIT.with(|flag| flag.set(abort));
}

#[cfg(test)]
thread_local! {
    pub(crate) static TEST_READ_TXNS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

fn note_read_txn() {
    #[cfg(test)]
    TEST_READ_TXNS.with(|count| count.set(count.get() + 1));
}

impl Heed3Tree {
    pub(crate) fn same_env(&self, other: &Heed3Tree) -> bool {
        Arc::ptr_eq(&self.env, &other.env)
    }

    /// Height → hash and that hash's header, in one read transaction.
    ///
    /// `self` is the height index. The header row is `height_be || hash`, then the bare
    /// hash, matching `block_height_row_key` and `BlockStore::get_header`.
    pub(crate) fn read_header_at_height(
        &self,
        headers: &Heed3Tree,
        height: u64,
    ) -> Result<Option<([u8; 32], Vec<u8>)>> {
        if !self.same_env(headers) {
            anyhow::bail!("heed3 header trees do not share an environment");
        }
        let _permit = self.txn_gate.enter();
        note_read_txn();
        let rtxn = self.env.read_txn().context("heed3 read_txn failed")?;
        let height_key = height.to_be_bytes();
        // Copy out before the next mdb_get. The returned slice aliases the transaction.
        let hash_owned = self
            .db
            .get(&rtxn, height_key.as_slice())?
            .map(|bytes| bytes.to_vec());
        let Some(hash_bytes) = hash_owned else {
            return Ok(None);
        };
        if hash_bytes.len() != 32 {
            anyhow::bail!(
                "height index row for {height} is {} bytes",
                hash_bytes.len()
            );
        }
        let mut hash = [0u8; 32];
        hash.copy_from_slice(&hash_bytes);
        let mut row = [0u8; 40];
        row[..8].copy_from_slice(&height_key);
        row[8..].copy_from_slice(&hash);
        if let Some(data) = headers.db.get(&rtxn, row.as_slice())? {
            return Ok(Some((hash, data.to_vec())));
        }
        if let Some(data) = headers.db.get(&rtxn, hash.as_slice())? {
            return Ok(Some((hash, data.to_vec())));
        }
        Ok(None)
    }

    /// Open a read transaction whose slices stay valid until the returned value drops.
    /// The permit is held for that whole lifetime so a map resize cannot unmap them.
    pub fn read_txn(&self) -> Result<Heed3ReadTxn<'_>> {
        let permit = self.txn_gate.enter();
        let txn = self.env.read_txn().context("heed3 read_txn failed")?;
        Ok(Heed3ReadTxn {
            txn,
            _permit: permit,
        })
    }

    /// Batch-read `keys` inside an existing read transaction.
    ///
    /// Returns slices into LMDB's mmap'd pages. The slices are valid until `rtxn` drops.
    /// Caller must not hold any references past the end of `rtxn`'s scope.
    pub fn get_many_heed3<'txn>(
        &self,
        keys: &[&[u8]],
        rtxn: &'txn blvm_storage_fence::heed3::RoTxn<'_, blvm_storage_fence::heed3::WithoutTls>,
    ) -> Result<Vec<Option<&'txn [u8]>>> {
        let mut out = Vec::with_capacity(keys.len());
        for key in keys {
            out.push(self.db.get(rtxn, key)?);
        }
        Ok(out)
    }

    /// Stream all entries in this tree as `(&[u8], &[u8])` slices backed by mmap'd LMDB
    /// pages — no `Vec<u8>` allocation per entry.
    ///
    /// Opens its own `RoTxn` internally so the caller does not need to manage one. The
    /// closure `f` receives `(key_bytes, value_bytes)` and must not retain references past
    /// each call (slices point into a short-lived read transaction window).
    ///
    /// Returns early with the first error from either LMDB or the closure.
    pub fn scan_heed3(&self, mut f: impl FnMut(&[u8], &[u8]) -> Result<()>) -> Result<()> {
        let _permit = self.txn_gate.enter();
        let rtxn = self.env.read_txn()?;
        for result in self.db.iter(&rtxn)? {
            let (k, v) = result?;
            f(k, v)?;
        }
        Ok(())
    }
}

/// Issue `MADV_WILLNEED` for a `(ptr, len)` LMDB mmap extent (>= 4 KiB) so Linux
/// issues one contiguous DMA read (and `mq-deadline` elevator-sorts batched ranges)
/// instead of dozens of synchronous 4 KiB page faults under `EnvFlags::NO_READ_AHEAD`.
#[inline]
fn willneed_mmap_ptr_len(ptr: *const u8, len: usize) {
    #[cfg(unix)]
    {
        if len < 4096 {
            return;
        }
        const PAGE: usize = 4096;
        let addr = ptr as usize;
        let aligned_start = addr & !(PAGE - 1);
        let aligned_end = addr.saturating_add(len).saturating_add(PAGE - 1) & !(PAGE - 1);
        let aligned_len = aligned_end.saturating_sub(aligned_start);
        if aligned_len > 0 {
            // SAFETY: `ptr..ptr+len` is a live LMDB mmap borrow within an active read txn;
            // rounding outward to the enclosing 4 KiB pages stays strictly inside
            // the mapped file pages that back the value. `MADV_WILLNEED` is advisory.
            unsafe {
                let _ = libc::madvise(
                    aligned_start as *mut libc::c_void,
                    aligned_len,
                    libc::MADV_WILLNEED,
                );
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = (ptr, len);
    }
}

#[inline]
fn willneed_mmap_slice(slice: &[u8]) {
    willneed_mmap_ptr_len(slice.as_ptr(), slice.len());
}

/// Page-align each `(addr, len)` extent outward to 4 KiB pages and coalesce
/// nearby ascending extents separated by at most `max_gap_bytes`, capping each
/// merged span at `max_span_bytes`.
///
/// Every input extent comes from the same live LMDB `data.mdb` mmap, so merging
/// a small gap between two valid extents stays strictly inside the mmap while
/// turning multiple rotational seeks into one sequential DMA read.
fn coalesce_sorted_extents(
    sorted_extents: &[(usize, usize)],
    max_gap_bytes: usize,
    max_span_bytes: usize,
) -> Vec<(usize, usize)> {
    const PAGE: usize = 4096;
    let mut merged: Vec<(usize, usize)> = Vec::new();
    for &(addr, len) in sorted_extents {
        if len == 0 {
            continue;
        }
        let start = addr & !(PAGE - 1);
        let end = addr.saturating_add(len).saturating_add(PAGE - 1) & !(PAGE - 1);
        if end <= start {
            continue;
        }
        if let Some((cur_start, cur_end)) = merged.last_mut() {
            let gap = start.saturating_sub(*cur_end);
            let new_end = (*cur_end).max(end);
            let new_span = new_end.saturating_sub(*cur_start);
            if gap <= max_gap_bytes && new_span <= max_span_bytes {
                *cur_end = new_end;
                continue;
            }
        }
        merged.push((start, end));
    }
    merged
}

/// Default coalescing parameters for elevator-sorted `MADV_WILLNEED` waves on
/// `data.mdb`: merge only strictly contiguous/overlapping 4 KiB pages (`gap = 0`)
/// so scattered LMDB overflow pages never amplify disk read bytes across
/// unrelated pages (live 222k–232k test showed `256 KiB` gap coalescing caused
/// ~3× read amplification and a -42% to -60% throughput regression); 4 MiB matches
/// `max_sectors_kb`.
const WILLNEED_COALESCE_GAP_BYTES: usize = 0;
const WILLNEED_MAX_SPAN_BYTES: usize = 4 * 1024 * 1024;

fn willneed_sorted_extents(extents: &mut [(usize, usize)]) {
    if extents.is_empty() {
        return;
    }
    extents.sort_unstable_by_key(|&(addr, _)| addr);
    let coalesced = coalesce_sorted_extents(
        extents,
        WILLNEED_COALESCE_GAP_BYTES,
        WILLNEED_MAX_SPAN_BYTES,
    );
    for (start, end) in coalesced {
        willneed_mmap_ptr_len(start as *const u8, end - start);
    }
}

#[cfg(all(target_os = "linux", feature = "libc"))]
fn fadvise_sorted_file_extents(fd: std::os::unix::io::RawFd, extents: &mut [(u64, usize)]) {
    if extents.is_empty() {
        return;
    }
    const PAGE: u64 = 4096;
    extents.sort_unstable_by_key(|&(off, _)| off);
    let max_span = WILLNEED_MAX_SPAN_BYTES as u64;
    let mut merged: Vec<(u64, u64)> = Vec::new();
    for &(off, len) in extents.iter() {
        if len == 0 {
            continue;
        }
        let start = off & !(PAGE - 1);
        let end = off.saturating_add(len as u64).saturating_add(PAGE - 1) & !(PAGE - 1);
        if end <= start {
            continue;
        }
        if let Some((cur_start, cur_end)) = merged.last_mut() {
            let gap = start.saturating_sub(*cur_end);
            let new_end = (*cur_end).max(end);
            if gap <= WILLNEED_COALESCE_GAP_BYTES as u64
                && new_end.saturating_sub(*cur_start) <= max_span
            {
                *cur_end = new_end;
                continue;
            }
        }
        merged.push((start, end));
    }
    for (start, end) in merged {
        let len = end.saturating_sub(start);
        if len > 0 {
            // SAFETY: `posix_fadvise(POSIX_FADV_WILLNEED)` is purely advisory on a valid
            // read-only `data.mdb` fd and never touches `mm->mmap_lock`.
            unsafe {
                let _ = libc::posix_fadvise(
                    fd,
                    start as libc::off_t,
                    len as libc::off_t,
                    libc::POSIX_FADV_WILLNEED,
                );
            }
        }
    }
}

impl Heed3Tree {
    #[cfg(target_os = "linux")]
    fn pread_handle(&self) -> Option<&Arc<DataMdbPread>> {
        self.pread_cache
            .get_or_init(|| DataMdbPread::open(self.env.path()))
            .as_ref()
    }

    /// Submit elevator-sorted, gap-coalesced `MADV_WILLNEED` for large LMDB values
    /// in `start..end` without faulting or copying their bytes.
    ///
    /// Sorting by mmap virtual address (= ascending file offset in `data.mdb`) and
    /// coalescing small gaps lets rotational block schedulers (`mq-deadline`/`bfq`)
    /// sweep the entire batch in one ascending disk pass while callers validate
    /// earlier blocks.
    pub fn willneed_key_range_sorted(&self, start: &[u8], end: &[u8]) -> Result<usize> {
        self.willneed_key_ranges_sorted(None, start, end)
    }

    /// Submit one combined elevator-sorted, gap-coalesced `MADV_WILLNEED` wave
    /// across `self` and an optional sibling tree `extra` sharing the same LMDB env.
    pub fn willneed_key_ranges_sorted(
        &self,
        extra: Option<&Heed3Tree>,
        start: &[u8],
        end: &[u8],
    ) -> Result<usize> {
        let (count, _) = self.willneed_key_ranges_sorted_bounded(extra, start, end, usize::MAX)?;
        Ok(count)
    }

    /// Submit one combined elevator-sorted prefetch wave capped at `max_bytes`.
    ///
    /// Returns `(extents_advised, last_height_advised)` where `last_height_advised` is
    /// decoded from the big-endian `u64` prefix of the last advised key in `self` (if any).
    ///
    /// On Linux, translates LMDB mmap pointers to `data.mdb` file offsets and issues
    /// `posix_fadvise(POSIX_FADV_WILLNEED)` so background readahead never acquires
    /// `mm->mmap_lock` (eliminating `lock_mm_and_find_vma` contention with concurrent
    /// page faults and jemalloc `munmap`). Falls back to `madvise(MADV_WILLNEED)`.
    ///
    /// IMPORTANT: Never dereference `v` bytes here — `v.as_ptr()` and `v.len()` come
    /// directly from LMDB B-tree leaf metadata without faulting overflow pages.
    /// Reading even `&v[..4]` would synchronously page-fault every block in random
    /// key order and defeat ascending elevator readahead.
    pub fn willneed_key_ranges_sorted_bounded(
        &self,
        extra: Option<&Heed3Tree>,
        start: &[u8],
        end: &[u8],
        max_bytes: usize,
    ) -> Result<(usize, Option<u64>)> {
        let _permit = self.txn_gate.enter();
        let rtxn = self
            .env
            .read_txn()
            .context("heed3 willneed read_txn failed")?;
        let mut extents: Vec<(usize, usize)> = Vec::new();
        let mut total_bytes: usize = 0;
        let mut last_height: Option<u64> = None;
        let bounds = (
            std::ops::Bound::Included(start),
            std::ops::Bound::Excluded(end),
        );
        for item in self.db.range(&rtxn, &bounds)? {
            let (k, v) = item?;
            if v.len() >= 4096 {
                extents.push((v.as_ptr() as usize, v.len()));
                total_bytes = total_bytes.saturating_add(v.len());
            }
            if k.len() >= 8 {
                let mut hb = [0u8; 8];
                hb.copy_from_slice(&k[..8]);
                last_height = Some(u64::from_be_bytes(hb));
            }
            if max_bytes < usize::MAX && total_bytes >= max_bytes && !extents.is_empty() {
                break;
            }
        }
        if let Some(other) = extra
            && self.same_env(other)
        {
            let extra_end_buf = last_height.map(|h| h.saturating_add(1).to_be_bytes());
            let extra_end: &[u8] = match (&extra_end_buf, max_bytes < usize::MAX) {
                (Some(eb), true) => eb.as_slice(),
                _ => end,
            };
            let extra_bounds = (
                std::ops::Bound::Included(start),
                std::ops::Bound::Excluded(extra_end),
            );
            for item in other.db.range(&rtxn, &extra_bounds)? {
                let (_k, v) = item?;
                if v.len() >= 4096 {
                    extents.push((v.as_ptr() as usize, v.len()));
                }
            }
        }
        let count = extents.len();
        #[cfg(all(target_os = "linux", feature = "libc"))]
        {
            if let Some(pread) = self.pread_handle() {
                let mut file_extents: Vec<(u64, usize)> = Vec::with_capacity(extents.len());
                let mut fallback_extents: Vec<(usize, usize)> = Vec::new();
                for (addr, len) in extents {
                    if let Some(off) = pread.ptr_len_to_file_offset(addr, len) {
                        file_extents.push((off, len));
                    } else {
                        fallback_extents.push((addr, len));
                    }
                }
                if !file_extents.is_empty() {
                    use std::os::unix::io::AsRawFd;
                    fadvise_sorted_file_extents(pread.file.as_raw_fd(), &mut file_extents);
                }
                if !fallback_extents.is_empty() {
                    willneed_sorted_extents(&mut fallback_extents);
                }
                return Ok((count, last_height));
            }
        }
        willneed_sorted_extents(&mut extents);
        Ok((count, last_height))
    }

    /// Copy `start..end` in one read transaction. Keys are ordered, so a big-endian
    /// height prefix walks consecutive blocks without a transaction per key.
    ///
    /// On Linux, large LMDB overflow values (`>= 4 KiB`) are translated from their mmap
    /// pointers to `data.mdb` file offsets and read in parallel via `pread` (`read_exact_at`)
    /// sorted in ascending offset order. This bypasses `EnvFlags::NO_READ_AHEAD` (`MADV_RANDOM`)
    /// 4 KiB QD=1 page faults and `mm->mmap_lock` contention, turning ~60 MB/s single-threaded
    /// faults into contiguous multi-queue NVMe DMA reads with zero `file_backed` RSS growth.
    /// Small values (`< 4 KiB`, already resident in B-tree leaf pages) and non-Linux platforms
    /// copy directly from the mmap.
    pub fn copy_key_range(&self, start: &[u8], end: &[u8]) -> Result<Vec<(Vec<u8>, Vec<u8>)>> {
        let _permit = self.txn_gate.enter();
        let rtxn = self.env.read_txn().context("heed3 range read_txn failed")?;
        let mut refs: Vec<(&[u8], &[u8])> = Vec::new();
        let range = self.db.range(
            &rtxn,
            &(
                std::ops::Bound::Included(start),
                std::ops::Bound::Excluded(end),
            ),
        )?;
        for item in range {
            let (k, v) = item?;
            refs.push((k, v));
        }
        if refs.is_empty() {
            return Ok(Vec::new());
        }

        #[cfg(target_os = "linux")]
        if copy_range_pread_enabled()
            && let Some(pread) = self.pread_handle()
        {
            use rayon::prelude::*;
            use std::os::unix::fs::FileExt;

            let mut slots: Vec<Option<(Vec<u8>, Vec<u8>)>> = vec![None; refs.len()];
            // `(file_offset, orig_idx, key_bytes, value_len)`
            let mut large_jobs: Vec<(u64, usize, Vec<u8>, usize)> = Vec::new();
            for (idx, &(k, v)) in refs.iter().enumerate() {
                if v.len() >= 4096
                    && let Some(off) = pread.ptr_len_to_file_offset(v.as_ptr() as usize, v.len())
                {
                    large_jobs.push((off, idx, k.to_vec(), v.len()));
                } else {
                    slots[idx] = Some((k.to_vec(), v.to_vec()));
                }
            }
            if !large_jobs.is_empty() {
                large_jobs.sort_unstable_by_key(|&(off, _, _, _)| off);
                let chunk_size = (large_jobs.len() / 16).clamp(1, 4);
                let file = &pread.file;
                let completed: Vec<(u64, usize, usize, Vec<u8>, Option<Vec<u8>>)> = large_jobs
                    .par_chunks(chunk_size)
                    .flat_map_iter(|chunk| {
                        chunk.iter().map(|(off, idx, key, len)| {
                            let mut buf = vec![0u8; *len];
                            let val = if file.read_exact_at(&mut buf, *off).is_ok() {
                                Some(buf)
                            } else {
                                None
                            };
                            (*off, *len, *idx, key.clone(), val)
                        })
                    })
                    .collect();
                let mut evict_spans: Vec<(u64, usize)> = if copy_range_dontneed_enabled() {
                    Vec::with_capacity(completed.len())
                } else {
                    Vec::new()
                };
                for (off, len, idx, key, val_opt) in completed {
                    let val = match val_opt {
                        Some(buf) => {
                            if copy_range_dontneed_enabled() {
                                evict_spans.push((off, len));
                            }
                            buf
                        }
                        None => refs[idx].1.to_vec(),
                    };
                    slots[idx] = Some((key, val));
                }
                if !evict_spans.is_empty() {
                    // `completed` preserves `large_jobs` ascending offset order (Rayon `par_chunks`
                    // + `collect` is order-preserving).
                    evict_interior_pages_after_pread(file, &evict_spans);
                }
            }
            return Ok(slots.into_iter().map(|s| s.expect("slot filled")).collect());
        }

        let mut extents: Vec<(usize, usize)> = Vec::new();
        for &(_, v) in &refs {
            if v.len() >= 4096 {
                extents.push((v.as_ptr() as usize, v.len()));
            }
        }
        willneed_sorted_extents(&mut extents);
        if refs.len() <= 1 {
            return Ok(refs
                .into_iter()
                .map(|(k, v)| (k.to_vec(), v.to_vec()))
                .collect());
        }
        let mut order: Vec<usize> = (0..refs.len()).collect();
        order.sort_unstable_by_key(|&i| refs[i].1.as_ptr() as usize);
        let mut slots: Vec<Option<(Vec<u8>, Vec<u8>)>> = vec![None; refs.len()];
        for idx in order {
            let (k, v) = refs[idx];
            slots[idx] = Some((k.to_vec(), v.to_vec()));
        }
        Ok(slots.into_iter().map(|s| s.expect("slot filled")).collect())
    }
}

impl Tree for Heed3Tree {
    fn insert(&self, key: &[u8], value: &[u8]) -> Result<()> {
        let _guard = self.write_lock.lock();
        let _permit = self.txn_gate.enter();
        let mut wtxn = self.env.write_txn()?;
        self.db.put(&mut wtxn, key, value)?;
        wtxn.commit()?;
        Ok(())
    }

    fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>> {
        let _permit = self.txn_gate.enter();
        note_read_txn();
        let rtxn = self.env.read_txn()?;
        match self.db.get(&rtxn, key)? {
            Some(v) => {
                willneed_mmap_slice(v);
                Ok(Some(v.to_vec()))
            }
            None => Ok(None),
        }
    }

    fn get_many(&self, keys: &[&[u8]]) -> Result<Vec<Option<Vec<u8>>>> {
        let _permit = self.txn_gate.enter();
        let rtxn = self.env.read_txn()?;
        let mut refs: Vec<Option<&[u8]>> = Vec::with_capacity(keys.len());
        for key in keys {
            let v = self.db.get(&rtxn, key)?;
            if let Some(slice) = v {
                willneed_mmap_slice(slice);
            }
            refs.push(v);
        }
        Ok(refs.into_iter().map(|v| v.map(|s| s.to_vec())).collect())
    }

    fn get_many_no_cache(&self, keys: &[&[u8]]) -> Result<Vec<Option<Vec<u8>>>> {
        // LMDB has no block cache knob; single read txn is the efficient bulk path.
        self.get_many(keys)
    }

    fn remove(&self, key: &[u8]) -> Result<()> {
        let _guard = self.write_lock.lock();
        let _permit = self.txn_gate.enter();
        let mut wtxn = self.env.write_txn()?;
        self.db.delete(&mut wtxn, key)?;
        wtxn.commit()?;
        Ok(())
    }

    fn contains_key(&self, key: &[u8]) -> Result<bool> {
        let _permit = self.txn_gate.enter();
        let rtxn = self.env.read_txn()?;
        Ok(self.db.get(&rtxn, key)?.is_some())
    }

    fn clear(&self) -> Result<()> {
        let _guard = self.write_lock.lock();
        let _permit = self.txn_gate.enter();
        let mut wtxn = self.env.write_txn()?;
        self.db.clear(&mut wtxn)?;
        wtxn.commit()?;
        Ok(())
    }

    fn len(&self) -> Result<usize> {
        let _permit = self.txn_gate.enter();
        let rtxn = self.env.read_txn()?;
        Ok(self.db.len(&rtxn)? as usize)
    }

    fn iter(&self) -> Box<dyn Iterator<Item = Result<(Vec<u8>, Vec<u8>)>> + '_> {
        Box::new(Heed3TreeIter::new(
            Arc::clone(&self.env),
            Arc::clone(&self.txn_gate),
            self.db,
        ))
    }

    fn range(
        &self,
        start: &[u8],
        end_inclusive: &[u8],
    ) -> Box<dyn Iterator<Item = Result<(Vec<u8>, Vec<u8>)>> + '_> {
        use std::ops::Bound;
        let _permit = self.txn_gate.enter();
        let rtxn = match self.env.read_txn() {
            Ok(txn) => txn,
            Err(e) => {
                return Box::new(std::iter::once(Err(anyhow::anyhow!(
                    "heed3 range read txn: {e}"
                ))));
            }
        };
        let bounds = (Bound::Included(start), Bound::Included(end_inclusive));
        let items: Vec<_> = match self.db.range(&rtxn, &bounds) {
            Ok(iter) => iter
                .map(|item| {
                    item.map(|(k, v)| (k.to_vec(), v.to_vec()))
                        .map_err(|e| anyhow::anyhow!("heed3 range: {e}"))
                })
                .collect(),
            Err(e) => vec![Err(anyhow::anyhow!("heed3 range: {e}"))],
        };
        Box::new(items.into_iter())
    }

    fn range_keys_limit(
        &self,
        start: &[u8],
        end_inclusive: &[u8],
        limit: usize,
    ) -> Result<Vec<Vec<u8>>> {
        use std::ops::Bound;
        if limit == 0 {
            return Ok(Vec::new());
        }
        let _permit = self.txn_gate.enter();
        let rtxn = self
            .env
            .read_txn()
            .map_err(|e| anyhow::anyhow!("heed3 range_keys_limit read txn: {e}"))?;
        let bounds = (Bound::Included(start), Bound::Included(end_inclusive));
        let iter = self
            .db
            .range(&rtxn, &bounds)
            .map_err(|e| anyhow::anyhow!("heed3 range_keys_limit: {e}"))?;
        let mut keys = Vec::new();
        for item in iter.take(limit) {
            let (k, _) = item.map_err(|e| anyhow::anyhow!("heed3 range_keys_limit: {e}"))?;
            keys.push(k.to_vec());
        }
        Ok(keys)
    }

    fn batch(&self) -> Result<Box<dyn BatchWriter + '_>> {
        Ok(Box::new(Heed3BatchWriter {
            env: Arc::clone(&self.env),
            write_lock: Arc::clone(&self.write_lock),
            txn_gate: Arc::clone(&self.txn_gate),
            db: self.db,
            pending: Vec::new(),
        }))
    }

    fn bulk_load_sorted_kv(&self, sorted_kv: &[(Vec<u8>, Vec<u8>)]) -> Result<()> {
        if sorted_kv.is_empty() {
            return Ok(());
        }
        // One LMDB write txn per bulk_load call. Export chunks at 500k keys (~60 MB pairs) —
        // splitting at MAX_BATCH_OPS tripled commit overhead without RSS benefit on ckpt trees.
        // E4 APPEND is NOT used here: per-chunk key order is not globally monotonic.
        // Export merge path calls [`Heed3Tree::write_slice_batch_append`] after a k-way merge.
        let iter = sorted_kv
            .iter()
            .map(|(k, v)| (k.as_slice(), Some(v.as_slice())));
        self.write_slice_batch(iter)
            .context("heed3 bulk_load_sorted_kv write_slice_batch failed")?;
        Ok(())
    }

    fn flush_to_disk(&self) -> crate::storage::database::Result<()> {
        // In NOSYNC mode every commit skips fdatasync. force_sync flushes all
        // pending writes to disk so callers (watermark checkpoints, IBD teardown)
        // can trust durability.
        self.env
            .force_sync()
            .context("heed3 flush_to_disk force_sync failed")?;
        // After fdatasync, release LMDB mmap pages from RSS via madvise(MADV_DONTNEED).
        // fadvise alone is insufficient because it only marks pages as evictable in the
        // kernel's page cache — it cannot evict pages still reachable via a live mmap.
        // madvise on the mmap range directly drops physical backing from those virtual
        // pages; the next LMDB access re-faults them from disk (safe post-fdatasync).
        lmdb_madvise_dontneed(self.env.path());
        Ok(())
    }

    #[cfg(feature = "heed3")]
    fn as_heed3_tree(&self) -> Option<&super::heed3_impl::Heed3Tree> {
        Some(self)
    }
}

impl Heed3Tree {
    /// Zero-copy batch write for the IBD UTXO flush hot path.
    ///
    /// Accepts `(key: &[u8], value: Option<&[u8]>)` pairs and writes them directly into a single
    /// LMDB write transaction, bypassing the intermediate `Vec<(Vec<u8>, Option<Vec<u8>>)>`
    /// buffer that `BatchWriter::put` uses. At 200k ops/batch this eliminates ~50–100 MB of
    /// `to_vec()` copies and the corresponding heap allocations.
    ///
    /// Returns the number of operations committed.
    pub fn write_slice_batch<'a>(
        &self,
        ops: impl IntoIterator<Item = (&'a [u8], Option<&'a [u8]>)>,
    ) -> anyhow::Result<usize> {
        let _guard = self.write_lock.lock();
        let _permit = self.txn_gate.enter();
        let mut wtxn = self.env.write_txn()?;
        let mut count = 0usize;
        for (key, value_opt) in ops {
            match value_opt {
                Some(v) => {
                    self.db.put(&mut wtxn, key, v)?;
                }
                None => {
                    self.db.delete(&mut wtxn, key)?;
                }
            }
            count += 1;
        }
        if count > 0 {
            wtxn.commit()?;
        }
        Ok(count)
    }

    /// Insert pairs whose keys are absent. One write transaction, so a batch of
    /// missing undo rows does not open a read transaction per key. An existing
    /// value is left as it was.
    pub fn put_if_absent<'a>(
        &self,
        pairs: impl IntoIterator<Item = (&'a [u8], &'a [u8])>,
    ) -> Result<usize> {
        let _guard = self.write_lock.lock();
        let _permit = self.txn_gate.enter();
        let mut wtxn = self.env.write_txn()?;
        let mut written = 0usize;
        for (key, value) in pairs {
            if self.db.get(&wtxn, key)?.is_none() {
                self.db.put(&mut wtxn, key, value)?;
                written += 1;
            }
        }
        if written > 0 {
            wtxn.commit()?;
        }
        Ok(written)
    }

    /// One LMDB write transaction across three trees that share this environment.
    /// A failure drops the transaction, so none of the puts are stored.
    pub fn commit_three_puts(
        &self,
        first: &[(Vec<u8>, Vec<u8>)],
        second_tree: &Heed3Tree,
        second: &[(Vec<u8>, Vec<u8>)],
        third_tree: &Heed3Tree,
        third: &[(Vec<u8>, Vec<u8>)],
    ) -> anyhow::Result<()> {
        if !std::sync::Arc::ptr_eq(&self.env, &second_tree.env)
            || !std::sync::Arc::ptr_eq(&self.env, &third_tree.env)
        {
            anyhow::bail!("header trees are not one heed3 environment");
        }
        let _guard = self.write_lock.lock();
        let _permit = self.txn_gate.enter();
        let mut wtxn = self.env.write_txn()?;
        for (key, value) in first {
            self.db.put(&mut wtxn, key.as_slice(), value.as_slice())?;
        }
        #[cfg(test)]
        if ABORT_THREE_PUTS_BEFORE_COMMIT.with(|flag| flag.replace(false)) {
            anyhow::bail!("header batch aborted before commit");
        }
        for (key, value) in second {
            second_tree
                .db
                .put(&mut wtxn, key.as_slice(), value.as_slice())?;
        }
        for (key, value) in third {
            third_tree
                .db
                .put(&mut wtxn, key.as_slice(), value.as_slice())?;
        }
        wtxn.commit()?;
        Ok(())
    }

    /// Puts and deletes on trees that share this environment, in one write transaction.
    pub fn commit_shared(ops: &[SharedWrite<'_>]) -> anyhow::Result<()> {
        if ops.is_empty() {
            return Ok(());
        }
        let env = &ops[0].tree.env;
        for op in ops {
            if !std::sync::Arc::ptr_eq(env, &op.tree.env) {
                anyhow::bail!("heed3 trees are not one environment");
            }
        }
        let _guard = ops[0].tree.write_lock.lock();
        let _permit = ops[0].tree.txn_gate.enter();
        let mut wtxn = env.write_txn()?;
        for op in ops {
            match op.value {
                Some(value) => {
                    op.tree.db.put(&mut wtxn, op.key, value)?;
                }
                None => {
                    op.tree.db.delete(&mut wtxn, op.key)?;
                }
            }
        }
        wtxn.commit()?;
        Ok(())
    }

    /// Clear every tree in one write transaction. The trees must share this environment.
    pub fn clear_shared(trees: &[&Heed3Tree]) -> anyhow::Result<()> {
        if trees.is_empty() {
            return Ok(());
        }
        let env = &trees[0].env;
        for tree in trees {
            if !std::sync::Arc::ptr_eq(env, &tree.env) {
                anyhow::bail!("heed3 trees are not one environment");
            }
        }
        let _guard = trees[0].write_lock.lock();
        let _permit = trees[0].txn_gate.enter();
        let mut wtxn = env.write_txn()?;
        for tree in trees {
            tree.db.clear(&mut wtxn)?;
        }
        wtxn.commit()?;
        Ok(())
    }

    /// E4: bulk-load **globally** sorted keys with `MDB_APPEND` (empty / append-only DB).
    ///
    /// Keys must be strictly ascending vs any existing key in the DB. Used by checkpoint
    /// export after a k-way merge of per-chunk sorted runs — not by ordinary `bulk_load`.
    pub fn write_slice_batch_append<'a>(
        &self,
        ops: impl IntoIterator<Item = (&'a [u8], &'a [u8])>,
    ) -> anyhow::Result<usize> {
        let _guard = self.write_lock.lock();
        let _permit = self.txn_gate.enter();
        let mut wtxn = self.env.write_txn()?;
        let mut count = 0usize;
        for (key, value) in ops {
            self.db
                .put_with_flags(&mut wtxn, PutFlags::APPEND, key, value)
                .with_context(|| {
                    format!("heed3 MDB_APPEND put failed at op {count} (keys not globally sorted?)")
                })?;
            count += 1;
        }
        if count > 0 {
            wtxn.commit()?;
        }
        Ok(count)
    }

    /// E5: stream globally sorted pairs into one (or few) `MDB_APPEND` write txn(s).
    ///
    /// `commit_every == 0` → single commit after all puts (fastest; dirty-page peak higher).
    /// `commit_every == N` → commit every N puts (APPEND still valid across commits when
    /// keys remain globally increasing).
    ///
    /// `next` yields the next sorted `(key, value)` or `Ok(None)` at end.
    pub fn write_append_from_fn<F>(&self, commit_every: usize, mut next: F) -> anyhow::Result<usize>
    where
        F: FnMut() -> anyhow::Result<Option<(Vec<u8>, Vec<u8>)>>,
    {
        let _guard = self.write_lock.lock();
        let _permit = self.txn_gate.enter();
        let mut wtxn = self.env.write_txn()?;
        let mut count = 0usize;
        let mut since_commit = 0usize;
        while let Some((key, value)) = next()? {
            self.db
                .put_with_flags(&mut wtxn, PutFlags::APPEND, &key, &value)
                .with_context(|| {
                    format!(
                        "heed3 MDB_APPEND stream put failed at op {count} (keys not globally sorted?)"
                    )
                })?;
            count += 1;
            since_commit += 1;
            if commit_every > 0 && since_commit >= commit_every {
                wtxn.commit()?;
                wtxn = self.env.write_txn()?;
                since_commit = 0;
            }
        }
        if count > 0 && (commit_every == 0 || since_commit > 0) {
            wtxn.commit()?;
        }
        Ok(count)
    }

    /// The directory path of this LMDB environment (data.mdb lives here).
    pub fn env_path(&self) -> &Path {
        self.env.path()
    }

    /// fdatasync only — no madvise. Use for the DEL-phase sync in the del-backlog
    /// loop where the preceding ADD-phase `flush_disk()` already evicted pages.
    pub fn force_sync_only(&self) -> anyhow::Result<()> {
        self.env
            .force_sync()
            .context("heed3 force_sync_only failed")
    }
}

/// heed3 / LMDB for **module** KV (`open_module_db`): dynamic named sub-DBs on `open_tree`.
pub struct Heed3ModuleDatabase {
    env: Arc<HeedEnv>,
    write_lock: Arc<Mutex<()>>,
    txn_gate: Arc<MapTxnGate>,
    trees: Mutex<HashMap<String, ByteDb>>,
    data_path: PathBuf,
}

impl Heed3ModuleDatabase {
    pub fn new<P: AsRef<Path>>(
        data_dir: P,
        storage_config: Option<&crate::config::StorageConfig>,
    ) -> Result<Self> {
        let heed_cfg = storage_config.and_then(|s| s.heed3.as_ref());
        let map_size_mb: usize = std::env::var("BLVM_MODULE_HEED3_MAP_SIZE_MB")
            .ok()
            .and_then(|s| s.parse().ok())
            .or_else(|| heed_cfg.and_then(|c| c.map_size_mb))
            .unwrap_or(1024);

        let max_readers: u32 = std::env::var("BLVM_HEED3_MAX_READERS")
            .ok()
            .and_then(|s| s.parse().ok())
            .or_else(|| heed_cfg.and_then(|c| c.max_readers))
            .unwrap_or(128);

        let max_dbs: u32 = std::env::var("BLVM_MODULE_HEED3_MAX_DBS")
            .ok()
            .and_then(|s| s.parse().ok())
            .or_else(|| heed_cfg.and_then(|c| c.max_dbs))
            .unwrap_or(256);

        let data_path = data_dir.as_ref().join("heed3_module");
        std::fs::create_dir_all(&data_path)?;

        let map_size = map_size_mb.saturating_mul(1024).saturating_mul(1024);

        tracing::info!(
            "[HEED3_MODULE] opening LMDB at {:?} map_size={} MB max_readers={} max_dbs={}",
            data_path,
            map_size_mb,
            max_readers,
            max_dbs
        );

        let mut options = EnvOpenOptions::new().read_txn_without_tls();
        let env = unsafe {
            options
                .map_size(map_size)
                .max_readers(max_readers)
                .max_dbs(max_dbs)
                .open(&data_path)
                .context("heed3 module EnvOpenOptions::open failed")?
        };

        Ok(Self {
            env: Arc::new(env),
            write_lock: Arc::new(Mutex::new(())),
            txn_gate: MapTxnGate::new(),
            trees: Mutex::new(HashMap::new()),
            data_path,
        })
    }

    fn get_or_create_tree(&self, name: &str) -> Result<ByteDb> {
        if let Some(db) = self.trees.lock().get(name) {
            return Ok(*db);
        }
        let _guard = self.write_lock.lock();
        if let Some(db) = self.trees.lock().get(name) {
            return Ok(*db);
        }
        let _permit = self.txn_gate.enter();
        let mut wtxn = self.env.write_txn()?;
        let db = self
            .env
            .create_database(&mut wtxn, Some(name))
            .with_context(|| format!("heed3 module create_database({name}) failed"))?;
        wtxn.commit()?;
        self.trees.lock().insert(name.to_string(), db);
        Ok(db)
    }
}

impl Database for Heed3ModuleDatabase {
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }

    fn open_tree(&self, name: &str) -> Result<Box<dyn Tree>> {
        let db = self.get_or_create_tree(name)?;
        Ok(Box::new(Heed3Tree {
            env: Arc::clone(&self.env),
            write_lock: Arc::clone(&self.write_lock),
            txn_gate: Arc::clone(&self.txn_gate),
            db,
            name: name.to_string(),
            pread_cache: OnceLock::new(),
        }))
    }

    fn flush(&self) -> Result<()> {
        self.env
            .force_sync()
            .context("heed3 module force_sync failed")?;
        Ok(())
    }
}

struct Heed3BatchWriter {
    env: Arc<HeedEnv>,
    write_lock: Arc<Mutex<()>>,
    txn_gate: Arc<MapTxnGate>,
    db: ByteDb,
    pending: Vec<(Vec<u8>, Option<Vec<u8>>)>,
}

impl BatchWriter for Heed3BatchWriter {
    fn put(&mut self, key: &[u8], value: &[u8]) {
        self.pending.push((key.to_vec(), Some(value.to_vec())));
    }

    fn delete(&mut self, key: &[u8]) {
        self.pending.push((key.to_vec(), None));
    }

    fn commit(self: Box<Self>) -> Result<()> {
        if self.pending.is_empty() {
            return Ok(());
        }
        let _guard = self.write_lock.lock();
        let _permit = self.txn_gate.enter();
        let mut wtxn = self.env.write_txn()?;
        for (key, value) in self.pending {
            match value {
                Some(v) => {
                    self.db.put(&mut wtxn, key.as_slice(), v.as_slice())?;
                }
                None => {
                    self.db.delete(&mut wtxn, key.as_slice())?;
                }
            }
        }
        wtxn.commit()?;
        Ok(())
    }

    fn commit_no_wal(self: Box<Self>) -> Result<()> {
        // LMDB has no separate WAL; commit is already durable on sync policy.
        self.commit()
    }

    fn len(&self) -> usize {
        self.pending.len()
    }
}

#[cfg(test)]
mod map_size_tests {
    use super::{
        disk_based_map_size_mb, disk_free_mb_for_path, explicit_map_size_mb,
        live_map_resize_needed, map_size_mb_for_existing_file,
    };

    #[test]
    fn missing_path_uses_an_existing_parent() {
        let parent = std::env::temp_dir();
        let missing = parent.join("blvm-heed3-missing-map-dir");
        let parent_free = disk_free_mb_for_path(Some(&parent));
        let missing_free = disk_free_mb_for_path(Some(&missing));
        assert!(parent_free > 0);
        assert_eq!(missing_free, parent_free);
    }

    #[test]
    fn failed_disk_probe_uses_the_48gib_floor() {
        assert_eq!(disk_based_map_size_mb(0), 48 * 1024);
        assert_eq!(disk_based_map_size_mb(1), 48 * 1024);
    }

    #[test]
    fn map_size_bumps_for_near_full_1tib_file() {
        // Live soak: file ~984652 MB at open with 1 TiB cap — need file+128GiB.
        let file_mb = 984_652usize;
        let free_mb = 300_000u64; // would clamp to ~205 GiB from free alone
        let got = map_size_mb_for_existing_file(file_mb, free_mb);
        assert!(
            got >= file_mb + 128 * 1024,
            "got {got} MB, need ≥{} MB",
            file_mb + 128 * 1024
        );
        assert!(got <= 4 * 1024 * 1024);
    }

    #[test]
    fn map_size_cap_is_4tib() {
        let got = map_size_mb_for_existing_file(3 * 1024 * 1024, 10_000_000);
        assert_eq!(got, 4 * 1024 * 1024);
    }

    #[test]
    fn explicit_map_stays_requested_until_the_file_is_larger() {
        let empty = std::env::temp_dir().join(format!("blvm-explicit-map-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&empty);
        std::fs::create_dir_all(&empty).unwrap();
        assert_eq!(explicit_map_size_mb(1, Some(&empty)), 1);

        let dir = empty.join("with-file");
        std::fs::create_dir_all(dir.join("heed3")).unwrap();
        let file = std::fs::File::create(dir.join("heed3").join("data.mdb")).unwrap();
        file.set_len(4 * 1024 * 1024).unwrap();
        assert_eq!(explicit_map_size_mb(1, Some(&dir)), 4);
        let _ = std::fs::remove_dir_all(&empty);
    }

    #[test]
    fn live_resize_skips_when_another_copy_of_the_file_fits() {
        // 2026-11-19 bounds crash: free map 131051 MB, file 71841 MB.
        assert!(!live_map_resize_needed(202_892, 71_841));
        assert!(!live_map_resize_needed(123_973, 50_382));
        assert!(!live_map_resize_needed(181_454, 61_406));
        assert!(!live_map_resize_needed(192_478, 71_820));
        assert!(!live_map_resize_needed(128 * 1024, 0));
    }

    #[test]
    fn live_resize_runs_when_the_file_fills_the_map() {
        // 2026-07-13: map 1 TiB, file 99.998% full.
        let map_mb = 1024 * 1024;
        assert!(live_map_resize_needed(map_mb, map_mb - 20));
        assert!(live_map_resize_needed(100, 60));
    }
}

#[cfg(test)]
mod map_txn_gate_tests {
    use super::MapTxnGate;
    use parking_lot::Mutex;
    use std::sync::Arc;
    use std::sync::mpsc;
    use std::time::Duration;

    #[test]
    fn resize_waits_until_the_read_permit_drops() {
        let gate = MapTxnGate::new();
        let write = Mutex::new(());
        let permit = gate.enter();
        let (started_tx, started_rx) = mpsc::channel();
        let gate2 = Arc::clone(&gate);
        let worker = std::thread::spawn(move || {
            gate2
                .exclusive(&write, || {
                    started_tx.send(()).unwrap();
                    Ok(())
                })
                .unwrap();
        });
        assert!(
            started_rx.recv_timeout(Duration::from_millis(200)).is_err(),
            "resize ran while a read permit was held"
        );
        drop(permit);
        started_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        worker.join().unwrap();
    }

    #[test]
    fn resize_blocks_a_new_reader_until_it_finishes() {
        let gate = MapTxnGate::new();
        let write = Mutex::new(());
        let (inside_tx, inside_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let gate2 = Arc::clone(&gate);
        let resizer = std::thread::spawn(move || {
            gate2
                .exclusive(&write, || {
                    inside_tx.send(()).unwrap();
                    release_rx.recv().unwrap();
                    Ok(())
                })
                .unwrap();
        });
        inside_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        let (entered_tx, entered_rx) = mpsc::channel();
        let gate3 = Arc::clone(&gate);
        let reader = std::thread::spawn(move || {
            let _permit = gate3.enter();
            entered_tx.send(()).unwrap();
        });
        assert!(
            entered_rx.recv_timeout(Duration::from_millis(200)).is_err(),
            "a reader entered during resize"
        );
        release_tx.send(()).unwrap();
        entered_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        resizer.join().unwrap();
        reader.join().unwrap();
    }

    #[test]
    fn coalesce_sorted_extents_merges_small_gaps_and_respects_max_span() {
        const PAGE: usize = 4096;
        // Three extents: [16K..24K], [40K..48K] (16K gap -> merge), [512K..520K] (464K gap -> split).
        let input = [
            (4 * PAGE + 123, 2 * PAGE),
            (10 * PAGE, 2 * PAGE),
            (128 * PAGE, 2 * PAGE),
        ];
        let merged = super::coalesce_sorted_extents(&input, 64 * 1024, 1024 * 1024);
        assert_eq!(
            merged,
            vec![(4 * PAGE, 12 * PAGE), (128 * PAGE, 130 * PAGE)],
            "nearby extents within max_gap should coalesce while distant extents split"
        );

        // Max span cap stops coalescing once merged length would exceed max_span.
        let capped = super::coalesce_sorted_extents(&input, 64 * 1024, 6 * PAGE);
        assert_eq!(
            capped,
            vec![
                (4 * PAGE, 7 * PAGE),
                (10 * PAGE, 12 * PAGE),
                (128 * PAGE, 130 * PAGE),
            ],
            "extents should not coalesce past max_span"
        );
    }

    #[test]
    fn copy_key_range_preserves_key_order_and_willneed_scans_both_trees() {
        use crate::storage::database::Database;
        let dir = tempfile::tempdir().unwrap();
        let db = super::Heed3Database::new_for_ibd_with_map_size_mb(dir.path(), None, 16).unwrap();
        let t1 = db.open_tree("blocks").unwrap();
        let t2 = db.open_tree("witnesses").unwrap();
        let h1 = t1.as_heed3_tree().unwrap();
        let h2 = t2.as_heed3_tree().unwrap();

        // Insert out-of-height order with >= 4 KiB values so physical mmap order differs from key order.
        for &h in &[5u64, 1, 4, 2, 3] {
            let mut key = Vec::with_capacity(40);
            key.extend_from_slice(&h.to_be_bytes());
            key.extend_from_slice(&[h as u8; 32]);
            let val = vec![h as u8; 8192];
            t1.insert(&key, &val).unwrap();
            t2.insert(&key, &vec![(h + 10) as u8; 4096]).unwrap();
        }

        let start = 1u64.to_be_bytes();
        let end = 6u64.to_be_bytes();
        let advised = h1
            .willneed_key_ranges_sorted(Some(h2), &start, &end)
            .unwrap();
        assert_eq!(
            advised, 10,
            "both blocks and witnesses large values advised"
        );

        let rows = h1.copy_key_range(&start, &end).unwrap();
        assert_eq!(rows.len(), 5);
        for (idx, (k, v)) in rows.iter().enumerate() {
            let expected_h = (idx + 1) as u64;
            assert_eq!(&k[..8], &expected_h.to_be_bytes());
            assert_eq!(v.len(), 8192);
            assert!(v.iter().all(|&b| b == expected_h as u8));
        }

        // Byte-bounded wave stops early and returns the last advised height.
        let (bounded_count, last_h) = h1
            .willneed_key_ranges_sorted_bounded(Some(h2), &start, &end, 16_384)
            .unwrap();
        assert_eq!(last_h, Some(2), "2 * 8192 == 16384 stops after height 2");
        assert_eq!(
            bounded_count, 4,
            "2 blocks + 2 matching witness rows advised"
        );
    }

    #[test]
    fn parse_proc_maps_vmas_for_path_filters_exact_readable_mappings() {
        let sample = "\
7f0000000000-7f0001000000 r--s 00000000 fe:01 12345 /tmp/test dir/heed3/data.mdb\n\
7f0002000000-7f0003000000 ---s 00001000 fe:01 12345 /tmp/test dir/heed3/data.mdb\n\
7f0004000000-7f0005000000 r--s 00200000 fe:01 12345 /tmp/test dir/heed3/data.mdb\n\
7f0006000000-7f0007000000 r--s 00000000 fe:01 99999 /tmp/test dir/heed3/data.mdb (deleted)\n\
7f0008000000-7f0009000000 r--s 00000000 fe:01 54321 /tmp/other/heed3/data.mdb\n";
        let vmas = super::parse_proc_maps_vmas_for_path(
            std::io::Cursor::new(sample.as_bytes()),
            "/tmp/test dir/heed3/data.mdb",
        );
        assert_eq!(
            vmas,
            vec![
                (0x7f0000000000usize, 0x7f0001000000usize, 0x0u64),
                (0x7f0004000000usize, 0x7f0005000000usize, 0x200000u64),
            ]
        );
    }

    #[test]
    fn copy_key_range_pread_matches_small_and_large_values_in_key_order() {
        use crate::storage::database::Database;
        let dir = tempfile::tempdir().unwrap();
        let db = super::Heed3Database::new_for_ibd_with_map_size_mb(dir.path(), None, 32).unwrap();
        let tree = db.open_tree("blocks").unwrap();
        let htree = tree.as_heed3_tree().unwrap();

        // Insert 24 heights out of order with mixed small (<4 KiB) and large (up to 256 KiB)
        // non-uniform payloads so any offset or ordering bug immediately fails byte comparison.
        let mut expected: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();
        let heights: Vec<u64> = (1..=24).rev().collect();
        for &h in &heights {
            let mut key = Vec::with_capacity(40);
            key.extend_from_slice(&h.to_be_bytes());
            key.extend_from_slice(&[(h as u8).wrapping_mul(7); 32]);
            let len = if h % 3 == 0 {
                512 + (h as usize) * 13
            } else if h % 2 == 0 {
                262_144 + (h as usize) * 37
            } else {
                12_288 + (h as usize) * 19
            };
            let val: Vec<u8> = (0..len)
                .map(|i| ((i as u64).wrapping_mul(31).wrapping_add(h * 17) & 0xff) as u8)
                .collect();
            tree.insert(&key, &val).unwrap();
            expected.push((key, val));
        }
        expected.sort_by(|a, b| a.0.cmp(&b.0));

        #[cfg(target_os = "linux")]
        assert!(
            htree.pread_handle().is_some(),
            "Linux heed3 tree should open DataMdbPread handle"
        );

        let start = 1u64.to_be_bytes();
        let end = 25u64.to_be_bytes();
        let rows = htree.copy_key_range(&start, &end).unwrap();
        assert_eq!(rows.len(), expected.len());
        for (got, exp) in rows.iter().zip(expected.iter()) {
            assert_eq!(got.0, exp.0, "key order mismatch");
            assert_eq!(got.1.len(), exp.1.len(), "value length mismatch");
            assert_eq!(got.1, exp.1, "value bytes mismatch");
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn interior_page_span_skips_partial_edge_pages_and_handles_small_values() {
        // LMDB overflow page starts at page + 16 (16-byte MDB_page header).
        // For a 1 MiB value at offset 4096 + 16, skip leading page (4096..8192) and partial tail.
        assert_eq!(
            super::interior_page_span(4096 + 16, 1_000_000, 4096),
            Some((8192, (4096 + 16 + 1_000_000) / 4096 * 4096 - 8192))
        );
        // Exact page-aligned span keeps every full page.
        assert_eq!(
            super::interior_page_span(8192, 16_384, 4096),
            Some((8192, 16_384))
        );
        // Value spanning < 1 full interior page returns None (never evicts shared pages).
        assert_eq!(super::interior_page_span(4096 + 16, 4096, 4096), None);
        assert_eq!(super::interior_page_span(4096 + 16, 8000, 4096), None);
        // Overflow safety near u64::MAX.
        assert_eq!(super::interior_page_span(u64::MAX - 10, 100, 4096), None);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn copy_key_range_dontneed_evicts_interior_overflow_pages_from_page_cache() {
        use crate::storage::database::Database;
        use std::ffi::CString;
        use std::os::fd::AsRawFd;
        use std::os::unix::ffi::OsStrExt;

        let dir = tempfile::tempdir().unwrap();
        // Match production `nosync=false` so committed overflow pages are clean on disk and
        // immediately evictable by `POSIX_FADV_DONTNEED`.
        let db = super::Heed3Database::new_inner(dir.path(), None, false, Some(32)).unwrap();
        let tree = db.open_tree("blocks").unwrap();
        let htree = tree.as_heed3_tree().unwrap();

        let key_evict = 1u64.to_be_bytes();
        let key_keep = 2u64.to_be_bytes();
        let val_evict: Vec<u8> = (0..524_288).map(|i| ((i * 13 + 7) & 0xff) as u8).collect();
        let val_keep: Vec<u8> = (0..524_288).map(|i| ((i * 29 + 3) & 0xff) as u8).collect();
        tree.insert(&key_evict, &val_evict).unwrap();
        tree.insert(&key_keep, &val_keep).unwrap();

        // Read the file offset of both values via a read txn without dereferencing their payload
        // bytes (so we don't fault PTEs into LMDB's mmap).
        let pread = htree.pread_handle().expect("DataMdbPread on Linux");
        let (off_evict, off_keep) = {
            let rtxn = htree.env.read_txn().unwrap();
            let v1 = htree.db.get(&rtxn, &key_evict).unwrap().unwrap();
            let v2 = htree.db.get(&rtxn, &key_keep).unwrap().unwrap();
            (
                pread
                    .ptr_len_to_file_offset(v1.as_ptr() as usize, v1.len())
                    .unwrap(),
                pread
                    .ptr_len_to_file_offset(v2.as_ptr() as usize, v2.len())
                    .unwrap(),
            )
        };

        // Consuming key 1 via `copy_key_range` must return exact bytes AND evict its interior pages.
        let rows = htree
            .copy_key_range(&1u64.to_be_bytes(), &2u64.to_be_bytes())
            .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].1, val_evict);

        // On `tmpfs` (e.g. Arch `/tmp`), pages are RAM-backed and `POSIX_FADV_DONTNEED` cannot
        // evict them; only assert `mincore` residency on disk-backed filesystems.
        let is_tmpfs = {
            let cpath = CString::new(dir.path().as_os_str().as_bytes()).unwrap();
            let mut st: libc::statfs = unsafe { std::mem::zeroed() };
            let rc = unsafe { libc::statfs(cpath.as_ptr(), &mut st) };
            rc == 0 && (st.f_type as i64) == (libc::TMPFS_MAGIC as i64)
        };
        if is_tmpfs {
            return;
        }

        let page_size = super::os_page_size() as usize;
        let count_resident = |off: u64, len: usize| -> (usize, usize) {
            let (ps, plen) = super::interior_page_span(off, len, page_size as u64).unwrap();
            let npages = (plen as usize) / page_size;
            let map = unsafe {
                libc::mmap(
                    std::ptr::null_mut(),
                    plen as usize,
                    libc::PROT_READ,
                    libc::MAP_SHARED,
                    pread.file.as_raw_fd(),
                    ps as libc::off_t,
                )
            };
            assert_ne!(map, libc::MAP_FAILED);
            let mut vec = vec![0u8; npages];
            let rc = unsafe { libc::mincore(map, plen as usize, vec.as_mut_ptr()) };
            unsafe { libc::munmap(map, plen as usize) };
            assert_eq!(rc, 0, "mincore failed");
            let res = vec.iter().filter(|&&b| (b & 1) != 0).count();
            (res, npages)
        };

        let (evicted_res, evicted_total) = count_resident(off_evict, val_evict.len());
        let (kept_res, kept_total) = count_resident(off_keep, val_keep.len());
        assert!(evicted_total >= 64, "expected >=64 interior pages");
        // On Linux 6.x/7.x, the leading/trailing partial edge pages may belong to a 64 KiB
        // (16-page) large folio, leaving up to 15 pages at each boundary resident while every
        // interior folio is evicted (`127 -> 15` on ext4 for a 512 KiB overflow value).
        assert!(
            evicted_res * 4 <= evicted_total,
            "copy_key_range POSIX_FADV_DONTNEED must evict >=75% of consumed overflow pages (still resident: {evicted_res}/{evicted_total})"
        );
        assert_eq!(
            kept_res, kept_total,
            "unconsumed sibling overflow value must stay resident in page cache ({kept_res}/{kept_total})"
        );
    }
}
