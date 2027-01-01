//! Database abstraction layer
//!
//! Provides a unified interface for different database backends (redb, rocksdb, heed3).
//! Allows switching between storage engines via feature flags.
//!
//! All backends must support the same set of tree names.
//! Module storage has been removed; modules use their own DB at {data_dir}/db/.

use anyhow::{Context, Result};
use std::any::Any;
use std::path::{Path, PathBuf};
use std::sync::Arc;

mod known_trees;
pub use known_trees::{KNOWN_TREE_NAMES, is_removed_module_tree};

#[cfg(feature = "heed3")]
mod heed3_impl;
#[cfg(feature = "heed3")]
pub use heed3_impl::{Heed3Database, Heed3ModuleDatabase, Heed3Tree};
#[cfg(all(test, feature = "heed3"))]
pub(crate) use heed3_impl::{TEST_READ_TXNS, abort_next_three_put_commit};

/// Database abstraction trait
///
/// Provides a unified interface for key-value storage operations
/// that can be implemented by different backends (redb, heed3).
pub trait Database: Send + Sync {
    /// Open a named tree/table
    fn open_tree(&self, name: &str) -> Result<Box<dyn Tree>>;

    /// Return the filesystem root of this database, if it is file-backed.
    ///
    /// For Heed3/LMDB this is the directory that contains the `heed3/` subdirectory (i.e. the
    /// parent of `<root>/heed3/`). Used by callers that need to place ancillary data (e.g. a
    /// separate IBD UTXO store) alongside the main database.
    ///
    /// Returns `None` for in-memory or non-file-backed backends.
    fn storage_root_path(&self) -> Option<PathBuf> {
        None
    }

    /// Flush all pending writes
    fn flush(&self) -> Result<()>;

    /// Optional: reduce RocksDB background work / shrink caches when IBD reports memory pressure.
    /// `level_u8` is `PressureLevel` as `u8` (see `parallel_ibd::memory`).
    fn ibd_memory_pressure_tick(&self, _level_u8: u8) {}

    /// Estimated MiB of file-backed database pages that may be resident in the process RSS.
    ///
    /// For Heed3/LMDB this is the size of `data.mdb` on disk: those pages show up in
    /// `VmRSS` as file-backed resident memory and cannot be freed by UTXO cache eviction.
    /// `MemoryGuard` uses this value to deduct expected file-backed pages from the anonymous
    /// RSS budget so the adaptive cache cap doesn't chase a phantom target.
    ///
    /// Returns 0 for backends without a single-file layout or on I/O error.
    fn db_file_size_mb(&self) -> u64 {
        0
    }

    /// Enable or disable IBD write-optimisation (e.g. `MDB_NOSYNC` for Heed3/LMDB).
    ///
    /// When `enable=true` (IBD start), per-commit `fdatasync` is skipped so that block-data
    /// writes — which can issue hundreds of commits per flush cycle — complete in milliseconds
    /// instead of 30–90 s. Durability is provided by `flush()` calls at UTXO watermark
    /// boundaries; block data can be re-downloaded on crash.
    ///
    /// When `enable=false` (IBD end), the backend returns to its normal sync policy. Callers
    /// **must** call `flush()` after disabling to ensure all in-flight writes are durable.
    ///
    /// Default implementation is a no-op (safe for backends that do not support this).
    fn set_ibd_nosync(&self, _enable: bool) -> Result<()> {
        Ok(())
    }

    /// For backend-specific fast paths (e.g. cross-column-family RocksDB `WriteBatch`).
    fn as_any(&self) -> &dyn Any;
}

/// Tree/Table abstraction trait
///
/// Represents a named collection of key-value pairs within a database.
pub trait Tree: Send + Sync {
    /// Insert a key-value pair
    fn insert(&self, key: &[u8], value: &[u8]) -> Result<()>;

    /// Get a value by key
    fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>>;

    /// Batch get: fetch multiple keys in one call. Default impl does sequential get.
    /// RocksDB overrides with multi_get_cf for much faster bulk reads (avoids per-key overhead).
    fn get_many(&self, keys: &[&[u8]]) -> Result<Vec<Option<Vec<u8>>>> {
        let mut results = Vec::with_capacity(keys.len());
        for key in keys {
            results.push(self.get(key)?);
        }
        Ok(results)
    }

    /// Like `get_many` but requests that the backend skip populating its block cache.
    ///
    /// Use for IBD prefetch reads: each UTXO is loaded once, used for one block, then the
    /// entry is retired. Filling the UTXO block cache (128 MB on 16 GB hosts) with these
    /// cold SST data blocks evicts hot recently-written blocks that subsequent prefetch rounds
    /// are more likely to re-read. Setting `fill_cache = false` leaves the cache state
    /// unchanged and avoids an unnecessary cache-insertion cost per key.
    ///
    /// Default: delegates to `get_many` (correct for all non-RocksDB backends, and for
    /// RocksDB builds where the opt path is not compiled in).
    fn get_many_no_cache(&self, keys: &[&[u8]]) -> Result<Vec<Option<Vec<u8>>>> {
        self.get_many(keys)
    }

    /// Remove a key-value pair
    fn remove(&self, key: &[u8]) -> Result<()>;

    /// Check if a key exists
    fn contains_key(&self, key: &[u8]) -> Result<bool>;

    /// Clear all entries
    fn clear(&self) -> Result<()>;

    /// Get number of entries
    fn len(&self) -> Result<usize>;

    /// Check if tree is empty
    fn is_empty(&self) -> Result<bool> {
        Ok(self.len()? == 0)
    }

    /// Flush in-memory (memtable) data for this tree to durable on-disk storage.
    /// Required before writing a persistence marker when writes used `commit_no_wal`.
    fn flush_to_disk(&self) -> Result<()> {
        Ok(())
    }

    /// Downcast to the concrete `Heed3Tree` for zero-copy mmap reads.
    ///
    /// Returns `Some` only when the underlying backend is heed3/LMDB. All other backends
    /// return `None` and callers fall back to the standard `get_many_no_cache` path.
    ///
    /// Used by [`crate::storage::disk_utxo::load_keys_from_disk`] and
    /// [`crate::storage::utxostore::UtxoStore::get_utxo`] for the IBD zero-copy fast path.
    #[cfg(feature = "heed3")]
    fn as_heed3_tree(&self) -> Option<&heed3_impl::Heed3Tree> {
        None
    }

    /// Iterate over all key-value pairs
    fn iter(&self) -> Box<dyn Iterator<Item = Result<(Vec<u8>, Vec<u8>)>> + '_>;

    /// Inclusive key range. Default walks `iter`; backends override with a seek.
    fn range(
        &self,
        start: &[u8],
        end_inclusive: &[u8],
    ) -> Box<dyn Iterator<Item = Result<(Vec<u8>, Vec<u8>)>> + '_> {
        let start = start.to_vec();
        let end = end_inclusive.to_vec();
        Box::new(self.iter().filter_map(move |item| match item {
            Ok((key, value))
                if key.as_slice() >= start.as_slice() && key.as_slice() <= end.as_slice() =>
            {
                Some(Ok((key, value)))
            }
            Ok(_) => None,
            Err(error) => Some(Err(error)),
        }))
    }

    /// At most `limit` keys in the inclusive range `[start, end_inclusive]`.
    /// Backends override this so they stop scanning at `limit` and skip value copies.
    fn range_keys_limit(
        &self,
        start: &[u8],
        end_inclusive: &[u8],
        limit: usize,
    ) -> Result<Vec<Vec<u8>>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        self.range(start, end_inclusive)
            .take(limit)
            .map(|item| item.map(|(key, _)| key))
            .collect()
    }

    /// Bulk-load pre-sorted key-value pairs in a single operation.
    ///
    /// `sorted_kv` **must** be in lexicographically ascending key order (same comparator as the
    /// tree). Violating this constraint may produce silent data corruption on SST-based backends.
    ///
    /// Default implementation uses batched `batch().commit_no_wal()` writes (correct on all
    /// backends). The RocksDB backend overrides this with `SstFileWriter` +
    /// `ingest_external_file_cf` for 10–50× higher throughput at millions of entries — the
    /// primary speedup for the IBD checkpoint export at heights ≥ 300k.
    fn bulk_load_sorted_kv(&self, sorted_kv: &[(Vec<u8>, Vec<u8>)]) -> Result<()> {
        const BATCH: usize = 10_000;
        let mut i = 0;
        while i < sorted_kv.len() {
            let end = (i + BATCH).min(sorted_kv.len());
            let mut b = self.batch()?;
            for (k, v) in &sorted_kv[i..end] {
                b.put(k, v);
            }
            b.commit_no_wal()?;
            i = end;
        }
        Ok(())
    }

    /// Create a batch writer for efficient bulk operations
    ///
    /// Batch writes are 10-100x faster than individual inserts because they
    /// commit all operations in a single transaction instead of one per operation.
    ///
    /// # Example
    /// ```ignore
    /// let mut batch = tree.batch()?;
    /// for (key, value) in items {
    ///     batch.put(key, value);
    /// }
    /// batch.commit()?;  // Single atomic commit
    /// ```
    ///
    /// Returns `Err` if a batch cannot be created (e.g. RocksDB column family missing).
    fn batch(&self) -> Result<Box<dyn BatchWriter + '_>>;
}

/// Batch writer for efficient bulk database operations
///
/// Accumulates multiple put/delete operations and commits them atomically.
/// This is critical for IBD performance where we need to update thousands
/// of UTXO entries per block.
///
/// # Performance
/// - Individual Tree::insert(): ~1ms per operation (transaction overhead)
/// - BatchWriter: ~1ms total for thousands of operations (single transaction)
///
/// # Atomicity
/// All operations in a batch are committed atomically - either all succeed
/// or none do. This ensures database consistency even on crash.
pub trait BatchWriter {
    /// Add a key-value pair to the batch
    fn put(&mut self, key: &[u8], value: &[u8]);

    /// Mark a key for deletion in the batch
    fn delete(&mut self, key: &[u8]);

    /// Commit all batched operations atomically
    ///
    /// Returns Ok(()) if all operations were applied successfully.
    /// On error, no operations are applied (atomic rollback).
    fn commit(self: Box<Self>) -> Result<()>;

    /// Commit without Write-Ahead Log (WAL).
    /// Safe for IBD where crash recovery re-downloads from peers.
    /// Default: falls back to `commit()`.
    fn commit_no_wal(self: Box<Self>) -> Result<()> {
        self.commit()
    }

    /// Get the number of pending operations in the batch
    fn len(&self) -> usize;

