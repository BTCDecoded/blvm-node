//! Storage layer for blvm-node
//!
//! This module provides persistent storage for blocks, UTXO set, and chain state.
//! Supports multiple database backends via feature flags (redb, rocksdb, heed3).

pub mod assumeutxo;
pub mod basic_filter;
pub(crate) mod basic_filter_index;
pub mod bitcoin_core_blocks;
pub mod bitcoin_core_format;
#[cfg(feature = "rocksdb")]
pub mod bitcoin_core_leveldb;
#[cfg(feature = "rocksdb")]
pub mod bitcoin_core_migrate;
#[cfg(feature = "rocksdb")]
pub mod bitcoin_core_obfuscation;
pub mod bitcoin_core_storage;
pub mod bitcoin_detection;
pub mod block_index;
pub mod blockstore;
pub mod chain_coins;
pub mod chainstate;
#[cfg(feature = "utxo-commitments")]
pub mod commitment_store;
#[cfg(all(test, feature = "rocksdb"))]
mod core_reuse_tests;
pub mod database;
pub mod disk_utxo;
mod engine_fence;
pub(crate) mod flat_block_files;
pub mod hashing;
pub mod ibd_autorepair;
/// Age-tiered IBD UTXO engine for high-throughput Initial Block Download validation.
pub mod ibd_engine;
#[cfg(feature = "production")]
pub mod ibd_utxo_muhash;
#[cfg(feature = "production")]
pub mod ibd_utxo_store;
#[cfg(test)]
mod pass_fix_tests;
pub mod pruning;
pub(crate) mod reliability_decisions;
#[cfg(feature = "heed3")]
pub mod rkyv_codec;
pub mod serialization_cache;
#[cfg(feature = "utxo-commitments")]
pub mod tip_commitment;
#[cfg(feature = "utxo-commitments")]
pub(crate) mod tip_smt_store;
pub mod txindex;
pub mod utxo_value_codec;
pub mod utxostore;
#[cfg(any(
    feature = "block-compression",
    feature = "utxo-compression",
    feature = "witness-compression",
    feature = "compression"
))]
pub mod zstd_limit;

use crate::config::PruningConfig;
use anyhow::{Context, Result};
use database::{Database, DatabaseBackend, create_database, default_backend, fallback_backend};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use tracing::{info, warn};

#[cfg(feature = "rocksdb")]
use bitcoin_core_storage::BitcoinCoreStorage;
#[cfg(feature = "rocksdb")]
use bitcoin_detection::BitcoinCoreDetection;
#[cfg(feature = "rocksdb")]
use bitcoin_detection::CoreDataNetwork;

/// A slot-read error is not slot 0. A missing slot key is already `Ok(0)`.
pub(crate) fn resume_ckpt_slot(slot: Result<u8>) -> Result<u8> {
    slot
}

/// An empty-check error is not an empty tree. `Ok(true)` means the tree has no rows.
pub(crate) fn snapshot_has_rows(is_empty: Result<bool>) -> Result<bool> {
    Ok(!is_empty?)
}

/// Which named tree holds the durable UTXO snapshot for an engine resume.
///
/// Slot ckpt wins when it has rows. Otherwise the stored canonical tree, when
/// it has rows and is a different name. An unset canonical key does not fall
/// through to `ibd_utxos`: Phase 3 writes that key only after the full export.
pub(crate) fn engine_resume_snapshot_name<'a>(
    slot_ckpt: &'a str,
    slot_has_rows: bool,
    stored_canonical: Option<&'a str>,
    canonical_has_rows: bool,
) -> Option<&'a str> {
    if slot_has_rows {
        return Some(slot_ckpt);
    }
    match stored_canonical {
        Some(name) if canonical_has_rows && name != slot_ckpt => Some(name),
        _ => None,
    }
}

/// Protocol engine when the node has one; otherwise the network stored in chain info.
/// Missing chain info is mainnet. A damaged chain-info row is an error.
pub fn resolve_consensus_network(
    protocol: Option<&blvm_protocol::BitcoinProtocolEngine>,
    storage: Option<&Storage>,
) -> Result<blvm_protocol::types::Network> {
    if let Some(protocol) = protocol {
        return Ok(protocol.get_protocol_version().consensus_network());
    }
    match storage {
        Some(storage) => storage.chain().consensus_network(),
        None => Ok(blvm_protocol::types::Network::Mainnet),
    }
}

/// Storage manager that coordinates all storage operations
pub struct Storage {
    db: Arc<dyn Database>,
    blockstore: Arc<blockstore::BlockStore>,
    utxostore: Arc<utxostore::UtxoStore>,
    chainstate: chainstate::ChainState,
    txindex: Arc<txindex::TxIndex>,
    pruning_manager: Option<Arc<pruning::PruningManager>>,
    #[cfg(feature = "utxo-commitments")]
    commitment_store: Arc<commitment_store::CommitmentStore>,
    pub(crate) coin_count: Mutex<Option<(u64, [u8; 32], bool, u64, u64)>>,
    pub(crate) snapshot_coin_count: Mutex<Option<(u64, [u8; 32], u64, u64)>>,
    pub(crate) coin_skip: Mutex<Option<std::sync::Arc<chain_coins::CoinSkipIndex>>>,
    pub(crate) snapshot_coin_skip: Mutex<Option<std::sync::Arc<chain_coins::CoinSkipIndex>>>,
    pub(crate) coin_skip_fill: Mutex<()>,
    pub(crate) coin_skip_epoch: std::sync::Arc<std::sync::atomic::AtomicU64>,
    #[cfg(feature = "utxo-commitments")]
    pub(crate) tip_commitment_cache: tip_commitment::TipCommitmentCache,
}

#[cfg(feature = "utxo-commitments")]
fn open_commitment_store(db: &Arc<dyn Database>) -> Result<Arc<commitment_store::CommitmentStore>> {
    Ok(Arc::new(commitment_store::CommitmentStore::new(
        Arc::clone(db),
    )?))
}

impl Storage {
    /// Create a new storage instance with explicit Bitcoin network for Core data detection.
    ///
    /// Pass the runtime network (mainnet / testnet / regtest) so that existing Bitcoin Core
    /// data directories are detected for the correct network variant.  All callers that know
    /// the network at construction time should prefer this over [`Storage::new`].
    pub fn new_with_network<P: AsRef<Path>>(
        data_dir: P,
        network: blvm_protocol::types::Network,
    ) -> Result<Self> {
        #[cfg(feature = "rocksdb")]
        {
            use bitcoin_detection::CoreDataNetwork;
            let core_network = match network {
                blvm_protocol::types::Network::Mainnet => CoreDataNetwork::Mainnet,
                blvm_protocol::types::Network::Testnet => CoreDataNetwork::Testnet,
                blvm_protocol::types::Network::Regtest => CoreDataNetwork::Regtest,
                blvm_protocol::types::Network::Signet => CoreDataNetwork::Signet,
                blvm_protocol::types::Network::Testnet4 => CoreDataNetwork::Testnet4,
            };
            Storage::new_inner(data_dir, core_network)
        }
        #[cfg(not(feature = "rocksdb"))]
        {
            let _ = network;
            Storage::new(data_dir)
        }
    }

    /// Create a new storage instance with default backend.
    ///
    /// Attempts to use the default backend, and gracefully
    /// falls back to alternatives if the primary fails.
    ///
    /// If existing node data is detected, will use RocksDB to read it.
    ///
    /// **Prefer [`Storage::new_with_network`] whenever the runtime network is known.**
    /// This function defaults to [`CoreDataNetwork::Mainnet`] for Bitcoin Core data detection,
    /// which means testnet/regtest Core datadirs will never be auto-detected when called
    /// through this path.  Only use `Storage::new` for tests or when the network is
    /// genuinely unavailable at construction time.
    pub fn new<P: AsRef<Path>>(data_dir: P) -> Result<Self> {
        #[cfg(feature = "rocksdb")]
        {
            use bitcoin_detection::CoreDataNetwork;
            Storage::new_inner(data_dir, CoreDataNetwork::Mainnet)
        }
        #[cfg(not(feature = "rocksdb"))]
        {
            let default = default_backend();
            match Self::with_backend(data_dir.as_ref(), default) {
                Ok(storage) => Ok(storage),
                Err(e) => {
                    if let Some(fallback_backend) = fallback_backend(default) {
                        warn!(
                            "Failed to initialize {:?} backend: {}. Falling back to {:?}.",
                            default, e, fallback_backend
                        );
                        Self::with_backend(data_dir, fallback_backend)
                    } else {
                        Err(anyhow::anyhow!(
                            "Failed to initialize {default:?} backend: {e}. No fallback available."
                        ))
                    }
                }
            }
        }
    }

