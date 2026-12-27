//! Append-only flat-file storage for raw block bodies (`blkNNNNN.dat`) and undo logs (`revNNNNN.dat`).
//!
//! Formal durability-ordering model: `docs/models/COMMIT_SLOT_PROTOCOL.md`
//! (`tests/formal_models.rs`).
//!
//! Moving multi-megabyte immutable block bodies and undo records out of LMDB (`heed3/data.mdb`)
//! into sequential 128 MiB segment files keeps LMDB compact (~24-byte locator per block instead of
//! 1–4 MiB copy-on-write B+tree values), eliminates LMDB 70% map-size stalls, and lets Linux
//! evict written block bytes from page cache via `POSIX_FADV_DONTNEED` so UTXO index pages stay hot.
//!
//! # Record layout on disk
//! ```text
//! [magic: 4 B ("BLVF" | "BLVR")] [len: u32_le] [payload: len B] [crc32: u32_le]
//! ```
//!
//! # LMDB locator layout (24 bytes, stored in `blocks` / `block_undo` trees)
//! ```text
//! [magic: 4 B ("BLVF" | "BLVR")] [file_no: u32_le] [offset: u64_le] [len: u32_le] [crc32: u32_le]
//! ```
//! where `offset` points directly to the first byte of `payload` inside `{blk|rev}{file_no:05}.dat`.

use anyhow::{Context, Result, anyhow};
use std::collections::{HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{IoSlice, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};

/// Magic tag for flat-file block body records and 24-byte LMDB locators.
pub(crate) const FLAT_BLK_MAGIC: &[u8; 4] = b"BLVF";
/// Magic tag for flat-file undo log records and 24-byte LMDB locators.
pub(crate) const FLAT_REV_MAGIC: &[u8; 4] = b"BLVR";
/// Fixed byte length of an encoded LMDB flat-file locator.
pub(crate) const FLAT_LOCATOR_LEN: usize = 24;

/// Default maximum size per `blkNNNNN.dat` / `revNNNNN.dat` segment (128 MiB, matching Core).
const DEFAULT_MAX_FILE_BYTES: u64 = 128 * 1024 * 1024;
/// Flush/evict window for Linux `sync_file_range` + `POSIX_FADV_DONTNEED` (4 MiB).
#[cfg(target_os = "linux")]
const DONTNEED_WINDOW_BYTES: u64 = 4 * 1024 * 1024;
/// Upper bound on cached read-only segment file descriptors per log (`blk` / `rev`).
const MAX_OPEN_READ_FDS: usize = 64;

/// Standard IEEE 802.3 CRC32 checksum (hardware PCLMULQDQ/PMULL accelerated via `crc32fast`).
#[inline]
pub(crate) fn crc32_ieee(bytes: &[u8]) -> u32 {
    crc32fast::hash(bytes)
}

/// Compact 24-byte pointer into `blkNNNNN.dat` or `revNNNNN.dat`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct FlatLocator {
    pub file_no: u32,
    pub offset: u64,
    pub len: u32,
    pub crc32: u32,
}

impl FlatLocator {
    #[inline]
    pub(crate) fn encode(self, magic: &[u8; 4]) -> [u8; FLAT_LOCATOR_LEN] {
        let mut out = [0u8; FLAT_LOCATOR_LEN];
        out[0..4].copy_from_slice(magic);
        out[4..8].copy_from_slice(&self.file_no.to_le_bytes());
        out[8..16].copy_from_slice(&self.offset.to_le_bytes());
        out[16..20].copy_from_slice(&self.len.to_le_bytes());
        out[20..24].copy_from_slice(&self.crc32.to_le_bytes());
        out
    }

    #[inline]
    pub(crate) fn decode(data: &[u8], expected_magic: &[u8; 4]) -> Option<Self> {
        if data.len() != FLAT_LOCATOR_LEN || &data[0..4] != expected_magic {
            return None;
        }
        let file_no = u32::from_le_bytes(data[4..8].try_into().ok()?);
        let offset = u64::from_le_bytes(data[8..16].try_into().ok()?);
        let len = u32::from_le_bytes(data[16..20].try_into().ok()?);
        let crc32 = u32::from_le_bytes(data[20..24].try_into().ok()?);
        Some(Self {
            file_no,
            offset,
            len,
            crc32,
        })
    }
}

/// True when `data` is an encoded 24-byte `BLVF` block locator.
#[inline]
pub(crate) fn is_flat_block_locator(data: &[u8]) -> bool {
    data.len() == FLAT_LOCATOR_LEN && &data[0..4] == FLAT_BLK_MAGIC
}