    /// Check if the batch is empty
    fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// Apply puts and deletes in one LMDB transaction when every tree is heed3.
///
/// Other backends apply the operations one commit at a time.
pub fn commit_keyed(ops: &[(&dyn Tree, &[u8], Option<&[u8]>)]) -> Result<()> {
    if ops.is_empty() {
        return Ok(());
    }
    #[cfg(feature = "heed3")]
    if ops
        .iter()
        .all(|(tree, _, _)| tree.as_heed3_tree().is_some())
    {
        let trees: Vec<&Heed3Tree> = ops
            .iter()
            .map(|(tree, _, _)| tree.as_heed3_tree().expect("heed3 tree"))
            .collect();
        let writes: Vec<heed3_impl::SharedWrite<'_>> = ops
            .iter()
            .enumerate()
            .map(|(index, (_, key, value))| heed3_impl::SharedWrite {
                tree: trees[index],
                key,
                value: *value,
            })
            .collect();
        return Heed3Tree::commit_shared(&writes);
    }
    for (tree, key, value) in ops {
        match value {
            Some(bytes) => tree.insert(key, bytes)?,
            None => tree.remove(key)?,
        }
    }
    Ok(())
}

/// Clear trees in one LMDB transaction when every tree is heed3.
pub fn clear_trees(trees: &[&dyn Tree]) -> Result<()> {
    if trees.is_empty() {
        return Ok(());
    }
    #[cfg(feature = "heed3")]
    if trees.iter().all(|tree| tree.as_heed3_tree().is_some()) {
        let heed: Vec<&Heed3Tree> = trees
            .iter()
            .map(|tree| tree.as_heed3_tree().expect("heed3 tree"))
            .collect();
        return Heed3Tree::clear_shared(&heed);
    }
    for tree in trees {
        tree.clear()?;
    }
    Ok(())
}

/// Database backend type
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DatabaseBackend {
    Sled,
    Redb,
    RocksDB,
    Heed3,
}

/// String passed to module subprocesses as `MODULE_CONFIG_DATABASE_BACKEND` / `database_backend` merge key.
///
/// Generic module `ModuleDb` / [`open_module_db`](blvm_sdk::module::database::open_module_db) needs
/// dynamic `open_tree()`. heed3 is that backend. The node's
/// **RocksDB / Redb / heed3 chain** backend must **not** be forwarded as-is for RocksDB/Redb
/// (older `blvm-sdk` builds could mis-handle it). The default is **heed3** for every chain
/// backend. Override with
/// [`ModuleConfig::module_database_backend`](crate::config::ModuleConfig::module_database_backend).
pub fn module_subprocess_database_backend_preference(
    chain_backend: DatabaseBackend,
    modules_table_override: Option<&str>,
) -> String {
    if let Some(raw) = modules_table_override {
        let t = raw.trim();
        if !t.is_empty() {
            if t.eq_ignore_ascii_case("auto") {
                return module_subprocess_kv_backend_default(chain_backend);
            }
            return t.to_string();
        }
    }
    module_subprocess_kv_backend_default(chain_backend)
}

/// Default backend for module-process KV (`open_module_db`): dynamic `open_tree` only.
fn module_subprocess_kv_backend_default(_chain_backend: DatabaseBackend) -> String {
    "heed3".to_string()
}

/// Resolve config backend to concrete DatabaseBackend.
/// Returns Err if the requested backend's feature is not enabled.
pub fn backend_from_config(
    config: crate::config::DatabaseBackendConfig,
) -> Result<DatabaseBackend> {
    use crate::config::DatabaseBackendConfig;
    match config {
        DatabaseBackendConfig::Sled => {
            Err(anyhow::anyhow!("Sled backend has been removed; use heed3"))
        }
        DatabaseBackendConfig::Redb => {
            #[cfg(feature = "redb")]
            return Ok(DatabaseBackend::Redb);
            #[cfg(not(feature = "redb"))]
            return Err(anyhow::anyhow!(
                "Redb backend not available (feature not enabled)"
            ));
        }
        DatabaseBackendConfig::Rocksdb => {
            #[cfg(feature = "rocksdb")]
            return Ok(DatabaseBackend::RocksDB);
            #[cfg(not(feature = "rocksdb"))]
            return Err(anyhow::anyhow!(
                "RocksDB backend not available (build with --features rocksdb)"
            ));
        }
        DatabaseBackendConfig::Heed3 => {
            #[cfg(feature = "heed3")]
            return Ok(DatabaseBackend::Heed3);
            #[cfg(not(feature = "heed3"))]
            return Err(anyhow::anyhow!(
                "heed3/LMDB backend not available (build with --features heed3)"
            ));
        }
        DatabaseBackendConfig::Auto => Ok(default_backend()),
    }
}

/// Create a database instance based on backend type.
pub fn create_database<P: AsRef<Path>>(
    data_dir: P,
    backend: DatabaseBackend,
    storage_config: Option<&crate::config::StorageConfig>,
) -> Result<Box<dyn Database>> {
    match backend {
        DatabaseBackend::Sled => Err(anyhow::anyhow!("Sled backend has been removed; use heed3")),
        #[cfg(feature = "redb")]
        DatabaseBackend::Redb => Ok(Box::new(redb_impl::RedbDatabase::new(
            data_dir,
            storage_config,
        )?)),
        #[cfg(not(feature = "redb"))]
        DatabaseBackend::Redb => Err(anyhow::anyhow!(
            "Redb backend not available (feature not enabled)"
        )),
        #[cfg(feature = "rocksdb")]
        DatabaseBackend::RocksDB => Ok(Box::new(rocksdb_impl::RocksDBDatabase::new(
            data_dir,
            storage_config,
        )?)),
        #[cfg(not(feature = "rocksdb"))]
        DatabaseBackend::RocksDB => Err(anyhow::anyhow!(
            "RocksDB backend not available (feature not enabled)"
        )),
        #[cfg(feature = "heed3")]
        DatabaseBackend::Heed3 => Ok(Box::new(heed3_impl::Heed3Database::new(
            data_dir,
            storage_config,
        )?)),
        #[cfg(not(feature = "heed3"))]
        DatabaseBackend::Heed3 => Err(anyhow::anyhow!(
            "heed3/LMDB backend not available (build with --features heed3)"
        )),
    }
}

/// Create a database instance optimised for parallel IBD.
///
/// For single-writer backends (Heed3/LMDB) this enables `MDB_NOSYNC` so every commit skips
/// `fdatasync`. Block storage does not need per-commit durability during IBD; blocks can be
/// re-downloaded on crash. The UTXO watermark path uses an explicit `flush_disk()` call
/// (→ `force_sync()`) for correctness — that is unaffected by `MDB_NOSYNC`.
///
/// For all other backends, falls back to `create_database`.
pub fn create_database_for_ibd<P: AsRef<Path>>(
    data_dir: P,
    backend: DatabaseBackend,
    storage_config: Option<&crate::config::StorageConfig>,
) -> Result<Box<dyn Database>> {
    #[cfg(feature = "heed3")]
    if backend == DatabaseBackend::Heed3 {
        return Ok(Box::new(heed3_impl::Heed3Database::new_for_ibd(
            data_dir,
            storage_config,
        )?));
    }
    create_database(data_dir, backend, storage_config)
}

/// Subdirectory name used for the standalone IBD UTXO LMDB (relative to the node data dir).
///
/// Keeping the IBD UTXO store in a SEPARATE, fresh LMDB environment prevents the free-list
/// bloat problem that occurs when `ibd_utxos.clear()` frees millions of pages scattered
/// throughout the main 400+ GB block-store LMDB. Reusing those freed pages requires random
/// disk reads (page faults at ~89% miss rate), making each 200k-op write transaction take
/// 40+ seconds. A separate file allocates pages sequentially → fast writes (~1s per batch).
pub const IBD_UTXO_STORE_SUBDIR: &str = "ibd_utxo_store";

/// Whether legacy standalone `ibd_utxo_store/data.mdb` exists with non-trivial size.
///
/// Does not open the LMDB environment (avoids 128 GiB mmap reservation on engine-mode startup).
pub fn legacy_ibd_utxo_standalone_has_data(data_dir: &Path) -> bool {
    let mdb = data_dir.join(IBD_UTXO_STORE_SUBDIR).join("data.mdb");
    mdb.metadata().map(|m| m.len() > 4096).unwrap_or(false)
}

/// Create a standalone Heed3/LMDB database for IBD UTXO storage only.
///
/// Opens the database at `utxo_dir` (typically `<data_dir>/ibd_utxo_store/`) with IBD write
/// optimizations (`MDB_NOSYNC`) and a map size suitable for the UTXO set only (no block data).
/// At h=956k the live UTXO set is ~12 GB; 32 GB provides comfortable headroom.
///
/// Falls back to a no-op stub on non-Heed3 builds.
pub fn create_ibd_utxo_standalone_db<P: AsRef<Path>>(utxo_dir: P) -> Result<Box<dyn Database>> {
    std::fs::create_dir_all(utxo_dir.as_ref()).with_context(|| {
        format!(
            "create_ibd_utxo_standalone_db: failed to create directory {:?}",
            utxo_dir.as_ref()
        )
    })?;
    #[cfg(feature = "heed3")]
    {
        use heed3_impl::Heed3Database;
        // Use IBD mode (MDB_NOSYNC) but with a 32 GB map ceiling — enough for the full UTXO set
        // through the end of IBD without the hundreds of GBs reserved for block data.
        // BLVM_IBD_UTXO_MAP_SIZE_MB lets operators override this on constrained hardware.
        const IBD_UTXO_MAP_SIZE_MB_DEFAULT: usize = 32_768; // 32 GB
        let map_size_mb: usize = std::env::var("BLVM_IBD_UTXO_MAP_SIZE_MB")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(IBD_UTXO_MAP_SIZE_MB_DEFAULT);
        let result = Heed3Database::new_for_ibd_with_map_size_mb(utxo_dir, None, map_size_mb);
        Ok(Box::new(result?))
    }
    #[cfg(not(feature = "heed3"))]
    {
        // Non-Heed3 builds: fall back to the default backend (if any).
        // In practice blvm-node always builds with heed3 for IBD.
        Err(anyhow::anyhow!(
            "create_ibd_utxo_standalone_db: heed3 feature not enabled; \
             standalone IBD UTXO LMDB requires Heed3"
        ))
    }
}

/// Try to open a **module-process** KV store (dynamic `open_tree()` names).
///
/// Opens the heed3 module LMDB env (dynamic named DBs).
pub fn try_create_module_kv_database<P: AsRef<Path>>(db_path: P) -> Result<Box<dyn Database>> {
    try_create_module_kv_database_with_preference(db_path, None)
}

/// Open module KV with an optional preferred backend (must support dynamic `open_tree`).
pub fn try_create_module_kv_database_with_preference<P: AsRef<Path>>(
    db_path: P,
    _preferred: Option<DatabaseBackend>,
) -> Result<Box<dyn Database>> {
    let db_path = db_path.as_ref();

    #[cfg(not(feature = "heed3"))]
    {
        let _ = db_path;
        return Err(anyhow::anyhow!(
            "No dynamic module KV backend compiled into blvm-node (enable `heed3`)"
        ));
    }
    #[cfg(feature = "heed3")]
    {
        heed3_impl::Heed3ModuleDatabase::new(db_path, None)
            .map(|db| Box::new(db) as Box<dyn Database>)
    }
}

/// Detect the active backend from a live [`Database`] handle (downcast on `as_any`).
pub fn detect_backend_from_db(db: &dyn Database) -> DatabaseBackend {
    #[cfg(feature = "rocksdb")]
    {
        if db
            .as_any()
            .downcast_ref::<rocksdb_impl::RocksDBDatabase>()
            .is_some()
        {
            return DatabaseBackend::RocksDB;
        }
    }
    #[cfg(feature = "heed3")]
    {
        if db.as_any().downcast_ref::<Heed3Database>().is_some() {
            return DatabaseBackend::Heed3;
        }
    }
    #[cfg(feature = "redb")]
    {
        if db
            .as_any()
            .downcast_ref::<redb_impl::RedbDatabase>()
            .is_some()
        {
            return DatabaseBackend::Redb;
        }
    }
    default_backend()
}

/// Get default database backend
///
/// When `heed3` is enabled, returns heed3 (LMDB + rkyv zero-copy UTXO reads). Otherwise RocksDB
/// when compiled in, then Redb.
pub fn default_backend() -> DatabaseBackend {
    #[cfg(feature = "heed3")]
    return DatabaseBackend::Heed3;
    #[cfg(all(not(feature = "heed3"), feature = "rocksdb"))]
    return DatabaseBackend::RocksDB;
    #[cfg(all(not(feature = "heed3"), not(feature = "rocksdb"), feature = "redb"))]
    return DatabaseBackend::Redb;
    #[cfg(all(
        not(feature = "heed3"),
        not(feature = "rocksdb"),
        not(feature = "redb")
    ))]
    compile_error!("At least one storage backend must be enabled (rocksdb, redb, or heed3)");
    #[allow(unreachable_code)]
    DatabaseBackend::Redb // Only for cfg exhaustiveness; one of the above returns always runs
}

/// Get fallback database backend
///
/// Returns an alternative backend if the primary fails.
/// Returns None if no fallback is available.
pub fn fallback_backend(primary: DatabaseBackend) -> Option<DatabaseBackend> {
    match primary {
        DatabaseBackend::Redb => {
            #[cfg(feature = "rocksdb")]
            {
                Some(DatabaseBackend::RocksDB)
            }
            #[cfg(not(feature = "rocksdb"))]
            {
                None
            }
        }
        DatabaseBackend::Sled => {
            #[cfg(feature = "redb")]
            {
                Some(DatabaseBackend::Redb)
            }
            #[cfg(all(not(feature = "redb"), feature = "rocksdb"))]
            {
                Some(DatabaseBackend::RocksDB)
            }
            #[cfg(all(not(feature = "redb"), not(feature = "rocksdb")))]
            {
                None
            }
        }
        DatabaseBackend::RocksDB => {
            #[cfg(feature = "redb")]
            {
                Some(DatabaseBackend::Redb)
            }
            #[cfg(all(not(feature = "redb"), feature = "heed3"))]
            {
                Some(DatabaseBackend::Heed3)
            }
            #[cfg(all(not(feature = "redb"), not(feature = "heed3")))]
            {
                None
            }
        }
        DatabaseBackend::Heed3 => {
            #[cfg(feature = "rocksdb")]
            {
                Some(DatabaseBackend::RocksDB)
            }
            #[cfg(all(not(feature = "rocksdb"), feature = "redb"))]
            {
                Some(DatabaseBackend::Redb)
            }
            #[cfg(all(not(feature = "rocksdb"), not(feature = "redb")))]
            {
                None
            }
        }
    }
}

// Redb implementation
#[cfg(feature = "redb")]
pub(crate) mod redb_impl {
    use super::{BatchWriter, Database, Tree};
    use anyhow::Result;
    use blvm_storage_fence::redb::{Database as RedbDb, ReadableTable, TableDefinition};
    use std::path::Path;
    use std::sync::Arc;