    #[cfg(feature = "rocksdb")]
    fn new_inner<P: AsRef<Path>>(
        data_dir: P,
        core_network: bitcoin_detection::CoreDataNetwork,
    ) -> Result<Self> {
        use bitcoin_core_storage::BitcoinCoreStorage;
        if let Ok(Some(backend)) =
            BitcoinCoreStorage::detect_and_open(data_dir.as_ref(), core_network)
            && backend == DatabaseBackend::RocksDB
        {
            info!("Existing node data detected, opening with RocksDB backend");
            let core_dir = if BitcoinCoreDetection::is_core_layout_at(data_dir.as_ref()) {
                data_dir.as_ref().to_path_buf()
            } else if let Some(d) = BitcoinCoreDetection::detect_data_dir(core_network)? {
                d
            } else {
                data_dir.as_ref().to_path_buf()
            };
            let db = Arc::from(BitcoinCoreStorage::open_bitcoin_core_database(
                &core_dir,
                core_network,
            )?);

            let block_reader = {
                let blocks_dir = core_dir.join("blocks");
                if blocks_dir.exists() {
                    match bitcoin_core_blocks::BitcoinCoreBlockReader::new_with_cache(
                        &blocks_dir,
                        core_network,
                        Some(data_dir.as_ref()),
                    ) {
                        Ok(reader) => {
                            info!(
                                "Block files detected, enabling block file reader with index cache"
                            );
                            Some(Arc::new(reader))
                        }
                        Err(e) => {
                            warn!("Failed to initialize block file reader: {}", e);
                            None
                        }
                    }
                } else {
                    None
                }
            };

            // Initialize storage components with the opened database and block reader
            let blockstore = Arc::new(blockstore::BlockStore::new_with_bitcoin_core_reader(
                Arc::clone(&db),
                block_reader,
            )?);
            let coin_skip_epoch = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(
                chain_coins::load_coin_skip_epoch(db.as_ref()),
            ));
            let utxostore = Arc::new(utxostore::UtxoStore::new_with_skip_epoch(
                Arc::clone(&db),
                std::sync::Arc::clone(&coin_skip_epoch),
                #[cfg(feature = "utxo-compression")]
                false,
                #[cfg(feature = "utxo-compression")]
                1,
            )?);
            let chainstate = chainstate::ChainState::new(Arc::clone(&db))?;
            let txindex = Arc::new(txindex::TxIndex::new(Arc::clone(&db))?);
            #[cfg(feature = "utxo-commitments")]
            let commitment_store = open_commitment_store(&db)?;
            return Ok(Self {
                db,
                blockstore,
                utxostore,
                chainstate,
                txindex,
                pruning_manager: None,
                #[cfg(feature = "utxo-commitments")]
                commitment_store,
                coin_count: Mutex::new(None),
                snapshot_coin_count: Mutex::new(None),
                coin_skip: Mutex::new(None),
                snapshot_coin_skip: Mutex::new(None),
                coin_skip_fill: Mutex::new(()),
                coin_skip_epoch,
                #[cfg(feature = "utxo-commitments")]
                tip_commitment_cache: tip_commitment::TipCommitmentCache::new(),
            });
        }

        let default = default_backend();

