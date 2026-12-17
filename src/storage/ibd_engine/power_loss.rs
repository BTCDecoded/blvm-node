//! Power-loss simulation hooks for the IBD commit protocol (Item 7).
//!
//! Tracks the last `fdatasync`/`fsync`-confirmed length of every file written by
//! the commit protocol (`utxo_table.bin`, `seg_*.bin`, `.commit_wal`,
//! `.commit_undo`, `.commit_a`, `.commit_b`, and `*.tmp`) so integration tests
//! can simulate OS crash / power loss (losing unsynced page-cache bytes) at any
//! protocol step.
//!
//! Zero runtime cost when inactive: every hook checks `ACTIVE_SCOPES` (a single
//! relaxed atomic load) and returns immediately when no test scope is registered.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicUsize, Ordering};

use parking_lot::Mutex;

static ACTIVE_SCOPES: AtomicUsize = AtomicUsize::new(0);
static REGISTRY: OnceLock<Mutex<Vec<ScopeState>>> = OnceLock::new();

fn registry() -> &'static Mutex<Vec<ScopeState>> {
    REGISTRY.get_or_init(|| Mutex::new(Vec::new()))
}

/// Named protocol crash points inside `seal_commit` and surrounding storage writes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum CrashPoint {
    /// Before `.commit_wal` is flushed and fsynced in `seal_commit`.
    BeforeWalSync,
    /// After `.commit_wal` is fsynced, before `utxo_table.bin` is synced.
    AfterWalBeforeTableSync,
    /// After `utxo_table.bin` is synced, before `.commit_undo` is appended/synced.
    AfterTableBeforeUndoSync,
    /// After `.commit_undo` is appended/synced, before live `seg_*.bin` files are synced.
    AfterUndoBeforeSegSync,
    /// After live `seg_*.bin` files and `seg_dir` are fsynced, before `publish_slot`.
    AfterSegSyncBeforeSlotPublish,
    /// Inside `publish_slot`: after writing `.tmp` (partial/torn bytes), before `rename`.
    MidSlotWriteTorn,
    /// Inside `publish_slot`: after `rename`, before `fsync_dir`.
    AfterSlotRenameBeforeDirSync,
    /// Harness-level: after appending flat block/undo bytes without syncing, before LMDB commit.
    AfterFlatAppendBeforeLmdb,
    /// Harness-level: after syncing flat block/undo and committing LMDB, before `seal_commit`.
    AfterFlatSyncBeforeSeal,
    /// Harness-level: after `seal_commit` succeeds and uncommitted trailing blocks are appended.
    AfterSealWithUncommittedTail,
    /// Harness-level: after disk spill + compaction, before the next `seal_commit`.
    MidCompactionBeforeSeal,
    /// Harness-level: after disk compaction, crashing inside `seal_commit` before `publish_slot`.
    AfterCompactionBeforeSlotPublish,
    /// Harness-level: power loss before the very first `seal_commit` (with unsealed spill/table/WAL).
    BeforeFirstSeal,
    /// Harness-level: corrupt/truncated flat undo triggering open-time `demote_winner()`.
    BadFlatUndoDemoteWinner,
}

impl CrashPoint {
    pub const ALL: [Self; 14] = [
        Self::BeforeWalSync,
        Self::AfterWalBeforeTableSync,
        Self::AfterTableBeforeUndoSync,
        Self::AfterUndoBeforeSegSync,
        Self::AfterSegSyncBeforeSlotPublish,
        Self::MidSlotWriteTorn,
        Self::AfterSlotRenameBeforeDirSync,
        Self::AfterFlatAppendBeforeLmdb,
        Self::AfterFlatSyncBeforeSeal,
        Self::AfterSealWithUncommittedTail,
        Self::MidCompactionBeforeSeal,
        Self::AfterCompactionBeforeSlotPublish,
        Self::BeforeFirstSeal,
        Self::BadFlatUndoDemoteWinner,
    ];
}

/// Summary of what `simulate_power_loss` truncated or removed.
#[derive(Debug, Default, Clone)]
pub struct PowerLossReport {
    pub files_truncated: usize,
    pub bytes_lost: u64,
    pub tmp_files_removed: usize,
    pub torn_slots_written: usize,
}