    // Pre-defined table definitions for all known trees
    // Redb requires static table definitions, so we pre-define all possible tables
    static BLOCKS_TABLE: TableDefinition<&[u8], &[u8]> = TableDefinition::new("blocks");
    static HEADERS_TABLE: TableDefinition<&[u8], &[u8]> = TableDefinition::new("headers");
    static HEIGHT_INDEX_TABLE: TableDefinition<&[u8], &[u8]> = TableDefinition::new("height_index");
    static HASH_TO_HEIGHT_TABLE: TableDefinition<&[u8], &[u8]> =
        TableDefinition::new("hash_to_height");
    static WITNESSES_TABLE: TableDefinition<&[u8], &[u8]> = TableDefinition::new("witnesses");
    static RECENT_HEADERS_TABLE: TableDefinition<&[u8], &[u8]> =
        TableDefinition::new("recent_headers");
    static UTXOS_TABLE: TableDefinition<&[u8], &[u8]> = TableDefinition::new("utxos");
    static IBD_UTXOS_TABLE: TableDefinition<&[u8], &[u8]> = TableDefinition::new("ibd_utxos");
    static SPENT_OUTPUTS_TABLE: TableDefinition<&[u8], &[u8]> =
        TableDefinition::new("spent_outputs");
    static CHAIN_INFO_TABLE: TableDefinition<&[u8], &[u8]> = TableDefinition::new("chain_info");
    static WORK_CACHE_TABLE: TableDefinition<&[u8], &[u8]> = TableDefinition::new("work_cache");
    static TX_BY_HASH_TABLE: TableDefinition<&[u8], &[u8]> = TableDefinition::new("tx_by_hash");
    static TX_BY_WTXID_TABLE: TableDefinition<&[u8], &[u8]> = TableDefinition::new("tx_by_wtxid");
    static TX_BY_BLOCK_TABLE: TableDefinition<&[u8], &[u8]> = TableDefinition::new("tx_by_block");
    static TX_METADATA_TABLE: TableDefinition<&[u8], &[u8]> = TableDefinition::new("tx_metadata");
    static ADDRESS_TX_INDEX_TABLE: TableDefinition<&[u8], &[u8]> =
        TableDefinition::new("address_tx_index");
    static ADDRESS_OUTPUT_INDEX_TABLE: TableDefinition<&[u8], &[u8]> =
        TableDefinition::new("address_output_index");
    static ADDRESS_INPUT_INDEX_TABLE: TableDefinition<&[u8], &[u8]> =
        TableDefinition::new("address_input_index");
    static VALUE_INDEX_TABLE: TableDefinition<&[u8], &[u8]> = TableDefinition::new("value_index");
    static INVALID_BLOCKS_TABLE: TableDefinition<&[u8], &[u8]> =
        TableDefinition::new("invalid_blocks");
    static CHAIN_TIPS_TABLE: TableDefinition<&[u8], &[u8]> = TableDefinition::new("chain_tips");
    static BLOCK_METADATA_TABLE: TableDefinition<&[u8], &[u8]> =
        TableDefinition::new("block_metadata");
    static BLOCK_WITNESSED_TABLE: TableDefinition<&[u8], &[u8]> =
        TableDefinition::new("block_witnessed");
    static BLOCK_UNDO_TABLE: TableDefinition<&[u8], &[u8]> = TableDefinition::new("block_undo");
    static BLOCK_INDEX_TABLE: TableDefinition<&[u8], &[u8]> = TableDefinition::new("block_index");
    static CHAINWORK_CACHE_TABLE: TableDefinition<&[u8], &[u8]> =
        TableDefinition::new("chainwork_cache");
    static UTXO_STATS_CACHE_TABLE: TableDefinition<&[u8], &[u8]> =
        TableDefinition::new("utxo_stats_cache");
    static NETWORK_HASHRATE_CACHE_TABLE: TableDefinition<&[u8], &[u8]> =
        TableDefinition::new("network_hashrate_cache");
    static UTXO_COMMITMENTS_TABLE: TableDefinition<&[u8], &[u8]> =
        TableDefinition::new("utxo_commitments");
    static TIP_SMT_BRANCHES_TABLE: TableDefinition<&[u8], &[u8]> =
        TableDefinition::new("tip_smt_branches");
    static TIP_SMT_LEAVES_TABLE: TableDefinition<&[u8], &[u8]> =
        TableDefinition::new("tip_smt_leaves");
    static TIP_SMT_META_TABLE: TableDefinition<&[u8], &[u8]> = TableDefinition::new("tip_smt_meta");
    static COIN_SKIP_INDEX_TABLE: TableDefinition<&[u8], &[u8]> =
        TableDefinition::new("coin_skip_index");
    static UTXO_COMMITMENT_SNAPSHOT_TABLE: TableDefinition<&[u8], &[u8]> =
        TableDefinition::new("utxo_commitment_snapshot");
    static COMMITMENT_HEIGHT_INDEX_TABLE: TableDefinition<&[u8], &[u8]> =
        TableDefinition::new("commitment_height_index");
    static PRUNE_UTXO_SNAPSHOT_TABLE: TableDefinition<&[u8], &[u8]> =
        TableDefinition::new("prune_utxo_snapshot");
    // Payment system tables
    static VAULTS_TABLE: TableDefinition<&[u8], &[u8]> = TableDefinition::new("vaults");
    static POOLS_TABLE: TableDefinition<&[u8], &[u8]> = TableDefinition::new("pools");
    static BATCHES_TABLE: TableDefinition<&[u8], &[u8]> = TableDefinition::new("batches");
    static MODULE_TIMERS_TABLE: TableDefinition<&[u8], &[u8]> =
        TableDefinition::new("module_timers");
    static MODULE_TIMER_JOURNAL_TABLE: TableDefinition<&[u8], &[u8]> =
        TableDefinition::new("module_timer_journal");
    // Module DB tables (used by blvm-sdk open_module_db)
    static SCHEMA_TABLE: TableDefinition<&[u8], &[u8]> = TableDefinition::new("schema");
    static ITEMS_TABLE: TableDefinition<&[u8], &[u8]> = TableDefinition::new("items");
    // Test-only tables (used by storage_tests.rs)
    static TEST_ABC123_STATE: TableDefinition<&[u8], &[u8]> =
        TableDefinition::new("test_abc123_state");
    static TEST_XYZ789_STATE: TableDefinition<&[u8], &[u8]> =
        TableDefinition::new("test_xyz789_state");
    static TEST123_CACHE: TableDefinition<&[u8], &[u8]> = TableDefinition::new("test123_cache");
    static TEST456_DATA: TableDefinition<&[u8], &[u8]> = TableDefinition::new("test456_data");
    static TEST_MOD123_STATE: TableDefinition<&[u8], &[u8]> =
        TableDefinition::new("test_mod123_state");
    static TEST_MOD123_CACHE: TableDefinition<&[u8], &[u8]> =
        TableDefinition::new("test_mod123_cache");
    static TEST_STATE_A: TableDefinition<&[u8], &[u8]> = TableDefinition::new("test_state_a");
    static TEST_STATE_B: TableDefinition<&[u8], &[u8]> = TableDefinition::new("test_state_b");
    pub struct RedbDatabase {
        db: Arc<RedbDb>,
    }

    impl RedbDatabase {
        pub fn new<P: AsRef<Path>>(
            data_dir: P,
            storage_config: Option<&crate::config::StorageConfig>,
        ) -> Result<Self> {
            use std::sync::Mutex;
            // Global mutex to serialize database creation (prevents lock conflicts in tests)
            static DB_CREATE_MUTEX: Mutex<()> = Mutex::new(());
            tracing::info!("[REDB] Acquiring DB_CREATE_MUTEX...");
            let _guard = DB_CREATE_MUTEX.lock().unwrap();
            tracing::info!("[REDB] DB_CREATE_MUTEX acquired");

            // redb cache size: ENV > config > default 450 (matches Core -dbcache, 12-factor)
            let dbcache_mb: usize = std::env::var("BLVM_DBCACHE_MB")
                .ok()
                .and_then(|s| s.parse().ok())
                .or_else(|| storage_config.map(|s| s.dbcache_mb))
                .unwrap_or(450);
            let dbcache_bytes = dbcache_mb.saturating_mul(1024).saturating_mul(1024);
            let mut builder = RedbDb::builder();
            builder.set_cache_size(dbcache_bytes);
            tracing::info!(
                "[REDB] Cache size: {} MB (set via BLVM_DBCACHE_MB or config)",
                dbcache_mb
            );

            let db_path = data_dir.as_ref().join("redb.db");
            tracing::info!("[REDB] Database path: {:?}", db_path);
            tracing::info!(
                "[REDB] Database path absolute: {:?}",
                std::fs::canonicalize(&db_path).unwrap_or_else(|_| db_path.clone())
            );
            let exists = db_path.exists();
            tracing::info!("[REDB] db_path.exists() = {}", exists);
            // Try to open existing database first, then create if it doesn't exist
            let db = if exists {
                // Gather diagnostic information about the database file
                let file_size = std::fs::metadata(&db_path).map(|m| m.len()).unwrap_or(0);
                let file_size_mb = file_size / (1024 * 1024);
                tracing::info!(
                    "[REDB] Database file exists, size: {} MB ({})",
                    file_size_mb,
                    file_size
                );

                // Check if database is locked by another process
                // redb uses file locking, so if another process has it open, open() will fail immediately
                tracing::info!(
                    "[REDB] Attempting to open database (this may take time for large databases)..."
                );
                tracing::info!(
                    "[REDB] Note: redb validates checksums on open, which can be slow for large databases"
                );
                tracing::info!(
                    "[REDB] If this hangs, redb may be performing crash recovery validation"
                );

                use std::time::Instant;
                let start_time = Instant::now();

                // Open the database - this may take time for large databases
                // redb performs checksum validation during open, especially after crashes
                let open_result = builder.open(&db_path);

                let elapsed = start_time.elapsed();
                tracing::info!("[REDB] Database open completed in {:?}", elapsed);

                match open_result {
                    Ok(db) => {
                        tracing::info!(
                            "[REDB] Database opened successfully in {:?}, opening tables...",
                            elapsed
                        );
                        // Database exists and is openable, use it
                        let table_start = Instant::now();
                        let write_txn = db.begin_write()?;
                        {
                            // Open all tables to ensure they exist
                            let _ = write_txn.open_table(BLOCKS_TABLE)?;
                            let _ = write_txn.open_table(HEADERS_TABLE)?;
                            let _ = write_txn.open_table(HEIGHT_INDEX_TABLE)?;
                            let _ = write_txn.open_table(HASH_TO_HEIGHT_TABLE)?;
                            let _ = write_txn.open_table(WITNESSES_TABLE)?;
                            let _ = write_txn.open_table(RECENT_HEADERS_TABLE)?;
                            let _ = write_txn.open_table(UTXOS_TABLE)?;
                            let _ = write_txn.open_table(IBD_UTXOS_TABLE)?;
                            let _ = write_txn.open_table(SPENT_OUTPUTS_TABLE)?;
                            let _ = write_txn.open_table(CHAIN_INFO_TABLE)?;
                            let _ = write_txn.open_table(WORK_CACHE_TABLE)?;
                            let _ = write_txn.open_table(TX_BY_HASH_TABLE)?;
                            let _ = write_txn.open_table(TX_BY_WTXID_TABLE)?;
                            let _ = write_txn.open_table(TX_BY_BLOCK_TABLE)?;
                            let _ = write_txn.open_table(TX_METADATA_TABLE)?;
                            let _ = write_txn.open_table(ADDRESS_TX_INDEX_TABLE)?;
                            let _ = write_txn.open_table(ADDRESS_OUTPUT_INDEX_TABLE)?;
                            let _ = write_txn.open_table(ADDRESS_INPUT_INDEX_TABLE)?;
                            let _ = write_txn.open_table(VALUE_INDEX_TABLE)?;
                            // Payment system tables
                            let _ = write_txn.open_table(VAULTS_TABLE)?;
                            let _ = write_txn.open_table(POOLS_TABLE)?;
                            let _ = write_txn.open_table(BATCHES_TABLE)?;
                            let _ = write_txn.open_table(MODULE_TIMERS_TABLE)?;
                            let _ = write_txn.open_table(MODULE_TIMER_JOURNAL_TABLE)?;
                            // Module storage table
                            let _ = write_txn.open_table(INVALID_BLOCKS_TABLE)?;
                            let _ = write_txn.open_table(CHAIN_TIPS_TABLE)?;
                            let _ = write_txn.open_table(BLOCK_METADATA_TABLE)?;
                            let _ = write_txn.open_table(BLOCK_WITNESSED_TABLE)?;
                            let _ = write_txn.open_table(BLOCK_UNDO_TABLE)?;
                            let _ = write_txn.open_table(BLOCK_INDEX_TABLE)?;
                            let _ = write_txn.open_table(CHAINWORK_CACHE_TABLE)?;
                            let _ = write_txn.open_table(UTXO_STATS_CACHE_TABLE)?;
                            let _ = write_txn.open_table(NETWORK_HASHRATE_CACHE_TABLE)?;
                            let _ = write_txn.open_table(UTXO_COMMITMENTS_TABLE)?;
                            let _ = write_txn.open_table(TIP_SMT_BRANCHES_TABLE)?;
                            let _ = write_txn.open_table(TIP_SMT_LEAVES_TABLE)?;
                            let _ = write_txn.open_table(TIP_SMT_META_TABLE)?;
                            let _ = write_txn.open_table(COIN_SKIP_INDEX_TABLE)?;
                            let _ = write_txn.open_table(UTXO_COMMITMENT_SNAPSHOT_TABLE)?;
                            let _ = write_txn.open_table(COMMITMENT_HEIGHT_INDEX_TABLE)?;
                            let _ = write_txn.open_table(PRUNE_UTXO_SNAPSHOT_TABLE)?;
                            // Module DB tables (blvm-sdk open_module_db)
                            let _ = write_txn.open_table(SCHEMA_TABLE)?;
                            let _ = write_txn.open_table(ITEMS_TABLE)?;
                        }
                        write_txn.commit()?;
                        let table_elapsed = table_start.elapsed();
                        tracing::info!("[REDB] Tables opened and committed in {:?}", table_elapsed);
                        db
                    }
                    Err(e) => {
                        tracing::warn!(
                            "[REDB] Failed to open existing database after {:?}: {}",
                            elapsed,
                            e
                        );
                        tracing::warn!("[REDB] Error details: {:?}", e);
                        tracing::info!("[REDB] Creating new database...");
                        builder.create(&db_path)?
                    }
                }
            } else {
                tracing::info!("[REDB] Database doesn't exist, creating new one...");
                // Database doesn't exist, create new one
                builder.create(&db_path)?
            };
            tracing::info!("[REDB] Database created/opened, initializing tables...");

            // Initialize all tables in a write transaction
            tracing::info!("[REDB] Beginning write transaction to initialize tables...");
            let write_txn = db.begin_write()?;
            {
                tracing::info!("[REDB] Opening all tables...");
                // Open all tables to ensure they exist
                let _ = write_txn.open_table(BLOCKS_TABLE)?;
                let _ = write_txn.open_table(HEADERS_TABLE)?;
                let _ = write_txn.open_table(HEIGHT_INDEX_TABLE)?;
                let _ = write_txn.open_table(HASH_TO_HEIGHT_TABLE)?;
                let _ = write_txn.open_table(WITNESSES_TABLE)?;
                let _ = write_txn.open_table(RECENT_HEADERS_TABLE)?;
                let _ = write_txn.open_table(UTXOS_TABLE)?;
                let _ = write_txn.open_table(IBD_UTXOS_TABLE)?;
                let _ = write_txn.open_table(SPENT_OUTPUTS_TABLE)?;
                let _ = write_txn.open_table(CHAIN_INFO_TABLE)?;
                let _ = write_txn.open_table(WORK_CACHE_TABLE)?;
                let _ = write_txn.open_table(TX_BY_HASH_TABLE)?;
                let _ = write_txn.open_table(TX_BY_WTXID_TABLE)?;
                let _ = write_txn.open_table(TX_BY_BLOCK_TABLE)?;
                let _ = write_txn.open_table(TX_METADATA_TABLE)?;
                let _ = write_txn.open_table(ADDRESS_TX_INDEX_TABLE)?;
                let _ = write_txn.open_table(ADDRESS_OUTPUT_INDEX_TABLE)?;
                let _ = write_txn.open_table(ADDRESS_INPUT_INDEX_TABLE)?;
                let _ = write_txn.open_table(VALUE_INDEX_TABLE)?;
                let _ = write_txn.open_table(INVALID_BLOCKS_TABLE)?;
                let _ = write_txn.open_table(CHAIN_TIPS_TABLE)?;
                let _ = write_txn.open_table(BLOCK_METADATA_TABLE)?;
                let _ = write_txn.open_table(BLOCK_WITNESSED_TABLE)?;
                let _ = write_txn.open_table(BLOCK_UNDO_TABLE)?;
                let _ = write_txn.open_table(BLOCK_INDEX_TABLE)?;
                let _ = write_txn.open_table(CHAINWORK_CACHE_TABLE)?;
                let _ = write_txn.open_table(UTXO_STATS_CACHE_TABLE)?;
                let _ = write_txn.open_table(NETWORK_HASHRATE_CACHE_TABLE)?;
                let _ = write_txn.open_table(UTXO_COMMITMENTS_TABLE)?;
                let _ = write_txn.open_table(TIP_SMT_BRANCHES_TABLE)?;
                let _ = write_txn.open_table(TIP_SMT_LEAVES_TABLE)?;
                let _ = write_txn.open_table(TIP_SMT_META_TABLE)?;
                let _ = write_txn.open_table(COIN_SKIP_INDEX_TABLE)?;
                let _ = write_txn.open_table(UTXO_COMMITMENT_SNAPSHOT_TABLE)?;
                let _ = write_txn.open_table(COMMITMENT_HEIGHT_INDEX_TABLE)?;
                let _ = write_txn.open_table(PRUNE_UTXO_SNAPSHOT_TABLE)?;
                // Payment system tables
                let _ = write_txn.open_table(VAULTS_TABLE)?;
                let _ = write_txn.open_table(POOLS_TABLE)?;
                let _ = write_txn.open_table(BATCHES_TABLE)?;
                let _ = write_txn.open_table(MODULE_TIMERS_TABLE)?;
                let _ = write_txn.open_table(MODULE_TIMER_JOURNAL_TABLE)?;
                // Module DB tables (blvm-sdk open_module_db)
                let _ = write_txn.open_table(SCHEMA_TABLE)?;
                let _ = write_txn.open_table(ITEMS_TABLE)?;
            }
            write_txn.commit()?;

            Ok(Self { db: Arc::new(db) })
        }