        // Try default backend first
        match Self::with_backend(data_dir.as_ref(), default) {
            Ok(storage) => Ok(storage),
            Err(e) => {
                // If default backend fails, try fallback
                if let Some(fallback_backend) = fallback_backend(default) {
                    warn!(
                        "Failed to initialize {:?} backend: {}. Falling back to {:?}.",
                        default, e, fallback_backend
                    );
                    info!(
                        "Attempting to initialize storage with fallback backend: {:?}",
                        fallback_backend
                    );
                    Self::with_backend(data_dir, fallback_backend)
                } else {
                    Err(anyhow::anyhow!(
                        "Failed to initialize {:?} backend: {}. No fallback backend available.",
                        default,
                        e
                    ))
                }
            }
        }
    }

    /// Resolve and optionally migrate the BLVM store path for node startup.
    #[cfg(feature = "rocksdb")]
    pub fn prepare_node_store<P: AsRef<Path>>(
        data_dir: P,
        network: blvm_protocol::types::Network,
        storage_config: Option<&crate::config::StorageConfig>,
    ) -> Result<PathBuf> {
        Self::resolve_node_store_path(
            data_dir.as_ref(),
            Self::protocol_to_core_network(network),
            storage_config,
        )
    }

    /// Same as [`prepare_node_store`] using [`ProtocolVersion`].
    #[cfg(feature = "rocksdb")]
    pub fn prepare_node_store_from_protocol<P: AsRef<Path>>(
        data_dir: P,
        protocol: blvm_protocol::ProtocolVersion,
        storage_config: Option<&crate::config::StorageConfig>,
    ) -> Result<PathBuf> {
        let network = protocol.consensus_network();
        Self::prepare_node_store(data_dir, network, storage_config)
    }

    /// Create storage for node startup: resolves Core auto-migrate, then opens the BLVM store.
    pub fn open_for_node<P: AsRef<Path>>(
        data_dir: P,
        network: blvm_protocol::types::Network,
        storage_config: Option<&crate::config::StorageConfig>,
    ) -> Result<Self> {
        #[cfg(feature = "rocksdb")]
        let store_path = Self::resolve_node_store_path(
            data_dir.as_ref(),
            Self::protocol_to_core_network(network),
            storage_config,
        )?;
        #[cfg(not(feature = "rocksdb"))]
        let store_path = data_dir.as_ref().to_path_buf();

        let (backend, pruning_config, indexing_config) = if let Some(sc) = storage_config {
            let backend = database::backend_from_config(sc.database_backend)?;
            (backend, sc.pruning.clone(), sc.indexing.clone())
        } else {
            (default_backend(), None, None)
        };

        info!(
            "[NODE_INIT] Opening BLVM store at {:?} (backend {:?})",
            store_path, backend
        );
        Self::with_backend_pruning_and_indexing(
            store_path,
            backend,
            pruning_config,
            indexing_config,
            storage_config,
            Some(data_dir.as_ref()),
            Some(network),
        )
    }

    #[cfg(feature = "rocksdb")]
    fn protocol_to_core_network(network: blvm_protocol::types::Network) -> CoreDataNetwork {
        match network {
            blvm_protocol::types::Network::Mainnet => CoreDataNetwork::Mainnet,
            blvm_protocol::types::Network::Testnet => CoreDataNetwork::Testnet,
            blvm_protocol::types::Network::Regtest => CoreDataNetwork::Regtest,
            blvm_protocol::types::Network::Signet => CoreDataNetwork::Signet,
            blvm_protocol::types::Network::Testnet4 => CoreDataNetwork::Testnet4,
        }
    }

    /// Decide where the BLVM native database lives; auto-migrate from Core when needed.
    #[cfg(feature = "rocksdb")]
    fn resolve_node_store_path(
        data_dir: &Path,
        core_network: CoreDataNetwork,
        storage_config: Option<&crate::config::StorageConfig>,
    ) -> Result<PathBuf> {
        use bitcoin_core_migrate::{
            MigrateCoreArgs, has_migration_marker, migrate_core_data, read_migration_marker,
        };

        let auto_migrate = storage_config
            .map(|s| s.auto_migrate_core_effective())
            .unwrap_or_else(|| !crate::utils::env_bool("BLVM_NO_AUTO_MIGRATE_CORE"));

        let dest = storage_config
            .map(|s| s.resolve_core_migrate_destination(data_dir))
            .unwrap_or_else(|| data_dir.join("blvm"));

        if BitcoinCoreStorage::has_blvm_database(data_dir) {
            info!(
                "[CORE_IMPORT] layout=blvm-native action=open path={:?}",
                data_dir
            );
            return Ok(data_dir.to_path_buf());
        }

        if BitcoinCoreStorage::has_blvm_database(&dest) || has_migration_marker(&dest) {
            Self::warn_if_core_chainstate_newer_than_marker(data_dir, &dest);
            let marker_tip = read_migration_marker(&dest)
                .ok()
                .flatten()
                .map(|m| format!(" height={} tip={}", m.height, m.tip_hash))
                .unwrap_or_default();
            info!(
                "[CORE_IMPORT] layout=core-migrated action=open path={:?}{}",
                dest, marker_tip
            );
            return Ok(dest);
        }

        if auto_migrate && BitcoinCoreDetection::is_core_layout_at(data_dir) {
            BitcoinCoreStorage::ensure_not_locked(data_dir)?;

            info!(
                "[CORE_IMPORT] layout=core action=migrate source={:?} dest={:?} network={:?}",
                data_dir, dest, core_network
            );

            let backend = if let Some(sc) = storage_config {
                database::backend_from_config(sc.database_backend)?
            } else {
                default_backend()
            };

            migrate_core_data(MigrateCoreArgs {
                source: data_dir.to_path_buf(),
                destination: dest.clone(),
                network: core_network,
                verify: false,
                verbose: false,
                dest_backend: Some(backend),
                stop_after: None,
                reuse_core_block_files: storage_config
                    .map(|s| s.reuse_core_block_files_effective())
                    .unwrap_or_else(|| {
                        crate::config::StorageConfig::default().reuse_core_block_files_effective()
                    }),
            })?;

            return Ok(dest);
        }

        Ok(data_dir.to_path_buf())
    }

    #[cfg(feature = "rocksdb")]
    fn warn_if_core_chainstate_newer_than_marker(core_dir: &Path, blvm_store: &Path) {
        use bitcoin_core_migrate::{read_core_best_block_hash, read_migration_marker};

        let Ok(Some(marker)) = read_migration_marker(blvm_store) else {
            return;
        };

        if marker.source != core_dir {
            warn!(
                "[CORE_IMPORT] Migration marker source {:?} != current datadir {:?}; \
                 ensure you are using the same Core datadir that was migrated.",
                marker.source, core_dir
            );
        }

        if !marker.tip_hash.is_empty()
            && let Ok(marker_tip) = crate::storage::hashing::hash_from_rpc_hex(&marker.tip_hash)
            && let Ok(Some(core_tip)) = read_core_best_block_hash(core_dir)
            && core_tip != marker_tip
        {
            warn!(
                "[CORE_IMPORT] Core tip {} differs from migration marker {}; \
                             Core may have re-synced. Re-run `blvm migrate core --verify` to refresh.",
                crate::storage::hashing::hash_to_rpc_hex(&core_tip),
                marker.tip_hash
            );
        }

        let Ok(secs) = marker.migrated_at.parse::<u64>() else {
            return;
        };
        let chainstate = core_dir.join("chainstate");
        let Ok(meta) = std::fs::metadata(&chainstate) else {
            return;
        };
        let Ok(modified) = meta.modified() else {
            return;
        };
        let Some(migrated) =
            std::time::UNIX_EPOCH.checked_add(std::time::Duration::from_secs(secs))
        else {
            return;
        };
        if modified > migrated {
            warn!(
                "[CORE_IMPORT] Core chainstate at {:?} is newer than migration marker at {:?}; \
                 Core may have re-synced. Re-run `blvm migrate core --verify` if tip should match Core.",
                chainstate, blvm_store
            );
        }
    }

    /// Attempt to open a Bitcoin Core block reader for reuse.
    ///
    /// The network is resolved by [`BitcoinCoreDetection::resolve_reuse_network`]:
    /// migration marker, then Core folder name, then `node_network`, all known
    /// sources required to agree.
    ///
    /// Returns `None` if:
    /// - Reuse is not enabled (via config or marker)
    /// - The Core blocks directory doesn't exist
    /// - The network cannot be resolved: custom signet (`signet_<hash>`) folder,
    ///   sources that disagree, or no source at all
    #[cfg(feature = "rocksdb")]
    pub(crate) fn open_core_block_reader_for_store(
        blvm_store: &Path,
        core_datadir: Option<&Path>,
        storage_config: Option<&crate::config::StorageConfig>,
        node_network: Option<blvm_protocol::types::Network>,
    ) -> Option<Arc<bitcoin_core_blocks::BitcoinCoreBlockReader>> {
        use bitcoin_core_migrate::read_migration_marker;

        let marker = read_migration_marker(blvm_store).ok().flatten();
        let reuse = storage_config
            .map(|s| s.reuse_core_block_files_effective())
            .unwrap_or(false)
            || marker
                .as_ref()
                .and_then(|m| m.reuse_core_blocks)
                .unwrap_or(false);
        if !reuse {
            return None;
        }

        let core_dir = marker
            .as_ref()
            .map(|m| m.source.clone())
            .or_else(|| core_datadir.map(|p| p.to_path_buf()))?;
        let blocks_dir = core_dir.join("blocks");
        if !blocks_dir.is_dir() {
            warn!(
                "[CORE_IMPORT] reuse_core_blocks enabled but Core blocks dir missing at {:?}",
                blocks_dir
            );
            return None;
        }

        let network = match BitcoinCoreDetection::resolve_reuse_network(
            &core_dir,
            marker.as_ref().map(|m| m.network.as_str()),
            node_network.map(Self::protocol_to_core_network),
        ) {
            Ok(n) => n,
            Err(e) => {
                warn!(
                    "[CORE_IMPORT] Skipping Core block reuse for {:?}: {e}",
                    core_dir
                );
                return None;
            }
        };

        match bitcoin_core_blocks::BitcoinCoreBlockReader::new_with_cache(
            &blocks_dir,
            network,
            Some(blvm_store),
        ) {
            Ok(reader) => {
                info!(
                    "[CORE_IMPORT] Reading Core block files in place from {:?}",
                    blocks_dir
                );
                Some(Arc::new(reader))
            }
            Err(e) => {
                warn!("[CORE_IMPORT] Failed to open Core block file reader: {e}");
                None
            }
        }
    }

    fn attach_flat_block_files(
        store: blockstore::BlockStore,
        blvm_store: &Path,
    ) -> Result<blockstore::BlockStore> {
        if flat_block_files::flat_block_files_enabled() {
            store.with_flat_block_dir(blvm_store.join("blocks"))
        } else {
            Ok(store)
        }
    }

    fn open_blockstore(
        db: Arc<dyn database::Database>,
        blvm_store: &Path,
        core_datadir: Option<&Path>,
        storage_config: Option<&crate::config::StorageConfig>,
        node_network: Option<blvm_protocol::types::Network>,
    ) -> Result<Arc<blockstore::BlockStore>> {
        #[cfg(not(feature = "rocksdb"))]
        let _ = node_network;
        #[cfg(feature = "rocksdb")]
        {
            let reader = Self::open_core_block_reader_for_store(
                blvm_store,
                core_datadir,
                storage_config,
                node_network,
            );
            if let Some(reader) = reader {
                let store = blockstore::BlockStore::new_with_bitcoin_core_reader(db, Some(reader))?;
                return Ok(Arc::new(Self::attach_flat_block_files(store, blvm_store)?));
            }
        }
        let store = blockstore::BlockStore::new(db)?;
        Ok(Arc::new(Self::attach_flat_block_files(store, blvm_store)?))
    }

    /// Create a new storage instance with specified backend
    pub fn with_backend<P: AsRef<Path>>(data_dir: P, backend: DatabaseBackend) -> Result<Self> {
        Self::with_backend_and_pruning(data_dir, backend, None)
    }

    /// Create a new storage instance with specified backend and pruning config
    pub fn with_backend_and_pruning<P: AsRef<Path>>(
        data_dir: P,
        backend: DatabaseBackend,
        pruning_config: Option<PruningConfig>,
    ) -> Result<Self> {
        Self::with_backend_pruning_and_indexing(
            data_dir,
            backend,
            pruning_config,
            None,
            None,
            None,
            None,
        )
    }

    /// Create a new storage instance with backend, pruning, and indexing config
    pub fn with_backend_pruning_and_indexing<P: AsRef<Path>>(
        data_dir: P,
        backend: DatabaseBackend,
        pruning_config: Option<PruningConfig>,
        indexing_config: Option<crate::config::IndexingConfig>,
        storage_config: Option<&crate::config::StorageConfig>,
        core_datadir: Option<&Path>,
        consensus_network: Option<blvm_protocol::types::Network>,
    ) -> Result<Self> {
        let network = consensus_network.unwrap_or(blvm_protocol::types::Network::Mainnet);
        #[cfg(feature = "compression")]
        {
            let compression_config = storage_config.and_then(|sc| sc.compression.clone());
            Self::with_backend_pruning_indexing_and_compression(
                data_dir,
                backend,
                pruning_config,
                indexing_config,
                compression_config,
                storage_config,
                core_datadir,
                // The caller's network, not the Mainnet default: Core block reuse must
                // not treat "unknown" as mainnet.
                consensus_network,
            )
        }
        #[cfg(not(feature = "compression"))]
        {
            // When compression feature is disabled, use the internal implementation
            let store_path = data_dir.as_ref();
            let db = Arc::from(create_database(store_path, backend, storage_config)?);
            let blockstore = Self::open_blockstore(
                Arc::clone(&db),
                store_path,
                core_datadir,
                storage_config,
                consensus_network,
            )?;
            let coin_skip_epoch = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(
                chain_coins::load_coin_skip_epoch(db.as_ref()),
            ));
            let utxostore = Arc::new(utxostore::UtxoStore::new_with_skip_epoch(
                Arc::clone(&db),
                std::sync::Arc::clone(&coin_skip_epoch),
                #[cfg(feature = "utxo-compression")]
                false,
                #[cfg(feature = "utxo-compression")]
                1,
            )?);
            let chainstate = chainstate::ChainState::new(Arc::clone(&db))?;

            let txindex = if let Some(indexing) = indexing_config {
                Arc::new(txindex::TxIndex::with_config(Arc::clone(&db), indexing)?)
            } else {
                Arc::new(txindex::TxIndex::new(Arc::clone(&db))?)
            };

            let pruning_manager = Self::build_pruning_manager(
                pruning_config,
                Arc::clone(&db),
                Arc::clone(&blockstore),
                Arc::clone(&utxostore),
                network,
            );

            #[cfg(feature = "utxo-commitments")]
            let commitment_store = open_commitment_store(&db)?;
            Ok(Self {
                db,
                blockstore,
                utxostore,
                chainstate,
                txindex,
                pruning_manager,
                #[cfg(feature = "utxo-commitments")]
                commitment_store,
                coin_count: Mutex::new(None),
                snapshot_coin_count: Mutex::new(None),
                coin_skip: Mutex::new(None),
                snapshot_coin_skip: Mutex::new(None),
                coin_skip_fill: Mutex::new(()),
                coin_skip_epoch,
                #[cfg(feature = "utxo-commitments")]
                tip_commitment_cache: tip_commitment::TipCommitmentCache::new(),
            })
        }
    }

    fn build_pruning_manager(
        pruning_config: Option<PruningConfig>,
        db: Arc<dyn database::Database>,
        blockstore: Arc<blockstore::BlockStore>,
        utxostore: Arc<utxostore::UtxoStore>,
        network: blvm_protocol::types::Network,
    ) -> Option<Arc<pruning::PruningManager>> {
        pruning_config.map(|config| {
            #[cfg(feature = "utxo-commitments")]
            {
                let needs_commitments = matches!(
                    config.mode,
                    crate::config::PruningMode::Aggressive
                );
                if needs_commitments {
                    let commitment_store = match commitment_store::CommitmentStore::new(Arc::clone(&db))
                    {
                        Ok(store) => Arc::new(store),
                        Err(e) => {
                            warn!(
                                "Failed to create commitment store: {}. Pruning will continue without commitments.",
                                e
                            );
                            return Arc::new(
                                pruning::PruningManager::new(config, Arc::clone(&blockstore))
                                    .with_network(network),
                            );
                        }
                    };
                    Arc::new(
                        pruning::PruningManager::with_utxo_commitments(
                            config,
                            Arc::clone(&blockstore),
                            commitment_store,
                            Arc::clone(&utxostore),
                        )
                        .with_network(network),
                    )
                } else {
                    Arc::new(
                        pruning::PruningManager::new(config, Arc::clone(&blockstore))
                            .with_network(network),
                    )
                }
            }
            #[cfg(not(feature = "utxo-commitments"))]
            {
                Arc::new(
                    pruning::PruningManager::new(config, Arc::clone(&blockstore))
                        .with_network(network),
                )
            }
        })
    }

    /// Create a new storage instance with backend, pruning, indexing, and compression config
    #[cfg(feature = "compression")]
    pub fn with_backend_pruning_indexing_and_compression<P: AsRef<Path>>(
        data_dir: P,
        backend: DatabaseBackend,
        pruning_config: Option<PruningConfig>,
        indexing_config: Option<crate::config::IndexingConfig>,
        compression_config: Option<crate::config::CompressionConfig>,
        storage_config: Option<&crate::config::StorageConfig>,
        core_datadir: Option<&Path>,
        consensus_network: Option<blvm_protocol::types::Network>,
    ) -> Result<Self> {
        let network = consensus_network.unwrap_or(blvm_protocol::types::Network::Mainnet);
        let store_path = data_dir.as_ref();
        let db = Arc::from(create_database(store_path, backend, storage_config)?);

        // Configure block store with compression settings
        #[cfg(feature = "compression")]
        let blockstore = {
            let (
                block_compression_enabled,
                block_compression_level,
                witness_compression_enabled,
                witness_compression_level,
            ) = if let Some(compression) = &compression_config {
                (
                    compression.block_compression_enabled,
                    compression.block_compression_level,
                    compression.witness_compression_enabled,
                    compression.witness_compression_level,
                )
            } else {
                (false, 3, false, 2) // Defaults: disabled
            };
            #[cfg(feature = "rocksdb")]
            {
                let reader = Self::open_core_block_reader_for_store(
                    store_path,
                    core_datadir,
                    storage_config,
                    consensus_network,
                );
                let store = blockstore::BlockStore::new_with_compression_and_bitcoin_core_reader(
                    Arc::clone(&db),
                    block_compression_enabled,
                    block_compression_level,
                    witness_compression_enabled,
                    witness_compression_level,
                    reader,
                )?;
                Arc::new(Self::attach_flat_block_files(store, store_path)?)
            }
            #[cfg(not(feature = "rocksdb"))]
            {
                let store = blockstore::BlockStore::new_with_compression(
                    Arc::clone(&db),
                    block_compression_enabled,
                    block_compression_level,
                    witness_compression_enabled,
                    witness_compression_level,
                )?;
                Arc::new(Self::attach_flat_block_files(store, store_path)?)
            }
        };

        #[cfg(not(feature = "compression"))]
        let blockstore = Self::open_blockstore(
            Arc::clone(&db),
            store_path,
            core_datadir,
            storage_config,
            consensus_network,
        )?;
        let coin_skip_epoch = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(
            chain_coins::load_coin_skip_epoch(db.as_ref()),
        ));
        let utxostore = if let Some(compression) = &compression_config {
            Arc::new(utxostore::UtxoStore::new_with_skip_epoch(
                Arc::clone(&db),
                std::sync::Arc::clone(&coin_skip_epoch),
                #[cfg(feature = "utxo-compression")]
                compression.utxo_compression_enabled,
                #[cfg(feature = "utxo-compression")]
                compression.utxo_compression_level,
            )?)
        } else {
            Arc::new(utxostore::UtxoStore::new_with_skip_epoch(
                Arc::clone(&db),
                std::sync::Arc::clone(&coin_skip_epoch),
                #[cfg(feature = "utxo-compression")]
                false,
                #[cfg(feature = "utxo-compression")]
                1,
            )?)
        };
        let chainstate = chainstate::ChainState::new(Arc::clone(&db))?;

        // Configure transaction indexing based on config
        let txindex = if let Some(indexing) = indexing_config {
            Arc::new(txindex::TxIndex::with_config(Arc::clone(&db), indexing)?)
        } else {
            Arc::new(txindex::TxIndex::new(Arc::clone(&db))?)
        };

        let pruning_manager = Self::build_pruning_manager(
            pruning_config,
            Arc::clone(&db),
            Arc::clone(&blockstore),
            Arc::clone(&utxostore),
            network,
        );

        #[cfg(feature = "utxo-commitments")]
        let commitment_store = open_commitment_store(&db)?;
        Ok(Self {
            db,
            blockstore,
            utxostore,
            chainstate,
            txindex,
            pruning_manager,
            #[cfg(feature = "utxo-commitments")]
            commitment_store,
            coin_count: Mutex::new(None),
            snapshot_coin_count: Mutex::new(None),
            coin_skip: Mutex::new(None),
            snapshot_coin_skip: Mutex::new(None),
            coin_skip_fill: Mutex::new(()),
            coin_skip_epoch,
            #[cfg(feature = "utxo-commitments")]
            tip_commitment_cache: tip_commitment::TipCommitmentCache::new(),
        })
    }

    /// Get the block store (as Arc for sharing)
    pub fn blocks(&self) -> Arc<blockstore::BlockStore> {
        Arc::clone(&self.blockstore)
    }

    /// Get the UTXO store
    pub fn utxos(&self) -> &utxostore::UtxoStore {
        &self.utxostore
    }

    /// Get the UTXO store as Arc (for sharing)
    pub fn utxos_arc(&self) -> Arc<utxostore::UtxoStore> {
        Arc::clone(&self.utxostore)
    }

    /// Get the chain state
    pub fn chain(&self) -> &chainstate::ChainState {
        &self.chainstate
    }

    /// Load AssumeUTXO snapshot into storage.
    /// Uses `tip_header` when provided; otherwise fetches header from blockstore by metadata.block_hash.
    pub fn load_assumeutxo_snapshot(
        &self,
        utxo_set: &blvm_protocol::UtxoSet,
        metadata: &crate::storage::assumeutxo::SnapshotMetadata,
        tip_header: Option<&blvm_protocol::BlockHeader>,
    ) -> Result<()> {
        self.activate_assumeutxo_snapshot(utxo_set, metadata, tip_header)
    }

    /// Install a compiled AssumeUTXO snapshot as the active chainstate.
    ///
    /// Keeps the running `chain_params`, sets the UTXO watermark to the snapshot
    /// height, clears stale IBD snapshot trees, and writes the restart marker.
    pub fn activate_assumeutxo_snapshot(
        &self,
        utxo_set: &blvm_protocol::UtxoSet,
        metadata: &crate::storage::assumeutxo::SnapshotMetadata,
        tip_header: Option<&blvm_protocol::BlockHeader>,
    ) -> Result<()> {
        if self.chainstate.load_chain_info()?.is_none() {
            anyhow::bail!("AssumeUTXO requires initialized chainstate");
        }
        let header = match tip_header {
            Some(h) => h.clone(),
            None => self
                .blockstore
                .get_header(&metadata.block_hash)?
                .ok_or_else(|| {
                    anyhow::anyhow!(
                        "AssumeUTXO requires block header. Block {} not in store. Run IBD first or include header in snapshot.",
                        hex::encode(metadata.block_hash)
                    )
                })?,
        };
        self.clear_ibd_snapshot_trees();
        self.chainstate.force_reset_engine_checkpoint_metadata()?;
        self.utxostore.store_utxo_set(utxo_set)?;
        self.chainstate
            .set_snapshot_tip(&metadata.block_hash, metadata.block_height, &header)?;
        if self
            .chainstate
            .get_chainwork(&metadata.block_hash)?
            .is_none()
        {
            let work = self.chainwork_through_header(&header, metadata.block_height)?;
            self.chainstate
                .store_chainwork(&metadata.block_hash, work)?;
        }
        self.chainstate
            .force_set_ibd_utxo_watermark(metadata.block_height)?;
        let total_amount = chainstate::utxo_money_total(utxo_set.values().map(|utxo| utxo.value))?;
        let stats = chainstate::UTXOStats {
            height: metadata.block_height,
            txouts: utxo_set.len() as u64,
            total_amount,
            muhash: metadata.utxo_hash,
            transactions: 0,
        };
        self.chainstate
            .store_utxo_stats(&metadata.block_hash, &stats)?;
        let data_dir = self.data_dir().ok_or_else(|| {
            anyhow::anyhow!("AssumeUTXO marker requires a file-backed data directory")
        })?;
        crate::storage::assumeutxo::write_base_blockhash_marker(&data_dir, &metadata.block_hash)?;
        Ok(())
    }

    pub(crate) fn chainwork_through_header(
        &self,
        header: &blvm_protocol::BlockHeader,
        height: u64,
    ) -> Result<blvm_consensus::pow::U256> {
        let mut work = blvm_consensus::pow::get_block_proof(header.bits)
            .unwrap_or_else(|_| blvm_consensus::pow::U256::zero());
        let mut cursor = header.prev_block_hash;
        let mut remaining = height;
        while remaining > 0 {
            if let Some(prev) = self.chainstate.get_chainwork(&cursor)? {
                return Ok(prev.saturating_add(work));
            }
            let Some(prev_header) = self.blockstore.get_header(&cursor)? else {
                anyhow::bail!("AssumeUTXO chainwork needs header {}", hex::encode(cursor));
            };
            work = work.saturating_add(
                blvm_consensus::pow::get_block_proof(prev_header.bits)
                    .unwrap_or_else(|_| blvm_consensus::pow::U256::zero()),
            );
            if prev_header.prev_block_hash == cursor {
                break;
            }
            cursor = prev_header.prev_block_hash;
            remaining = remaining.saturating_sub(1);
        }
        Ok(work)
    }

    /// Advance `chain_info` to `target_height` when the block index already has that block
    /// (e.g. UTXO watermark persisted ahead of a block-storage metadata flush).
    ///
    /// Tries the full block body first (needed for chainwork computation from scratch).
    /// If the body was pruned or lost in a crash, falls back to the stored block header
    /// (which is retained independently of the body in the `recent_headers` index).
    /// This allows IBD to resume from the watermark even when incremental pruning has
    /// removed the intervening block bodies.
    pub fn sync_chain_info_to_height(&self, target_height: u64) -> Result<()> {
        let current = self.chain().get_height()?.unwrap_or(0);
        if target_height <= current {
            return Ok(());
        }
        let Some(tip_hash) = self.blockstore.get_hash_by_height(target_height)? else {
            anyhow::bail!(
                "cannot sync chain_info to height {target_height}: block not in blockstore"
            );
        };
        // Try full block body first (provides header + validates body is intact).
        let header_opt = if let Some(block) = self.blockstore.get_block(&tip_hash)? {
            Some(block.header.clone())
        } else {
            // Body was pruned or lost — try the separately-stored recent header index.
            // IBD stores headers independently so this is available even after pruning.
            self.blockstore.get_header_at_height(target_height)?
        };
        let header = match header_opt {
            Some(h) => {
                if h.prev_block_hash != [0u8; 32] {
                    info!(
                        "[IBD_RESUME] using stored header at height {target_height} for chain_info catch-up"
                    );
                }
                h
            }
            None => {
                // Do not synthesize a zeroed header. A fake merkle/bits/nonce at
                // `target_height` poisons prevhash for height+1 and stalls the feeder
                // (see node/mod.rs IBD_RESUME watermark>tip notes). Fail closed; caller
                // may wipe+replay or wait for a real header.
                anyhow::bail!(
                    "cannot sync chain_info to height {target_height}: \
                     block body and header both missing (refusing synthetic header)"
                );
            }
        };
        self.ensure_parent_chainwork(&header, target_height)?;
        self.chain().update_tip(&tip_hash, &header, target_height)?;
        info!(
            "[IBD_RESUME] advanced chain_info height {current} → {target_height} (UTXO watermark catch-up)"
        );
        Ok(())
    }

    /// Rebuild or advance `chain_info` tip from the highest height present in the block index.
    ///
    /// Covers two cases:
    /// 1. `chain_info` missing (crash before metadata flush / legacy IBD).
    /// 2. `chain_info.height` **stale** below `highest_stored_height` — e.g. async block
    ///    flushes wrote bodies + height index but `update_tip` lagged, or a prior session
    ///    left tip at the local-replay boundary while later bodies were flushed.
    ///
    /// Without (2), resume sees `watermark > chain_tip` and resets UTXO state to h=0 even
    /// when block bodies for the gap are already on disk.
    pub fn recover_chain_tip_from_blockstore(&self) -> Result<()> {
        use crate::storage::chainstate::{ChainInfo, ChainParams};

        // A height-index row at tip+1 is not the tip. av4 wrote
        // `000000000045a50e…` over the validated tip because that hash occupied
        // the next height and its prev was a different block.
        if let Some(info) = self.chain().load_chain_info()?
            && info.height > 0
            && let Some(parent_hash) = self.blockstore.get_hash_by_height(info.height - 1)?
            && info.tip_header.prev_block_hash != parent_hash
            && let Some(parent) = self.blockstore.get_block(&parent_hash)?
        {
            let restored = info.height - 1;
            let mut repaired = info;
            repaired.tip_hash = parent_hash;
            repaired.tip_header = parent.header.clone();
            repaired.height = restored;
            self.chainstate.store_chain_info(&repaired)?;
            warn!(
                "chain_info tip did not extend the active block at height {restored}; restored that block (prefix {:02x}{:02x}{:02x}{:02x})",
                parent_hash[0], parent_hash[1], parent_hash[2], parent_hash[3]
            );
        }

        let Some(stored_max) = self.blockstore.highest_stored_height()? else {
            return Ok(());
        };
        let current = self.chain().get_height()?.unwrap_or(0);
        if self.chain().load_chain_info()?.is_some() {
            // A stored body above the tip is not a connected block. Catch-up
            // connects it after coins and undo exist.
            return Ok(());
        }
        let mut max_h = stored_max;
        while max_h > 0 {
            let Some(hash) = self.blockstore.get_hash_by_height(max_h)? else {
                max_h -= 1;
                continue;
            };
            if self.blockstore.has_undo_log(&hash)? {
                break;
            }
            max_h -= 1;
        }
        let Some(tip_hash) = self.blockstore.get_hash_by_height(max_h)? else {
            return Ok(());
        };
        let Some(block) = self.blockstore.get_block(&tip_hash)? else {
            return Ok(());
        };
        if let Some(_info) = self.chain().load_chain_info()? {
            let _ = current;
            return Ok(());
        } else {
            let genesis_hash = self.blockstore.get_hash_by_height(0)?.unwrap_or_default();
            if max_h > 0 && !indexed_chain_extends(&self.blockstore, &genesis_hash, 0, max_h)? {
                warn!(
                    "highest stored height {max_h} does not extend genesis; not recovering chain_info"
                );
                return Ok(());
            }
            let mut params = ChainParams::default();
            params.genesis_hash = genesis_hash;
            let info = ChainInfo {
                tip_hash,
                tip_header: block.header.clone(),
                height: max_h,
                total_work: 0,
                chain_params: params,
            };
            self.chainstate.store_chain_info(&info)?;
            info!(
                "Recovered chain_info from block index (tip_height={}, tip_hash prefix {:02x}{:02x}{:02x}{:02x})",
                max_h, tip_hash[0], tip_hash[1], tip_hash[2], tip_hash[3]
            );
        }
        Ok(())
    }
}