/// True when `data` is an encoded 24-byte `BLVR` undo locator.
#[inline]
pub(crate) fn is_flat_undo_locator(data: &[u8]) -> bool {
    data.len() == FLAT_LOCATOR_LEN && &data[0..4] == FLAT_REV_MAGIC
}

/// Whether flat-file block/undo storage is enabled by environment.
///
/// Defaults to enabled (`true`) whenever `Storage` has a filesystem data directory; set
/// `BLVM_FLAT_BLOCK_FILES=0` to force inline LMDB storage for A/B diagnostics.
pub(crate) fn flat_block_files_enabled() -> bool {
    match std::env::var("BLVM_FLAT_BLOCK_FILES") {
        Ok(v) => {
            let trimmed = v.trim();
            !(trimmed == "0"
                || trimmed.eq_ignore_ascii_case("false")
                || trimmed.eq_ignore_ascii_case("off"))
        }
        Err(_) => true,
    }
}

struct WriterState {
    file_no: u32,
    file: File,
    pos: u64,
    synced_pos: u64,
    #[cfg(target_os = "linux")]
    writeback_issued_through: u64,
    #[cfg(target_os = "linux")]
    dontneed_issued_through: u64,
}

/// Statistics returned by [`FlatBlockFiles::reclaim_unreferenced`].
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct FlatReclaimStats {
    pub blk_files_removed: usize,
    pub rev_files_removed: usize,
    pub bytes_freed: u64,
}

struct AppendLog {
    dir: PathBuf,
    prefix: &'static str,
    magic: [u8; 4],
    max_file_bytes: u64,
    writer: Mutex<WriterState>,
    readers: RwLock<HashMap<u32, Arc<File>>>,
    /// Last `fdatasync`-confirmed byte length for each segment file number.
    synced_lengths: Mutex<HashMap<u32, u64>>,
    skip_sync_for_test: AtomicBool,
}

impl AppendLog {
    fn open(
        dir: PathBuf,
        prefix: &'static str,
        magic: [u8; 4],
        max_file_bytes: u64,
    ) -> Result<Self> {
        fs::create_dir_all(&dir)
            .with_context(|| format!("create flat block directory {}", dir.display()))?;

        let mut max_no: Option<u32> = None;
        let mut initial_synced = HashMap::new();
        for entry in fs::read_dir(&dir)
            .with_context(|| format!("scan flat block directory {}", dir.display()))?
        {
            let entry = entry?;
            let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            if let Some(no) = parse_segment_file_no(&name, prefix) {
                let len = entry.metadata().map(|m| m.len()).unwrap_or(0);
                initial_synced.insert(no, len);
                max_no = Some(max_no.map_or(no, |prev| prev.max(no)));
            }
        }

        let mut file_no = max_no.unwrap_or(0);
        let mut path = segment_path(&dir, prefix, file_no);
        let created_initial = !path.exists();
        let mut file = open_append_file(&path)?;
        let mut pos = file.metadata()?.len();
        if pos >= max_file_bytes {
            file_no = file_no.saturating_add(1);
            path = segment_path(&dir, prefix, file_no);
            let created_roll = !path.exists();
            file = open_append_file(&path)?;
            pos = file.metadata()?.len();
            if created_roll {
                sync_dir(&dir);
            }
        } else if created_initial {
            sync_dir(&dir);
        }
        initial_synced.entry(file_no).or_insert(pos);
        let active_reader = Arc::new(file.try_clone().with_context(|| {
            format!("clone active flat-file segment handle {}", path.display())
        })?);
        let mut initial_readers = HashMap::new();
        initial_readers.insert(file_no, active_reader);

        Ok(Self {
            dir,
            prefix,
            magic,
            max_file_bytes,
            writer: Mutex::new(WriterState {
                file_no,
                file,
                pos,
                synced_pos: pos,
                #[cfg(target_os = "linux")]
                writeback_issued_through: pos,
                #[cfg(target_os = "linux")]
                dontneed_issued_through: pos,
            }),
            readers: RwLock::new(initial_readers),
            synced_lengths: Mutex::new(initial_synced),
            skip_sync_for_test: AtomicBool::new(false),
        })
    }

    fn append_one(&self, payload: &[u8]) -> Result<FlatLocator> {
        let len_u32 = u32::try_from(payload.len())
            .map_err(|_| anyhow!("flat-file record exceeds 4 GiB ({} bytes)", payload.len()))?;
        let crc = crc32_ieee(payload);
        let mut st = self
            .writer
            .lock()
            .map_err(|_| anyhow!("flat-file writer mutex poisoned"))?;
        self.write_record_locked(&mut st, payload, len_u32, crc)
    }

