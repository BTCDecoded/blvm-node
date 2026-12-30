//! Pruning manager for blockchain storage
//!
//! Implements configurable pruning modes:
//! - Disabled: No pruning (archival node)
//! - Normal: Keep the trailing `keep_blocks` bodies
//! - Aggressive: Same window, and write UTXO commitments (requires utxo-commitments)

use crate::config::{PruningConfig, PruningMode};
use crate::network::filter_service::BlockFilterService;
use crate::storage::blockstore::BlockStore;
#[cfg(feature = "utxo-commitments")]
use crate::storage::commitment_store::CommitmentStore;
#[cfg(feature = "utxo-commitments")]
use crate::storage::utxostore::UtxoStore;
use anyhow::{Result, anyhow};
#[cfg(feature = "utxo-commitments")]
use blvm_protocol::Hash;
#[cfg(feature = "utxo-commitments")]
use hex;
use std::sync::Arc;
use tracing::{debug, info, warn};

/// Pruning statistics
#[derive(Debug, Clone, Default)]
pub struct PruningStats {
    /// Number of blocks pruned
    pub blocks_pruned: u64,
    /// Number of headers kept
    pub headers_kept: u64,
    /// Number of blocks kept
    pub blocks_kept: u64,
    /// Storage space freed (bytes, approximate)
    pub storage_freed: u64,
    /// Last pruning height
    pub last_prune_height: Option<u64>,
}

pub(crate) fn incremental_prune_target(current_height: u64, keep_blocks: u64) -> u64 {
    current_height.saturating_sub(keep_blocks)
}

/// Pruning manager
pub struct PruningManager {
    pub config: PruningConfig,
    pub(crate) network: blvm_protocol::types::Network,
    hashcover_activation_height: std::sync::atomic::AtomicU64,
    hashstone_activation_height: std::sync::atomic::AtomicU64,
    panic_activation_height: std::sync::atomic::AtomicU64,
    signet_challenge: std::sync::Mutex<Option<Vec<u8>>>,
    blockstore: Arc<BlockStore>,
    #[cfg(feature = "utxo-commitments")]
    commitment_store: Option<Arc<CommitmentStore>>,
    #[cfg(feature = "utxo-commitments")]
    utxostore: Option<Arc<UtxoStore>>,
    filter_service: Option<Arc<BlockFilterService>>,
    stats: std::sync::Mutex<PruningStats>,
}

impl PruningManager {
    /// Create a new pruning manager
    pub fn new(config: PruningConfig, blockstore: Arc<BlockStore>) -> Self {
        Self {
            config,
            network: blvm_protocol::types::Network::Mainnet,
            hashcover_activation_height: std::sync::atomic::AtomicU64::new(u64::MAX),
            hashstone_activation_height: std::sync::atomic::AtomicU64::new(u64::MAX),
            panic_activation_height: std::sync::atomic::AtomicU64::new(u64::MAX),
            signet_challenge: std::sync::Mutex::new(None),
            blockstore,
            #[cfg(feature = "utxo-commitments")]
            commitment_store: None,
            #[cfg(feature = "utxo-commitments")]
            utxostore: None,
            filter_service: None,
            stats: std::sync::Mutex::new(PruningStats::default()),
        }
    }

    /// Set the network for consensus-sensitive operations (e.g. UTXO reconstruction).
    pub fn with_network(mut self, network: blvm_protocol::types::Network) -> Self {
        self.network = network;
        self.set_hashcover_activation_height(
            blvm_consensus::activation::default_hashcover_activation(network),
        );
        self
    }

    /// Set the Hashcover activation height for UTXO reconstruction validation (builder).
    pub fn with_hashcover_activation_height(self, height: Option<u64>) -> Self {
        self.set_hashcover_activation_height(height);
        self
    }

    /// Set the Hashcover activation height for UTXO reconstruction validation (`None` = disabled).
    pub fn set_hashcover_activation_height(&self, height: Option<u64>) {
        self.hashcover_activation_height.store(
            height.unwrap_or(u64::MAX),
            std::sync::atomic::Ordering::Relaxed,
        );
    }

    /// Configured Hashcover activation height for UTXO reconstruction validation, if enabled.
    pub fn hashcover_activation_height(&self) -> Option<u64> {
        let h = self
            .hashcover_activation_height
            .load(std::sync::atomic::Ordering::Relaxed);
        (h != u64::MAX).then_some(h)
    }

    /// Set the Hashstone activation height for UTXO reconstruction validation (`None` = disabled).
    pub fn set_hashstone_activation_height(&self, height: Option<u64>) {
        self.hashstone_activation_height.store(
            height.unwrap_or(u64::MAX),
            std::sync::atomic::Ordering::Relaxed,
        );
    }

    /// Configured Hashstone activation height for UTXO reconstruction validation, if enabled.
    pub fn hashstone_activation_height(&self) -> Option<u64> {
        let h = self
            .hashstone_activation_height
            .load(std::sync::atomic::Ordering::Relaxed);
        (h != u64::MAX).then_some(h)
    }