/// True when every height in `(from_height, to_height]` is the child of the hash before it.
fn indexed_chain_extends(
    blockstore: &blockstore::BlockStore,
    from_hash: &blvm_protocol::Hash,
    from_height: u64,
    to_height: u64,
) -> Result<bool> {
    if to_height <= from_height {
        return Ok(false);
    }
    let mut expect = *from_hash;
    for height in (from_height + 1)..=to_height {
        let Some(hash) = blockstore.get_hash_by_height(height)? else {
            return Ok(false);
        };
        let Some(header) = blockstore.get_header(&hash)? else {
            return Ok(false);
        };
        if header.prev_block_hash != expect {
            return Ok(false);
        }
        expect = hash;
    }
    Ok(true)
}

impl Storage {
    /// Get the transaction index (as Arc for sharing)
    pub fn transactions(&self) -> Arc<txindex::TxIndex> {
        Arc::clone(&self.txindex)
    }

    /// Open a custom tree for application-specific data
    ///
    /// This allows modules to store their own key-value data in the database.
    /// The tree name should be unique and descriptive (e.g., "payment_states", "vaults").
    pub fn open_tree(&self, name: &str) -> Result<Arc<dyn database::Tree>> {
        Ok(Arc::from(self.db.open_tree(name)?))
    }

