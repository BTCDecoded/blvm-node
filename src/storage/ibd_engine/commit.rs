//! Commit slots for the UTXO engine.
//!
//! Formal specification & exhaustive BFS model check: `docs/models/COMMIT_SLOT_PROTOCOL.md`
//! (`tests/formal_models.rs`).
//!
//! A directory with a readable commit file is the coin tip. The sidecar, the
//! heed watermark, and the export height are not. A directory with no commit
//! file keeps the old resume path.

use std::fs::{File, OpenOptions};
use std::io::{BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::thread::{self, JoinHandle};

use sha2::{Digest, Sha256};

use super::types::OutputKV;

pub const MAGIC: &[u8; 8] = b"BLVMC001";
/// Commit slot with no MuHash running state and no per-segment lengths.
pub const VERSION: u32 = 2;
/// Commit slot that appends a MuHash3072 running state after the segment list.
pub const VERSION_MUHASH: u32 = 3;
/// Commit slot that stores each segment's byte length. A MuHash may follow.
pub const VERSION_SEG_LEN: u32 = 4;
pub const RECORD_SIZE: usize = 56;

const HEADER_LEN: usize = 92;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommitRecord {
    pub generation: u64,
    pub height: i32,
    pub tip_hash: [u8; 32],
    pub table_len: u64,
    pub wal_start: u64,
    pub wal_len: u64,
    pub undo_len: u64,
    pub segments: Vec<String>,
}

/// Commit slot including the fields that are not part of the public struct.
///
/// `segment_lens` and `muhash` stay crate-private so adding them is not a
/// breaking change to [`CommitRecord`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CommitSlot {
    pub generation: u64,
    pub height: i32,
    pub tip_hash: [u8; 32],
    pub table_len: u64,
    pub wal_start: u64,
    pub wal_len: u64,
    pub undo_len: u64,
    pub segments: Vec<String>,
    /// Empty when the slot is v2 or v3 and lengths were not stored.
    pub segment_lens: Vec<u64>,
    pub muhash: Option<Vec<u8>>,
}

impl CommitSlot {
    pub(crate) fn into_record(self) -> CommitRecord {
        CommitRecord {
            generation: self.generation,
            height: self.height,
            tip_hash: self.tip_hash,
            table_len: self.table_len,
            wal_start: self.wal_start,
            wal_len: self.wal_len,
            undo_len: self.undo_len,
            segments: self.segments,
        }
    }

    fn from_record(rec: CommitRecord) -> Self {
        Self {
            generation: rec.generation,
            height: rec.height,
            tip_hash: rec.tip_hash,
            table_len: rec.table_len,
            wal_start: rec.wal_start,
            wal_len: rec.wal_len,
            undo_len: rec.undo_len,
            segments: rec.segments,
            segment_lens: Vec::new(),
            muhash: None,
        }
    }
}