    fn append_batch(&self, payloads: &[&[u8]]) -> Result<Vec<FlatLocator>> {
        let mut pre = Vec::with_capacity(payloads.len());
        for payload in payloads {
            let len_u32 = u32::try_from(payload.len())
                .map_err(|_| anyhow!("flat-file record exceeds 4 GiB ({} bytes)", payload.len()))?;
            pre.push((len_u32, crc32_ieee(payload)));
        }
        let mut st = self
            .writer
            .lock()
            .map_err(|_| anyhow!("flat-file writer mutex poisoned"))?;
        let mut out = Vec::with_capacity(payloads.len());
        for (payload, (len_u32, crc)) in payloads.iter().zip(pre.into_iter()) {
            out.push(self.write_record_locked(&mut st, payload, len_u32, crc)?);
        }
        Ok(out)
    }

    fn write_record_locked(
        &self,
        st: &mut WriterState,
        payload: &[u8],
        len_u32: u32,
        crc: u32,
    ) -> Result<FlatLocator> {
        let record_len = 8u64 + (len_u32 as u64) + 4u64;
        if st.pos > 0 && st.pos.saturating_add(record_len) > self.max_file_bytes {
            self.roll_segment_locked(st)?;
        }

        let mut header = [0u8; 8];
        header[0..4].copy_from_slice(&self.magic);
        header[4..8].copy_from_slice(&len_u32.to_le_bytes());
        let trailer = crc.to_le_bytes();

        let payload_offset = st.pos + 8;
        let slices = [
            IoSlice::new(&header),
            IoSlice::new(payload),
            IoSlice::new(&trailer),
        ];
        write_all_vectored(&mut st.file, &slices).with_context(|| {
            format!(
                "write flat record to {}{:05}.dat at offset {}",
                self.prefix, st.file_no, st.pos
            )
        })?;
        st.pos = st.pos.saturating_add(record_len);

        #[cfg(target_os = "linux")]
        maybe_evict_written_window(st);

        Ok(FlatLocator {
            file_no: st.file_no,
            offset: payload_offset,
            len: len_u32,
            crc32: crc,
        })
    }

    fn sync_locked(&self, st: &mut WriterState) -> Result<()> {
        if st.pos <= st.synced_pos {
            return Ok(());
        }
        if self.skip_sync_for_test.load(Ordering::Acquire) {
            return Ok(());
        }
        st.file.sync_data()?;
        st.synced_pos = st.pos;
        if let Ok(mut map) = self.synced_lengths.lock() {
            map.insert(st.file_no, st.pos);
        }
        Ok(())
    }

    fn roll_segment_locked(&self, st: &mut WriterState) -> Result<()> {
        self.sync_locked(st)?;
        #[cfg(target_os = "linux")]
        {
            use std::os::unix::io::AsRawFd;
            let fd = st.file.as_raw_fd();
            if st.pos > st.dontneed_issued_through {
                let len = (st.pos - st.dontneed_issued_through) as libc::off_t;
                unsafe {
                    libc::posix_fadvise(
                        fd,
                        st.dontneed_issued_through as libc::off_t,
                        len,
                        libc::POSIX_FADV_DONTNEED,
                    );
                }
            }
        }
        let next_no = st.file_no.saturating_add(1);
        let next_path = segment_path(&self.dir, self.prefix, next_no);
        let created = !next_path.exists();
        let next_file = open_append_file(&next_path)?;
        if created && !self.skip_sync_for_test.load(Ordering::Acquire) {
            sync_dir(&self.dir);
        }
        let next_reader = Arc::new(next_file.try_clone().with_context(|| {
            format!(
                "clone active flat-file segment handle {}",
                next_path.display()
            )
        })?);
        let next_pos = next_file.metadata()?.len();
        st.file_no = next_no;
        st.file = next_file;
        st.pos = next_pos;
        st.synced_pos = next_pos;
        if let Ok(mut map) = self.synced_lengths.lock() {
            map.entry(next_no).or_insert(next_pos);
        }
        #[cfg(target_os = "linux")]
        {
            st.writeback_issued_through = next_pos;
            st.dontneed_issued_through = next_pos;
        }
        if let Ok(mut guard) = self.readers.write() {
            if guard.len() >= MAX_OPEN_READ_FDS {
                guard.clear();
            }
            guard.insert(next_no, next_reader);
        }
        Ok(())
    }

    fn flush(&self) -> Result<()> {
        let mut st = self
            .writer
            .lock()
            .map_err(|_| anyhow!("flat-file writer mutex poisoned"))?;
        self.sync_locked(&mut st)
    }

    fn has_inactive_segments(&self) -> bool {
        let active_no = match self.writer.lock() {
            Ok(st) => st.file_no,
            Err(_) => return false,
        };
        let Ok(entries) = fs::read_dir(&self.dir) else {
            return false;
        };
        for entry in entries.flatten() {
            if let Some(name) = entry.file_name().to_str()
                && let Some(no) = parse_segment_file_no(name, self.prefix)
                && no < active_no
            {
                return true;
            }
        }
        false
    }