        fn get_table_def(
            &self,
            name: &str,
        ) -> Option<&'static TableDefinition<'static, &'static [u8], &'static [u8]>> {
            match name {
                "blocks" => Some(&BLOCKS_TABLE),
                "headers" => Some(&HEADERS_TABLE),
                "height_index" => Some(&HEIGHT_INDEX_TABLE),
                "hash_to_height" => Some(&HASH_TO_HEIGHT_TABLE),
                "witnesses" => Some(&WITNESSES_TABLE),
                "recent_headers" => Some(&RECENT_HEADERS_TABLE),
                "utxos" => Some(&UTXOS_TABLE),
                "ibd_utxos" => Some(&IBD_UTXOS_TABLE),
                "spent_outputs" => Some(&SPENT_OUTPUTS_TABLE),
                "chain_info" => Some(&CHAIN_INFO_TABLE),
                "work_cache" => Some(&WORK_CACHE_TABLE),
                "tx_by_hash" => Some(&TX_BY_HASH_TABLE),
                "tx_by_wtxid" => Some(&TX_BY_WTXID_TABLE),
                "tx_by_block" => Some(&TX_BY_BLOCK_TABLE),
                "tx_metadata" => Some(&TX_METADATA_TABLE),
                "address_tx_index" => Some(&ADDRESS_TX_INDEX_TABLE),
                "address_output_index" => Some(&ADDRESS_OUTPUT_INDEX_TABLE),
                "address_input_index" => Some(&ADDRESS_INPUT_INDEX_TABLE),
                "value_index" => Some(&VALUE_INDEX_TABLE),
                "invalid_blocks" => Some(&INVALID_BLOCKS_TABLE),
                "chain_tips" => Some(&CHAIN_TIPS_TABLE),
                "block_metadata" => Some(&BLOCK_METADATA_TABLE),
                "block_witnessed" => Some(&BLOCK_WITNESSED_TABLE),
                "block_undo" => Some(&BLOCK_UNDO_TABLE),
                "block_index" => Some(&BLOCK_INDEX_TABLE),
                "chainwork_cache" => Some(&CHAINWORK_CACHE_TABLE),
                "utxo_stats_cache" => Some(&UTXO_STATS_CACHE_TABLE),
                "network_hashrate_cache" => Some(&NETWORK_HASHRATE_CACHE_TABLE),
                "utxo_commitments" => Some(&UTXO_COMMITMENTS_TABLE),
                "tip_smt_branches" => Some(&TIP_SMT_BRANCHES_TABLE),
                "tip_smt_leaves" => Some(&TIP_SMT_LEAVES_TABLE),
                "tip_smt_meta" => Some(&TIP_SMT_META_TABLE),
                "coin_skip_index" => Some(&COIN_SKIP_INDEX_TABLE),
                "utxo_commitment_snapshot" => Some(&UTXO_COMMITMENT_SNAPSHOT_TABLE),
                "commitment_height_index" => Some(&COMMITMENT_HEIGHT_INDEX_TABLE),
                "prune_utxo_snapshot" => Some(&PRUNE_UTXO_SNAPSHOT_TABLE),
                // Payment system tables
                "vaults" => Some(&VAULTS_TABLE),
                "pools" => Some(&POOLS_TABLE),
                "batches" => Some(&BATCHES_TABLE),
                "module_timers" => Some(&MODULE_TIMERS_TABLE),
                "module_timer_journal" => Some(&MODULE_TIMER_JOURNAL_TABLE),
                // Module DB tables (blvm-sdk open_module_db)
                "schema" => Some(&SCHEMA_TABLE),
                "items" => Some(&ITEMS_TABLE),
                // Test-only tables
                "test_abc123_state" => Some(&TEST_ABC123_STATE),
                "test_xyz789_state" => Some(&TEST_XYZ789_STATE),
                "test123_cache" => Some(&TEST123_CACHE),
                "test456_data" => Some(&TEST456_DATA),
                "test_mod123_state" => Some(&TEST_MOD123_STATE),
                "test_mod123_cache" => Some(&TEST_MOD123_CACHE),
                "test_state_a" => Some(&TEST_STATE_A),
                "test_state_b" => Some(&TEST_STATE_B),
                _ => None,
            }
        }

        /// Single Redb write transaction for one parallel IBD block batch: all blockstore tables plus
        /// recent-header MTP rows. Matches per-tree `commit_no_wal` semantics in `parallel_ibd`.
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

            let n = flush_order.len();
            let mut blocks_ops: Vec<(
                [u8; crate::storage::blockstore::BLOCK_HEIGHT_ROW_KEY_LEN],
                usize,
            )> = Vec::with_capacity(n);
            let mut headers_ops: Vec<(
                [u8; crate::storage::blockstore::BLOCK_HEIGHT_ROW_KEY_LEN],
                usize,
            )> = Vec::with_capacity(n);
            let mut witness_ops: Vec<(
                [u8; crate::storage::blockstore::BLOCK_HEIGHT_ROW_KEY_LEN],
                usize,
            )> = Vec::new();
            let mut height_ops: Vec<([u8; 8], usize)> = Vec::with_capacity(n);
            let mut h2h_ops: Vec<(usize, [u8; 8])> = Vec::with_capacity(n);
            let mut meta_ops: Vec<(
                [u8; crate::storage::blockstore::BLOCK_HEIGHT_ROW_KEY_LEN],
                usize,
            )> = Vec::with_capacity(n);

            for &i in flush_order {
                let height = heights[i];
                let key = block_height_row_key(height, &block_hashes[i]);
                blocks_ops.push((key, i));
                headers_ops.push((key, i));
                if witness_blobs[i].is_some() {
                    witness_ops.push((key, i));
                }
                height_ops.push((height.to_be_bytes(), i));
                h2h_ops.push((i, height.to_be_bytes()));
                meta_ops.push((key, i));
            }