pub(crate) enum SlotLoad {
    Absent,
    Record(CommitSlot),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Preimage {
    pub table_len: u64,
    pub wal_len: u64,
    pub undo_len: u64,
}

#[derive(Debug)]
pub enum LoadCommit {
    Absent,
    Record(CommitRecord),
}

fn beside(table: &Path, suffix: &str) -> PathBuf {
    let mut p = table.as_os_str().to_owned();
    p.push(suffix);
    PathBuf::from(p)
}

fn commit_paths(table: &Path) -> (PathBuf, PathBuf) {
    (beside(table, ".commit_a"), beside(table, ".commit_b"))
}

pub fn wal_path(table: &Path) -> PathBuf {
    beside(table, ".commit_wal")
}

pub fn undo_path(table: &Path) -> PathBuf {
    beside(table, ".commit_undo")
}

fn parent_dir(table: &Path) -> &Path {
    table
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
}

pub fn engine_dir(table_path: &Path) -> Option<&Path> {
    table_path.parent().filter(|p| !p.as_os_str().is_empty())
}

fn encode(rec: &CommitSlot) -> Vec<u8> {
    let with_lens = !rec.segment_lens.is_empty() && rec.segment_lens.len() == rec.segments.len();
    let version = if with_lens {
        VERSION_SEG_LEN
    } else if rec.muhash.is_some() {
        VERSION_MUHASH
    } else {
        VERSION
    };
    let mut body = Vec::with_capacity(HEADER_LEN + 32);
    body.extend_from_slice(MAGIC);
    body.extend_from_slice(&version.to_le_bytes());
    body.extend_from_slice(&rec.generation.to_le_bytes());
    body.extend_from_slice(&rec.height.to_le_bytes());
    body.extend_from_slice(&rec.tip_hash);
    body.extend_from_slice(&rec.table_len.to_le_bytes());
    body.extend_from_slice(&rec.wal_start.to_le_bytes());
    body.extend_from_slice(&rec.wal_len.to_le_bytes());
    body.extend_from_slice(&rec.undo_len.to_le_bytes());
    let n = u32::try_from(rec.segments.len()).unwrap_or(u32::MAX);
    body.extend_from_slice(&n.to_le_bytes());
    debug_assert_eq!(body.len(), HEADER_LEN);
    for (i, name) in rec.segments.iter().enumerate() {
        let bytes = name.as_bytes();
        let len = u16::try_from(bytes.len()).unwrap_or(u16::MAX);
        body.extend_from_slice(&len.to_le_bytes());
        body.extend_from_slice(bytes);
        if with_lens {
            body.extend_from_slice(&rec.segment_lens[i].to_le_bytes());
        }
    }
    if let Some(muhash) = &rec.muhash {
        body.extend_from_slice(muhash);
    }
    let sum = Sha256::digest(&body);
    body.extend_from_slice(&sum);
    body
}

fn decode(bytes: &[u8]) -> Option<CommitSlot> {
    if bytes.len() < HEADER_LEN + 32 {
        return None;
    }
    let (body, sum) = bytes.split_at(bytes.len() - 32);
    let expect = Sha256::digest(body);
    if sum.len() != expect.len() || sum.iter().zip(expect.iter()).any(|(a, b)| a != b) {
        return None;
    }
    if body.len() < HEADER_LEN || &body[..8] != MAGIC {
        return None;
    }
    let version = u32::from_le_bytes(body[8..12].try_into().ok()?);
    if version != VERSION && version != VERSION_MUHASH && version != VERSION_SEG_LEN {
        return None;
    }
    let generation = u64::from_le_bytes(body[12..20].try_into().ok()?);
    let height = i32::from_le_bytes(body[20..24].try_into().ok()?);
    let mut tip_hash = [0u8; 32];
    tip_hash.copy_from_slice(&body[24..56]);
    let table_len = u64::from_le_bytes(body[56..64].try_into().ok()?);
    let wal_start = u64::from_le_bytes(body[64..72].try_into().ok()?);
    let wal_len = u64::from_le_bytes(body[72..80].try_into().ok()?);
    let undo_len = u64::from_le_bytes(body[80..88].try_into().ok()?);
    let n = u32::from_le_bytes(body[88..92].try_into().ok()?) as usize;
    let with_lens = version == VERSION_SEG_LEN;
    let mut segments = Vec::with_capacity(n);
    let mut segment_lens = Vec::with_capacity(if with_lens { n } else { 0 });
    let mut at = HEADER_LEN;
    for _ in 0..n {
        if at + 2 > body.len() {
            return None;
        }
        let len = u16::from_le_bytes(body[at..at + 2].try_into().ok()?) as usize;
        at += 2;
        if at + len > body.len() {
            return None;
        }
        let name = std::str::from_utf8(&body[at..at + len]).ok()?.to_string();
        at += len;
        if with_lens {
            if at + 8 > body.len() {
                return None;
            }
            segment_lens.push(u64::from_le_bytes(body[at..at + 8].try_into().ok()?));
            at += 8;
        }
        segments.push(name);
    }
    let muhash_len = blvm_muhash::MUHASH_RUNNING_STATE_BYTES;
    let muhash = if version == VERSION_MUHASH || (with_lens && body.len() - at == muhash_len) {
        if at + muhash_len != body.len() {
            return None;
        }
        Some(body[at..at + muhash_len].to_vec())
    } else if at != body.len() {
        return None;
    } else {
        None
    };
    Some(CommitSlot {
        generation,
        height,
        tip_hash,
        table_len,
        wal_start,
        wal_len,
        undo_len,
        segments,
        segment_lens,
        muhash,
    })
}

fn read_slot(path: &Path) -> Option<CommitSlot> {
    let bytes = std::fs::read(path).ok()?;
    decode(&bytes)
}

/// Highest valid generation. `Absent` when neither slot exists. Error when a
/// slot file exists and neither one checksums as a known version.
pub fn load(dir: &Path) -> anyhow::Result<LoadCommit> {
    match load_slot(dir)? {
        SlotLoad::Absent => Ok(LoadCommit::Absent),
        SlotLoad::Record(slot) => Ok(LoadCommit::Record(slot.into_record())),
    }
}

pub(crate) fn load_slot(dir: &Path) -> anyhow::Result<SlotLoad> {
    let (a, b) = commit_paths(dir);
    let ra = read_slot(&a);
    let rb = read_slot(&b);
    match (ra, rb) {
        (None, None) if !a.exists() && !b.exists() => Ok(SlotLoad::Absent),
        (None, None) => anyhow::bail!("commit slots torn or unknown version in {}", dir.display()),
        (Some(r), None) => Ok(SlotLoad::Record(r)),
        (None, Some(r)) => Ok(SlotLoad::Record(r)),
        (Some(left), Some(right)) => Ok(SlotLoad::Record(if right.generation >= left.generation {
            right
        } else {
            left
        })),
    }
}

pub fn winning_height(dir: &Path) -> Option<i32> {
    match load(dir).ok()? {
        LoadCommit::Record(r) => Some(r.height),
        LoadCommit::Absent => None,
    }
}

/// Read both ping-pong commit slots (`.commit_a` and `.commit_b`) if valid.
///
/// Used to protect segments and WAL prefixes referenced by *either* the winning
/// slot or the fallback slot so `demote_winner()` always has a complete view.
pub fn load_both_slot_records(dir: &Path) -> (Option<CommitRecord>, Option<CommitRecord>) {
    let (a, b) = commit_paths(dir);
    (
        read_slot(&a).map(CommitSlot::into_record),
        read_slot(&b).map(CommitSlot::into_record),
    )
}

/// Unlink the winning slot so the other generation becomes the tip.
/// One file. The engine directory stays. Errors when there is no second slot,
/// and does not unlink the only slot.
pub fn demote_winner(table: &Path) -> anyhow::Result<i32> {
    let (a, b) = commit_paths(table);
    let ra = read_slot(&a);
    let rb = read_slot(&b);
    let (winner, kept_height) = match (ra, rb) {
        (Some(left), Some(right)) if right.generation >= left.generation => (b, left.height),
        (Some(left), Some(right)) => (a, right.height),
        _ => anyhow::bail!("commit has no previous slot"),
    };
    std::fs::remove_file(&winner)?;
    let _ = fsync_dir(parent_dir(table));
    super::power_loss::record_durable_unlink(&winner);
    Ok(kept_height)
}

fn fsync_dir(dir: &Path) -> std::io::Result<()> {
    File::open(dir)?.sync_all()
}

/// Write the inactive slot, fsync it, then fsync the directory.
pub fn publish(dir: &Path, rec: CommitRecord) -> anyhow::Result<CommitRecord> {
    publish_slot(dir, CommitSlot::from_record(rec)).map(CommitSlot::into_record)
}

pub(crate) fn publish_slot(dir: &Path, mut rec: CommitSlot) -> anyhow::Result<CommitSlot> {
    std::fs::create_dir_all(parent_dir(dir))?;
    let (a, b) = commit_paths(dir);
    let prev = match load_slot(dir)? {
        SlotLoad::Record(r) => Some(r),
        SlotLoad::Absent => None,
    };
    rec.generation = prev
        .as_ref()
        .map(|p| p.generation.saturating_add(1))
        .unwrap_or(1);
    let inactive = match &prev {
        None => a.clone(),
        Some(p) => {
            if read_slot(&a).map(|r| r.generation) == Some(p.generation) {
                b.clone()
            } else {
                a.clone()
            }
        }
    };
    let bytes = encode(&rec);
    let tmp = inactive.with_extension("tmp");
    if super::power_loss::is_crash_armed(dir, super::power_loss::CrashPoint::MidSlotWriteTorn) {
        let mut f = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(&tmp)?;
        // Write only a torn prefix of the commit slot without fsyncing or renaming.
        let half = (bytes.len() / 2).max(1);
        f.write_all(&bytes[..half])?;
        super::power_loss::maybe_inject_crash(
            dir,
            super::power_loss::CrashPoint::MidSlotWriteTorn,
        )?;
    }
    {
        let mut f = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(&tmp)?;
        f.write_all(&bytes)?;
        f.sync_all()?;
        super::power_loss::record_sync(&tmp, bytes.len() as u64);
    }
    std::fs::rename(&tmp, &inactive)?;
    super::power_loss::maybe_inject_crash(
        dir,
        super::power_loss::CrashPoint::AfterSlotRenameBeforeDirSync,
    )?;
    fsync_dir(parent_dir(dir))?;
    super::power_loss::record_durable_rename(&tmp, &inactive, bytes.len() as u64);
    Ok(rec)
}

pub fn encode_kv(kv: &OutputKV) -> [u8; RECORD_SIZE] {
    let mut out = [0u8; RECORD_SIZE];
    out[..36].copy_from_slice(&kv.key);
    out[36..40].copy_from_slice(&kv.height().to_le_bytes());
    out[40] = kv.op_i8() as u8;
    out[48..56].copy_from_slice(&kv.id.to_le_bytes());
    out
}

pub fn decode_kv(buf: &[u8; RECORD_SIZE]) -> OutputKV {
    let mut key = [0u8; 36];
    key.copy_from_slice(&buf[..36]);
    let height = i32::from_le_bytes(buf[36..40].try_into().unwrap());
    let op = buf[40] as i8;
    let id = u64::from_le_bytes(buf[48..56].try_into().unwrap());
    if op == 0 {
        OutputKV::new_add(key, height, id)
    } else {
        OutputKV::new_delete(key, height)
    }
}

/// Encode a block's `OutputKV` slice into a contiguous WAL byte buffer.
///
/// Safe to invoke on parallel `ibd-engine-prep` threads so the serial append
/// thread never spends CPU encoding records or making per-record syscalls.
pub fn encode_wal_entries(entries: &[OutputKV]) -> Vec<u8> {
    let mut buf = Vec::with_capacity(entries.len().saturating_mul(RECORD_SIZE));
    for e in entries {
        buf.extend_from_slice(&encode_kv(e));
    }
    buf
}

pub fn append_wal(dir: &Path, entries: &[OutputKV]) -> anyhow::Result<u64> {
    let path = wal_path(dir);
    let mut f = OpenOptions::new().create(true).append(true).open(&path)?;
    let bytes = encode_wal_entries(entries);
    if !bytes.is_empty() {
        f.write_all(&bytes)?;
    }
    f.flush()?;
    Ok(f.metadata()?.len())
}

/// Reclaim physical blocks in `[0 .. align_down_4k(safe_wal_start))` of `.commit_wal`
/// without shifting logical file offsets (`FALLOC_FL_PUNCH_HOLE | FALLOC_FL_KEEP_SIZE`).
///
/// Returns the punched byte length (0 when below 4 KiB or unsupported on the platform/FS).
#[cfg(target_os = "linux")]
pub fn punch_wal_file_prefix(file: &File, safe_wal_start: u64) -> u64 {
    use std::os::unix::io::AsRawFd;
    const PAGE_SIZE: u64 = 4096;
    let aligned = safe_wal_start & !(PAGE_SIZE - 1);
    if aligned == 0 {
        return 0;
    }
    let len = match libc::off_t::try_from(aligned) {
        Ok(v) if v > 0 => v,
        _ => return 0,
    };
    let mode = libc::FALLOC_FL_PUNCH_HOLE | libc::FALLOC_FL_KEEP_SIZE;
    // SAFETY: `file` is a valid open writable file descriptor; `offset = 0` and
    // `len > 0` are page-aligned. On filesystems that do not support hole punching
    // (e.g. FAT/tmpfs quirks), `fallocate` returns EOPNOTSUPP and we ignore it safely.
    let rc = unsafe { libc::fallocate(file.as_raw_fd(), mode, 0, len) };
    if rc == 0 { aligned } else { 0 }
}

#[cfg(not(target_os = "linux"))]
pub fn punch_wal_file_prefix(_file: &File, _safe_wal_start: u64) -> u64 {
    0
}

enum WalCmd {
    Append(Vec<u8>),
    FlushAndSync(mpsc::SyncSender<anyhow::Result<()>>),
    Truncate(u64, mpsc::SyncSender<anyhow::Result<()>>),
    PunchPrefix(u64),
}

/// Persistent buffered background writer for `.commit_wal`.
///
/// Replaces per-block `open + 10k write() + close` on the serial `ibd-engine-append`
/// thread with an ordered single-thread `BufWriter<File>` (`ibd-commit-wal`).
/// `seal_commit()` calls `flush_and_sync()` to establish a durability barrier before
/// publishing the new commit slot.
pub struct CommitWalWriter {
    tx: Option<mpsc::SyncSender<WalCmd>>,
    handle: Option<JoinHandle<()>>,
}

impl CommitWalWriter {
    pub fn open(table_path: &Path) -> anyhow::Result<Self> {
        let path = wal_path(table_path);
        std::fs::create_dir_all(parent_dir(table_path))?;
        let file = OpenOptions::new().create(true).append(true).open(&path)?;
        let wal_file_path = path.clone();
        let (tx, rx) = mpsc::sync_channel::<WalCmd>(256);
        let handle = thread::Builder::new()
            .name("ibd-commit-wal".to_string())
            .spawn(move || {
                let mut writer = BufWriter::with_capacity(2 * 1024 * 1024, file);
                let mut sticky_err: Option<String> = None;
                let mut punched_through: u64 = 0;
                while let Ok(cmd) = rx.recv() {
                    match cmd {
                        WalCmd::Append(bytes) => {
                            if sticky_err.is_some() || bytes.is_empty() {
                                continue;
                            }
                            if let Err(e) = writer.write_all(&bytes) {
                                sticky_err = Some(format!("commit_wal write failed: {e}"));
                            }
                        }
                        WalCmd::FlushAndSync(reply) => {
                            let res = if let Some(ref msg) = sticky_err {
                                Err(anyhow::anyhow!("{msg}"))
                            } else {
                                writer
                                    .flush()
                                    .and_then(|()| {
                                        let f = writer.get_ref();
                                        f.sync_all()?;
                                        if let Ok(m) = f.metadata() {
                                            super::power_loss::record_sync(&wal_file_path, m.len());
                                        }
                                        Ok(())
                                    })
                                    .map_err(|e| {
                                        let msg = format!("commit_wal sync failed: {e}");
                                        sticky_err = Some(msg.clone());
                                        anyhow::anyhow!(msg)
                                    })
                            };
                            let _ = reply.send(res);
                        }
                        WalCmd::Truncate(new_len, reply) => {
                            let res = if let Some(ref msg) = sticky_err {
                                Err(anyhow::anyhow!("{msg}"))
                            } else {
                                writer
                                    .flush()
                                    .and_then(|()| writer.get_ref().set_len(new_len))
                                    .and_then(|()| writer.get_ref().sync_all())
                                    .map(|()| {
                                        punched_through = punched_through.min(new_len);
                                    })
                                    .map_err(|e| {
                                        let msg = format!("commit_wal truncate failed: {e}");
                                        sticky_err = Some(msg.clone());
                                        anyhow::anyhow!(msg)
                                    })
                            };
                            let _ = reply.send(res);
                        }
                        WalCmd::PunchPrefix(safe_wal_start) => {
                            if sticky_err.is_some() || safe_wal_start <= punched_through {
                                continue;
                            }
                            if writer.flush().is_ok() {
                                let punched =
                                    punch_wal_file_prefix(writer.get_ref(), safe_wal_start);
                                if punched > punched_through {
                                    punched_through = punched;
                                }
                            }
                        }
                    }
                }
                let _ = writer.flush();
            })?;
        Ok(Self {
            tx: Some(tx),
            handle: Some(handle),
        })
    }