    fn reclaim_unreferenced(&self, referenced: &HashSet<u32>) -> Result<(usize, u64)> {
        let st = self
            .writer
            .lock()
            .map_err(|_| anyhow!("flat-file writer mutex poisoned"))?;
        self.reclaim_unreferenced_locked(&st, referenced)
    }

    fn reclaim_unreferenced_locked(
        &self,
        st: &WriterState,
        referenced: &HashSet<u32>,
    ) -> Result<(usize, u64)> {
        let active_no = st.file_no;
        let mut candidates = Vec::new();
        for entry in fs::read_dir(&self.dir)
            .with_context(|| format!("scan flat block directory {}", self.dir.display()))?
        {
            let entry = entry?;
            let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            if let Some(no) = parse_segment_file_no(&name, self.prefix)
                && no < active_no
                && !referenced.contains(&no)
            {
                let len = entry.metadata().map(|m| m.len()).unwrap_or(0);
                candidates.push((no, entry.path(), len));
            }
        }
        if candidates.is_empty() {
            return Ok((0, 0));
        }
        let mut removed = 0usize;
        let mut freed = 0u64;
        for (no, path, len) in candidates {
            if let Ok(mut guard) = self.readers.write() {
                guard.remove(&no);
            }
            match fs::remove_file(&path) {
                Ok(()) => {
                    removed += 1;
                    freed = freed.saturating_add(len);
                    if let Ok(mut map) = self.synced_lengths.lock() {
                        map.remove(&no);
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => {
                    return Err(e).with_context(|| {
                        format!("unlink unreferenced flat-file segment {}", path.display())
                    });
                }
            }
        }
        Ok((removed, freed))
    }

    #[cfg(test)]
    fn active_len(&self) -> u64 {
        self.writer.lock().map(|st| st.pos).unwrap_or(0)
    }

    /// Simulate OS crash / power loss by truncating every segment file to its last `fdatasync`ed
    /// byte length (dropping all unsynced page-cache bytes).
    fn simulate_os_crash_truncate_unsynced(&self) -> Result<usize> {
        let mut st = self
            .writer
            .lock()
            .map_err(|_| anyhow!("flat-file writer mutex poisoned"))?;
        let synced = self
            .synced_lengths
            .lock()
            .map_err(|_| anyhow!("flat-file synced_lengths mutex poisoned"))?
            .clone();
        if let Ok(mut guard) = self.readers.write() {
            guard.clear();
        }
        let mut truncated = 0usize;
        for entry in fs::read_dir(&self.dir)? {
            let entry = entry?;
            let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            if let Some(no) = parse_segment_file_no(&name, self.prefix) {
                let path = entry.path();
                let cur_len = entry.metadata()?.len();
                let target_len = synced.get(&no).copied().unwrap_or(0);
                if cur_len > target_len {
                    let f = OpenOptions::new().write(true).open(&path)?;
                    f.set_len(target_len)?;
                    truncated += 1;
                }
            }
        }
        // Re-open the active segment cleanly at its synced length so post-crash operations see
        // the truncated disk state.
        let active_path = segment_path(&self.dir, self.prefix, st.file_no);
        let active_file = open_append_file(&active_path)?;
        let active_pos = active_file.metadata()?.len();
        let active_reader = Arc::new(active_file.try_clone()?);
        st.file = active_file;
        st.pos = active_pos;
        st.synced_pos = active_pos;
        #[cfg(target_os = "linux")]
        {
            st.writeback_issued_through = active_pos;
            st.dontneed_issued_through = active_pos;
        }
        if let Ok(mut guard) = self.readers.write() {
            guard.insert(st.file_no, active_reader);
        }
        Ok(truncated)
    }

    fn read(&self, loc: FlatLocator) -> Result<Vec<u8>> {
        let file = self.reader_for(loc.file_no)?;
        let file_len = file
            .metadata()
            .with_context(|| format!("stat {}{:05}.dat", self.prefix, loc.file_no))?
            .len();
        let end = loc
            .offset
            .checked_add(u64::from(loc.len))
            .ok_or_else(|| anyhow!("flat-file locator offset overflow"))?;
        if end > file_len {
            return Err(anyhow!(
                "flat-file locator len {} at offset {} exceeds {}{:05}.dat length {}",
                loc.len,
                loc.offset,
                self.prefix,
                loc.file_no,
                file_len
            ));
        }
        let mut buf = vec![0u8; loc.len as usize];
        read_exact_at_file(&file, &mut buf, loc.offset).with_context(|| {
            format!(
                "read {} bytes from {}{:05}.dat at offset {}",
                loc.len, self.prefix, loc.file_no, loc.offset
            )
        })?;
        let actual_crc = crc32_ieee(&buf);
        if actual_crc != loc.crc32 {
            return Err(anyhow!(
                "flat-file CRC mismatch in {}{:05}.dat at offset {} (len={}): expected {:#010x}, got {:#010x}",
                self.prefix,
                loc.file_no,
                loc.offset,
                loc.len,
                loc.crc32,
                actual_crc
            ));
        }
        Ok(buf)
    }

    fn reader_for(&self, file_no: u32) -> Result<Arc<File>> {
        if let Ok(guard) = self.readers.read()
            && let Some(file) = guard.get(&file_no)
        {
            return Ok(Arc::clone(file));
        }
        let path = segment_path(&self.dir, self.prefix, file_no);
        let file = Arc::new(
            File::open(&path)
                .with_context(|| format!("open flat-file segment {}", path.display()))?,
        );
        if let Ok(mut guard) = self.readers.write() {
            if guard.len() >= MAX_OPEN_READ_FDS {
                let keep_no = self.writer.try_lock().ok().map(|st| st.file_no);
                guard.retain(|&k, _| Some(k) == keep_no);
            }
            guard.insert(file_no, Arc::clone(&file));
        }
        Ok(file)
    }
}

/// Append-only flat-file store for block bodies (`blkNNNNN.dat`) and undo logs (`revNNNNN.dat`).
pub(crate) struct FlatBlockFiles {
    blocks: AppendLog,
    undos: AppendLog,
}

impl FlatBlockFiles {
    /// Open or create `<dir>/blkNNNNN.dat` and `<dir>/revNNNNN.dat`.
    pub(crate) fn open(dir: impl AsRef<Path>) -> Result<Self> {
        Self::open_with_max_file_bytes(dir, DEFAULT_MAX_FILE_BYTES)
    }

    pub(crate) fn open_with_max_file_bytes(
        dir: impl AsRef<Path>,
        max_file_bytes: u64,
    ) -> Result<Self> {
        let dir = dir.as_ref().to_path_buf();
        let blocks = AppendLog::open(dir.clone(), "blk", *FLAT_BLK_MAGIC, max_file_bytes)?;
        let undos = AppendLog::open(dir, "rev", *FLAT_REV_MAGIC, max_file_bytes)?;
        Ok(Self { blocks, undos })
    }

    /// Append a block body blob and return its 24-byte `BLVF` LMDB locator.
    pub(crate) fn append_block_blob(&self, blob: &[u8]) -> Result<Vec<u8>> {
        if is_flat_block_locator(blob) {
            return Ok(blob.to_vec());
        }
        let loc = self.blocks.append_one(blob)?;
        Ok(loc.encode(FLAT_BLK_MAGIC).to_vec())
    }

    /// Append a batch of block body blobs under one lock acquisition.
    pub(crate) fn append_block_blobs_batch(&self, blobs: &[&[u8]]) -> Result<Vec<Vec<u8>>> {
        let mut to_write_idx = Vec::with_capacity(blobs.len());
        let mut to_write = Vec::with_capacity(blobs.len());
        let mut out = vec![Vec::new(); blobs.len()];
        for (i, blob) in blobs.iter().enumerate() {
            if is_flat_block_locator(blob) {
                out[i] = blob.to_vec();
            } else {
                to_write_idx.push(i);
                to_write.push(*blob);
            }
        }
        if !to_write.is_empty() {
            let locs = self.blocks.append_batch(&to_write)?;
            for (i, loc) in to_write_idx.into_iter().zip(locs.into_iter()) {
                out[i] = loc.encode(FLAT_BLK_MAGIC).to_vec();
            }
        }
        Ok(out)
    }

    /// If `raw` is a 24-byte `BLVF` locator, read and verify the payload from `blkNNNNN.dat`.
    pub(crate) fn read_block_blob(&self, raw: &[u8]) -> Result<Option<Vec<u8>>> {
        let Some(loc) = FlatLocator::decode(raw, FLAT_BLK_MAGIC) else {
            return Ok(None);
        };
        Ok(Some(self.blocks.read(loc)?))
    }

    /// Append an undo log blob and return its 24-byte `BLVR` LMDB locator.
    #[cfg(feature = "production")]
    pub(crate) fn append_undo_blob(&self, blob: &[u8]) -> Result<Vec<u8>> {
        if is_flat_undo_locator(blob) {
            return Ok(blob.to_vec());
        }
        let loc = self.undos.append_one(blob)?;
        Ok(loc.encode(FLAT_REV_MAGIC).to_vec())
    }

    /// Append a batch of undo log blobs under one lock acquisition.
    #[cfg(feature = "production")]
    pub(crate) fn append_undo_blobs_batch(&self, blobs: &[&[u8]]) -> Result<Vec<Vec<u8>>> {
        let locs = self.undos.append_batch(blobs)?;
        Ok(locs
            .into_iter()
            .map(|loc| loc.encode(FLAT_REV_MAGIC).to_vec())
            .collect())
    }

    /// If `raw` is a 24-byte `BLVR` locator, read and verify the payload from `revNNNNN.dat`.
    #[cfg(feature = "production")]
    pub(crate) fn read_undo_blob(&self, raw: &[u8]) -> Result<Option<Vec<u8>>> {
        let Some(loc) = FlatLocator::decode(raw, FLAT_REV_MAGIC) else {
            return Ok(None);
        };
        Ok(Some(self.undos.read(loc)?))
    }

    /// `fdatasync` the active `blkNNNNN.dat` segment through its highest written offset.
    pub(crate) fn sync_blocks(&self) -> Result<()> {
        self.blocks.flush()
    }

    /// `fdatasync` the active `revNNNNN.dat` segment through its highest written offset.
    #[cfg(feature = "production")]
    pub(crate) fn sync_undos(&self) -> Result<()> {
        self.undos.flush()
    }

    /// Sync both active segment files (`blk` and `rev`) to disk.
    pub(crate) fn flush_all(&self) -> Result<()> {
        self.blocks.flush()?;
        self.undos.flush()?;
        Ok(())
    }

    /// Fast-path check before scanning LMDB at open: true when at least one older segment exists.
    pub(crate) fn has_inactive_segments(&self) -> bool {
        self.blocks.has_inactive_segments() || self.undos.has_inactive_segments()
    }

    /// Scan locators while both writer locks are held, then unlink unreferenced segments.
    pub(crate) fn reclaim_with_locator_scan<F>(&self, scan: F) -> Result<FlatReclaimStats>
    where
        F: FnOnce() -> Result<(HashSet<u32>, HashSet<u32>)>,
    {
        let _blocks = self
            .blocks
            .writer
            .lock()
            .map_err(|_| anyhow!("flat-file writer mutex poisoned"))?;
        let _undos = self
            .undos
            .writer
            .lock()
            .map_err(|_| anyhow!("flat-file writer mutex poisoned"))?;
        let (referenced_blk, referenced_rev) = scan()?;
        let (blk_files_removed, blk_freed) = self
            .blocks
            .reclaim_unreferenced_locked(&_blocks, &referenced_blk)?;
        let (rev_files_removed, rev_freed) = self
            .undos
            .reclaim_unreferenced_locked(&_undos, &referenced_rev)?;
        Ok(FlatReclaimStats {
            blk_files_removed,
            rev_files_removed,
            bytes_freed: blk_freed.saturating_add(rev_freed),
        })
    }

    /// Unlink older (`file_no < active_file_no`) `blk` and `rev` segments not referenced by any
    /// surviving LMDB locator. Never unlinks the active segment.
    pub(crate) fn reclaim_unreferenced(
        &self,
        referenced_blk: &HashSet<u32>,
        referenced_rev: &HashSet<u32>,
    ) -> Result<FlatReclaimStats> {
        let (blk_files_removed, blk_freed) = self.blocks.reclaim_unreferenced(referenced_blk)?;
        let (rev_files_removed, rev_freed) = self.undos.reclaim_unreferenced(referenced_rev)?;
        Ok(FlatReclaimStats {
            blk_files_removed,
            rev_files_removed,
            bytes_freed: blk_freed.saturating_add(rev_freed),
        })
    }

    pub(crate) fn set_skip_sync_for_test(&self, skip: bool) {
        self.blocks
            .skip_sync_for_test
            .store(skip, Ordering::Release);
        self.undos.skip_sync_for_test.store(skip, Ordering::Release);
    }

    pub(crate) fn simulate_os_crash_truncate_unsynced(&self) -> Result<usize> {
        let a = self.blocks.simulate_os_crash_truncate_unsynced()?;
        let b = self.undos.simulate_os_crash_truncate_unsynced()?;
        Ok(a + b)
    }

    #[cfg(test)]
    pub(crate) fn active_block_segment_len(&self) -> u64 {
        self.blocks.active_len()
    }
}

fn sync_dir(dir: &Path) {
    #[cfg(unix)]
    if let Ok(d) = File::open(dir) {
        let _ = d.sync_all();
    }
    #[cfg(not(unix))]
    let _ = dir;
}

fn segment_path(dir: &Path, prefix: &str, file_no: u32) -> PathBuf {
    dir.join(format!("{prefix}{file_no:05}.dat"))
}

fn parse_segment_file_no(name: &str, prefix: &str) -> Option<u32> {
    let rest = name.strip_prefix(prefix)?.strip_suffix(".dat")?;
    if rest.is_empty() || !rest.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    rest.parse::<u32>().ok()
}

fn open_append_file(path: &Path) -> Result<File> {
    OpenOptions::new()
        .create(true)
        .append(true)
        .read(true)
        .open(path)
        .with_context(|| format!("open flat-file segment for append {}", path.display()))
}

fn write_all_vectored(file: &mut File, slices: &[IoSlice<'_>]) -> std::io::Result<()> {
    let total: usize = slices.iter().map(|s| s.len()).sum();
    let written = file.write_vectored(slices)?;
    if written == total {
        return Ok(());
    }
    let mut skip = written;
    for slice in slices {
        let bytes: &[u8] = slice;
        if skip >= bytes.len() {
            skip -= bytes.len();
            continue;
        }
        file.write_all(&bytes[skip..])?;
        skip = 0;
    }
    Ok(())
}

#[cfg(unix)]
fn read_exact_at_file(file: &File, mut buf: &mut [u8], mut offset: u64) -> std::io::Result<()> {
    use std::os::unix::fs::FileExt;
    while !buf.is_empty() {
        let n = file.read_at(buf, offset)?;
        if n == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "unexpected EOF reading flat-file record",
            ));
        }
        buf = &mut buf[n..];
        offset += n as u64;
    }
    Ok(())
}