    /// Drop skip indexes built before this coin-table write.
    pub(crate) fn note_chain_coins_changed(&self) {
        chain_coins::bump_coin_skip_epoch(self.db.as_ref(), &self.coin_skip_epoch);
    }

    /// Return the filesystem root that this storage was opened from, if it is file-backed.
    ///
    /// For Heed3/LMDB this is the directory passed to `Storage::new()` / `Storage::with_backend()`
    /// (the parent of the internal `heed3/` subdirectory). Returns `None` for in-memory backends.
    pub fn data_dir(&self) -> Option<std::path::PathBuf> {
        self.db.storage_root_path()
    }

    /// UTXO row encoding for this store (rkyv on heed3/LMDB, bincode otherwise).
    pub fn utxo_value_codec(&self) -> utxo_value_codec::ValueCodec {
        utxo_value_codec::ValueCodec::for_database(self.db.as_ref())
    }

    /// Active chain database backend — used by IBD [`MemoryGuard`] for backend-aware tuning.
    pub fn database_backend(&self) -> DatabaseBackend {
        database::detect_backend_from_db(self.db.as_ref())
    }

    /// Open the canonical IBD UTXO snapshot tree (may be a ckpt tree after Phase 3 promote).
    pub fn open_ibd_utxo_tree(&self) -> Result<std::sync::Arc<dyn database::Tree>> {
        let name = self.chain().get_ibd_utxo_canonical_tree()?;
        self.open_tree(&name)
            .with_context(|| format!("open canonical IBD UTXO tree {name}"))
    }

    /// Open the tree engine resume should seed from.
    ///
    /// Active ckpt when it has rows. Otherwise the explicitly stored canonical
    /// tree when that tree has rows and is not the empty slot. `None` means
    /// both snapshots are missing: replay from genesis. The default canonical
    /// name `ibd_utxos` is not used when the key was never written. A slot
    /// read, tree open, or empty-check error is returned to the caller.
    pub fn open_engine_resume_snapshot(
        &self,
    ) -> Result<Option<(String, std::sync::Arc<dyn database::Tree>)>> {
        let slot = resume_ckpt_slot(self.chain().get_engine_ckpt_slot())?;
        let slot_name = crate::storage::ibd_engine::ckpt_tree_for_slot(slot);
        let slot_tree = self.open_tree(slot_name)?;
        let slot_has_rows = snapshot_has_rows(slot_tree.is_empty())?;
        let stored = self.chain().get_stored_ibd_utxo_canonical_tree()?;
        let canonical_has_rows = match stored.as_deref() {
            Some(name) if name != slot_name => {
                let tree = self.open_tree(name)?;
                snapshot_has_rows(tree.is_empty())?
            }
            _ => false,
        };
        let Some(name) = engine_resume_snapshot_name(
            slot_name,
            slot_has_rows,
            stored.as_deref(),
            canonical_has_rows,
        ) else {
            return Ok(None);
        };
        let tree = self
            .open_tree(name)
            .with_context(|| format!("open engine resume snapshot {name}"))?;
        Ok(Some((name.to_string(), tree)))
    }

    /// Drop every IBD snapshot tree resume or admission might treat as the chain.
    pub(crate) fn clear_ibd_snapshot_trees(&self) {
        let slot = self.chain().get_engine_ckpt_slot().unwrap_or(0);
        let active = if slot & 1 == 0 {
            "ibd_utxos_ckpt_a"
        } else {
            "ibd_utxos_ckpt_b"
        };
        let mut names = ["ibd_utxos", "ibd_utxos_ckpt_a", "ibd_utxos_ckpt_b"];
        names.sort_by_key(|name| *name == active);
        let mut opened = Vec::new();
        for name in names {
            if let Ok(tree) = self.open_tree(name) {
                opened.push(tree);
            }
        }
        let refs: Vec<&dyn database::Tree> = opened.iter().map(|tree| tree.as_ref()).collect();
        if database::clear_trees(&refs).is_err() {
            for tree in &opened {
                let _ = tree.clear();
            }
        }
    }