    pub fn append_async(&self, bytes: Vec<u8>) -> anyhow::Result<()> {
        if bytes.is_empty() {
            return Ok(());
        }
        let tx = self
            .tx
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("commit_wal writer closed"))?;
        tx.send(WalCmd::Append(bytes))
            .map_err(|_| anyhow::anyhow!("commit_wal writer thread exited"))
    }

    pub fn flush_and_sync(&self) -> anyhow::Result<()> {
        let tx = self
            .tx
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("commit_wal writer closed"))?;
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        tx.send(WalCmd::FlushAndSync(reply_tx))
            .map_err(|_| anyhow::anyhow!("commit_wal writer thread exited"))?;
        reply_rx
            .recv()
            .map_err(|_| anyhow::anyhow!("commit_wal writer thread exited during flush"))?
    }

    /// Flush buffered writes and truncate `.commit_wal` back to `new_len` (used on
    /// `erase_since` / block rejection so rejected heights never replay on restart).
    pub fn truncate_to(&self, new_len: u64) -> anyhow::Result<()> {
        let tx = self
            .tx
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("commit_wal writer closed"))?;
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        tx.send(WalCmd::Truncate(new_len, reply_tx))
            .map_err(|_| anyhow::anyhow!("commit_wal writer thread exited"))?;
        reply_rx
            .recv()
            .map_err(|_| anyhow::anyhow!("commit_wal writer thread exited during truncate"))?
    }

    pub fn punch_prefix(&self, safe_wal_start: u64) {
        if safe_wal_start == 0 {
            return;
        }
        if let Some(tx) = self.tx.as_ref() {
            let _ = tx.send(WalCmd::PunchPrefix(safe_wal_start));
        }
    }
}