#[cfg(not(unix))]
fn read_exact_at_file(file: &File, buf: &mut [u8], offset: u64) -> std::io::Result<()> {
    use std::io::{Read, Seek, SeekFrom};
    let mut cloned = file.try_clone()?;
    cloned.seek(SeekFrom::Start(offset))?;
    cloned.read_exact(buf)
}

#[cfg(target_os = "linux")]
fn maybe_evict_written_window(st: &mut WriterState) {
    use std::os::unix::io::AsRawFd;
    if st.pos.saturating_sub(st.writeback_issued_through) < DONTNEED_WINDOW_BYTES {
        return;
    }
    let fd = st.file.as_raw_fd();
    // 1. Evict the PREVIOUS window whose async writeback was started one window ago.
    if st.writeback_issued_through > st.dontneed_issued_through {
        let evict_len = (st.writeback_issued_through - st.dontneed_issued_through) as libc::off_t;
        unsafe {
            libc::posix_fadvise(
                fd,
                st.dontneed_issued_through as libc::off_t,
                evict_len,
                libc::POSIX_FADV_DONTNEED,
            );
        }
        st.dontneed_issued_through = st.writeback_issued_through;
    }
    // 2. Kick off non-blocking async writeback on the newly completed window.
    let wb_len = (st.pos - st.writeback_issued_through) as libc::off_t;
    unsafe {
        libc::sync_file_range(
            fd,
            st.writeback_issued_through as libc::off_t,
            wb_len,
            libc::SYNC_FILE_RANGE_WRITE,
        );
    }
    st.writeback_issued_through = st.pos;
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn flat_block_files_roundtrip_and_rollover_and_reopen() {
        let dir = TempDir::new().unwrap();
        // Tiny 96-byte segment cap to force multi-file rollover.
        let store = FlatBlockFiles::open_with_max_file_bytes(dir.path(), 96).unwrap();

        let b1 = vec![0x11u8; 40];
        let b2 = vec![0x22u8; 40];
        let b3 = vec![0x33u8; 40];

        let l1 = store.append_block_blob(&b1).unwrap();
        let l2 = store.append_block_blob(&b2).unwrap();
        let l3 = store.append_block_blob(&b3).unwrap();
        assert_eq!(l1.len(), FLAT_LOCATOR_LEN);
        assert_eq!(FlatLocator::decode(&l1, FLAT_BLK_MAGIC).unwrap().file_no, 0);
        assert_eq!(FlatLocator::decode(&l2, FLAT_BLK_MAGIC).unwrap().file_no, 1);
        assert_eq!(FlatLocator::decode(&l3, FLAT_BLK_MAGIC).unwrap().file_no, 2);

        assert_eq!(store.read_block_blob(&l1).unwrap().unwrap(), b1);
        assert_eq!(store.read_block_blob(&l2).unwrap().unwrap(), b2);
        assert_eq!(store.read_block_blob(&l3).unwrap().unwrap(), b3);

        // Reopen from disk: continues at highest segment without clobbering existing data.
        drop(store);
        let reopened = FlatBlockFiles::open_with_max_file_bytes(dir.path(), 96).unwrap();
        let b4 = vec![0x44u8; 32];
        let l4 = reopened.append_block_blob(&b4).unwrap();
        assert!(FlatLocator::decode(&l4, FLAT_BLK_MAGIC).unwrap().file_no >= 2);
        assert_eq!(reopened.read_block_blob(&l1).unwrap().unwrap(), b1);
        assert_eq!(reopened.read_block_blob(&l2).unwrap().unwrap(), b2);
        assert_eq!(reopened.read_block_blob(&l3).unwrap().unwrap(), b3);
        assert_eq!(reopened.read_block_blob(&l4).unwrap().unwrap(), b4);
    }

    #[test]
    fn flat_block_files_detects_bitrot_via_crc32() {
        let dir = TempDir::new().unwrap();
        let store = FlatBlockFiles::open(dir.path()).unwrap();
        let payload = b"bitcoin block wire bytes sample payload".to_vec();
        let loc_bytes = store.append_block_blob(&payload).unwrap();
        let loc = FlatLocator::decode(&loc_bytes, FLAT_BLK_MAGIC).unwrap();

        // Flip one byte inside blk00000.dat at the payload offset.
        let path = dir.path().join("blk00000.dat");
        let mut raw = fs::read(&path).unwrap();
        raw[loc.offset as usize] ^= 0xFF;
        fs::write(&path, raw).unwrap();

        let err = store.read_block_blob(&loc_bytes).unwrap_err();
        assert!(err.to_string().contains("CRC mismatch"));
    }

    #[test]
    fn oversized_locator_len_is_rejected_before_allocation() {
        let dir = TempDir::new().unwrap();
        let store = FlatBlockFiles::open(dir.path()).unwrap();
        let loc_bytes = store.append_block_blob(b"short payload").unwrap();
        let mut loc = FlatLocator::decode(&loc_bytes, FLAT_BLK_MAGIC).unwrap();
        loc.len = u32::MAX;
        let err = store
            .blocks
            .read(loc)
            .expect_err("a locator past EOF must fail");
        assert!(err.to_string().contains("exceeds"), "{}", err);
    }

    #[test]
    fn empty_locator_payload_still_reads() {
        let dir = TempDir::new().unwrap();
        let store = FlatBlockFiles::open(dir.path()).unwrap();
        let loc_bytes = store.append_block_blob(b"").unwrap();
        assert_eq!(store.read_block_blob(&loc_bytes).unwrap().unwrap(), b"");
    }

    #[test]
    fn flat_block_files_batch_append_idempotent_on_existing_locators() {
        let dir = TempDir::new().unwrap();
        let store = FlatBlockFiles::open(dir.path()).unwrap();
        let existing = store.append_block_blob(b"already offloaded").unwrap();
        let batch = store
            .append_block_blobs_batch(&[existing.as_slice(), b"fresh block payload"])
            .unwrap();
        assert_eq!(batch[0], existing);
        assert_eq!(
            store.read_block_blob(&batch[0]).unwrap().unwrap(),
            b"already offloaded"
        );
        assert_eq!(
            store.read_block_blob(&batch[1]).unwrap().unwrap(),
            b"fresh block payload"
        );
    }

    #[test]
    fn crc32_ieee_matches_reference_bitwise_ieee802_3() {
        fn reference(bytes: &[u8]) -> u32 {
            let mut crc = 0xFFFF_FFFFu32;
            for &b in bytes {
                crc ^= b as u32;
                for _ in 0..8 {
                    crc = if (crc & 1) != 0 {
                        (crc >> 1) ^ 0xEDB8_8320
                    } else {
                        crc >> 1
                    };
                }
            }
            !crc
        }

        // Standard IEEE 802.3 check value for "123456789".
        assert_eq!(crc32_ieee(b"123456789"), 0xCBF4_3926);
        assert_eq!(crc32_ieee(b""), reference(b""));
        for len in [1usize, 7, 15, 16, 31, 64, 127, 257, 4099] {
            let buf: Vec<u8> = (0..len).map(|i| ((i * 37 + 13) & 0xFF) as u8).collect();
            assert_eq!(crc32_ieee(&buf), reference(&buf), "len={len}");
            // Also check unaligned subslice offsets.
            if len > 5 {
                assert_eq!(
                    crc32_ieee(&buf[3..]),
                    reference(&buf[3..]),
                    "unaligned len={len}"
                );
            }
        }
        // Large 1 MiB block-sized buffer matches reference.
        let large: Vec<u8> = (0..1_048_576usize)
            .map(|i| ((i.wrapping_mul(131) ^ (i >> 8)) & 0xFF) as u8)
            .collect();
        assert_eq!(crc32_ieee(&large), reference(&large));
    }
}