    /// Coin for admission and the UTXO RPCs.
    ///
    /// A snapshot with rows is the chain. A miss there is final, because the
    /// `utxos` table can still hold coins that snapshot has spent. With no
    /// snapshot, the table is the chain. An open error is returned to the
    /// caller; admission treats it as a miss.
    pub(crate) fn read_chain_prevout(
        &self,
        prevout: &blvm_protocol::OutPoint,
    ) -> Result<Option<blvm_protocol::UTXO>> {
        match self.open_engine_resume_snapshot()? {
            Some((_, tree)) => {
                let key = crate::storage::disk_utxo::outpoint_to_key(prevout);
                let Some(bytes) = tree.get(&key)? else {
                    return Ok(None);
                };
                utxo_value_codec::decode_utxo_with_codec(self.utxo_value_codec(), &bytes).map(Some)
            }
            None => self.utxos().get_utxo(prevout),
        }
    }

    /// Every coin in the chain set. The snapshot when it has rows, otherwise
    /// the `utxos` table. Callers that hash, rewind, or commit the whole set
    /// use this so a stale table cannot stand in for the checkpoint.
    pub(crate) fn load_chain_utxo_set(&self) -> Result<blvm_protocol::UtxoSet> {
        match self.open_engine_resume_snapshot()? {
            Some((_, tree)) => self.utxo_set_from_tree(tree.as_ref()),
            None => self.utxos().get_all_utxos(),
        }
    }

    /// True when `txid` still has an unspent output on the chain store.
    ///
    /// Walks keys only. The chain table also holds reorg markers such as
    /// `blvm-reorg-rollback`, which are not outpoints.
    pub(crate) fn chain_txid_is_unspent(&self, txid: &[u8; 32]) -> Result<bool> {
        self.chain_txid_is_unspent_after_spends(txid, &std::collections::HashSet::new())
    }

    pub(crate) fn chain_txid_is_unspent_after_spends(
        &self,
        txid: &[u8; 32],
        spent: &std::collections::HashSet<([u8; 32], u32)>,
    ) -> Result<bool> {
        match self.open_engine_resume_snapshot()? {
            Some((_, tree)) => tree_has_unspent_txid(tree.as_ref(), txid, true, spent),
            None => tree_has_unspent_txid(self.utxos().utxo_tree().as_ref(), txid, false, spent),
        }
    }

    /// BIP30 index of live coins at IBD start or resume.
    ///
    /// Snapshot first, then the IBD engine, then the chain table. An empty
    /// store yields an empty index: early fixtures connect from height 1
    /// before any coin row is written.
    pub(crate) fn live_bip30_index(
        &self,
        engine: Option<&crate::storage::ibd_engine::UtxoDatabase>,
    ) -> Result<blvm_protocol::bip_validation::Bip30Index> {
        let mut index = blvm_protocol::bip_validation::Bip30Index::default();
        if let Some((_, tree)) = self.open_engine_resume_snapshot()? {
            count_tree_txids(tree.as_ref(), true, &mut index)?;
            return Ok(index);
        }
        if let Some(engine) = engine {
            let live = engine.scan_live();
            if !live.is_empty() {
                for entry in live {
                    note_txid(&mut index, &entry.key);
                }
                return Ok(index);
            }
        }
        count_tree_txids(self.utxos().utxo_tree().as_ref(), false, &mut index)?;
        Ok(index)
    }

    fn utxo_set_from_tree(&self, tree: &dyn database::Tree) -> Result<blvm_protocol::UtxoSet> {
        use database::Tree;
        use std::sync::Arc;

        let codec = self.utxo_value_codec();
        let mut set = blvm_protocol::UtxoSet::default();
        for item in tree.iter() {
            let (key, bytes) = item?;
            if key.len() != 40 {
                continue;
            }
            let mut arr = [0u8; 40];
            arr.copy_from_slice(&key);
            let outpoint = disk_utxo::key_to_outpoint(&arr);
            let utxo = utxo_value_codec::decode_utxo_with_codec(codec, &bytes)?;
            set.insert(outpoint, Arc::new(utxo));
        }
        Ok(set)
    }
}

fn utxo_key_txid(key: &[u8], snapshot_key: bool) -> Option<[u8; 32]> {
    let expected = if snapshot_key {
        key.len() == 40
    } else {
        key.len() == 36 || key.len() == 40
    };
    if !expected {
        return None;
    }
    let mut txid = [0u8; 32];
    txid.copy_from_slice(&key[..32]);
    Some(txid)
}

fn note_txid(index: &mut blvm_protocol::bip_validation::Bip30Index, key: &[u8]) {
    if key.len() < 32 {
        return;
    }
    let mut txid = [0u8; 32];
    txid.copy_from_slice(&key[..32]);
    *index.entry(txid).or_insert(0) += 1;
}

fn tree_has_txid(tree: &dyn database::Tree, txid: &[u8; 32], snapshot_key: bool) -> Result<bool> {
    tree_has_unspent_txid(tree, txid, snapshot_key, &std::collections::HashSet::new())
}

fn tree_has_unspent_txid(
    tree: &dyn database::Tree,
    txid: &[u8; 32],
    snapshot_key: bool,
    spent: &std::collections::HashSet<([u8; 32], u32)>,
) -> Result<bool> {
    let mut end = [0xffu8; 40];
    end[..32].copy_from_slice(txid);
    for item in tree.range(txid, &end) {
        let (key, _) = item?;
        if utxo_key_txid(&key, snapshot_key).as_ref() != Some(txid) {
            continue;
        }
        let vout = if key.len() == 40 {
            let mut bytes = [0u8; 8];
            bytes.copy_from_slice(&key[32..40]);
            u64::from_be_bytes(bytes) as u32
        } else if key.len() == 36 {
            let mut bytes = [0u8; 4];
            bytes.copy_from_slice(&key[32..36]);
            u32::from_be_bytes(bytes)
        } else {
            return Ok(true);
        };
        if spent.contains(&(*txid, vout)) {
            continue;
        }
        return Ok(true);
    }
    Ok(false)
}

fn count_tree_txids(
    tree: &dyn database::Tree,
    snapshot_key: bool,
    index: &mut blvm_protocol::bip_validation::Bip30Index,
) -> Result<()> {
    for item in tree.iter() {
        let (key, _) = item?;
        if let Some(txid) = utxo_key_txid(&key, snapshot_key) {
            *index.entry(txid).or_insert(0) += 1;
        }
    }
    Ok(())
}

impl Storage {
    /// Ensure LMDB map headroom for Phase 3 without destroying the active checkpoint.
    ///
    /// Clears only the **inactive** ping-pong ckpt (and empty/stale `ibd_utxos` when unused)
    /// so freelist can absorb a tip catch-up export. The active ckpt is the promote source.
    pub fn prepare_heed3_for_phase3_promote(&self) -> Result<()> {
        let active = self.chain().get_engine_ckpt_slot().unwrap_or(0);
        let inactive = crate::storage::ibd_engine::ckpt_inactive_slot(active);
        let inactive_name = crate::storage::ibd_engine::ckpt_tree_for_slot(inactive);
        match self.open_tree(inactive_name) {
            Ok(tree) => {
                if let Err(e) = tree.clear() {
                    warn!("prepare phase3 promote: clear {inactive_name} failed: {e:#}");
                } else {
                    info!(
                        "[HEED3] cleared inactive {inactive_name} before Phase 3 (keep active ckpt)"
                    );
                }
            }
            Err(e) => warn!("prepare phase3 promote: open {inactive_name} failed: {e:#}"),
        }
        // Clear legacy production tree only when canonical is not pointing at it — reclaim space.
        let canonical = self
            .chain()
            .get_ibd_utxo_canonical_tree()
            .unwrap_or_else(|_| crate::storage::ibd_engine::IBD_UTXOS_TREE.to_string());
        if canonical == crate::storage::ibd_engine::IBD_UTXOS_TREE {
            // Still using ibd_utxos as canonical — leave it; catchup/full path will clear+rewrite.
        } else if let Ok(tree) = self.open_tree(crate::storage::ibd_engine::IBD_UTXOS_TREE) {
            if let Err(e) = tree.clear() {
                warn!("prepare phase3 promote: clear ibd_utxos failed: {e:#}");
            } else {
                info!(
                    "[HEED3] cleared unused ibd_utxos before Phase 3 promote (canonical={canonical})"
                );
            }
        }
        if let Err(e) = self.flush() {
            warn!("prepare phase3 promote: flush failed: {e:#}");
        }
        #[cfg(feature = "heed3")]
        {
            let headroom_mb: usize = std::env::var("BLVM_HEED3_PHASE3_HEADROOM_MB")
                .ok()
                .and_then(|s| s.parse().ok())
                .unwrap_or(128 * 1024);
            if let Some(heed) = self.db.as_any().downcast_ref::<database::Heed3Database>() {
                heed.ensure_map_headroom_mb(headroom_mb)
                    .context("ensure LMDB map headroom before Phase 3")?;
            }
        }
        Ok(())
    }

    /// Prepare main LMDB for tip-scale Phase 3 / checkpoint export into `ibd_utxos`.
    ///
    /// 1. Clear ping-pong ckpt trees so freelist pages can be reused (same env as blocks;
    ///    engine segments remain the source of truth for a failed Phase 3).
    /// 2. Grow the LMDB map when `data.mdb` is near the map limit (default +128 GiB headroom).
    ///
    /// Prefer [`Self::prepare_heed3_for_phase3_promote`] when promoting an existing tip ckpt
    /// (do not wipe the active snapshot).
    ///
    /// Live 2026-07-13: Phase 3 hit `MDB_MAP_FULL` at map=1 TiB / file=99.998% with ckpt
    /// trees still holding a full UTXO snapshot alongside blocks.
    pub fn prepare_heed3_for_tip_utxo_export(&self) -> Result<()> {
        for name in ["ibd_utxos_ckpt_a", "ibd_utxos_ckpt_b"] {
            let tree = self
                .open_tree(name)
                .with_context(|| format!("prepare tip export: open {name}"))?;
            if reliability_decisions::should_clear_checkpoint(tree.is_empty())? {
                tree.clear()
                    .with_context(|| format!("prepare tip export: clear {name}"))?;
                info!("[HEED3] cleared empty {name} before tip UTXO export (reclaim freelist)");
            }
        }
        // Force freelist visibility before grow/write.
        if let Err(e) = self.flush() {
            warn!("prepare tip export: flush after ckpt clear failed: {e:#}");
        }
        #[cfg(feature = "heed3")]
        {
            let headroom_mb: usize = std::env::var("BLVM_HEED3_PHASE3_HEADROOM_MB")
                .ok()
                .and_then(|s| s.parse().ok())
                .unwrap_or(128 * 1024); // 128 GiB
            if let Some(heed) = self.db.as_any().downcast_ref::<database::Heed3Database>() {
                heed.ensure_map_headroom_mb(headroom_mb)
                    .context("ensure LMDB map headroom before tip UTXO export")?;
            }
        }
        Ok(())
    }