            let write_txn = self.db.begin_write()?;
            {
                {
                    let mut t = write_txn.open_table(BLOCKS_TABLE)?;
                    for (key, i) in blocks_ops {
                        t.insert(key.as_slice(), block_data[i].as_slice())?;
                    }
                }
                {
                    let mut t = write_txn.open_table(HEADERS_TABLE)?;
                    for (key, i) in headers_ops {
                        t.insert(key.as_slice(), header_data[i].as_slice())?;
                    }
                }
                if !witness_ops.is_empty() {
                    let mut t = write_txn.open_table(WITNESSES_TABLE)?;
                    for (key, i) in witness_ops {
                        let w = witness_blobs[i].as_ref().ok_or_else(|| {
                            anyhow::anyhow!("IBD Redb flush: witness_ops index missing blob")
                        })?;
                        t.insert(key.as_slice(), w.as_slice())?;
                    }
                }
                {
                    let mut t = write_txn.open_table(HEIGHT_INDEX_TABLE)?;
                    for (height_key, i) in height_ops {
                        t.insert(height_key.as_slice(), block_hashes[i].as_slice())?;
                    }
                }
                {
                    let mut t = write_txn.open_table(HASH_TO_HEIGHT_TABLE)?;
                    for (i, height_key) in h2h_ops {
                        t.insert(block_hashes[i].as_slice(), height_key.as_slice())?;
                    }
                }
                {
                    let mut t = write_txn.open_table(BLOCK_METADATA_TABLE)?;
                    for (key, i) in meta_ops {
                        t.insert(key.as_slice(), metadata_blobs[i].as_slice())?;
                    }
                }
                {
                    let mut t = write_txn.open_table(BLOCK_WITNESSED_TABLE)?;
                    for &i in flush_order {
                        t.insert(
                            block_hashes[i].as_slice(),
                            [u8::from(witnessed[i])].as_slice(),
                        )?;
                    }
                }
                {
                    let mut t = write_txn.open_table(RECENT_HEADERS_TABLE)?;
                    for &(height, ref header_bytes) in recent_entries {
                        let height_bytes = height.to_be_bytes();
                        t.insert(height_bytes.as_slice(), header_bytes.as_slice())?;
                        if height > 11 {
                            let rm = (height - 12).to_be_bytes();
                            let _ = t.remove(rm.as_slice());
                        }
                    }
                }
            }
            write_txn.commit()?;
            Ok(())
        }
    }

    impl Database for RedbDatabase {
        fn as_any(&self) -> &dyn std::any::Any {
            self
        }

        fn open_tree(&self, name: &str) -> Result<Box<dyn Tree>> {
            if super::is_removed_module_tree(name) {
                return Err(anyhow::anyhow!(
                    "Module storage has been removed. Use blvm_sdk::module::open_module_db."
                ));
            }

            // Existing static table logic
            let table_def = self.get_table_def(name).ok_or_else(|| {
                anyhow::anyhow!(
                    "Unknown table name: {}. Redb requires pre-defined tables.",
                    name
                )
            })?;

            Ok(Box::new(RedbTree {
                db: Arc::clone(&self.db),
                table_def,
                name: name.to_string(),
            }))
        }

        fn flush(&self) -> Result<()> {
            // Redb flushes automatically on transaction commit
            // For explicit flush, we can trigger a write transaction
            let write_txn = self.db.begin_write()?;
            write_txn.commit()?;
            Ok(())
        }
    }

    struct RedbTree {
        db: Arc<RedbDb>,
        table_def: &'static TableDefinition<'static, &'static [u8], &'static [u8]>,
        name: String,
    }

    impl Tree for RedbTree {
        fn insert(&self, key: &[u8], value: &[u8]) -> Result<()> {
            let write_txn = self.db.begin_write()?;
            {
                let mut table = write_txn.open_table(*self.table_def)?;
                table.insert(key, value)?;
            }
            write_txn.commit()?;
            Ok(())
        }

        fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>> {
            let read_txn = self.db.begin_read()?;
            let table = read_txn.open_table(*self.table_def)?;
            let result = table.get(key)?.map(|v| v.value().to_vec());
            Ok(result)
        }

        fn remove(&self, key: &[u8]) -> Result<()> {
            let write_txn = self.db.begin_write()?;
            {
                let mut table = write_txn.open_table(*self.table_def)?;
                table.remove(key)?;
            }
            write_txn.commit()?;
            Ok(())
        }

        fn contains_key(&self, key: &[u8]) -> Result<bool> {
            let read_txn = self.db.begin_read()?;
            let table = read_txn.open_table(*self.table_def)?;
            let result = table.get(key)?.is_some();
            Ok(result)
        }

        fn clear(&self) -> Result<()> {
            // Redb clear implementation: delete all entries in a write transaction
            // We need to collect keys in a read transaction first, then delete in write transaction
            let keys: Vec<Vec<u8>> = {
                let read_txn = self.db.begin_read()?;
                let table = read_txn.open_table(*self.table_def)?;
                let mut collected_keys = Vec::new();
                // Collect all keys from the iterator
                match table.range::<&[u8]>(..) {
                    Ok(range_iter) => {
                        for item_result in range_iter {
                            match item_result {
                                Ok((key, _)) => {
                                    collected_keys.push(key.value().to_vec());
                                }
                                Err(e) => {
                                    return Err(anyhow::anyhow!("Redb iteration error: {}", e));
                                }
                            }
                        }
                    }
                    Err(e) => {
                        return Err(anyhow::anyhow!("Failed to create range: {}", e));
                    }
                }
                collected_keys
            };

            // Delete all keys in write transaction
            if !keys.is_empty() {
                let write_txn = self.db.begin_write()?;
                {
                    let mut table = write_txn.open_table(*self.table_def)?;
                    for key in keys {
                        // Remove using key as &[u8] (same API as remove() method above)
                        let _ = table.remove(key.as_slice());
                    }
                }
                write_txn.commit()?;
            }
            Ok(())
        }

        fn len(&self) -> Result<usize> {
            let read_txn = self.db.begin_read()?;
            let table = read_txn.open_table(*self.table_def)?;
            Ok(table.len()? as usize)
        }

        fn range(
            &self,
            start: &[u8],
            end_inclusive: &[u8],
        ) -> Box<dyn Iterator<Item = Result<(Vec<u8>, Vec<u8>)>> + '_> {
            let read_txn = match self.db.begin_read() {
                Ok(txn) => txn,
                Err(e) => {
                    return Box::new(std::iter::once(Err(anyhow::anyhow!(
                        "Failed to begin read transaction: {}",
                        e
                    ))));
                }
            };
            let table = match read_txn.open_table(*self.table_def) {
                Ok(tbl) => tbl,
                Err(e) => {
                    return Box::new(std::iter::once(Err(anyhow::anyhow!(
                        "Failed to open table: {}",
                        e
                    ))));
                }
            };
            let mut items = Vec::new();
            match table.range::<&[u8]>(start..=end_inclusive) {
                Ok(range_iter) => {
                    for item_result in range_iter {
                        match item_result {
                            Ok((key, value)) => {
                                items.push(Ok((key.value().to_vec(), value.value().to_vec())));
                            }
                            Err(e) => {
                                items.push(Err(anyhow::anyhow!("Redb iteration error: {}", e)));
                            }
                        }
                    }
                }
                Err(e) => {
                    items.push(Err(anyhow::anyhow!("Redb range error: {}", e)));
                }
            }
            Box::new(items.into_iter())
        }

        fn range_keys_limit(
            &self,
            start: &[u8],
            end_inclusive: &[u8],
            limit: usize,
        ) -> Result<Vec<Vec<u8>>> {
            if limit == 0 {
                return Ok(Vec::new());
            }
            let read_txn = self.db.begin_read()?;
            let table = read_txn.open_table(*self.table_def)?;
            let mut keys = Vec::new();
            for item_result in table.range::<&[u8]>(start..=end_inclusive)? {
                let (key, _) = item_result?;
                keys.push(key.value().to_vec());
                if keys.len() >= limit {
                    break;
                }
            }
            Ok(keys)
        }

        fn iter(&self) -> Box<dyn Iterator<Item = Result<(Vec<u8>, Vec<u8>)>> + '_> {
            // Redb iteration requires a read transaction
            // We need to collect all items into a vector since the transaction must outlive the iterator
            let read_txn = match self.db.begin_read() {
                Ok(txn) => txn,
                Err(e) => {
                    return Box::new(std::iter::once(Err(anyhow::anyhow!(
                        "Failed to begin read transaction: {}",
                        e
                    ))));
                }
            };

            let table = match read_txn.open_table(*self.table_def) {
                Ok(tbl) => tbl,
                Err(e) => {
                    return Box::new(std::iter::once(Err(anyhow::anyhow!(
                        "Failed to open table: {}",
                        e
                    ))));
                }
            };

            // Collect all items into a vector
            // Redb Range implements IntoIterator, but we need to collect into a vector
            // because the read transaction must outlive the iterator
            let mut items = Vec::new();
            // Redb's range() returns a Result<Range, Error>
            // Each iteration over the Range yields a Result<(Key, Value), Error>
            // Use turbofish syntax to specify the type parameter for the range bounds
            match table.range::<&[u8]>(..) {
                Ok(range_iter) => {
                    for item_result in range_iter {
                        match item_result {
                            Ok((key, value)) => {
                                items.push(Ok((key.value().to_vec(), value.value().to_vec())));
                            }
                            Err(e) => {
                                items.push(Err(anyhow::anyhow!("Redb iteration error: {}", e)));
                            }
                        }
                    }
                }
                Err(e) => {
                    items.push(Err(anyhow::anyhow!("Failed to create range: {}", e)));
                }
            }

            Box::new(items.into_iter())
        }

        fn batch(&self) -> Result<Box<dyn BatchWriter + '_>> {
            Ok(Box::new(RedbBatchWriter {
                db: Arc::clone(&self.db),
                table_def: self.table_def,
                pending: Vec::new(),
            }))
        }
    }

    /// Redb batch writer - buffers operations and commits in single transaction
    ///
    /// This is the key optimization for IBD: instead of one transaction per insert,
    /// we buffer all operations and commit them atomically in a single transaction.
    struct RedbBatchWriter {
        db: Arc<RedbDb>,
        table_def: &'static TableDefinition<'static, &'static [u8], &'static [u8]>,
        /// Pending operations: (key, Some(value)) for put, (key, None) for delete
        pending: Vec<(Vec<u8>, Option<Vec<u8>>)>,
    }

    impl BatchWriter for RedbBatchWriter {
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

            // Single write transaction for all operations
            let write_txn = self.db.begin_write()?;
            {
                let mut table = write_txn.open_table(*self.table_def)?;
                for (key, value) in self.pending {
                    match value {
                        Some(v) => {
                            table.insert(key.as_slice(), v.as_slice())?;
                        }
                        None => {
                            let _ = table.remove(key.as_slice());
                        }
                    }
                }
            }
            write_txn.commit()?;
            Ok(())
        }

        fn len(&self) -> usize {
            self.pending.len()
        }
    }
}

// RocksDB implementation
#[cfg(feature = "rocksdb")]
pub mod rocksdb_impl {
    use super::{
        BatchWriter, Database, Tree, rocksdb_block_cache_mb, rocksdb_block_cache_resolved,
        rocksdb_env_over_file,
    };
    use anyhow::Result;
    use blvm_storage_fence::rocksdb::{
        self, BlockBasedOptions, Cache, ColumnFamily, ColumnFamilyDescriptor, DB,
        IngestExternalFileOptions, Options, ReadOptions, SstFileWriter, WriteOptions,
    };
    use std::path::Path;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    pub struct RocksDBDatabase {
        cache: std::sync::Mutex<Option<Cache>>,
        cache_nominal_bytes: usize,
        db: Arc<DB>,
    }

    /// GC orphan `.sst` files left behind by prior crashes / SIGKILLs / autorepair runs.
    ///
    /// **Why:** with WAL disabled for IBD (per-CF) and crashes leaving partial state, RocksDB's
    /// own bootstrap can leave SSTs on disk that are not in any live MANIFEST. Across many IBD
    /// attempts, this accumulates: one workload here had 5 016 SST files / 333 GB on disk where
    /// only ~200 were live. The dead files don't affect correctness but **do** affect
    /// performance: they sit in the same dir, occupy inodes, and (because they were closed at
    /// different times) inflate the working set the OS has to track.
    ///
    /// **Safety:** uses RocksDB's own `live_files()` (the canonical "files referenced by the
    /// MANIFEST" list) as the keep-set. Anything `.sst` on disk that is NOT in that set is
    /// **moved** (not deleted) to a sibling quarantine dir `<db_path>_orphan_quarantine_<ts>/`
    /// — so even if there is a bug here, the user can move them back. RocksDB itself does NOT
    /// recurse into subdirectories of the data dir, so the quarantine is invisible to it.
    ///
    /// **When:** runs once on open, before any read/write traffic. Skipped entirely when
    /// `BLVM_DISABLE_SST_GC=1` (escape hatch for diagnostics). On a healthy DB this is a few ms
    /// (one `live_files()` call + one `read_dir()` set-difference).
    fn gc_orphaned_ssts(db: &DB, db_path: &Path) -> Result<(usize, u64)> {
        if std::env::var("BLVM_DISABLE_SST_GC")
            .map(|v| v == "1")
            .unwrap_or(false)
        {
            tracing::info!("[ROCKSDB] orphan-SST GC: disabled via BLVM_DISABLE_SST_GC=1");
            return Ok((0, 0));
        }

        // Build the keep-set from RocksDB's MANIFEST-driven live-files list.
        // `LiveFile::name` is the basename with a leading `/` (e.g. `/000123.sst`).
        let live_files = match db.live_files() {
            Ok(v) => v,
            Err(e) => {
                tracing::warn!(
                    "[ROCKSDB] orphan-SST GC: live_files() failed ({}); skipping (DB will manage its own files)",
                    e
                );
                return Ok((0, 0));
            }
        };
        let live_set: std::collections::HashSet<String> = live_files
            .iter()
            .map(|f| f.name.trim_start_matches('/').to_string())
            .collect();

        // Walk db_path looking for `.sst` files not in the live set.
        let mut orphans: Vec<(std::path::PathBuf, String, u64)> = Vec::new();
        let read_dir = match std::fs::read_dir(db_path) {
            Ok(it) => it,
            Err(e) => {
                tracing::warn!(
                    "[ROCKSDB] orphan-SST GC: cannot read {} ({}); skipping",
                    db_path.display(),
                    e
                );
                return Ok((0, 0));
            }
        };
        for entry in read_dir.flatten() {
            let name_os = entry.file_name();
            let name = name_os.to_string_lossy();
            if !name.ends_with(".sst") {
                continue;
            }
            if live_set.contains(name.as_ref()) {
                continue;
            }
            let size = entry.metadata().map(|m| m.len()).unwrap_or(0);
            orphans.push((entry.path(), name.into_owned(), size));
        }

        if orphans.is_empty() {
            tracing::info!(
                "[ROCKSDB] orphan-SST GC: clean ({} live SSTs, no orphans)",
                live_set.len()
            );
            return Ok((0, 0));
        }

        // Quarantine, don't delete. Sibling of db_path; new dir per run (timestamped) so
        // multiple GC runs don't clobber prior orphan sets.
        let parent = db_path.parent().unwrap_or_else(|| Path::new("."));
        let basename = db_path
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| "rocksdb".to_string());
        let ts = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let quarantine = parent.join(format!("{basename}_orphan_quarantine_{ts}"));
        if let Err(e) = std::fs::create_dir_all(&quarantine) {
            tracing::warn!(
                "[ROCKSDB] orphan-SST GC: cannot create quarantine dir {} ({}); leaving orphans in place",
                quarantine.display(),
                e
            );
            return Ok((0, 0));
        }

        let mut moved = 0usize;
        let mut total_bytes = 0u64;
        for (src, name, size) in orphans.iter() {
            let dst = quarantine.join(name);
            // `rename` is atomic on a single filesystem (the common case — quarantine is a
            // sibling of `db_path`). Cross-device fallback (copy+remove) is rare on a sane
            // setup; if rename fails for any reason we leave the orphan in place rather than
            // risking a partial copy that doubles disk usage. Operator can rerun later or
            // delete manually.
            match std::fs::rename(src, &dst) {
                Ok(()) => {
                    moved += 1;
                    total_bytes += size;
                }
                Err(e) => {
                    tracing::warn!(
                        "[ROCKSDB] orphan-SST GC: failed to quarantine {} ({}); leaving in place",
                        src.display(),
                        e
                    );
                }
            }
        }