impl Drop for CommitWalWriter {
    fn drop(&mut self) {
        drop(self.tx.take());
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

pub fn wal_len(dir: &Path) -> u64 {
    std::fs::metadata(wal_path(dir))
        .map(|m| m.len())
        .unwrap_or(0)
}

pub fn undo_len(dir: &Path) -> u64 {
    std::fs::metadata(undo_path(dir))
        .map(|m| m.len())
        .unwrap_or(0)
}

pub fn read_wal(dir: &Path, start: u64, end: u64) -> anyhow::Result<Vec<OutputKV>> {
    if end == start {
        return Ok(Vec::new());
    }
    if end < start || !(end - start).is_multiple_of(RECORD_SIZE as u64) {
        anyhow::bail!("wal range {start}..{end} is not a multiple of {RECORD_SIZE}");
    }
    let mut f = File::open(wal_path(dir))?;
    f.seek(SeekFrom::Start(start))?;
    let mut buf = vec![0u8; (end - start) as usize];
    f.read_exact(&mut buf)?;
    let mut out = Vec::with_capacity(buf.len() / RECORD_SIZE);
    for chunk in buf.chunks_exact(RECORD_SIZE) {
        let mut arr = [0u8; RECORD_SIZE];
        arr.copy_from_slice(chunk);
        out.push(decode_kv(&arr));
    }
    Ok(out)
}

/// `payload` is the already-encoded `BlockUndoLog`. The preimage is the
/// lengths from before this block.
pub fn append_undo(dir: &Path, pre: Preimage, payload: &[u8]) -> anyhow::Result<u64> {
    let path = undo_path(dir);
    let mut f = OpenOptions::new().create(true).append(true).open(&path)?;
    f.write_all(&pre.table_len.to_le_bytes())?;
    f.write_all(&pre.wal_len.to_le_bytes())?;
    f.write_all(&pre.undo_len.to_le_bytes())?;
    let n = u32::try_from(payload.len()).map_err(|_| anyhow::anyhow!("undo payload too large"))?;
    f.write_all(&n.to_le_bytes())?;
    f.write_all(payload)?;
    f.flush()?;
    Ok(f.metadata()?.len())
}

pub fn truncate_file(path: &Path, len: u64) -> std::io::Result<()> {
    if !path.exists() {
        if len == 0 {
            return Ok(());
        }
        return Err(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            "truncate missing file",
        ));
    }
    let f = OpenOptions::new().write(true).open(path)?;
    f.set_len(len)?;
    f.sync_all()?;
    super::power_loss::record_sync(path, len);
    Ok(())
}

pub fn sync_undo(dir: &Path) -> std::io::Result<()> {
    let p = undo_path(dir);
    if p.exists() {
        let f = OpenOptions::new().write(true).open(&p)?;
        f.sync_all()?;
        super::power_loss::record_sync(&p, f.metadata()?.len());
    }
    Ok(())
}

pub fn sync_wal_and_undo(dir: &Path) -> std::io::Result<()> {
    let wp = wal_path(dir);
    if wp.exists() {
        let f = OpenOptions::new().write(true).open(&wp)?;
        f.sync_all()?;
        super::power_loss::record_sync(&wp, f.metadata()?.len());
    }
    sync_undo(dir)
}

pub fn truncate_logs(dir: &Path, record: &CommitRecord) -> std::io::Result<()> {
    truncate_file(&wal_path(dir), record.wal_len)?;
    truncate_file(&undo_path(dir), record.undo_len)?;
    Ok(())
}

pub fn segment_names(seg_dir: &Path) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(seg_dir) else {
        return Vec::new();
    };
    let mut names: Vec<String> = entries
        .filter_map(|e| e.ok())
        .filter_map(|e| {
            let name = e.file_name().into_string().ok()?;
            if name.starts_with("seg_") && name.ends_with(".bin") {
                Some(name)
            } else {
                None
            }
        })
        .collect();
    names.sort();
    names
}