    /// Flush all pending writes to disk (flat block/undo segments before DB metadata).
    pub fn flush(&self) -> Result<()> {
        self.blockstore.flush_flat_files()?;
        self.db.flush()
    }

    /// Forward IBD memory pressure to the database backend (RocksDB may reduce background jobs when opted in).
    #[inline]
    pub fn ibd_memory_pressure_tick(&self, level_u8: u8) {
        self.db.ibd_memory_pressure_tick(level_u8);
    }

    /// Estimated MiB of file-backed database pages that may be resident in our process RSS.
    ///
    /// For Heed3/LMDB: returns the size of `data.mdb` on disk. These pages are counted in
    /// `VmRSS` when accessed and cannot be freed by UTXO cache eviction — the OS must write
    /// them back under memory pressure. Used by `MemoryGuard` to deduct expected file-backed
    /// resident pages from the anonymous RSS budget.
    ///
    /// Returns 0 on any error or for backends without a known single-file layout.
    pub fn db_file_size_mb(&self) -> u64 {
        self.db.db_file_size_mb()
    }

    /// Enable (`true`) or disable (`false`) write-optimised IBD mode on the underlying database.
    ///
    /// For Heed3/LMDB this toggles `MDB_NOSYNC`: commits skip `fdatasync`, cutting flush time
    /// by 10–100× on rotating/NVMe storage. When disabling, `flush()` is called automatically
    /// to ensure all in-flight writes are durable before returning.
    pub fn set_ibd_nosync(&self, enable: bool) -> anyhow::Result<()> {
        self.db.set_ibd_nosync(enable)
    }

    /// Get approximate disk size used by storage (in bytes)
    ///
    /// Returns an estimate based on tree sizes. If any operation fails,
    /// returns 0 gracefully rather than erroring.
    /// Includes bounds checking to prevent overflow.
    pub fn disk_size(&self) -> Result<u64> {
        // Estimate based on tree sizes (graceful degradation if counts fail)
        let mut size = 0u64;

        // Block size estimate (gracefully handle errors, with bounds checking)
        if let Ok(count) = self.blockstore.block_count() {
            const MAX_BLOCKS: u64 = 10_000_000; // 10M blocks max (safety limit)
            let safe_count = count.min(MAX_BLOCKS as usize) as u64;
            const BYTES_PER_BLOCK: u64 = 1_024_000; // ~1MB per block
            size = size.saturating_add(safe_count.saturating_mul(BYTES_PER_BLOCK));
        }

        // UTXO size estimate (gracefully handle errors, with bounds checking)
        if let Ok(count) = self.utxostore.utxo_count() {
            const MAX_UTXOS: u64 = 1_000_000_000; // 1B UTXOs max (safety limit)
            let safe_count = count.min(MAX_UTXOS as usize) as u64;
            const BYTES_PER_UTXO: u64 = 100; // ~100 bytes per UTXO
            size = size.saturating_add(safe_count.saturating_mul(BYTES_PER_UTXO));
        }

        // Transaction size estimate (gracefully handle errors, with bounds checking)
        if let Ok(count) = self.txindex.transaction_count() {
            const MAX_TXS: u64 = 1_000_000_000; // 1B transactions max (safety limit)
            let safe_count = count.min(MAX_TXS as usize) as u64;
            const BYTES_PER_TX: u64 = 500; // ~500 bytes per transaction
            size = size.saturating_add(safe_count.saturating_mul(BYTES_PER_TX));
        }

        // Final bounds check: prevent returning unrealistic values
        const MAX_DISK_SIZE: u64 = 10_000_000_000_000; // 10TB max (safety limit)
        Ok(size.min(MAX_DISK_SIZE))
    }

    /// Check storage bounds before operations
    /// Returns true if storage is within safe bounds, false if approaching limits
    pub fn check_storage_bounds(&self) -> Result<bool> {
        const MAX_BLOCKS: usize = 10_000_000; // 10M blocks
        const MAX_UTXOS: usize = 1_000_000_000; // 1B UTXOs
        const MAX_TXS: usize = 1_000_000_000; // 1B transactions

        let block_count = self.blockstore.block_count()?;
        let utxo_count = self.utxostore.utxo_count()?;
        let tx_count = self.txindex.transaction_count()?;

        // Check if we're approaching limits (80% threshold)
        let blocks_ok = reliability_decisions::count_within_cap(
            Ok::<usize, anyhow::Error>(block_count),
            MAX_BLOCKS,
        )?;
        let utxos_ok = reliability_decisions::count_within_cap(
            Ok::<usize, anyhow::Error>(utxo_count),
            MAX_UTXOS,
        )?;
        let txs_ok =
            reliability_decisions::count_within_cap(Ok::<usize, anyhow::Error>(tx_count), MAX_TXS)?;

        if !blocks_ok {
            warn!(
                "Storage bounds: block count ({}) approaching limit ({})",
                block_count, MAX_BLOCKS
            );
        }
        if !utxos_ok {
            warn!(
                "Storage bounds: UTXO count ({}) approaching limit ({})",
                utxo_count, MAX_UTXOS
            );
        }
        if !txs_ok {
            warn!(
                "Storage bounds: transaction count ({}) approaching limit ({})",
                tx_count, MAX_TXS
            );
        }

        Ok(blocks_ok && utxos_ok && txs_ok)
    }

    /// Get transaction count from txindex
    pub fn transaction_count(&self) -> Result<usize> {
        self.txindex.transaction_count()
    }

    /// Index a block's transactions (optimized batch indexing)
    /// This should be called after a block is stored to index all its transactions
    pub fn index_block(
        &self,
        block: &blvm_protocol::Block,
        block_hash: &blvm_protocol::Hash,
        block_height: u64,
    ) -> Result<()> {
        self.txindex.index_block(block, block_hash, block_height)
    }

    /// Tip-commitment rows. Opened for every node that compiles UTXO commitments.
    #[cfg(feature = "utxo-commitments")]
    pub fn commitments(&self) -> Option<Arc<commitment_store::CommitmentStore>> {
        Some(Arc::clone(&self.commitment_store))
    }

    /// Get pruning manager (if pruning is configured)
    pub fn pruning(&self) -> Option<Arc<pruning::PruningManager>> {
        self.pruning_manager.as_ref().map(Arc::clone)
    }

    /// Check if pruning is enabled
    pub fn is_pruning_enabled(&self) -> bool {
        self.pruning_manager
            .as_ref()
            .map(|pm| pm.is_enabled())
            .unwrap_or(false)
    }

    /// Set the active network on the pruning manager so UTXO reconstruction
    /// uses the correct consensus rules. Must be called before the Storage is
    /// shared (i.e. before wrapping in Arc).
    pub fn set_pruning_network(&mut self, network: blvm_protocol::types::Network) {
        if let Some(pm) = self.pruning_manager.take() {
            if let Ok(mut inner) = Arc::try_unwrap(pm) {
                inner.network = network;
                self.pruning_manager = Some(Arc::new(inner));
            } else {
                warn!("set_pruning_network: PruningManager already shared; network not updated");
            }
        }
    }

    /// Store cumulative chainwork for `header.prev_block_hash` when prune skipped
    /// that parent body. `update_tip` refuses the child until the parent row exists.
    ///
    /// Headers stay in the height index after the body is skipped. The sum walks
    /// those headers back to the last stored chainwork, or to genesis.
    pub fn ensure_parent_chainwork(
        &self,
        header: &blvm_protocol::BlockHeader,
        height: u64,
    ) -> Result<()> {
        if height == 0 {
            return Ok(());
        }
        if self
            .chain()
            .get_chainwork(&header.prev_block_hash)?
            .is_some()
        {
            return Ok(());
        }
        let parent_height = height - 1;
        let (chainwork, parent_proof, walked) =
            self.cumulative_chainwork_at(parent_height, header.prev_block_hash)?;
        self.chain()
            .store_work(&header.prev_block_hash, parent_proof)?;
        self.chain()
            .store_chainwork(&header.prev_block_hash, chainwork)?;
        if walked > 1 {
            info!(
                "[IBD_CHAINWORK_GAP] bridged {walked} header(s) so chainwork exists \
                 for the parent of height {height}"
            );
        }
        Ok(())
    }