        tracing::warn!(
            "[ROCKSDB] orphan-SST GC: moved {} orphan SST(s) ({:.1} MB) to {}; live SSTs: {}",
            moved,
            total_bytes as f64 / (1024.0 * 1024.0),
            quarantine.display(),
            live_set.len()
        );
        tracing::warn!(
            "[ROCKSDB] orphan-SST GC: review and `rm -rf {}` once you confirm the DB opens cleanly",
            quarantine.display()
        );
        Ok((moved, total_bytes))
    }

    impl RocksDBDatabase {
        /// Create a new RocksDB database
        pub fn new<P: AsRef<Path>>(
            data_dir: P,
            storage_config: Option<&crate::config::StorageConfig>,
        ) -> Result<Self> {
            let db_path = data_dir.as_ref().join("rocksdb");
            let mut opts = Options::default();
            opts.create_if_missing(true);
            opts.create_missing_column_families(true);

            // Align with MemoryGuard total_mb probing + [`crate::utils::ram_tier::total_gb_rounded`].
            let total_ram_gb: u64 = crate::utils::ram_tier::total_gb_rounded(
                crate::utils::ram_tier::probe_total_ram_mib(),
            );

            let default_parallelism = std::thread::available_parallelism()
                .map(|p| p.get() as i32)
                .unwrap_or(2)
                .max(1);
            let parallelism: i32 = rocksdb_env_over_file(
                std::env::var("BLVM_ROCKSDB_PARALLELISM")
                    .ok()
                    .and_then(|s| s.parse().ok()),
                storage_config
                    .and_then(|s| s.rocksdb.as_ref())
                    .and_then(|r| r.parallelism),
                default_parallelism,
            );
            opts.increase_parallelism(parallelism);
            let max_open = if total_ram_gb >= 32 {
                256
            } else if total_ram_gb >= 24 {
                192
            } else {
                64
            };
            opts.set_max_open_files(max_open);

            // Each compaction thread holds ~64MB of input/output buffers in memory.
            // 16 GB: 3 compactors keep up with IBD's UTXO write bursts (~50k ops/flush * heights/sec)
            // without falling behind into L0 stalls; ~3*64=192 MB compaction RSS is tolerable.
            let default_compactions = if total_ram_gb >= 32 {
                4
            } else if total_ram_gb >= 16 {
                3
            } else {
                1
            };
            let default_flushes = if total_ram_gb >= 32 {
                4
            } else if total_ram_gb >= 16 {
                2
            } else {
                1
            };
            let rocksdb_cfg = storage_config.and_then(|s| s.rocksdb.as_ref());
            let max_compactions: i32 = rocksdb_env_over_file(
                std::env::var("BLVM_ROCKSDB_MAX_BACKGROUND_COMPACTIONS")
                    .ok()
                    .and_then(|s| s.parse().ok()),
                rocksdb_cfg.and_then(|r| r.max_background_compactions),
                default_compactions,
            );
            let max_flushes: i32 = rocksdb_env_over_file(
                std::env::var("BLVM_ROCKSDB_MAX_BACKGROUND_FLUSHES")
                    .ok()
                    .and_then(|s| s.parse().ok()),
                rocksdb_cfg.and_then(|r| r.max_background_flushes),
                default_flushes,
            );
            let level0_trigger: i32 = rocksdb_env_over_file(
                std::env::var("BLVM_ROCKSDB_LEVEL0_COMPACTION_TRIGGER")
                    .ok()
                    .and_then(|s| s.parse().ok()),
                rocksdb_cfg.map(|r| r.level0_compaction_trigger),
                8,
            );
            // RocksDB uses max_background_jobs; it allocates between flushes and compactions
            opts.set_max_background_jobs(max_compactions + max_flushes);
            opts.set_level_zero_file_num_compaction_trigger(level0_trigger);
            let max_subcompactions: u32 = std::env::var("BLVM_ROCKSDB_MAX_SUBCOMPACTIONS")
                .ok()
                .and_then(|s| s.parse().ok())
                .unwrap_or({
                    if total_ram_gb >= 32 {
                        4
                    } else if total_ram_gb >= 24 {
                        3
                    } else {
                        2
                    }
                })
                .clamp(1, 64);
            opts.set_max_subcompactions(max_subcompactions);
            if let Ok(bps) = std::env::var("BLVM_ROCKSDB_BYTES_PER_SYNC")
                && let Ok(n) = bps.parse::<u64>()
                && n > 0
            {
                opts.set_bytes_per_sync(n);
            }

            // Direct I/O for compaction reads/writes: keeps the OS page cache hot for the
            // validation/prefetch read path. Without this, RocksDB's compaction (~3 threads
            // pushing 100s of MB/s) evicts our hot UTXO blocks from the page cache, forcing
            // every subsequent read back through SSD. Compaction itself reads sequentially
            // and benefits from explicit readahead instead of the page cache. Default off
            // because some filesystems / older kernels don't support O_DIRECT.
            let direct_io_compaction = std::env::var("BLVM_ROCKSDB_DIRECT_IO_COMPACTION")
                .ok()
                .map(|v| v != "0" && !v.eq_ignore_ascii_case("false"))
                .unwrap_or(true);
            if direct_io_compaction {
                opts.set_use_direct_io_for_flush_and_compaction(true);
                // 2 MiB readahead matches the SST block-group size for sequential compaction reads.
                opts.set_compaction_readahead_size(2 * 1024 * 1024);
                tracing::info!(
                    "[ROCKSDB] direct I/O for flush+compaction enabled (preserves page cache for reads)"
                );
            }
            let default_write_buffer = if total_ram_gb >= 32 {
                256
            } else if total_ram_gb >= 24 {
                192
            } else if total_ram_gb >= 16 {
                64
            } else {
                16
            };
            let default_block_cache = if total_ram_gb >= 32 {
                768
            } else if total_ram_gb >= 24 {
                512
            } else if total_ram_gb >= 16 {
                // Reduced from 384 MB: shared block cache is only used for blocks/headers/witnesses
                // CFs, not for UTXOs (which have a dedicated cache). 192 MB is ample for those CFs.
                192
            } else {
                32
            };

            // Precedence: ENV > config > RAM-tier default
            let db_write_buffer_mb: usize = rocksdb_env_over_file(
                std::env::var("BLVM_ROCKSDB_WRITE_BUFFER_MB")
                    .ok()
                    .and_then(|s| s.parse().ok()),
                rocksdb_cfg.and_then(|r| r.write_buffer_mb),
                default_write_buffer,
            );
            opts.set_db_write_buffer_size(db_write_buffer_mb * 1024 * 1024);

            tracing::info!(
                "[ROCKSDB] parallelism={} max_compactions={} max_flushes={} level0_trigger={} write_buffer={}MB (ram={}GB)",
                parallelism,
                max_compactions,
                max_flushes,
                level0_trigger,
                db_write_buffer_mb,
                total_ram_gb
            );

            // Block cache: BLVM_DBCACHE_MB, then `[storage.cache] block_cache_mb`,
            // then `dbcache_mb`, then the RAM tier. The RAM tier is used only when
            // `dbcache_mb` is 0.
            if let Some(header_mb) = storage_config
                .and_then(|s| s.cache.as_ref())
                .map(|cache| cache.header_cache_mb)
                .filter(|&n| n > 0)
            {
                crate::storage::serialization_cache::set_header_serialize_cache_mb(header_mb);
            }
            let configured_block_cache = storage_config
                .and_then(|s| s.cache.as_ref())
                .map(|cache| cache.block_cache_mb)
                .filter(|&n| n > 0);
            let dbcache_mb: usize = rocksdb_block_cache_resolved(
                std::env::var("BLVM_DBCACHE_MB")
                    .ok()
                    .and_then(|s| s.parse().ok()),
                configured_block_cache,
                storage_config.map(|s| s.dbcache_mb).unwrap_or(0),
                default_block_cache,
            );
            let dbcache_bytes = dbcache_mb.saturating_mul(1024).saturating_mul(1024);
            let cache = Cache::new_lru_cache(dbcache_bytes);
            let mut block_opts = BlockBasedOptions::default();
            block_opts.set_block_cache(&cache);
            block_opts.set_cache_index_and_filter_blocks(true);
            block_opts.set_pin_l0_filter_and_index_blocks_in_cache(true);
            opts.set_block_based_table_factory(&block_opts);
            tracing::info!(
                "[ROCKSDB] block_cache={}MB (ram={}GB)",
                dbcache_mb,
                total_ram_gb
            );

            // WriteBufferManager: hard cap on total memtable memory across ALL CFs.
            // allow_stall=true blocks writes instead of exceeding the cap.
            //
            // Sizing: must cover all CFs at their peak concurrent memtable usage.
            // Bulk CFs (blocks/headers/witnesses) each have write_buffer=64MB×6=384MB max.
            // ibd_utxos: write_buffer=64MB×2=128MB. utxos: 64MB×2=128MB.
            // In practice only 1-2 immutable memtables active per CF during steady IBD,
            // but bursts can spike all CFs simultaneously. 1024MB on 16GB gives headroom
            // without pushing into OOM territory (leaves >14GB for UTXO cache + OS).
            let wbm_mb: usize = std::env::var("BLVM_ROCKSDB_WBM_MB")
                .ok()
                .and_then(|s| s.parse().ok())
                .unwrap_or({
                    if total_ram_gb >= 32 {
                        2048
                    } else if total_ram_gb >= 24 {
                        1536
                    } else if total_ram_gb >= 16 {
                        1024
                    } else {
                        256
                    }
                });
            let wbm =
                rocksdb::WriteBufferManager::new_write_buffer_manager(wbm_mb * 1024 * 1024, true);
            opts.set_write_buffer_manager(&wbm);
            tracing::info!(
                "[ROCKSDB] WriteBufferManager: {}MB memtable cap (allow_stall=true)",
                wbm_mb
            );

            // Dedicated block cache for ibd_utxos/utxos CFs.
            // The shared `cache` above covers all other CFs. A separate UTXO cache prevents
            // block and header reads from evicting hot UTXO SST blocks during IBD.
            // At h=270k the UTXO SST is several GB; the shared 32 MB cache has ~0% hit rate.
            // A 128 MB dedicated cache on 16 GB covers more of the recently-written UTXO SST
            // blocks, reducing multi_get SSD round-trips in the prefetch workers.
            let configured_utxo_cache = storage_config
                .and_then(|s| s.cache.as_ref())
                .map(|cache| cache.utxo_cache_mb)
                .filter(|&n| n > 0);
            let utxo_ram_default = if total_ram_gb >= 64 {
                2048
            } else if total_ram_gb >= 32 {
                1536
            } else if total_ram_gb >= 24 {
                1024
            } else if total_ram_gb >= 16 {
                // 256 MB: on 16 GB hosts RSS at h=400k+ is already 8+ GB (79% of budget).
                // A larger block cache would increase RSS → adaptive cap shrinks the DashMap
                // → net negative effect. Keep at 256 MB until RSS headroom is confirmed large
                // enough (e.g. on 32 GB+ hosts or at early heights before UTXO buildup).
                256
            } else {
                64
            };
            let utxo_block_cache_mb: usize = std::env::var("BLVM_ROCKSDB_UTXO_BLOCK_CACHE_MB")
                .ok()
                .and_then(|s| s.parse::<usize>().ok())
                .filter(|&n| n > 0 && n <= 16_384)
                .or(configured_utxo_cache)
                .unwrap_or(utxo_ram_default);
            let utxo_cache = Cache::new_lru_cache(utxo_block_cache_mb * 1024 * 1024);
            tracing::info!(
                "[ROCKSDB] utxo_block_cache={}MB (dedicated, ram={}GB)",
                utxo_block_cache_mb,
                total_ram_gb
            );

            // Per-CF options for the persistent UTXO column family (`utxos`).
            // Used by the chainstate after IBD completes; survives long-term, so we keep
            // moderate Zstd compression for L2+ to bound on-disk size.
            let make_utxo_cf_opts = |uc: &Cache| -> Options {
                let mut o = Options::default();
                let mut bbo = BlockBasedOptions::default();
                bbo.set_bloom_filter(10.0, false);
                bbo.set_block_cache(uc);
                bbo.set_cache_index_and_filter_blocks(true);
                bbo.set_pin_l0_filter_and_index_blocks_in_cache(true);
                o.set_block_based_table_factory(&bbo);
                let wb = if total_ram_gb >= 32 {
                    256
                } else if total_ram_gb >= 24 {
                    128
                } else if total_ram_gb >= 16 {
                    64
                } else {
                    4
                };
                o.set_write_buffer_size(wb * 1024 * 1024);
                o.set_max_write_buffer_number(2);
                o.set_level_zero_file_num_compaction_trigger(12);
                o.set_target_file_size_base(
                    if total_ram_gb >= 16 { 128 } else { 64 } * 1024 * 1024,
                );
                // L0/L1 = uncompressed: flush + L0→L1 compaction are CPU bound on Zstd
                // during IBD (3 RocksDB threads at >90% CPU on 16 GB hosts). UTXOs entries
                // are tiny (~80 B) so L0/L1 disk usage is bounded (a few hundred MB peak)
                // and the OS page cache is preserved by direct I/O. L2+ stays Zstd for
                // bottommost storage efficiency.
                o.set_compression_per_level(&[
                    rocksdb::DBCompressionType::None,
                    rocksdb::DBCompressionType::None,
                    rocksdb::DBCompressionType::Zstd,
                    rocksdb::DBCompressionType::Zstd,
                    rocksdb::DBCompressionType::Zstd,
                    rocksdb::DBCompressionType::Zstd,
                    rocksdb::DBCompressionType::Zstd,
                ]);
                o.set_bottommost_compression_type(rocksdb::DBCompressionType::Zstd);
                o
            };

            // Per-CF options for the *temporary* `ibd_utxos` column family.
            // This CF is wiped at IBD completion (see ibd_autorepair / chainstate cutover),
            // so on-disk durability and storage efficiency don't matter — only IBD throughput.
            //
            // Differences vs the persistent `utxos` CF (each chosen to keep RocksDB's compaction
            // threads off the critical path so validation workers stay fed):
            //   • compression = None at every level (Zstd compaction CPU dominated one core
            //     even with L0/L1 uncompressed; no point compressing data we'll throw away).
            //   • write_buffer = 2× larger and max_write_buffer_number = 4 → more dedup of
            //     overwrite/spend churn before flush, fewer L0 SSTs per 1k blocks.
            //   • level0 trigger = 16 → defer L0→L1 compaction longer (we have more headroom
            //     in the larger memtables to absorb bursts before stalling becomes a risk).
            //   • target_file_size_base = 256 MB → fewer, larger SSTs in deeper levels means
            //     less metadata per byte and less file-rotation overhead during compaction.
            let make_ibd_utxo_cf_opts = |uc: &Cache| -> Options {
                let mut o = Options::default();
                let mut bbo = BlockBasedOptions::default();
                // Bloom filter (10 bits/key, whole-key mode): at h=230k+ blocks have 200+ tx
                // and the prefetcher makes 100-200 RocksDB reads per block. Without bloom filters
                // each read must binary-search all L0 SST files (up to 16) → 160μs/lookup.
                // With bloom filters (in-memory): each L0 file check is ~200ns, reducing
                // effective latency to ~5μs/lookup and giving ~30× prefetch speedup.
                // RAM cost: l0_trigger(16) × ~12MB/filter = ~192MB; safe when UTXO cache is
                // hard-capped (no DashMap shrink risk) and we have >2 GB RSS headroom.
                bbo.set_bloom_filter(10.0, false);
                bbo.set_block_cache(uc);
                // Pin bloom filters and index blocks in block cache to avoid re-reading them
                // on every L0 file check (critical for the 16-file L0 case).
                bbo.set_pin_l0_filter_and_index_blocks_in_cache(true);
                o.set_block_based_table_factory(&bbo);
                let wb = std::env::var("BLVM_ROCKSDB_IBD_WB_MB")
                    .ok()
                    .and_then(|s| s.parse::<usize>().ok())
                    .unwrap_or({
                        if total_ram_gb >= 32 {
                            256
                        } else if total_ram_gb >= 24 {
                            128
                        } else if total_ram_gb >= 16 {
                            // 64 MB × 2 = 128 MB peak. Increase via BLVM_ROCKSDB_IBD_WB_MB if
                            // flush concurrency (utxo_flush_handles in-flight) causes write stalls.
                            64
                        } else {
                            8
                        }
                    });
                // max_write_buffer_number must be large enough to hold all in-flight async
                // commit_no_wal batches without stalling. We allow max_utxo_flushes_auto
                // (8 on 16 GB) async threads concurrently; each writes ~19 MB. With the
                // old default of 2 (2×64MB=128MB), the 8th async commit stalled waiting
                // for background flush — causing the retire loop to block during durability
                // drain and workers to park on pending cap for 5-40s. Set default to 10
                // (10×64MB=640MB on 16 GB) to absorb all in-flight commits without stalling.
                let max_wbn = std::env::var("BLVM_ROCKSDB_IBD_MAX_WB_NUM")
                    .ok()
                    .and_then(|s| s.parse::<i32>().ok())
                    .unwrap_or({
                        if total_ram_gb >= 32 {
                            12
                        } else if total_ram_gb >= 16 {
                            10
                        } else {
                            4
                        }
                    });
                o.set_write_buffer_size(wb * 1024 * 1024);
                o.set_max_write_buffer_number(max_wbn);
                o.set_min_write_buffer_number_to_merge(1);
                // L0 trigger: tunes how many L0 SSTs accumulate before compaction kicks in.
                // 16 GB host default raised 16 → 32 because the previous setting (slowdown=64,
                // stop=128) wedged retire at h~183k: with retire flushing ~10 small SSTs/sec
                // and 3 compactor threads, L0 climbed past 64 and RocksDB emitted
                // WaitUntilFlushWouldNotStallWrites; pending grew to the cap and IBD froze.
                // 32 (slowdown=128, stop=256) gives RocksDB headroom to absorb retire's burst
                // rate; the 6.1 GB compaction burst that motivated the old 16-cap was at
                // l0=64 with 96 MB write_buffer (96*64=6144 MB merge); current write_buffer is
                // 64 MB so 32×64 = 2 GB merge — well within the 8.8 GB RSS budget on a 16 GB host.
                // Override via BLVM_ROCKSDB_IBD_UTXOS_L0_TRIGGER if the workload changes.
                let l0_trigger: i32 = std::env::var("BLVM_ROCKSDB_IBD_UTXOS_L0_TRIGGER")
                    .ok()
                    .and_then(|s| s.parse().ok())
                    .unwrap_or({
                        if total_ram_gb >= 32 {
                            64
                        } else if total_ram_gb >= 16 {
                            32
                        } else {
                            8
                        }
                    });
                o.set_level_zero_file_num_compaction_trigger(l0_trigger);
                // Scale slowdown/stop triggers proportionally to the new compact trigger.
                o.set_level_zero_slowdown_writes_trigger(l0_trigger * 4);
                o.set_level_zero_stop_writes_trigger(l0_trigger * 8);
                o.set_target_file_size_base(
                    if total_ram_gb >= 16 { 256 } else { 64 } * 1024 * 1024,
                );
                o.set_max_bytes_for_level_base(
                    if total_ram_gb >= 16 { 1024 } else { 256 } * 1024 * 1024,
                );
                // No compression anywhere: this CF's lifetime is the IBD run.
                // Compaction CPU was the dominant bottleneck (validate workers starved at
                // ~17% CPU each because the single active rocksdb compaction thread sat at
                // 99% CPU competing for cores). Skipping Zstd entirely on the temporary CF
                // returns those cycles to the validate workers.
                o.set_compression_type(rocksdb::DBCompressionType::None);
                o.set_bottommost_compression_type(rocksdb::DBCompressionType::None);
                o
            };
            let make_bulk_cf_opts = |cache: &Cache| -> Options {
                let mut o = Options::default();
                let mut bbo = BlockBasedOptions::default();
                bbo.set_block_cache(cache);
                bbo.set_cache_index_and_filter_blocks(true);
                o.set_block_based_table_factory(&bbo);
                let wb = if total_ram_gb >= 32 {
                    128
                } else if total_ram_gb >= 16 {
                    64
                } else {
                    16
                };
                o.set_write_buffer_size(wb * 1024 * 1024);
                // Increase from default (2) to 6: allows up to 5 immutable memtables before
                // writes stall. The [blocks] CF was stopping writes every ~30s during IBD at
                // h~170-190k because block data filled both memtables before the background
                // flush could complete. 6 buffers give the flusher plenty of headroom.
                o.set_max_write_buffer_number(6);
                o.set_level_zero_file_num_compaction_trigger(12);
                o.set_compression_type(rocksdb::DBCompressionType::Zstd);
                o.set_bottommost_compression_type(rocksdb::DBCompressionType::Zstd);
                o
            };
            let cf_opts_for = |name: &str| -> Options {
                match name {
                    "ibd_utxos" | "ibd_utxos_ckpt_a" | "ibd_utxos_ckpt_b" => {
                        make_ibd_utxo_cf_opts(&utxo_cache)
                    }
                    "utxos" => make_utxo_cf_opts(&utxo_cache),
                    "blocks" | "headers" | "witnesses" | "height_index" => {
                        make_bulk_cf_opts(&cache)
                    }
                    _ => Options::default(),
                }
            };
            tracing::info!(
                "[ROCKSDB] per-CF: ibd_utxos=no-compression+large-memtables (temp), utxos=zstd-L2+, blocks/headers/witnesses=zstd, WAL disabled for IBD"
            );

            let mut cfs = vec![ColumnFamilyDescriptor::new("default", Options::default())];
            cfs.extend(
                super::KNOWN_TREE_NAMES
                    .iter()
                    .map(|n| ColumnFamilyDescriptor::new(*n, cf_opts_for(n))),
            );

            let db = if db_path.exists() {
                let known: std::collections::HashSet<_> = ["default"]
                    .iter()
                    .chain(super::KNOWN_TREE_NAMES)
                    .map(|s| (*s).to_string())
                    .collect();
                let cf_descriptors: Vec<ColumnFamilyDescriptor> = cfs
                    .into_iter()
                    .chain(
                        rocksdb::DB::list_cf(&opts, &db_path)
                            .unwrap_or_default()
                            .into_iter()
                            .filter(|name| !known.contains(name))
                            .map(|name| {
                                let o = cf_opts_for(&name);
                                ColumnFamilyDescriptor::new(name, o)
                            }),
                    )
                    .collect();
                DB::open_cf_descriptors(&opts, &db_path, cf_descriptors)?
            } else {
                DB::open_cf_descriptors(&opts, &db_path, cfs)?
            };

            // Reclaim disk space + drop file count from any prior crash / SIGKILL leftovers.
            // Safe: uses RocksDB's own MANIFEST-driven `live_files()` as the keep-set.
            // Skip-fast on a healthy DB (no orphans → one `live_files()` + one `read_dir`).
            let _ = gc_orphaned_ssts(&db, &db_path);

            Ok(Self {
                cache: std::sync::Mutex::new(Some(cache)),
                cache_nominal_bytes: dbcache_bytes,
                db: Arc::new(db),
            })
        }

        /// Open an existing Core LevelDB directory (chainstate, blocks/index, …).
        pub fn open_core_leveldb<P: AsRef<Path>>(leveldb_dir: P) -> Result<Self> {
            let leveldb_path = leveldb_dir.as_ref();
            let mut opts = Options::default();
            opts.create_if_missing(false);

            let cfs = vec![ColumnFamilyDescriptor::new("default", Options::default())];
            let db = DB::open_cf_descriptors(&opts, leveldb_path, cfs)?;

            Ok(Self {
                cache: std::sync::Mutex::new(None),
                cache_nominal_bytes: 0,
                db: Arc::new(db),
            })
        }

        /// Open RocksDB with LevelDB format
        ///
        /// Opens an existing chainstate database (LevelDB format) under `data_dir/chainstate`.
        /// RocksDB can read LevelDB databases directly (backward compatible).
        pub fn open_bitcoin_core<P: AsRef<Path>>(data_dir: P) -> Result<Self> {
            let chainstate_path = data_dir.as_ref().join("chainstate");
            Self::open_core_leveldb(chainstate_path)
        }

        /// Open Core `blocks/index` LevelDB under `data_dir/blocks/index`.
        pub fn open_bitcoin_core_block_index<P: AsRef<Path>>(data_dir: P) -> Result<Self> {
            let index_path = data_dir.as_ref().join("blocks").join("index");
            Self::open_core_leveldb(index_path)
        }
    }

    impl RocksDBDatabase {
        /// One cross-CF `WriteBatch` + `write_opt` (no WAL) for parallel IBD block flush.
        /// Semantics match separate per-tree `commit_no_wal` batches in `parallel_ibd::do_flush_to_storage`.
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

            let cf_blocks = self
                .db
                .cf_handle("blocks")
                .ok_or_else(|| anyhow::anyhow!("RocksDB column family \"blocks\" not found"))?;
            let cf_headers = self
                .db
                .cf_handle("headers")
                .ok_or_else(|| anyhow::anyhow!("RocksDB column family \"headers\" not found"))?;
            let cf_witnesses = self
                .db
                .cf_handle("witnesses")
                .ok_or_else(|| anyhow::anyhow!("RocksDB column family \"witnesses\" not found"))?;
            let cf_height = self.db.cf_handle("height_index").ok_or_else(|| {
                anyhow::anyhow!("RocksDB column family \"height_index\" not found")
            })?;
            let cf_h2h = self.db.cf_handle("hash_to_height").ok_or_else(|| {
                anyhow::anyhow!("RocksDB column family \"hash_to_height\" not found")
            })?;
            let cf_meta = self.db.cf_handle("block_metadata").ok_or_else(|| {
                anyhow::anyhow!("RocksDB column family \"block_metadata\" not found")
            })?;
            let cf_witnessed = self.db.cf_handle("block_witnessed").ok_or_else(|| {
                anyhow::anyhow!("RocksDB column family \"block_witnessed\" not found")
            })?;
            let cf_recent = self.db.cf_handle("recent_headers").ok_or_else(|| {
                anyhow::anyhow!("RocksDB column family \"recent_headers\" not found")
            })?;

            let mut batch = rocksdb::WriteBatch::default();

            for &i in flush_order {
                let height = heights[i];
                let key = block_height_row_key(height, &block_hashes[i]);
                batch.put_cf(cf_blocks, key, &block_data[i]);
                batch.put_cf(cf_headers, key, header_data[i].as_slice());
                if let Some(w) = witness_blobs[i].as_ref() {
                    batch.put_cf(cf_witnesses, key, w.as_slice());
                }
                let height_key = height.to_be_bytes();
                batch.put_cf(cf_height, height_key, block_hashes[i]);
                batch.put_cf(cf_h2h, block_hashes[i], height_key);
                batch.put_cf(cf_meta, key, &metadata_blobs[i]);
                batch.put_cf(cf_witnessed, block_hashes[i], [u8::from(witnessed[i])]);
            }

            for &(height, ref header_bytes) in recent_entries {
                let height_bytes = height.to_be_bytes();
                batch.put_cf(cf_recent, height_bytes, header_bytes.as_slice());
                if height > 11 {
                    let rm = (height - 12).to_be_bytes();
                    batch.delete_cf(cf_recent, rm);
                }
            }

            let mut wo = WriteOptions::default();
            wo.set_sync(false);
            wo.disable_wal(true);
            self.db.write_opt(batch, &wo)?;
            Ok(())
        }
    }

    impl Database for RocksDBDatabase {
        fn as_any(&self) -> &dyn std::any::Any {
            self
        }

        fn ibd_memory_pressure_tick(&self, level_u8: u8) {
            static THROTTLED: AtomicBool = AtomicBool::new(false);
            static CACHE_SHRUNK: AtomicBool = AtomicBool::new(false);

            let critical_plus = level_u8 >= 2;
            let emergency = level_u8 >= 3;
            let throttled = THROTTLED.load(Ordering::Relaxed);

            if emergency
                && !throttled
                && let Ok(()) = self.db.set_options(&[("max_background_jobs", "1")])
            {
                self.db.cancel_all_background_work(false);
                THROTTLED.store(true, Ordering::Relaxed);
                tracing::warn!(
                    "[ROCKSDB] EMERGENCY: max_background_jobs -> 1, cancelled pending bg work"
                );
            } else if critical_plus
                && !throttled
                && let Ok(()) = self.db.set_options(&[("max_background_jobs", "1")])
            {
                THROTTLED.store(true, Ordering::Relaxed);
                tracing::warn!("[ROCKSDB] IBD: max_background_jobs -> 1 under Critical+");
            } else if !critical_plus
                && throttled
                && let Ok(()) = self.db.set_options(&[("max_background_jobs", "2")])
            {
                THROTTLED.store(false, Ordering::Relaxed);
                tracing::info!("[ROCKSDB] IBD: max_background_jobs restored to 2");
            }

            let cache_is_shrunk = CACHE_SHRUNK.load(Ordering::Relaxed);
            if emergency
                && !cache_is_shrunk
                && let Ok(mut guard) = self.cache.lock()
                && let Some(c) = guard.as_mut()
            {
                c.set_capacity(8 * 1024 * 1024);
                CACHE_SHRUNK.store(true, Ordering::Relaxed);
                tracing::warn!(
                    "[ROCKSDB] EMERGENCY: block_cache shrunk to 8MB (was {}MB)",
                    self.cache_nominal_bytes / (1024 * 1024)
                );
            } else if !emergency
                && cache_is_shrunk
                && let Ok(mut guard) = self.cache.lock()
                && let Some(c) = guard.as_mut()
            {
                c.set_capacity(self.cache_nominal_bytes);
                CACHE_SHRUNK.store(false, Ordering::Relaxed);
                tracing::info!(
                    "[ROCKSDB] block_cache restored to {}MB",
                    self.cache_nominal_bytes / (1024 * 1024)
                );
            }
        }

        fn open_tree(&self, name: &str) -> Result<Box<dyn Tree>> {
            if super::is_removed_module_tree(name) {
                return Err(anyhow::anyhow!(
                    "Module storage has been removed. Use blvm_sdk::module::open_module_db."
                ));
            }

            // Known trees use pre-created CF. Arc<DB> can't provide &mut for create_cf.
            let _ = self.db.cf_handle(name).ok_or_else(|| {
                anyhow::anyhow!(
                    "Column family {} not found; RocksDB requires pre-creation at open time",
                    name
                )
            })?;

            Ok(Box::new(RocksDBTree {
                db: Arc::clone(&self.db),
                cf_name: name.to_string(),
            }))
        }

        fn flush(&self) -> Result<()> {
            self.db.flush()?;
            Ok(())
        }
    }

    struct RocksDBTree {
        db: Arc<DB>,
        cf_name: String,
    }

    impl RocksDBTree {
        fn cf(&self) -> Result<&ColumnFamily> {
            self.db
                .cf_handle(&self.cf_name)
                .ok_or_else(|| anyhow::anyhow!("Column family {} not found", self.cf_name))
        }
    }

    impl Tree for RocksDBTree {
        fn insert(&self, key: &[u8], value: &[u8]) -> Result<()> {
            self.db.put_cf(self.cf()?, key, value)?;
            Ok(())
        }

        fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>> {
            Ok(self.db.get_cf(self.cf()?, key)?.map(|v| v.to_vec()))
        }

        fn get_many(&self, keys: &[&[u8]]) -> Result<Vec<Option<Vec<u8>>>> {
            if keys.is_empty() {
                return Ok(Vec::new());
            }
            let cf = self.cf()?;
            let mut pairs = Vec::with_capacity(keys.len());
            pairs.extend(keys.iter().map(|k| (cf, *k)));
            let raw = self.db.multi_get_cf(pairs);
            let mut results = Vec::with_capacity(raw.len());
            for r in raw {
                results.push(r.map_err(|e| anyhow::anyhow!("RocksDB multi_get: {}", e))?);
            }
            Ok(results)
        }

        fn get_many_no_cache(&self, keys: &[&[u8]]) -> Result<Vec<Option<Vec<u8>>>> {
            if keys.is_empty() {
                return Ok(Vec::new());
            }
            let cf = self.cf()?;
            let mut opts = ReadOptions::default();
            // IBD prefetch reads each UTXO once; skip the block-cache insertion so that
            // cold SST data blocks don't evict hot index/data blocks. This keeps the 128 MB
            // UTXO block cache populated with recently-written SST blocks that have higher
            // temporal reuse across sequential prefetch batches.
            opts.fill_cache(false);
            let mut pairs = Vec::with_capacity(keys.len());
            pairs.extend(keys.iter().map(|k| (cf, *k)));
            let raw = self.db.multi_get_cf_opt(pairs, &opts);
            let mut results = Vec::with_capacity(raw.len());
            for r in raw {
                results.push(r.map_err(|e| anyhow::anyhow!("RocksDB multi_get_no_cache: {}", e))?);
            }
            Ok(results)
        }

        fn remove(&self, key: &[u8]) -> Result<()> {
            self.db.delete_cf(self.cf()?, key)?;
            Ok(())
        }

        fn contains_key(&self, key: &[u8]) -> Result<bool> {
            Ok(self.db.get_cf(self.cf()?, key)?.is_some())
        }

        fn flush_to_disk(&self) -> Result<()> {
            self.db
                .flush_cf(self.cf()?)
                .map_err(|e| anyhow::anyhow!("RocksDB flush_cf failed: {}", e))
        }

        fn clear(&self) -> Result<()> {
            let cf = self.cf()?;
            // Use a single range-delete with WAL disabled instead of iterating
            // and writing one delete per key.  The old approach generated a 3.6 GB
            // WAL for the ibd_utxos CF (millions of UTXO entries × ~40 B/key), which
            // caused an OOM on the next DB::Open() when RocksDB tried to replay it.
            // delete_range_cf is a single tombstone record; flush_cf persists it to
            // an SST file immediately so no WAL replay is needed on next open.
            let mut batch = rocksdb::WriteBatch::default();
            // Cover the full key space: empty begin key, max-length 0xFF end key.
            batch.delete_range_cf(cf, &[] as &[u8], &[0xFFu8; 128]);
            let mut wo = rocksdb::WriteOptions::default();
            wo.disable_wal(true);
            self.db.write_opt(batch, &wo)?;
            // Flush immediately so the tombstone is durable without any WAL entry.
            self.db.flush_cf(cf)?;
            Ok(())
        }

        fn len(&self) -> Result<usize> {
            let mut count = 0;
            let iter = self
                .db
                .iterator_cf(self.cf()?, rocksdb::IteratorMode::Start);
            for item in iter {
                let _ = item?;
                count += 1;
            }
            Ok(count)
        }

        fn range(
            &self,
            start: &[u8],
            end_inclusive: &[u8],
        ) -> Box<dyn Iterator<Item = Result<(Vec<u8>, Vec<u8>)>> + '_> {
            let cf = match self.cf() {
                Ok(c) => c,
                Err(e) => return Box::new(std::iter::once(Err(e))),
            };
            let iter = self.db.iterator_cf(
                cf,
                rocksdb::IteratorMode::From(start, rocksdb::Direction::Forward),
            );
            let mut items = Vec::new();
            for item in iter {
                match item {
                    Ok((k, v)) => {
                        if k.as_ref() > end_inclusive {
                            break;
                        }
                        items.push(Ok((k.to_vec(), v.to_vec())));
                    }
                    Err(e) => items.push(Err(anyhow::anyhow!("RocksDB iteration error: {}", e))),
                }
            }
            Box::new(items.into_iter())
        }

        fn range_keys_limit(
            &self,
            start: &[u8],
            end_inclusive: &[u8],
            limit: usize,
        ) -> Result<Vec<Vec<u8>>> {
            if limit == 0 {
                return Ok(Vec::new());
            }
            let cf = self.cf()?;
            let iter = self.db.iterator_cf(
                cf,
                rocksdb::IteratorMode::From(start, rocksdb::Direction::Forward),
            );
            let mut keys = Vec::new();
            for item in iter {
                let (k, _) = item.map_err(|e| anyhow::anyhow!("RocksDB iteration error: {e}"))?;
                if k.as_ref() > end_inclusive {
                    break;
                }
                keys.push(k.to_vec());
                if keys.len() >= limit {
                    break;
                }
            }
            Ok(keys)
        }

        fn iter(&self) -> Box<dyn Iterator<Item = Result<(Vec<u8>, Vec<u8>)>> + '_> {
            let cf = match self.cf() {
                Ok(c) => c,
                Err(e) => return Box::new(std::iter::once(Err(e))),
            };
            let iter = self.db.iterator_cf(cf, rocksdb::IteratorMode::Start);
            let items: Vec<_> = iter
                .map(|item| {
                    item.map(|(k, v)| (k.to_vec(), v.to_vec()))
                        .map_err(|e| anyhow::anyhow!("RocksDB iteration error: {}", e))
                })
                .collect();
            Box::new(items.into_iter())
        }

        fn batch(&self) -> Result<Box<dyn BatchWriter + '_>> {
            let cf = self.cf().map_err(|e| {
                anyhow::anyhow!(
                    "Column family '{}' not found; RocksDB schema may be corrupted or mismatched: {}",
                    self.cf_name,
                    e
                )
            })?;
            Ok(Box::new(RocksDBBatchWriter {
                db: Arc::clone(&self.db),
                cf,
                batch: rocksdb::WriteBatch::default(),
                op_count: 0,
            }))
        }

        /// RocksDB fast path: write all KV pairs to an SST file, then ingest it.
        ///
        /// This is 10–50× faster than repeated `WriteBatch::put_cf` for millions of entries
        /// because RocksDB ingests the SST directly into the LSM without memtable pressure or
        /// WAL overhead. The SST is written to the DB directory (same filesystem as the
        /// MANIFEST), so `set_move_files(true)` is a rename rather than a copy.
        ///
        /// Precondition: `sorted_kv` must be in ascending key order (same comparator as CF).
        fn bulk_load_sorted_kv(&self, sorted_kv: &[(Vec<u8>, Vec<u8>)]) -> Result<()> {
            if sorted_kv.is_empty() {
                return Ok(());
            }

            let db_path = self.db.path();
            // Use a CF-specific temp name to avoid collisions when multiple CFs export concurrently.
            let sst_path = db_path.join(format!("_blvm_bulk_{}.sst", self.cf_name));
            // Remove any leftover SST from a prior interrupted export.
            let _ = std::fs::remove_file(&sst_path);

            let opts = Options::default();
            let mut writer = SstFileWriter::create(&opts);
            writer.open(&sst_path).map_err(|e| {
                anyhow::anyhow!("SstFileWriter::open({}): {}", sst_path.display(), e)
            })?;

            for (k, v) in sorted_kv {
                writer
                    .put(k, v)
                    .map_err(|e| anyhow::anyhow!("SstFileWriter::put: {}", e))?;
            }
            writer
                .finish()
                .map_err(|e| anyhow::anyhow!("SstFileWriter::finish: {}", e))?;
            drop(writer);

            let cf = self.cf()?;
            let mut ingest_opts = IngestExternalFileOptions::default();
            // Move (rename) instead of copy — same filesystem, O(1) cost even for multi-GB SSTs.
            ingest_opts.set_move_files(true);
            self.db
                .ingest_external_file_cf_opts(cf, &ingest_opts, vec![sst_path.clone()])
                .map_err(|e| anyhow::anyhow!("ingest_external_file_cf: {}", e))?;

            // RocksDB moves the file on ingest; ignore if already gone.
            let _ = std::fs::remove_file(&sst_path);

            Ok(())
        }
    }

    /// RocksDB batch writer using native WriteBatch
    ///
    /// RocksDB's WriteBatch is highly optimized for bulk operations.
    /// CF handle is cached at batch creation to avoid repeated lookups and panic-on-missing.
    struct RocksDBBatchWriter<'a> {
        db: Arc<DB>,
        cf: &'a ColumnFamily,
        batch: rocksdb::WriteBatch,
        op_count: usize,
    }

    impl BatchWriter for RocksDBBatchWriter<'_> {
        fn put(&mut self, key: &[u8], value: &[u8]) {
            self.batch.put_cf(self.cf, key, value);
            self.op_count += 1;
        }

        fn delete(&mut self, key: &[u8]) {
            self.batch.delete_cf(self.cf, key);
            self.op_count += 1;
        }

        fn commit(self: Box<Self>) -> Result<()> {
            self.db.write(self.batch)?;
            Ok(())
        }

        fn commit_no_wal(self: Box<Self>) -> Result<()> {
            let mut wo = WriteOptions::default();
            wo.set_sync(false);
            wo.disable_wal(true);
            self.db.write_opt(self.batch, &wo)?;
            Ok(())
        }

        fn len(&self) -> usize {
            self.op_count
        }
    }
}