struct ScopeState {
    id: usize,
    root: PathBuf,
    synced_lens: HashMap<PathBuf, u64>,
    armed_crash: Option<CrashPoint>,
    skip_segment_sync: bool,
}

static NEXT_SCOPE_ID: AtomicUsize = AtomicUsize::new(1);

/// RAII scope tracking every `fdatasync`/`fsync` under `root`.
pub struct PowerLossScope {
    id: usize,
    root: PathBuf,
}

impl PowerLossScope {
    pub fn attach(root: impl AsRef<Path>) -> Self {
        let root = root.as_ref().to_path_buf();
        let id = NEXT_SCOPE_ID.fetch_add(1, Ordering::Relaxed);
        let mut synced_lens = HashMap::new();
        // Seed any pre-existing durable files under `root` (e.g., reopening after a prior crash).
        seed_existing_files(&root, &mut synced_lens);
        {
            let mut reg = registry().lock();
            reg.push(ScopeState {
                id,
                root: root.clone(),
                synced_lens,
                armed_crash: None,
                skip_segment_sync: false,
            });
            ACTIVE_SCOPES.fetch_add(1, Ordering::Release);
        }
        Self { id, root }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Arm a one-shot simulated power loss at `point` inside the commit protocol.
    pub fn arm_crash(&self, point: CrashPoint) {
        let mut reg = registry().lock();
        if let Some(s) = reg.iter_mut().find(|s| s.id == self.id) {
            s.armed_crash = Some(point);
        }
    }

    /// Clear any still-armed crash point.
    pub fn disarm_crash(&self) {
        let mut reg = registry().lock();
        if let Some(s) = reg.iter_mut().find(|s| s.id == self.id) {
            s.armed_crash = None;
        }
    }

    /// Fault-injection switch for negative regression testing ONLY: when enabled,
    /// `DiskSegment::ensure_synced()` omits `sync_data()`, proving the power-loss
    /// harness genuinely catches unsynced segments referenced by a commit slot.
    pub fn set_skip_segment_sync_for_negative_test(&self, skip: bool) {
        let mut reg = registry().lock();
        if let Some(s) = reg.iter_mut().find(|s| s.id == self.id) {
            s.skip_segment_sync = skip;
        }
    }

    /// Re-seed tracked synced lengths from the current durable on-disk state after recovery.
    pub fn resync_after_recovery(&self) {
        let mut reg = registry().lock();
        if let Some(s) = reg.iter_mut().find(|s| s.id == self.id) {
            s.synced_lens.clear();
            seed_existing_files(&s.root, &mut s.synced_lens);
        }
    }

    /// Simulate an OS power loss across all commit-protocol files under `self.root`:
    /// every engine file whose current length exceeds its last `fdatasync`ed length
    /// is truncated back to that synced length, and unsynced `.tmp` files are removed.
    pub fn simulate_power_loss(&self) -> anyhow::Result<PowerLossReport> {
        let synced_snapshot = {
            let mut reg = registry().lock();
            let Some(s) = reg.iter_mut().find(|s| s.id == self.id) else {
                return Ok(PowerLossReport::default());
            };
            s.armed_crash = None;
            s.synced_lens.clone()
        };

        let mut report = PowerLossReport::default();
        let mut files = Vec::new();
        collect_engine_files(&self.root, &mut files);

        for path in files {
            let fname = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if fname.ends_with(".tmp") {
                if std::fs::remove_file(&path).is_ok() {
                    report.tmp_files_removed += 1;
                }
                continue;
            }
            let Ok(meta) = std::fs::metadata(&path) else {
                continue;
            };
            if !meta.is_file() {
                continue;
            }
            let cur_len = meta.len();
            let synced_len = synced_snapshot.get(&path).copied().unwrap_or(0);
            if cur_len > synced_len {
                let f = std::fs::OpenOptions::new().write(true).open(&path)?;
                f.set_len(synced_len)?;
                report.files_truncated += 1;
                report.bytes_lost += cur_len - synced_len;
            }
        }
        Ok(report)
    }
}

impl Drop for PowerLossScope {
    fn drop(&mut self) {
        let mut reg = registry().lock();
        let before = reg.len();
        reg.retain(|s| s.id != self.id);
        let removed = before.saturating_sub(reg.len());
        if removed > 0 {
            ACTIVE_SCOPES.fetch_sub(removed, Ordering::Release);
        }
    }
}

#[inline(always)]
fn has_active_scopes() -> bool {
    ACTIVE_SCOPES.load(Ordering::Relaxed) > 0
}

/// Record that `path` has been durably synced through `synced_len` bytes.
#[inline]
pub fn record_sync(path: &Path, synced_len: u64) {
    if !has_active_scopes() {
        return;
    }
    let mut reg = registry().lock();
    for s in reg.iter_mut() {
        if path.starts_with(&s.root) {
            s.synced_lens.insert(path.to_path_buf(), synced_len);
        }
    }
}

/// Record that `dst` became durably linked (via `rename` + `fsync_dir`) with `len` bytes.
#[inline]
pub fn record_durable_rename(src: &Path, dst: &Path, len: u64) {
    if !has_active_scopes() {
        return;
    }
    let mut reg = registry().lock();
    for s in reg.iter_mut() {
        if dst.starts_with(&s.root) {
            s.synced_lens.remove(src);
            s.synced_lens.insert(dst.to_path_buf(), len);
        }
    }
}

/// Record that `path` was durably unlinked (after `fsync_dir`).
#[inline]
pub fn record_durable_unlink(path: &Path) {
    if !has_active_scopes() {
        return;
    }
    let mut reg = registry().lock();
    for s in reg.iter_mut() {
        if path.starts_with(&s.root) {
            s.synced_lens.remove(path);
        }
    }
}

/// Returns `true` ONLY when a negative regression test intentionally disabled segment fsync.
#[inline]
pub fn should_skip_segment_sync(path: &Path) -> bool {
    if !has_active_scopes() {
        return false;
    }
    let reg = registry().lock();
    reg.iter()
        .any(|s| s.skip_segment_sync && path.starts_with(&s.root))
}

/// Check whether `point` is armed for any active scope covering `path`.
/// If armed, consumes the trigger and returns an injected power-loss error.
#[inline]
pub fn maybe_inject_crash(path: &Path, point: CrashPoint) -> anyhow::Result<()> {
    if !has_active_scopes() {
        return Ok(());
    }
    let mut reg = registry().lock();
    for s in reg.iter_mut() {
        if path.starts_with(&s.root) && s.armed_crash == Some(point) {
            s.armed_crash = None;
            anyhow::bail!("simulated power loss at {:?}", point);
        }
    }
    Ok(())
}

/// Check whether a `CrashPoint` is currently armed without consuming it.
#[inline]
pub fn is_crash_armed(path: &Path, point: CrashPoint) -> bool {
    if !has_active_scopes() {
        return false;
    }
    let reg = registry().lock();
    reg.iter()
        .any(|s| path.starts_with(&s.root) && s.armed_crash == Some(point))
}

fn is_engine_tracked_file(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    name == "utxo_table.bin"
        || name.ends_with(".commit_wal")
        || name.ends_with(".commit_undo")
        || name.ends_with(".commit_a")
        || name.ends_with(".commit_b")
        || (name.starts_with("seg_") && name.ends_with(".bin"))
        || name.ends_with(".tmp")
}

fn collect_engine_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.filter_map(Result::ok) {
        let p = entry.path();
        if p.is_dir() {
            let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
            // Skip LMDB (`heed3`) and flat block files (`blocks`, handled by Item 1's hook).
            if name == "heed3" || name == "blocks" {
                continue;
            }
            collect_engine_files(&p, out);
        } else if is_engine_tracked_file(&p) {
            out.push(p);
        }
    }
}

fn seed_existing_files(root: &Path, map: &mut HashMap<PathBuf, u64>) {
    let mut files = Vec::new();
    collect_engine_files(root, &mut files);
    for p in files {
        if let Ok(meta) = std::fs::metadata(&p)
            && meta.is_file()
        {
            map.insert(p, meta.len());
        }
    }
}