#[cfg(test)]
mod tests {
    use super::*;

    fn table(dir: &Path) -> PathBuf {
        dir.join("utxo_table.bin")
    }

    fn rec(height: i32) -> CommitRecord {
        CommitRecord {
            generation: 0,
            height,
            tip_hash: [height as u8; 32],
            table_len: 0,
            wal_start: 0,
            wal_len: 0,
            undo_len: 0,
            segments: vec![],
        }
    }

    #[test]
    fn torn_inactive_slot_keeps_the_other_generation() {
        let dir = tempfile::tempdir().unwrap();
        publish(&table(dir.path()), rec(1)).unwrap();
        publish(&table(dir.path()), rec(2)).unwrap();
        std::fs::write(beside(&table(dir.path()), ".commit_b"), b"torn").unwrap();
        let LoadCommit::Record(got) = load(&table(dir.path())).unwrap() else {
            panic!("expected a record");
        };
        assert_eq!(got.height, 1);
    }

    #[test]
    fn both_slots_torn_refuses() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(beside(&table(dir.path()), ".commit_a"), b"aa").unwrap();
        std::fs::write(beside(&table(dir.path()), ".commit_b"), b"bb").unwrap();
        assert!(load(&table(dir.path())).is_err());
    }

    #[test]
    fn absent_when_no_files() {
        let dir = tempfile::tempdir().unwrap();
        assert!(matches!(
            load(&table(dir.path())).unwrap(),
            LoadCommit::Absent
        ));
    }

    #[test]
    fn unknown_version_refuses() {
        let dir = tempfile::tempdir().unwrap();
        let mut bytes = encode(&CommitSlot::from_record(rec(3)));
        bytes[8..12].copy_from_slice(&99u32.to_le_bytes());
        let sum = Sha256::digest(&bytes[..bytes.len() - 32]);
        let n = bytes.len();
        bytes[n - 32..].copy_from_slice(&sum);
        std::fs::write(beside(&table(dir.path()), ".commit_a"), bytes).unwrap();
        assert!(load(&table(dir.path())).is_err());
    }

    #[test]
    fn higher_generation_wins() {
        let dir = tempfile::tempdir().unwrap();
        publish(&table(dir.path()), rec(4)).unwrap();
        publish(&table(dir.path()), rec(5)).unwrap();
        let LoadCommit::Record(got) = load(&table(dir.path())).unwrap() else {
            panic!("record");
        };
        assert_eq!(got.height, 5);
        assert!(got.generation > 1);
    }

    #[test]
    fn wal_suffix_truncates() {
        let dir = tempfile::tempdir().unwrap();
        let kv = OutputKV::new_add([7u8; 36], 1, 99);
        append_wal(&table(dir.path()), &[kv]).unwrap();
        let extra = OutputKV::new_add([8u8; 36], 2, 100);
        append_wal(&table(dir.path()), &[extra]).unwrap();
        let end = RECORD_SIZE as u64;
        truncate_file(&wal_path(&table(dir.path())), end).unwrap();
        let got = read_wal(&table(dir.path()), 0, end).unwrap();
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].id, 99);
    }

    #[test]
    fn demote_winner_keeps_the_previous_generation() {
        let dir = tempfile::tempdir().unwrap();
        publish(&table(dir.path()), rec(1)).unwrap();
        publish(&table(dir.path()), rec(2)).unwrap();
        let kept = demote_winner(&table(dir.path())).unwrap();
        assert_eq!(kept, 1);
        let LoadCommit::Record(got) = load(&table(dir.path())).unwrap() else {
            panic!("record");
        };
        assert_eq!(got.height, 1);
    }

    #[test]
    fn demote_refuses_when_only_one_slot() {
        let dir = tempfile::tempdir().unwrap();
        publish(&table(dir.path()), rec(1)).unwrap();
        assert!(demote_winner(&table(dir.path())).is_err());
        let LoadCommit::Record(got) = load(&table(dir.path())).unwrap() else {
            panic!("record");
        };
        assert_eq!(got.height, 1);
    }

    #[test]
    fn kv_roundtrip_keeps_delete_op() {
        let kv = OutputKV::new_delete([1u8; 36], 12);
        let back = decode_kv(&encode_kv(&kv));
        assert!(back.is_delete());
        assert_eq!(back.height(), 12);
        assert_eq!(back.key, kv.key);
    }
}