    /// Set the PANIC activation height for UTXO reconstruction validation (`None` = disabled).
    pub fn set_panic_activation_height(&self, height: Option<u64>) {
        self.panic_activation_height.store(
            height.unwrap_or(u64::MAX),
            std::sync::atomic::Ordering::Relaxed,
        );
    }

    /// Configured PANIC activation height for UTXO reconstruction validation, if enabled.
    pub fn panic_activation_height(&self) -> Option<u64> {
        let h = self
            .panic_activation_height
            .load(std::sync::atomic::Ordering::Relaxed);
        (h != u64::MAX).then_some(h)
    }

    /// Set the BIP 325 signet challenge used during UTXO reconstruction.
    pub fn set_signet_challenge(&self, challenge: Option<Vec<u8>>) {
        *self
            .signet_challenge
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = challenge;
    }

    fn signet_challenge(&self) -> Option<Vec<u8>> {
        self.signet_challenge
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Create a new pruning manager with UTXO commitments support
    #[cfg(feature = "utxo-commitments")]
    pub fn with_utxo_commitments(
        config: PruningConfig,
        blockstore: Arc<BlockStore>,
        commitment_store: Arc<CommitmentStore>,
        utxostore: Arc<UtxoStore>,
    ) -> Self {
        Self {
            config,
            network: blvm_protocol::types::Network::Mainnet,
            hashcover_activation_height: std::sync::atomic::AtomicU64::new(u64::MAX),
            hashstone_activation_height: std::sync::atomic::AtomicU64::new(u64::MAX),
            panic_activation_height: std::sync::atomic::AtomicU64::new(u64::MAX),
            signet_challenge: std::sync::Mutex::new(None),
            blockstore,
            commitment_store: Some(commitment_store),
            utxostore: Some(utxostore),
            filter_service: None,
            stats: std::sync::Mutex::new(PruningStats::default()),
        }
    }

    /// Create a new pruning manager with all optional features
    pub fn with_features(
        config: PruningConfig,
        blockstore: Arc<BlockStore>,
        #[cfg(feature = "utxo-commitments")] commitment_store: Option<Arc<CommitmentStore>>,
        #[cfg(feature = "utxo-commitments")] utxostore: Option<Arc<UtxoStore>>,
        filter_service: Option<Arc<BlockFilterService>>,
    ) -> Self {
        Self {
            config,
            network: blvm_protocol::types::Network::Mainnet,
            hashcover_activation_height: std::sync::atomic::AtomicU64::new(u64::MAX),
            hashstone_activation_height: std::sync::atomic::AtomicU64::new(u64::MAX),
            panic_activation_height: std::sync::atomic::AtomicU64::new(u64::MAX),
            signet_challenge: std::sync::Mutex::new(None),
            blockstore,
            #[cfg(feature = "utxo-commitments")]
            commitment_store,
            #[cfg(feature = "utxo-commitments")]
            utxostore,
            filter_service,
            stats: std::sync::Mutex::new(PruningStats::default()),
        }
    }

    /// Get pruning statistics
    pub fn get_stats(&self) -> PruningStats {
        self.stats.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// Get commitment store (if available)
    #[cfg(feature = "utxo-commitments")]
    pub fn commitment_store(&self) -> Option<Arc<CommitmentStore>> {
        self.commitment_store.as_ref().map(Arc::clone)
    }

    /// Get UTXO store (if available)
    #[cfg(feature = "utxo-commitments")]
    pub fn utxostore(&self) -> Option<Arc<UtxoStore>> {
        self.utxostore.as_ref().map(Arc::clone)
    }

    /// Check if pruning is enabled
    pub fn is_enabled(&self) -> bool {
        !matches!(self.config.mode, PruningMode::Disabled)
    }

    /// Check if automatic pruning should run
    pub fn should_auto_prune(&self, current_height: u64, last_prune_height: Option<u64>) -> bool {
        if !self.config.auto_prune {
            return false;
        }

        if let Some(last_height) = last_prune_height {
            current_height >= last_height + crate::config::AUTO_PRUNE_INTERVAL
        } else {
            current_height >= crate::config::AUTO_PRUNE_INTERVAL
        }
    }

    /// Check if incremental pruning during IBD is possible
    /// Requires: UTXO commitments feature enabled and available
    fn can_incremental_prune_during_ibd(&self) -> bool {
        #[cfg(feature = "utxo-commitments")]
        {
            // Check if UTXO commitments are available
            let has_commitments = self.commitment_store.is_some() && self.utxostore.is_some();

            // Check if mode supports incremental pruning
            let mode_supports = self.config.mode == PruningMode::Aggressive;

            has_commitments && mode_supports
        }
        #[cfg(not(feature = "utxo-commitments"))]
        {
            false
        }
    }

    /// Incremental prune during IBD
    ///
    /// This method prunes old blocks while keeping a sliding window of recent blocks.
    /// It's designed to be called periodically during IBD to prevent storage from growing
    /// unbounded. Only works when incremental_prune_during_ibd is enabled and UTXO
    /// commitments are available.
    ///
    /// # Arguments
    /// * `current_height` - Current chain tip height
    /// * `is_ibd` - Whether initial block download is in progress
    ///
    /// # Returns
    /// Pruning statistics if pruning occurred, None if not needed
    pub fn incremental_prune_during_ibd(
        &self,
        current_height: u64,
        is_ibd: bool,
    ) -> Result<Option<PruningStats>> {
        // Only run during IBD if enabled
        if !is_ibd || !self.config.incremental_prune_during_ibd {
            return Ok(None);
        }

        // Check if prerequisites are met
        if !self.can_incremental_prune_during_ibd() {
            return Ok(None);
        }

        let Some(keep_blocks) = self.config.keep_window() else {
            return Ok(None);
        };
        let prune_to_height = incremental_prune_target(current_height, keep_blocks);

        // Don't prune if window size is larger than current height
        if prune_to_height == 0 || prune_to_height >= current_height {
            return Ok(None);
        }

        info!(
            "Incremental pruning during IBD: current_height={}, prune_to_height={}, keep_blocks={}",
            current_height, prune_to_height, keep_blocks
        );

        // Perform pruning
        let stats = self.prune_to_height(prune_to_height, current_height, is_ibd)?;
        Ok(Some(stats))
    }

    /// Prune blocks up to a specific height
    ///
    /// # Arguments
    /// * `prune_to_height` - Prune all blocks up to (but not including) this height
    /// * `current_height` - Current chain tip height
    /// * `is_ibd` - Whether initial block download is in progress
    ///
    /// # Returns
    /// Pruning statistics
    pub fn prune_to_height(
        &self,
        prune_to_height: u64,
        current_height: u64,
        is_ibd: bool,
    ) -> Result<PruningStats> {
        // Validate pruning is enabled
        if !self.is_enabled() {
            return Err(anyhow!("Pruning is disabled"));
        }

        // Check if incremental pruning during IBD is allowed
        if is_ibd {
            // Allow incremental pruning during IBD if:
            // 1. Incremental pruning is explicitly enabled
            // 2. UTXO commitments are available (for state verification)
            // 3. Aggressive mode, which writes commitments
            let can_incremental_prune =
                self.config.incremental_prune_during_ibd && self.can_incremental_prune_during_ibd();

            if !can_incremental_prune {
                return Err(anyhow!(
                    "Cannot prune during initial block download. Wait for IBD to complete, or enable incremental_prune_during_ibd on aggressive mode."
                ));
            }
        }

        // Validate prune height
        if prune_to_height >= current_height {
            return Err(anyhow!(
                "Cannot prune to height >= current height ({prune_to_height} >= {current_height})"
            ));
        }

        // Ensure we keep minimum blocks
        let blocks_to_keep = current_height.saturating_sub(prune_to_height);
        if let Some(keep) = self.config.keep_window()
            && blocks_to_keep < keep
        {
            return Err(anyhow!(
                "Pruning would leave {blocks_to_keep} blocks, but keep_blocks is {keep}"
            ));
        }

        info!(
            "Starting pruning: prune_to_height={}, current_height={}, mode={:?}",
            prune_to_height, current_height, self.config.mode
        );

        let mut stats = match &self.config.mode {
            PruningMode::Disabled => {
                return Err(anyhow!("Pruning is disabled"));
            }
            PruningMode::Normal => {
                self.prune_normal(prune_to_height, current_height, self.config.keep_blocks)?
            }
            PruningMode::Aggressive => {
                #[cfg(feature = "utxo-commitments")]
                {
                    self.prune_aggressive(prune_to_height, current_height, self.config.keep_blocks)?
                }
                #[cfg(not(feature = "utxo-commitments"))]
                {
                    return Err(anyhow!(
                        "Aggressive pruning requires utxo-commitments feature"
                    ));
                }
            }
        };

        if stats.blocks_pruned > 0 {
            let reclaimed = self.blockstore.reclaim_unreferenced_flat_segments()?;
            stats.storage_freed = stats.storage_freed.saturating_add(reclaimed.bytes_freed);
        }

        // Update statistics
        {
            let mut stats_guard = self.stats.lock().unwrap_or_else(|e| e.into_inner());
            stats_guard.blocks_pruned += stats.blocks_pruned;
            stats_guard.headers_kept = stats.headers_kept;
            stats_guard.blocks_kept = stats.blocks_kept;
            stats_guard.storage_freed += stats.storage_freed;
            stats_guard.last_prune_height = Some(prune_to_height);
        }

        info!(
            "Pruning complete: pruned {} blocks, kept {} blocks, freed ~{} bytes",
            stats.blocks_pruned, stats.blocks_kept, stats.storage_freed
        );

        Ok(stats)
    }

    /// Below the keep line nothing is kept: a pruned node cannot reorg deeper than it keeps.
    /// Each pass walks from height 0, so an already-pruned height is only read, not written.
    fn prune_block(&self, hash: &blvm_protocol::Hash, stats: &mut PruningStats) -> Result<()> {
        // Witness first. This also clears rows left by passes that kept them.
        if self.blockstore.has_witness_blob(hash)? {
            self.blockstore.remove_witness(hash)?;
        }
        if !self.blockstore.has_block_body(hash)? && !self.blockstore.has_undo_log(hash)? {
            return Ok(());
        }
        self.blockstore.remove_block(hash)?;
        stats.blocks_pruned += 1;
        stats.storage_freed += 1024;
        Ok(())
    }

    fn prune_normal(
        &self,
        prune_to_height: u64,
        current_height: u64,
        keep_blocks: u64,
    ) -> Result<PruningStats> {
        let mut stats = PruningStats::default();

        let effective_keep_height = current_height.saturating_sub(keep_blocks);
        let actual_prune_height = prune_to_height.min(effective_keep_height);

        debug!(
            "Normal pruning: prune_to={}, keep_blocks={}, effective_keep={}, actual_prune={}",
            prune_to_height, keep_blocks, effective_keep_height, actual_prune_height
        );

        // Prune blocks up to actual_prune_height
        for height in 0..actual_prune_height {
            if let Some(hash) = self.blockstore.get_hash_by_height(height)? {
                self.prune_block(&hash, &mut stats)?;
            }
        }

        // Count kept blocks
        stats.blocks_kept = current_height.saturating_sub(actual_prune_height);
        stats.headers_kept = current_height; // All headers are kept

        Ok(stats)
    }

    /// Aggressive pruning: Prune with UTXO commitments
    #[cfg(feature = "utxo-commitments")]
    fn prune_aggressive(
        &self,
        prune_to_height: u64,
        current_height: u64,
        keep_blocks: u64,
    ) -> Result<PruningStats> {
        let mut stats = PruningStats::default();

        let effective_keep_height = current_height.saturating_sub(keep_blocks);
        let actual_prune_height = prune_to_height.min(effective_keep_height);

        debug!(
            "Aggressive pruning: prune_to={}, keep_blocks={}, effective_keep={}, actual_prune={}",
            prune_to_height, keep_blocks, effective_keep_height, actual_prune_height
        );

        if let (Some(commitment_store), Some(utxostore)) =
            (self.commitment_store.as_ref(), self.utxostore.as_ref())
        {
            info!("Generating UTXO commitments for blocks to be pruned...");
            self.generate_commitments_before_prune(
                actual_prune_height,
                current_height,
                commitment_store,
                utxostore,
            )?;
            let snapshot = self.reconstruct_utxo_set_at_height(actual_prune_height, utxostore)?;
            commitment_store.store_prune_snapshot(actual_prune_height, &snapshot)?;
        } else {
            warn!("UTXO commitments requested but commitment store or UTXO store not available");
        }

        // Prune blocks up to actual_prune_height
        for height in 0..actual_prune_height {
            if let Some(hash) = self.blockstore.get_hash_by_height(height)? {
                // Remove block body and witness (keep header)
                self.prune_block(&hash, &mut stats)?;

                // Handle BIP158 filters if configured
                if let Some(ref filter_service) = self.filter_service {
                    // Remove filter from cache but keep filter header
                    if filter_service.has_filter(&hash) {
                        filter_service.remove_filter_for_pruned_block(&hash)?;
                        debug!(
                            "Removed BIP158 filter for pruned block at height {} (header kept)",
                            height
                        );
                    }
                }
            }
        }

        stats.blocks_kept = current_height.saturating_sub(actual_prune_height);
        stats.headers_kept = current_height;

        Ok(stats)
    }

    /// Generate UTXO commitments for blocks before pruning
    #[cfg(feature = "utxo-commitments")]
    fn generate_commitments_before_prune(
        &self,
        prune_to_height: u64,
        _current_height: u64,
        commitment_store: &CommitmentStore,
        utxostore: &UtxoStore,
    ) -> Result<()> {
        info!(
            "Generating UTXO commitments for heights 0..{}",
            prune_to_height
        );

        // For each block to be pruned, generate a commitment
        // We'll generate commitments at checkpoint intervals to save computation
        let checkpoint_interval = 144; // Every ~1 day at 10 min/block

        for height in (0..prune_to_height).step_by(checkpoint_interval as usize) {
            if let Some(hash) = self.blockstore.get_hash_by_height(height)? {
                // Check if commitment already exists
                if commitment_store.has_commitment(&hash)? {
                    debug!("Commitment already exists for height {}", height);
                    continue;
                }

                // Generate commitment for this block
                self.generate_commitment_for_block(&hash, height, commitment_store, utxostore)?;
            }
        }

        info!("Finished generating UTXO commitments");
        Ok(())
    }

    /// Generate a single UTXO commitment for a block
    #[cfg(feature = "utxo-commitments")]
    fn generate_commitment_for_block(
        &self,
        block_hash: &Hash,
        height: u64,
        commitment_store: &CommitmentStore,
        utxostore: &UtxoStore,
    ) -> Result<()> {
        #[cfg(feature = "utxo-commitments")]
        use blvm_protocol::utxo_commitments::merkle_tree::UtxoMerkleTree;

        // Reconstruct UTXO set at historical height by replaying blocks
        let utxo_set = self.reconstruct_utxo_set_at_height(height, utxostore)?;

        // Build Merkle tree from UTXO set
        let mut utxo_tree = UtxoMerkleTree::new()
            .map_err(|e| anyhow::anyhow!("Failed to create UTXO Merkle tree: {e:?}"))?;

        for (outpoint, utxo) in &utxo_set {
            utxo_tree
                .insert(*outpoint, utxo.as_ref().clone())
                .map_err(|e| anyhow::anyhow!("Failed to insert UTXO: {e:?}"))?;
        }

        // Generate commitment
        let commitment = utxo_tree.generate_commitment(*block_hash, height);

        // Store commitment
        commitment_store.store_commitment(block_hash, height, &commitment)?;

        debug!(
            "Generated and stored commitment for height {} (hash: {})",
            height,
            hex::encode(block_hash)
        );

        Ok(())
    }

    /// Generate UTXO commitment from current UTXO set state
    ///
    /// This method generates a commitment from the current UTXO set without replaying blocks.
    /// Used during incremental sync when the UTXO set is maintained incrementally.
    ///
    /// # Arguments
    /// * `block_hash` - Hash of the block at this height
    /// * `height` - Block height
    /// * `utxo_set` - Current UTXO set (from incremental updates)
    /// * `commitment_store` - Commitment store to save the commitment
    ///
    /// # Returns
    /// Result indicating success or failure
    #[cfg(feature = "utxo-commitments")]
    pub fn generate_commitment_from_current_state(
        &self,
        block_hash: &Hash,
        height: u64,
        utxo_set: &blvm_protocol::UtxoSet,
        commitment_store: &CommitmentStore,
    ) -> Result<()> {
        use blvm_protocol::utxo_commitments::merkle_tree::UtxoMerkleTree;

        // Build Merkle tree from current UTXO set
        let mut utxo_tree = UtxoMerkleTree::new()
            .map_err(|e| anyhow::anyhow!("Failed to create UTXO Merkle tree: {e:?}"))?;

        for (outpoint, utxo) in utxo_set {
            utxo_tree
                .insert(*outpoint, utxo.as_ref().clone())
                .map_err(|e| anyhow::anyhow!("Failed to insert UTXO: {e:?}"))?;
        }

        // Generate commitment
        let commitment = utxo_tree.generate_commitment(*block_hash, height);

        // Store commitment
        commitment_store.store_commitment(block_hash, height, &commitment)?;

        debug!(
            "Generated commitment from current state for height {} (hash: {})",
            height,
            hex::encode(block_hash)
        );

        Ok(())
    }

    /// Reconstruct UTXO set at a specific historical height
    ///
    /// This function replays blocks from genesis to the target height
    /// to reconstruct the exact UTXO set at that point in history.
    ///
    /// Note: For historical replay, we use connect_block directly since these blocks
    /// are already validated. Protocol validation is applied during initial block processing.
    #[cfg(feature = "utxo-commitments")]
    fn reconstruct_utxo_set_at_height(
        &self,
        target_height: u64,
        utxostore: &UtxoStore,
    ) -> Result<blvm_protocol::UtxoSet> {
        use blvm_protocol::UtxoSet;
        use blvm_protocol::block::connect_block;

        // Start from the last prune snapshot when genesis bodies are already gone.
        let (mut utxo_set, start_height) = if let Some(store) = self.commitment_store.as_ref()
            && let Some((snap_height, snap)) = store.load_prune_snapshot()?
            && snap_height <= target_height
        {
            (snap, snap_height)
        } else {
            (UtxoSet::default(), 0)
        };

        // If target height is 0, return empty UTXO set (genesis)
        if target_height == 0 {
            return Ok(UtxoSet::default());
        }

        // Replay remaining bodies through target_height, inclusive.
        let replay_from = if start_height == 0 {
            0
        } else {
            start_height.saturating_add(1)
        };
        for height in replay_from..=target_height {
            // Get block hash at this height
            if let Some(block_hash) = self.blockstore.get_hash_by_height(height)? {
                // Get block
                if let Some(block) = self.blockstore.get_block(&block_hash)? {
                    let witnesses = crate::node::block_processor::load_witnesses_for_block_network(
                        &self.blockstore,
                        &block,
                        height,
                        self.network,
                    )?;

                    let recent = if height == 0 {
                        Vec::new()
                    } else {
                        self.blockstore.headers_back_from(height - 1, 11)?
                    };
                    let network_time = crate::utils::current_timestamp();
                    let ctx = crate::node::block_processor::strict_or_legacy_context(
                        blvm_protocol::block::StrictConnectInputs {
                            height,
                            network: self.network,
                            network_time,
                            median_time_past: blvm_protocol::bip113::get_median_time_past(&recent),
                            difficulty_ancestor: self.blockstore.difficulty_ancestor_lookup(),
                            sequence_prev_mtp: self.blockstore.sequence_prev_mtp_lookup(),
                            bip34_hash_matches:
                                crate::node::sync::bip34_activation_hash_matches_blockstore(
                                    self.blockstore.as_ref(),
                                    self.network,
                                ),
                            signet_challenge: self.signet_challenge(),
                            bip54_activation_override: None,
                            bip54_boundary: None,
                        },
                        |inputs| blvm_protocol::block::BlockValidationContext::strict(inputs).ok(),
                        || {
                            let mut ctx =
                                blvm_protocol::block::block_validation_context_for_connect_ibd(
                                    if recent.is_empty() {
                                        None
                                    } else {
                                        Some(recent.as_slice())
                                    },
                                    network_time,
                                    self.network,
                                );
                            ctx.signet_challenge = self.signet_challenge();
                            ctx
                        },
                    )
                    .with_hashcover_activation(self.hashcover_activation_height())
                    .with_hashstone_activation(self.hashstone_activation_height())
                    .with_panic_activation(self.panic_activation_height());
                    let (validation_result, new_utxo_set, _undo_log) =
                        connect_block(&block, &witnesses, utxo_set, height, &ctx)?;

                    if !matches!(validation_result, blvm_protocol::ValidationResult::Valid) {
                        return Err(anyhow!(
                            "block at height {height} failed validation during UTXO reconstruction"
                        ));
                    }

                    utxo_set = new_utxo_set;
                } else {
                    return Err(anyhow!(
                        "block at height {height} not found during UTXO reconstruction"
                    ));
                }
            } else {
                return Err(anyhow!(
                    "height {height} not found in chain during UTXO reconstruction"
                ));
            }
        }

        debug!(
            "Reconstructed UTXO set at height {} with {} UTXOs",
            target_height,
            utxo_set.len()
        );
        Ok(utxo_set)
    }
}

#[cfg(all(test, feature = "utxo-commitments"))]
mod reconstruct_tests {
    use super::*;
    use crate::config::{PruningConfig, PruningMode};
    use crate::storage::blockstore::BlockStore;
    use crate::storage::database::{create_database, default_backend};
    use crate::storage::utxostore::UtxoStore;
    use blvm_protocol::types::Network;
    use std::sync::Arc;
    use tempfile::TempDir;

    #[test]
    fn reconstruct_missing_chain_height_errors() {
        let temp_dir = TempDir::new().unwrap();
        let db = Arc::from(create_database(temp_dir.path(), default_backend(), None).unwrap());
        let blockstore = Arc::new(BlockStore::new(Arc::clone(&db)).unwrap());
        let utxostore = UtxoStore::new(Arc::clone(&db)).unwrap();
        let config = PruningConfig {
            mode: PruningMode::Disabled,
            ..Default::default()
        };
        let manager = PruningManager::new(config, blockstore).with_network(Network::Regtest);

        let err = manager
            .reconstruct_utxo_set_at_height(1, &utxostore)
            .unwrap_err();
        assert!(
            err.to_string().contains("not found"),
            "unexpected error: {err}"
        );
    }

    fn coinbase_at(height: u64, value: i64) -> blvm_protocol::Transaction {
        blvm_protocol::Transaction {
            version: 1,
            inputs: vec![blvm_protocol::TransactionInput {
                prevout: blvm_protocol::OutPoint {
                    hash: [0u8; 32],
                    index: 0xffff_ffff,
                },
                script_sig: blvm_protocol::bip_validation::encode_bip34_coinbase_script(height),
                sequence: 0xffff_ffff,
            }]
            .into(),
            outputs: vec![blvm_protocol::TransactionOutput {
                value,
                script_pubkey: vec![0x51],
            }]
            .into(),
            lock_time: 0,
        }
    }

    fn mine_regtest(
        prev: [u8; 32],
        timestamp: u64,
        transactions: Vec<blvm_protocol::Transaction>,
    ) -> blvm_protocol::Block {
        let merkle_root =
            blvm_protocol::mining::calculate_merkle_root(&transactions).expect("merkle");
        let mut header = blvm_protocol::BlockHeader {
            version: 4,
            prev_block_hash: prev,
            merkle_root,
            timestamp,
            bits: 0x207f_ffff,
            nonce: 0,
        };
        while !blvm_protocol::pow::check_proof_of_work(&header).unwrap_or(false) {
            header.nonce += 1;
        }
        blvm_protocol::Block {
            header,
            transactions: transactions.into_boxed_slice(),
        }
    }

    fn empty_witnesses(block: &blvm_protocol::Block) -> Vec<Vec<blvm_protocol::Witness>> {
        block
            .transactions
            .iter()
            .map(|tx| tx.inputs.iter().map(|_| Vec::new()).collect())
            .collect()
    }

    fn store_chain_block(blockstore: &BlockStore, height: u64, block: &blvm_protocol::Block) {
        let witnesses = empty_witnesses(block);
        blockstore
            .store_block_with_witness(block, &witnesses, height)
            .unwrap();
        let hash = blockstore.get_block_hash(block);
        blockstore.store_height(height, &hash).unwrap();
    }

    #[test]
    fn reconstruct_accepts_a_time_locked_spend_that_is_final_under_mtp() {
        let temp_dir = TempDir::new().unwrap();
        let db = Arc::from(create_database(temp_dir.path(), default_backend(), None).unwrap());
        let blockstore = Arc::new(BlockStore::new(Arc::clone(&db)).unwrap());
        let utxostore = UtxoStore::new(Arc::clone(&db)).unwrap();
        let config = PruningConfig {
            mode: PruningMode::Disabled,
            ..Default::default()
        };
        let manager =
            PruningManager::new(config, Arc::clone(&blockstore)).with_network(Network::Regtest);

        let subsidy = 5_000_000_000i64;
        let mut prev = [0u8; 32];
        let mut coin_txid = [0u8; 32];
        for height in 0..=100 {
            let timestamp = if height == 0 {
                1_700_000_000
            } else {
                1_700_010_000 + height
            };
            let block = mine_regtest(prev, timestamp, vec![coinbase_at(height, subsidy)]);
            if height == 1 {
                coin_txid = blvm_protocol::block::calculate_tx_id(&block.transactions[0]);
            }
            store_chain_block(&blockstore, height, &block);
            prev = blockstore.get_block_hash(&block);
        }

        let spend = blvm_protocol::Transaction {
            version: 2,
            inputs: vec![blvm_protocol::TransactionInput {
                prevout: blvm_protocol::OutPoint {
                    hash: coin_txid,
                    index: 0,
                },
                script_sig: Vec::new(),
                sequence: 0x0040_0000 | 1,
            }]
            .into(),
            outputs: vec![blvm_protocol::TransactionOutput {
                value: subsidy - 1_000,
                script_pubkey: vec![0x51],
            }]
            .into(),
            lock_time: 0,
        };
        let tip = mine_regtest(
            prev,
            1_700_010_101,
            vec![coinbase_at(101, subsidy + 1_000), spend],
        );
        store_chain_block(&blockstore, 101, &tip);

        let set = manager
            .reconstruct_utxo_set_at_height(101, &utxostore)
            .expect("MTP-final CSV spend reconstructs");
        assert!(
            set.values().any(|utxo| utxo.value == subsidy - 1_000),
            "reconstructed set is missing the CSV spend output"
        );
    }

    fn sha256d(data: &[u8]) -> [u8; 32] {
        use sha2::{Digest, Sha256};
        let first = Sha256::digest(data);
        Sha256::digest(first).into()
    }

    fn coinbase_only_witness_commitment(nonce: &[u8; 32]) -> Vec<u8> {
        // BIP141: coinbase wtxid is 32 zero bytes, so a coinbase-only witness root is zeros.
        let mut preimage = [0u8; 64];
        preimage[32..].copy_from_slice(nonce);
        let mut script = vec![0x6a, 0x24, 0xaa, 0x21, 0xa9, 0xed];
        script.extend_from_slice(&sha256d(&preimage));
        script
    }

    fn mine_signet(
        prev: [u8; 32],
        timestamp: u64,
        transactions: Vec<blvm_protocol::Transaction>,
    ) -> blvm_protocol::Block {
        let merkle_root =
            blvm_protocol::mining::calculate_merkle_root(&transactions).expect("merkle");
        let mut header = blvm_protocol::BlockHeader {
            version: 4,
            prev_block_hash: prev,
            merkle_root,
            timestamp,
            bits: 0x1e03_77ae,
            nonce: 0,
        };
        while !blvm_protocol::pow::check_proof_of_work(&header).unwrap_or(false) {
            header.nonce = header.nonce.wrapping_add(1);
            if header.nonce == 0 {
                header.timestamp += 1;
            }
        }
        blvm_protocol::Block {
            header,
            transactions: transactions.into_boxed_slice(),
        }
    }

    #[test]
    fn reconstruct_uses_the_configured_custom_signet_challenge() {
        let temp_dir = TempDir::new().unwrap();
        let db = Arc::from(create_database(temp_dir.path(), default_backend(), None).unwrap());
        let blockstore = Arc::new(BlockStore::new(Arc::clone(&db)).unwrap());
        let utxostore = UtxoStore::new(Arc::clone(&db)).unwrap();
        let config = PruningConfig {
            mode: PruningMode::Disabled,
            ..Default::default()
        };
        let manager =
            PruningManager::new(config, Arc::clone(&blockstore)).with_network(Network::Signet);

        let subsidy = 5_000_000_000i64;
        let genesis = mine_signet([0u8; 32], 1_700_000_000, vec![coinbase_at(0, subsidy)]);
        store_chain_block(&blockstore, 0, &genesis);
        let prev = blockstore.get_block_hash(&genesis);

        let nonce = [0u8; 32];
        let mut coinbase = coinbase_at(1, subsidy);
        coinbase.outputs.push(blvm_protocol::TransactionOutput {
            value: 0,
            script_pubkey: coinbase_only_witness_commitment(&nonce),
        });
        let height1 = mine_signet(prev, 1_700_000_600, vec![coinbase]);
        let witnesses = vec![vec![vec![nonce.to_vec()]]];
        blockstore
            .store_block_with_witness(&height1, &witnesses, 1)
            .unwrap();
        let hash = blockstore.get_block_hash(&height1);
        blockstore.store_height(1, &hash).unwrap();

        manager.set_signet_challenge(Some(vec![0x51]));
        let set = manager
            .reconstruct_utxo_set_at_height(1, &utxostore)
            .expect("custom OP_TRUE signet challenge reconstructs");
        assert!(
            set.values()
                .any(|utxo| utxo.value == subsidy && utxo.height == 1),
            "reconstructed set is missing the height-1 coinbase"
        );

        manager.set_signet_challenge(None);
        let err = manager
            .reconstruct_utxo_set_at_height(1, &utxostore)
            .unwrap_err();
        assert!(
            err.to_string().contains("failed validation"),
            "default signet challenge must reject an unsigned custom-signet block: {err}"
        );
    }
}

#[cfg(test)]
mod prune_undo_tests {
    use super::{PruningManager, incremental_prune_target};
    use crate::config::{PruningConfig, PruningMode};
    use crate::storage::blockstore::BlockStore;
    use crate::storage::database::{create_database, default_backend};
    use std::sync::Arc;
    use tempfile::TempDir;

    #[test]
    fn default_window_keeps_the_floor() {
        assert_eq!(incremental_prune_target(1000, 288), 712);
        let temp_dir = TempDir::new().unwrap();
        let db = Arc::from(create_database(temp_dir.path(), default_backend(), None).unwrap());
        let blockstore = Arc::new(BlockStore::new(Arc::clone(&db)).unwrap());
        let config = PruningConfig {
            mode: PruningMode::Normal,
            keep_blocks: 288,
            ..PruningConfig::default()
        };
        let manager = PruningManager::new(config, blockstore);
        let short = manager
            .prune_to_height(1000 - 144, 1000, false)
            .unwrap_err();
        assert!(short.to_string().contains("would leave 144"), "{short}");
        manager.prune_to_height(712, 1000, false).unwrap();
        let first = manager.get_stats().blocks_kept;
        manager.prune_to_height(712, 1000, false).unwrap();
        assert_eq!(manager.get_stats().blocks_kept, first);
        assert_eq!(first, 288);
    }

    #[test]
    fn normal_pruning_drops_witness_rows() {
        let temp_dir = TempDir::new().unwrap();
        let db = Arc::from(create_database(temp_dir.path(), default_backend(), None).unwrap());
        let blockstore = Arc::new(BlockStore::new(Arc::clone(&db)).unwrap());
        let config = PruningConfig {
            mode: PruningMode::Normal,
            keep_blocks: 288,
            ..PruningConfig::default()
        };
        let manager = PruningManager::new(config, Arc::clone(&blockstore));
        let witness = vec![vec![vec![vec![0xab]]]];

        let block = blvm_protocol::Block {
            header: blvm_protocol::BlockHeader {
                version: 1,
                prev_block_hash: [0; 32],
                merkle_root: [1; 32],
                timestamp: 1,
                bits: 0x207f_ffff,
                nonce: 1,
            },
            transactions: Vec::new().into_boxed_slice(),
        };
        let full = blockstore.get_block_hash(&block);
        let (leftover, kept) = ([2u8; 32], [3u8; 32]);
        blockstore.store_block(&block).unwrap();
        blockstore.store_height(1, &full).unwrap();
        blockstore.store_witness(&full, &witness).unwrap();
        // A witness row whose body an earlier pass already removed.
        blockstore.store_height(2, &leftover).unwrap();
        blockstore
            .store_witness_at_height(&leftover, 2, &witness)
            .unwrap();
        blockstore.store_height(800, &kept).unwrap();
        blockstore
            .store_witness_at_height(&kept, 800, &witness)
            .unwrap();

        let stats = manager.prune_to_height(712, 1000, false).unwrap();
        assert_eq!(stats.blocks_pruned, 1);
        for hash in [full, leftover] {
            assert!(!blockstore.has_block_body(&hash).unwrap());
            assert!(!blockstore.has_witness_blob(&hash).unwrap());
            assert!(!blockstore.has_nonempty_witness(&hash).unwrap());
        }
        assert!(blockstore.has_witness_blob(&kept).unwrap());
        let again = manager.prune_to_height(712, 1000, false).unwrap();
        assert_eq!(again.blocks_pruned, 0);
    }
}