/// ENV, then the file, then the built-in default.
pub(crate) fn rocksdb_env_over_file<T>(
    env_value: Option<T>,
    file_value: Option<T>,
    default: T,
) -> T {
    env_value.or(file_value).unwrap_or(default)
}

/// `BLVM_DBCACHE_MB`, then `[storage.cache].block_cache_mb`, then `dbcache_mb`, then the RAM tier.
pub(crate) fn rocksdb_block_cache_resolved(
    env_mb: Option<usize>,
    file_block_cache_mb: Option<usize>,
    dbcache_mb: usize,
    ram_tier_mb: usize,
) -> usize {
    if let Some(mb) = env_mb {
        return mb;
    }
    if let Some(mb) = file_block_cache_mb.filter(|&n| n > 0) {
        return mb;
    }
    rocksdb_block_cache_mb(dbcache_mb, ram_tier_mb)
}

/// RocksDB block-cache size when `[storage.cache] block_cache_mb` and
/// `BLVM_DBCACHE_MB` are both unset. A positive `dbcache_mb` is used as given.
pub(crate) fn rocksdb_block_cache_mb(dbcache_mb: usize, ram_tier_mb: usize) -> usize {
    if dbcache_mb > 0 {
        dbcache_mb
    } else {
        ram_tier_mb
    }
}

#[cfg(test)]
mod rocksdb_cache_tests {
    use super::{rocksdb_block_cache_mb, rocksdb_block_cache_resolved, rocksdb_env_over_file};

    #[test]
    fn configured_dbcache_is_not_shrunk_to_the_ram_tier() {
        assert_eq!(rocksdb_block_cache_mb(4096, 768), 4096);
        assert_eq!(rocksdb_block_cache_mb(0, 768), 768);
    }

    #[test]
    fn parallelism_env_beats_file_and_file_beats_default() {
        assert_eq!(rocksdb_env_over_file(Some(8), Some(2), 4), 8);
        assert_eq!(rocksdb_env_over_file(None, Some(2), 4), 2);
        assert_eq!(rocksdb_env_over_file::<i32>(None, None, 4), 4);
    }

    #[test]
    fn block_cache_env_beats_file_cache() {
        assert_eq!(rocksdb_block_cache_resolved(Some(8), Some(2), 450, 768), 8);
        assert_eq!(rocksdb_block_cache_resolved(None, Some(2), 450, 768), 2);
        assert_eq!(rocksdb_block_cache_resolved(None, None, 450, 768), 450);
        assert_eq!(rocksdb_block_cache_resolved(None, None, 0, 768), 768);
    }
}