    /// Chainwork through `height`, plus that block's own proof (for the work cache).
    /// `walked` is how many headers were summed because their chainwork was missing.
    ///
    /// `expected_hash` is the hash of the header at `height`. Each older header must
    /// hash to the previous header's `prev_block_hash`.
    fn cumulative_chainwork_at(
        &self,
        height: u64,
        mut expected_hash: [u8; 32],
    ) -> Result<(blvm_consensus::pow::U256, blvm_consensus::pow::U256, u64)> {
        use blvm_consensus::pow::U256;
        let mut above = U256::zero();
        let mut h = height;
        let mut walked = 0u64;
        let mut target_proof: Option<U256> = None;
        loop {
            let header = self.blockstore.get_header_at_height(h)?.ok_or_else(|| {
                anyhow::anyhow!("header {h} missing while summing chainwork through {height}")
            })?;
            let actual = self.chain().calculate_hash(&header);
            if actual != expected_hash {
                anyhow::bail!(
                    "header {h} hash does not match the previous link \
                     while summing chainwork through {height}"
                );
            }
            let proof = blvm_consensus::pow::get_block_proof(header.bits).unwrap_or(U256::zero());
            if target_proof.is_none() {
                target_proof = Some(proof);
            }
            walked += 1;
            let own = target_proof.unwrap_or(proof);
            if h == 0 {
                return Ok((above.saturating_add(proof), own, walked));
            }
            if let Some(prev) = self.chain().get_chainwork(&header.prev_block_hash)? {
                return Ok((
                    prev.saturating_add(proof).saturating_add(above),
                    own,
                    walked,
                ));
            }
            above = above.saturating_add(proof);
            expected_hash = header.prev_block_hash;
            h -= 1;
        }
    }
}

#[cfg(test)]
mod chainwork_gap_tests {
    use super::Storage;
    use blvm_consensus::pow::get_block_proof;
    use blvm_protocol::BlockHeader;

    fn header(prev: [u8; 32], bits: u64, nonce: u64) -> BlockHeader {
        BlockHeader {
            version: 1,
            prev_block_hash: prev,
            merkle_root: [0u8; 32],
            timestamp: 1_700_000_000,
            bits,
            nonce,
        }
    }

    /// Store three linked headers under their real double-SHA256 hashes.
    fn store_three(storage: &Storage, bits: u64) -> [([u8; 32], BlockHeader); 3] {
        let mut prev = [0u8; 32];
        let mut out = Vec::with_capacity(3);
        for nonce in 0..3u64 {
            let hdr = header(prev, bits, nonce);
            let hash = storage.chain().calculate_hash(&hdr);
            storage.blockstore.store_header(&hash, &hdr).unwrap();
            storage.blockstore.store_height(nonce, &hash).unwrap();
            out.push((hash, hdr));
            prev = hash;
        }
        out.try_into().unwrap()
    }

    #[test]
    fn prune_gap_still_advances_chain_tip() {
        let dir = tempfile::tempdir().unwrap();
        let storage = Storage::new(dir.path()).unwrap();
        let bits = 0x1d00ffffu64;
        let headers = store_three(&storage, bits);
        let h1 = headers[1].0;
        let h2 = headers[2].0;
        let tip_header = headers[2].1.clone();
        assert!(storage.chain().get_chainwork(&h1).unwrap().is_none());

        storage.ensure_parent_chainwork(&tip_header, 2).unwrap();
        storage.chain().update_tip(&h2, &tip_header, 2).unwrap();

        assert_eq!(storage.chain().get_height().unwrap(), Some(2));
        let proof = get_block_proof(bits).unwrap();
        let expected = proof.saturating_add(proof).saturating_add(proof);
        assert_eq!(storage.chain().get_chainwork(&h2).unwrap(), Some(expected));
        assert_eq!(storage.chain().get_work(&h1).unwrap(), Some(proof));
    }

    #[test]
    fn parent_hash_mismatch_writes_no_chainwork() {
        let dir = tempfile::tempdir().unwrap();
        let storage = Storage::new(dir.path()).unwrap();
        let bits = 0x1d00ffffu64;
        let parent = header([0u8; 32], bits, 0);
        let parent_hash = storage.chain().calculate_hash(&parent);
        storage
            .blockstore
            .store_header(&parent_hash, &parent)
            .unwrap();
        storage.blockstore.store_height(0, &parent_hash).unwrap();

        let bogus_prev = [9u8; 32];
        assert_ne!(bogus_prev, parent_hash);
        let child = header(bogus_prev, bits, 1);
        assert!(storage.ensure_parent_chainwork(&child, 1).is_err());
        assert!(
            storage
                .chain()
                .get_chainwork(&bogus_prev)
                .unwrap()
                .is_none()
        );
    }
}

#[cfg(test)]
mod recover_tip_tests {
    use super::Storage;
    use blvm_protocol::{Block, BlockHeader};

    fn header(prev: [u8; 32], nonce: u64) -> BlockHeader {
        BlockHeader {
            version: 1,
            prev_block_hash: prev,
            merkle_root: [0u8; 32],
            timestamp: 1_700_000_000,
            bits: 0x1d00ffff,
            nonce,
        }
    }

    fn store_body(storage: &Storage, height: u64, prev: [u8; 32], nonce: u64) -> [u8; 32] {
        let block = Block {
            header: header(prev, nonce),
            transactions: vec![].into_boxed_slice(),
        };
        let hash = storage.blocks().get_block_hash(&block);
        storage.blocks().store_block(&block).unwrap();
        storage.blocks().store_height(height, &hash).unwrap();
        hash
    }

    fn set_tip(storage: &Storage, hash: [u8; 32], height: u64) {
        let header = storage.blocks().get_header(&hash).unwrap().unwrap();
        let mut info = storage.chain().load_chain_info().unwrap().unwrap();
        info.tip_hash = hash;
        info.tip_header = header;
        info.height = height;
        storage.chain().store_chain_info(&info).unwrap();
    }

    #[test]
    fn unlinked_next_height_does_not_replace_the_tip() {
        let dir = tempfile::tempdir().unwrap();
        let storage = Storage::new(dir.path()).unwrap();
        let genesis = store_body(&storage, 0, [0u8; 32], 1);
        storage
            .chain()
            .initialize(&storage.blocks().get_header(&genesis).unwrap().unwrap())
            .unwrap();
        let tip = store_body(&storage, 1, genesis, 2);
        set_tip(&storage, tip, 1);
        let side = store_body(&storage, 2, [9u8; 32], 3);
        set_tip(&storage, side, 2);

        storage.recover_chain_tip_from_blockstore().unwrap();

        let after = storage.chain().load_chain_info().unwrap().unwrap();
        assert_eq!(after.height, 1);
        assert_eq!(after.tip_hash, tip);
    }

    #[test]
    fn linked_next_height_does_not_advance_an_uncommitted_tip() {
        let dir = tempfile::tempdir().unwrap();
        let storage = Storage::new(dir.path()).unwrap();
        let genesis = store_body(&storage, 0, [0u8; 32], 1);
        storage
            .chain()
            .initialize(&storage.blocks().get_header(&genesis).unwrap().unwrap())
            .unwrap();
        let tip = store_body(&storage, 1, genesis, 2);
        set_tip(&storage, tip, 1);
        let _child = store_body(&storage, 2, tip, 3);

        storage.recover_chain_tip_from_blockstore().unwrap();

        let after = storage.chain().load_chain_info().unwrap().unwrap();
        assert_eq!(after.height, 1);
        assert_eq!(after.tip_hash, tip);
    }

    #[cfg(feature = "production")]
    #[test]
    fn undo_missing_from_the_skip_path_is_stored_once() {
        let dir = tempfile::tempdir().unwrap();
        let storage = Storage::new(dir.path()).unwrap();
        let hash = [4u8; 32];
        let undo = blvm_consensus::reorganization::BlockUndoLog::new();
        assert!(
            storage
                .blocks()
                .store_undo_log_if_absent(&hash, &undo)
                .unwrap()
        );
        assert!(storage.blocks().get_undo_log(&hash).unwrap().is_some());
        assert!(
            !storage
                .blocks()
                .store_undo_log_if_absent(&hash, &undo)
                .unwrap()
        );
    }
}

#[cfg(test)]
mod chain_utxo_set_tests {
    use super::Storage;
    use blvm_protocol::opcodes::OP_1;
    use blvm_protocol::{OutPoint, UTXO};

    #[test]
    fn chain_utxo_set_reads_the_snapshot_and_skips_the_table() {
        let dir = tempfile::tempdir().unwrap();
        let storage = Storage::new(dir.path()).unwrap();
        let table_coin = OutPoint {
            hash: [1u8; 32],
            index: 0,
        };
        storage
            .utxos()
            .add_utxo(
                &table_coin,
                &UTXO {
                    value: 1,
                    script_pubkey: vec![OP_1].into(),
                    height: 1,
                    is_coinbase: false,
                },
            )
            .unwrap();
        let snapshot_coin = OutPoint {
            hash: [2u8; 32],
            index: 0,
        };
        let tree = storage.open_tree("ibd_utxos_ckpt_a").unwrap();
        let utxo = UTXO {
            value: 50_000,
            script_pubkey: vec![OP_1].into(),
            height: 1,
            is_coinbase: false,
        };
        let key = crate::storage::disk_utxo::outpoint_to_key(&snapshot_coin);
        let bytes = crate::storage::utxo_value_codec::encode_utxo_with_codec(
            storage.utxo_value_codec(),
            &utxo,
        )
        .unwrap();
        tree.insert(&key, &bytes).unwrap();

        let set = storage.load_chain_utxo_set().unwrap();
        assert!(set.get(&table_coin).is_none());
        assert_eq!(set.get(&snapshot_coin).unwrap().value, 50_000);
    }

    #[test]
    fn live_txid_lookup_follows_matching_keys_only() {
        let dir = tempfile::tempdir().unwrap();
        let storage = Storage::new(dir.path()).unwrap();
        let live = OutPoint {
            hash: [0xabu8; 32],
            index: 1,
        };
        let other = OutPoint {
            hash: [0xcdu8; 32],
            index: 0,
        };
        let coin = UTXO {
            value: 1,
            script_pubkey: vec![OP_1].into(),
            height: 1,
            is_coinbase: false,
        };
        storage.utxos().add_utxo(&live, &coin).unwrap();
        storage.utxos().add_utxo(&other, &coin).unwrap();
        assert!(storage.chain_txid_is_unspent(&live.hash).unwrap());
        assert!(!storage.chain_txid_is_unspent(&[0xefu8; 32]).unwrap());
        storage.utxos().remove_utxo(&live).unwrap();
        assert!(!storage.chain_txid_is_unspent(&live.hash).unwrap());
    }
}
