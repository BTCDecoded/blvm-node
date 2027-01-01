//! Block sync coordinator
//!
//! Handles blockchain synchronization, header download, block validation,
//! and chain reorganization.

#[cfg(feature = "production")]
use crate::node::block_processor::{
    index_block_spends, validate_block_protocol_only, validate_block_with_context_and_undo,
};
use crate::node::block_processor::{
    mtp_headers_before, parse_block_from_wire, prepare_block_validation_context,
    store_block_with_context_and_index, validate_block_with_context,
};
use crate::node::event_publisher::EventPublisher;
use crate::node::metrics::MetricsCollector;
use crate::node::performance::{OperationType, PerformanceProfiler, PerformanceTimer};
#[cfg(feature = "production")]
use crate::node::reorg_executor::{
    commit_utxo_snapshot_delta, note_snapshot_height, read_snapshot_inputs,
    record_snapshot_coin_delta, recover_if_snapshot_step_failed, recover_snapshot_commit,
    running_hash_from_read, snapshot_connect_coin_delta, try_activate_heavier_fork,
};
use crate::storage::Storage;
use crate::storage::blockstore::BlockStore;
use anyhow::Result;
use blvm_protocol::{BitcoinProtocolEngine, Block, BlockHeader, UtxoSet, ValidationResult};
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Instant;
use tracing::{debug, error, info, warn};

/// Abstraction for reading and writing blocks/headers by hash.
/// Implemented by [InMemoryBlockProvider] (default sync path) and [MockBlockProvider] (tests).
pub trait BlockProvider {
    fn get_block(&self, hash: &[u8; 32]) -> Result<Option<Block>>;
    fn get_block_header(&self, hash: &[u8; 32]) -> Result<Option<BlockHeader>>;
    fn get_best_header(&self) -> Result<Option<BlockHeader>>;
    fn store_block(&mut self, block: &Block) -> Result<()>;
    fn store_block_header(&mut self, header: &BlockHeader) -> Result<()>;
    fn get_block_count(&self) -> Result<u64>;
}

/// In-memory block provider for dependency injection (default sync coordinator).
pub struct InMemoryBlockProvider {
    blocks: std::collections::HashMap<[u8; 32], Block>,
    headers: std::collections::HashMap<[u8; 32], BlockHeader>,
    block_count: u64,
}

/// Sync state machine
pub struct SyncStateMachine {
    /// Current sync state
    state: SyncState,
    /// Best known header
    best_header: Option<BlockHeader>,
    /// Current chain tip
    chain_tip: Option<BlockHeader>,
    /// Sync progress (0.0 to 1.0)
    progress: f64,
    /// Error message if in error state
    error_message: Option<String>,
}

impl Default for SyncStateMachine {
    fn default() -> Self {
        Self::new()
    }
}

impl SyncStateMachine {
    /// Create a new sync state machine
    pub fn new() -> Self {
        Self {
            state: SyncState::Initial,
            best_header: None,
            chain_tip: None,
            progress: 0.0,
            error_message: None,
        }
    }

    /// Transition to a new state
    pub fn transition_to(&mut self, new_state: SyncState) {
        debug!("Sync state transition: {:?} -> {:?}", self.state, new_state);
        self.state = new_state;
        self.update_progress();
    }

    /// Set error state
    pub fn set_error(&mut self, error: String) {
        self.state = SyncState::Error(error.clone());
        self.error_message = Some(error);
        self.progress = 0.0;
    }

    /// Update best header
    pub fn update_best_header(&mut self, header: BlockHeader) {
        self.best_header = Some(header);
    }

    /// Update chain tip
    pub fn update_chain_tip(&mut self, header: BlockHeader) {
        self.chain_tip = Some(header);
    }

    /// Get current state
    pub fn state(&self) -> &SyncState {
        &self.state
    }

    /// Get sync progress
    pub fn progress(&self) -> f64 {
        self.progress
    }

    /// Check if sync is complete
    pub fn is_synced(&self) -> bool {
        matches!(self.state, SyncState::Synced)
    }

    /// Get best header
    pub fn best_header(&self) -> Option<&BlockHeader> {
        self.best_header.as_ref()
    }

    /// Get chain tip
    pub fn chain_tip(&self) -> Option<&BlockHeader> {
        self.chain_tip.as_ref()
    }

    /// Update progress based on current state
    fn update_progress(&mut self) {
        self.progress = match self.state {
            SyncState::Initial => 0.0,
            SyncState::Headers => 0.3,
            SyncState::Blocks => 0.6,
            SyncState::Synced => 1.0,
            SyncState::Error(_) => 0.0,
        };
    }
}

/// Sync states
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SyncState {
    Initial,
    Headers,
    Blocks,
    Synced,
    Error(String),
}

impl SyncState {
    /// String representation for event payloads (e.g. SyncStateChanged).
    pub fn as_event_str(&self) -> &'static str {
        match self {
            SyncState::Initial => "Initial",
            SyncState::Headers => "Headers",
            SyncState::Blocks => "Blocks",
            SyncState::Synced => "Synced",
            SyncState::Error(_) => "Error",
        }
    }
}

/// Sync coordinator that manages blockchain synchronization
/// A heavier-fork body whose parent block is not indexed yet.
///
/// Peers send the child before the parent. Dropping it leaves the heavier
/// chain one block short, so it never activates.
const FORK_BODY_HOLD_LIMIT: usize = 16;

struct HeldForkBody {
    block: Block,
    witnesses: Vec<Vec<blvm_protocol::segwit::Witness>>,
}

#[derive(Default)]
struct ForkBodyHold {
    by_parent: HashMap<blvm_protocol::Hash, Vec<HeldForkBody>>,
    order: std::collections::VecDeque<blvm_protocol::Hash>,
    len: usize,
}

impl ForkBodyHold {
    fn park(
        &mut self,
        parent: blvm_protocol::Hash,
        block: Block,
        witnesses: Vec<Vec<blvm_protocol::segwit::Witness>>,
    ) -> bool {
        let hash = blvm_consensus::block::block_header_hash(&block.header);
        if self.by_parent.values().any(|held| {
            held.iter()
                .any(|item| blvm_consensus::block::block_header_hash(&item.block.header) == hash)
        }) {
            return true;
        }
        if self.len >= FORK_BODY_HOLD_LIMIT {
            self.drop_oldest();
        }
        self.by_parent
            .entry(parent)
            .or_default()
            .push(HeldForkBody { block, witnesses });
        self.order.push_back(hash);
        self.len += 1;
        true
    }

    fn drop_oldest(&mut self) {
        while let Some(hash) = self.order.pop_front() {
            let mut removed = false;
            for children in self.by_parent.values_mut() {
                if let Some(index) = children.iter().position(|item| {
                    blvm_consensus::block::block_header_hash(&item.block.header) == hash
                }) {
                    children.remove(index);
                    self.len = self.len.saturating_sub(1);
                    removed = true;
                    break;
                }
            }
            self.by_parent.retain(|_, children| !children.is_empty());
            if removed {
                return;
            }
        }
    }

    fn take_children(&mut self, parent: &blvm_protocol::Hash) -> Vec<HeldForkBody> {
        let children = self.by_parent.remove(parent).unwrap_or_default();
        if !children.is_empty() {
            let taken: Vec<blvm_protocol::Hash> = children
                .iter()
                .map(|item| blvm_consensus::block::block_header_hash(&item.block.header))
                .collect();
            self.order.retain(|hash| !taken.contains(hash));
            self.len = self.len.saturating_sub(children.len());
        }
        children
    }
}

pub struct SyncCoordinator {
    state_machine: SyncStateMachine,
    block_provider: InMemoryBlockProvider,
    event_publisher: Option<Arc<EventPublisher>>,
    mempool: Option<Arc<crate::node::mempool::MempoolManager>>,
    fork_hold: Arc<Mutex<ForkBodyHold>>,
}

impl Default for SyncCoordinator {
    fn default() -> Self {
        Self::new()
    }
}

impl Clone for SyncCoordinator {
    fn clone(&self) -> Self {
        Self {
            state_machine: SyncStateMachine::new(),
            block_provider: InMemoryBlockProvider::new(),
            event_publisher: self.event_publisher.clone(),
            mempool: self.mempool.clone(),
            fork_hold: Arc::clone(&self.fork_hold),
        }
    }
}

/// A matching wire witness list is not copied. `Some` is the unused clone.
fn stored_copy_of_matching_witnesses<T: Clone>(wire: &[T]) -> Option<Vec<T>> {
    let _ = wire;
    None
}

/// The fork-choice deque takes the block the caller already owns. `Some` is the unused clone.
fn cloned_fork_choice_entry<T: Clone, W: Clone>(block: &T, witnesses: &[W]) -> Option<(T, Vec<W>)> {
    let _ = (block, witnesses);
    None
}

/// The chainstate write has to succeed before the tip moves.
pub(crate) fn chainstate_undo_before_tip(batch: Result<()>) -> Result<()> {
    batch
}

/// The memory-set write has to succeed before the tip moves.
pub(crate) fn memory_set_store_before_tip(store: Result<()>) -> Result<()> {
    store
}

impl SyncCoordinator {
    /// Create a new sync coordinator
    pub fn new() -> Self {
        Self {
            state_machine: SyncStateMachine::new(),
            block_provider: InMemoryBlockProvider::new(),
            event_publisher: None,
            mempool: None,
            fork_hold: Arc::new(Mutex::new(ForkBodyHold::default())),
        }
    }

    /// Attach an event publisher for fork-choice reorg notifications.
    pub fn set_event_publisher(&mut self, publisher: Option<Arc<EventPublisher>>) {
        self.event_publisher = publisher;
    }

    /// Pool updated when a heavier fork becomes the active chain.
    pub fn set_mempool(&mut self, mempool: Option<Arc<crate::node::mempool::MempoolManager>>) {
        self.mempool = mempool;
    }

    /// Mark sync complete when chainstate is already current (no IBD download).
    ///
    /// Does not fetch blocks from peers. Production callers must only use this when the local
    /// tip is known to match the desired chain (e.g. regtest after local mining, restored node).
    pub fn mark_chain_current(&mut self) {
        info!("Marking sync state as current (no block download)");
        self.state_machine.transition_to(SyncState::Synced);
    }

    /// Start parallel IBD sync (if enabled and peers available).
    ///
    /// Attempts to use parallel IBD for faster initial block download.
    /// Sequential sync is not supported; IBD must succeed in parallel mode.
    ///
    /// - `synced_chain_height`: last flushed tip `H` from `Storage::chain().get_height()` (0 if none).
    /// - `first_block_height`: first block to validate this session — `0` if no tip yet, else `H + 1`.
    #[cfg(feature = "production")]
    pub async fn start_parallel_ibd(
        &mut self,
        synced_chain_height: u64,
        first_block_height: u64,
        target_height: u64,
        blockstore: Arc<BlockStore>,
        storage: Option<Arc<Storage>>,
        protocol: Arc<BitcoinProtocolEngine>,
        utxo_set: &mut UtxoSet,
        network: Option<Arc<crate::network::NetworkManager>>,
        peer_addresses: Vec<String>,
        ibd_config: Option<&crate::config::IbdConfig>,
        event_publisher: Option<Arc<crate::node::event_publisher::EventPublisher>>,
        ibd_data_dir: Option<&std::path::Path>,
    ) -> Result<bool> {
        use crate::node::parallel_ibd::{ParallelIBD, ParallelIBDConfig};

        let mut config = ParallelIBDConfig::resolve_for_session(
            ibd_config,
            synced_chain_height,
            &peer_addresses,
        );
        config.network = protocol.get_protocol_version().consensus_network();
        let min_peers = config.min_peers_for_ibd();
        if peer_addresses.len() < min_peers {
            debug!(
                "Not enough peers for parallel IBD (have {}, need {}). Sequential sync is not supported.",
                peer_addresses.len(),
                min_peers
            );
            return Ok(false);
        }

        // Check if we're actually in IBD (significant height difference)
        if target_height <= synced_chain_height {
            debug!(
                "Already synced (synced tip {} >= target {}), skipping parallel IBD",
                synced_chain_height, target_height
            );
            return Ok(false);
        }

        info!(
            "Attempting parallel IBD from block height {} (synced tip {}) to {} with {} peers",
            first_block_height,
            synced_chain_height,
            target_height,
            peer_addresses.len()
        );

        // Transition to Blocks and emit SyncStateChanged before starting block download
        let old_state = self.state_machine.state().as_event_str();
        self.state_machine.transition_to(SyncState::Blocks);
        if let Some(ref ep) = event_publisher {
            ep.publish_sync_state_changed(old_state, "Blocks").await;
        }

        // Create parallel IBD coordinator (Arc allows dedicated validation thread to call validate_block_only)
        let mut parallel_ibd = ParallelIBD::new(config)
            .with_hashcover_activation_height(protocol.hashcover_activation_height())
            .with_hashstone_activation_height(protocol.hashstone_activation_height())
            .with_panic_activation_height(protocol.panic_activation_height())
            .with_signet_challenge(protocol.get_network_params().signet_challenge.clone());
        parallel_ibd.initialize_peers(&peer_addresses);
        let parallel_ibd = std::sync::Arc::new(parallel_ibd);

        // Attempt parallel sync (clone event_publisher so we can use it after for SyncStateChanged)
        let ep_for_completion = event_publisher.clone();
        match parallel_ibd
            .sync_parallel(
                first_block_height,
                target_height,
                &peer_addresses,
                blockstore,
                storage.as_ref(),
                std::sync::Arc::clone(&protocol),
                utxo_set,
                network,
                event_publisher,
            )
            .await
        {
            Ok(()) => {
                info!("Parallel IBD completed successfully");
                if let Some(storage) = storage.as_ref() {
                    if let Err(e) = storage.persist_chain_utxo_stats() {
                        tracing::warn!("Failed to persist UTXO stats after IBD: {e}");
                    }
                    #[cfg(feature = "utxo-commitments")]
                    crate::storage::tip_commitment::spawn_tip_commitment_refresh(Arc::clone(
                        storage,
                    ));
                }
                self.state_machine.transition_to(SyncState::Synced);
                if let Some(ref ep) = ep_for_completion {
                    ep.publish_sync_state_changed("Blocks", "Synced").await;
                }
                Ok(true)
            }
            Err(e) => {
                if let Some(dir) = ibd_data_dir
                    && crate::storage::ibd_autorepair::validation_error_suggests_utxo_repair(&e)
                    && let Err(flag_e) =
                        crate::storage::ibd_autorepair::set_ibd_utxo_repair_flag(dir)
                {
                    tracing::warn!("Could not write IBD UTXO repair marker: {}", flag_e);
                }
                error!(
                    "Parallel IBD failed: {:#}. Sequential sync is not supported - IBD must succeed in parallel mode.",
                    e
                );
                Err(e)
            }
        }
    }

    #[cfg(not(feature = "production"))]
    pub async fn start_parallel_ibd(
        &mut self,
        _synced_chain_height: u64,
        _first_block_height: u64,
        _target_height: u64,
        _blockstore: Arc<BlockStore>,
        _storage: Option<Arc<Storage>>,
        _protocol: Arc<BitcoinProtocolEngine>,
        _utxo_set: &mut UtxoSet,
        _network: Option<Arc<crate::network::NetworkManager>>,
        _peer_addresses: Vec<String>,
        _ibd_config: Option<&crate::config::IbdConfig>,
        _event_publisher: Option<Arc<crate::node::event_publisher::EventPublisher>>,
        _ibd_data_dir: Option<&std::path::Path>,
    ) -> Result<bool> {
        // Parallel IBD not available without production feature
        Ok(false)
    }

    /// Get sync progress
    pub fn progress(&self) -> f64 {
        self.state_machine.progress()
    }

    /// Check if sync is complete
    pub fn is_synced(&self) -> bool {
        self.state_machine.is_synced()
    }

    /// Current sync phase (for module APIs, e.g. [`crate::module::traits::NodeAPI::get_sync_status`]).
    pub fn current_sync_state(&self) -> SyncState {
        self.state_machine.state().clone()
    }

    /// Process an incoming block from the network
    ///
    /// This function:
    /// 1. Parses the block from wire format (extracting witness data)
    /// 2. Validates the block with proper witnesses and headers
    /// 3. Stores the block with witnesses and updates headers
    /// 4. Indexes transactions if storage is provided
    pub fn process_block(
        &mut self,
        blockstore: &BlockStore,
        protocol: &BitcoinProtocolEngine,
        storage: Option<&Arc<Storage>>,
        block_data: &[u8],
        current_height: u64,
        utxo_set: &mut UtxoSet,
        metrics: Option<Arc<MetricsCollector>>,
        profiler: Option<Arc<PerformanceProfiler>>,
    ) -> Result<bool> {
        let _timer = profiler
            .as_ref()
            .map(|p| PerformanceTimer::start(Arc::clone(p), OperationType::BlockProcessing));
        let start_time = Instant::now();

        // Parse block from wire format (extracts witness data)
        let (block, witnesses) = parse_block_from_wire(block_data)?;

        // Use wire witnesses when present; otherwise load from blockstore (fail closed post-SegWit).
        let (stored_witnesses, recent_headers) = if witnesses.len() == block.transactions.len() {
            (
                stored_copy_of_matching_witnesses(&witnesses),
                mtp_headers_before(blockstore, current_height),
            )
        } else {
            let (loaded, headers) = prepare_block_validation_context(
                blockstore,
                &block,
                current_height,
                protocol.get_protocol_version(),
            )?;
            (Some(loaded), headers)
        };

        // Log recent headers availability for BIP113 median time validation
        if let Some(ref headers) = recent_headers {
            debug!(
                "Using {} recent headers for BIP113 median time validation",
                headers.len()
            );
        }

        // Validate block with witness data and headers using protocol validation
        #[cfg(feature = "production")]
        if let Some(storage) = storage.as_ref() {
            let witnesses_owned = stored_witnesses.unwrap_or(witnesses);
            return self.process_block_with_fork_choice(
                blockstore,
                protocol,
                storage,
                block,
                witnesses_owned,
                current_height,
                utxo_set,
                metrics,
                start_time,
            );
        }

        let witnesses_to_use = stored_witnesses.as_deref().unwrap_or(&witnesses);

        let validation_result = validate_block_with_context(
            blockstore,
            protocol,
            &block,
            witnesses_to_use,
            utxo_set,
            current_height,
        )?;

        let processing_time = start_time.elapsed();

        if matches!(validation_result, ValidationResult::Valid) {
            // Store block with witnesses, update headers, and index transactions
            store_block_with_context_and_index(
                blockstore,
                storage,
                &block,
                witnesses_to_use,
                current_height,
                true,
            )?;

            // Update metrics
            if let Some(ref metrics) = metrics {
                metrics.update_storage(|m| {
                    m.block_count += 1;
                    m.transaction_count += block.transactions.len();
                });
                metrics.update_performance(|m| {
                    let time_ms = processing_time.as_secs_f64() * 1000.0;
                    // Update average block processing time (exponential moving average)
                    m.avg_block_processing_time_ms =
                        (m.avg_block_processing_time_ms * 0.9) + (time_ms * 0.1);
                    // Update blocks per second
                    if processing_time.as_secs_f64() > 0.0 {
                        m.blocks_per_second = 1.0 / processing_time.as_secs_f64();
                    }
                });
            }

            info!(
                "Block validated and stored at height {} (took {:?})",
                current_height, processing_time
            );
            Ok(true)
        } else {
            error!(
                "Block validation failed at height {}: {validation_result:?}",
                current_height
            );
            Ok(false)
        }
    }

    #[cfg(feature = "production")]
    fn read_table_inputs(
        storage: &Storage,
        block: &Block,
        utxo_set: &mut UtxoSet,
    ) -> Result<usize> {
        let mut loaded = 0usize;
        for tx in block.transactions.iter() {
            if blvm_consensus::transaction::is_coinbase(tx) {
                continue;
            }
            for input in tx.inputs.iter() {
                if utxo_set.contains_key(&input.prevout) {
                    continue;
                }
                if let Some(utxo) = storage.utxos().get_utxo(&input.prevout)? {
                    utxo_set.insert(input.prevout, Arc::new(utxo));
                    loaded += 1;
                }
            }
        }
        Ok(loaded)
    }

    #[cfg(feature = "production")]
    fn apply_connect_undo_to_chainstate(
        storage: &Storage,
        undo: &blvm_consensus::reorganization::BlockUndoLog,
    ) -> Result<()> {
        let mut ops = Vec::new();
        for entry in undo.entries.iter().rev() {
            if entry.previous_utxo.is_some() {
                ops.push((&entry.outpoint, None));
            }
            if let Some(created) = &entry.new_utxo
                && !crate::storage::ibd_engine::types::is_provably_unspendable(
                    &created.script_pubkey,
                )
            {
                ops.push((&entry.outpoint, Some(created.as_ref())));
            }
        }
        storage.utxos().commit_outpoint_batch(&ops)
    }

    #[cfg(feature = "production")]
    fn process_block_with_fork_choice(
        &self,
        blockstore: &BlockStore,
        protocol: &BitcoinProtocolEngine,
        storage: &Arc<Storage>,
        block: Block,
        witnesses: Vec<Vec<blvm_protocol::segwit::Witness>>,
        _current_height: u64,
        utxo_set: &mut UtxoSet,
        metrics: Option<Arc<MetricsCollector>>,
        start_time: Instant,
    ) -> Result<bool> {
        let (block, witnesses) = match cloned_fork_choice_entry(&block, &witnesses) {
            Some(cloned) => cloned,
            None => (block, witnesses),
        };
        let mut pending: VecDeque<(Block, Vec<Vec<blvm_protocol::segwit::Witness>>)> =
            VecDeque::from([(block, witnesses)]);
        let mut stored_any = false;
        let mut held_any = false;

        while let Some((block, witnesses)) = pending.pop_front() {
            let parent_hash = block.header.prev_block_hash;
            let block_hash_now = blockstore.get_block_hash(&block);
            if crate::node::chain_selector::hash_or_ancestor_invalid(storage, &block_hash_now)?
                || crate::node::chain_selector::hash_or_ancestor_invalid(storage, &parent_hash)?
            {
                warn!("Rejecting block: hash or ancestor is marked invalid");
                if !stored_any {
                    return Ok(false);
                }
                continue;
            }
            let (active_tip, active_height) = storage.chain().get_tip_hash_and_height()?;

            // A side block is stored without claiming the active height, so the
            // chain index does not contain it. The body is still the parent.
            // Parking that child drops the heavier chain on the floor.
            let parent_body_height = if parent_hash != active_tip
                && storage.chain().block_index().get(&parent_hash)?.is_none()
                && blockstore.has_block(&parent_hash)?
            {
                blockstore.get_height_by_hash(&parent_hash)?
            } else {
                None
            };
            let connect_height = if parent_hash == active_tip {
                active_height + 1
            } else if let Some(entry) = storage.chain().block_index().get(&parent_hash)? {
                entry.height + 1
            } else if let Some(parent_height) = parent_body_height {
                parent_height.saturating_add(1)
            } else if blockstore.get_header(&parent_hash)?.is_some() {
                let parked = self
                    .fork_hold
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .park(parent_hash, block, witnesses);
                if parked {
                    held_any = true;
                    warn!(
                        "[FORK_HOLD] parent {} is a header only — holding the child until that body is indexed",
                        hex::encode(parent_hash)
                    );
                } else {
                    warn!(
                        "Rejecting block: fork hold is full and parent {:?} is not indexed",
                        parent_hash
                    );
                }
                continue;
            } else {
                warn!(
                    "Rejecting block: parent {:?} not in block index",
                    parent_hash
                );
                continue;
            };

            let extends_active = parent_hash == active_tip;
            let processing_time;
            let block_hash;

            if extends_active {
                // An empty set means the coins are on disk. Filling it with only
                // this block's inputs and then `store_utxo_set` deletes every
                // other row in the chainstate table.
                let from_disk = utxo_set.is_empty();
                let mut utxo_for_connect = std::mem::take(utxo_set);
                let snapshot = if from_disk {
                    storage.open_engine_resume_snapshot()?
                } else {
                    None
                };
                if let Some((name, tree)) = &snapshot {
                    let loaded = read_snapshot_inputs(
                        tree.as_ref(),
                        storage.utxo_value_codec(),
                        std::slice::from_ref(&block),
                        &mut utxo_for_connect,
                    )?;
                    info!("[CONNECT] read {loaded} inputs from UTXO snapshot {name}");
                } else if from_disk {
                    let loaded = Self::read_table_inputs(storage, &block, &mut utxo_for_connect)?;
                    info!("[CONNECT] read {loaded} inputs from chainstate table");
                }
                if from_disk
                    && crate::node::sync::bip30_created_txid_is_live(
                        storage,
                        protocol,
                        &block,
                        connect_height,
                    )?
                {
                    *utxo_set = UtxoSet::default();
                    error!(
                        "Block validation failed at height {}: BIP30 duplicate txid",
                        connect_height
                    );
                    if !stored_any {
                        return Ok(false);
                    }
                    continue;
                }
                let (validation_result, connected_utxo, undo_log) =
                    validate_block_with_context_and_undo(
                        blockstore,
                        protocol,
                        &block,
                        &witnesses,
                        &mut utxo_for_connect,
                        connect_height,
                    )?;

                processing_time = start_time.elapsed();
                if !matches!(validation_result, ValidationResult::Valid) {
                    *utxo_set = if from_disk {
                        UtxoSet::default()
                    } else {
                        connected_utxo
                    };
                    error!(
                        "Block validation failed at height {}: {validation_result:?}",
                        connect_height
                    );
                    if !stored_any {
                        return Ok(false);
                    }
                    continue;
                }

                store_block_with_context_and_index(
                    blockstore,
                    Some(storage),
                    &block,
                    &witnesses,
                    connect_height,
                    true,
                )?;

                block_hash = blockstore.get_block_hash(&block);
                blockstore.store_undo_log(&block_hash, &undo_log)?;
                // Indexing above ran before this log existed.
                index_block_spends(&storage.transactions(), &block, &undo_log);
                storage.chain().cache_block_chainwork(
                    &block_hash,
                    &block.header,
                    connect_height,
                )?;

                if let Some((name, tree)) = &snapshot {
                    // Coins first, then the tip. The journal is in the coin
                    // batch, so a crash here is finished on the next start
                    // instead of validating against coins that are already spent.
                    let mut muhash = running_hash_from_read(
                        storage.chain().get_ibd_utxo_muhash_running(),
                    )?
                    .map(|bytes| blvm_muhash::MuHash3072::deserialize_running_state(&bytes));
                    let written = commit_utxo_snapshot_delta(
                        tree.as_ref(),
                        storage.utxo_value_codec(),
                        &[],
                        &[&undo_log],
                        Some((connect_height, block_hash)),
                        muhash.as_mut(),
                    )?;
                    storage.note_chain_coins_changed();
                    let recovered = recover_if_snapshot_step_failed(
                        (|| -> Result<()> {
                            record_snapshot_coin_delta(
                                storage,
                                snapshot_connect_coin_delta(&[&undo_log]),
                                Some(connect_height),
                            )?;
                            storage.chain().update_tip(
                                &block_hash,
                                &block.header,
                                connect_height,
                            )?;
                            if let Err(e) = crate::storage::basic_filter_index::index_connected(
                                storage,
                                &block_hash,
                                connect_height,
                            ) {
                                tracing::warn!(
                                    "Failed to persist compact filter at height {connect_height}: {e}"
                                );
                            }
                            note_snapshot_height(storage, connect_height)?;
                            if let Some(mh) = muhash.as_ref() {
                                let bytes = mh.serialize_running_state();
                                storage
                                    .chain()
                                    .persist_ibd_utxo_muhash_running_only(&bytes)?;
                            }
                            Ok(())
                        })(),
                        || recover_snapshot_commit(storage.as_ref(), blockstore),
                    )?;
                    if !recovered {
                        let _ =
                            tree.remove(crate::node::reorg_executor::SNAPSHOT_REORG_JOURNAL_KEY);
                        let _ = tree.remove(crate::node::reorg_executor::SNAPSHOT_MUHASH_KEY);
                    }
                    info!("[CONNECT] wrote {written} UTXO rows in snapshot {name}");
                    *utxo_set = UtxoSet::default();
                } else if from_disk {
                    let export_height_set =
                        crate::node::reliability_decisions::export_height_is_set(
                            storage.chain().get_engine_export_height(),
                        )?;
                    if crate::node::reorg_executor::disk_utxo_source(false, export_height_set)
                        == crate::node::reorg_executor::DiskUtxoSource::MissingSnapshot
                    {
                        anyhow::bail!("connect refused: IBD UTXO snapshot is empty");
                    }
                    chainstate_undo_before_tip(Self::apply_connect_undo_to_chainstate(
                        storage, &undo_log,
                    ))?;
                    storage
                        .chain()
                        .update_tip(&block_hash, &block.header, connect_height)?;
                    if let Err(e) = crate::storage::basic_filter_index::index_connected(
                        storage,
                        &block_hash,
                        connect_height,
                    ) {
                        tracing::warn!(
                            "Failed to persist compact filter at height {connect_height}: {e}"
                        );
                    }
                    *utxo_set = UtxoSet::default();
                } else {
                    memory_set_store_before_tip(storage.utxos().store_utxo_set(&connected_utxo))?;
                    storage
                        .chain()
                        .update_tip(&block_hash, &block.header, connect_height)?;
                    if let Err(e) = crate::storage::basic_filter_index::index_connected(
                        storage,
                        &block_hash,
                        connect_height,
                    ) {
                        tracing::warn!(
                            "Failed to persist compact filter at height {connect_height}: {e}"
                        );
                    }
                    *utxo_set = connected_utxo;
                }
            } else {
                let validation_result = validate_block_protocol_only(
                    blockstore,
                    protocol,
                    &block,
                    &witnesses,
                    connect_height,
                    utxo_set,
                )?;

                processing_time = start_time.elapsed();
                if !matches!(validation_result, ValidationResult::Valid) {
                    error!("Block validation failed at height {}", connect_height);
                    if !stored_any {
                        return Ok(false);
                    }
                    continue;
                }

                let meets_required_work = (|| {
                    let stored_network = storage.chain().consensus_network().ok()?;
                    let consensus_network = crate::network::header_work::network_for_header_work(
                        Some(protocol.get_protocol_version()),
                        stored_network,
                    );
                    let mut side_ancestors = std::collections::HashMap::new();
                    let mut cursor = block.header.prev_block_hash;
                    let mut walked = 0u32;
                    loop {
                        if walked >= 2016 {
                            break;
                        }
                        let Some(header) = storage.blocks().get_header(&cursor).ok().flatten()
                        else {
                            break;
                        };
                        if let Ok(Some(height)) = storage.blocks().get_height_by_hash(&cursor) {
                            side_ancestors.insert(height, (header.bits, header.timestamp));
                        }
                        if cursor == [0u8; 32] || header.prev_block_hash == cursor {
                            break;
                        }
                        cursor = header.prev_block_hash;
                        walked = walked.saturating_add(1);
                    }
                    let stored_at = |height: u64| side_ancestors.get(&height).copied();
                    let ancestor =
                        crate::network::header_work::ancestor_seeing_pending(&[], &stored_at);
                    Some(crate::network::header_work::header_meets_required_work(
                        &block.header,
                        connect_height,
                        consensus_network,
                        &ancestor,
                        crate::network::header_work::spacing_for(
                            consensus_network,
                            protocol.get_network_params().signet_challenge.as_deref(),
                        ),
                    ))
                })()
                .unwrap_or(false);
                if !meets_required_work {
                    warn!(
                        "side block at height {} does not meet required work; not stored",
                        connect_height
                    );
                    if !stored_any {
                        return Ok(false);
                    }
                    continue;
                }

                store_block_with_context_and_index(
                    blockstore,
                    Some(storage),
                    &block,
                    &witnesses,
                    connect_height,
                    false,
                )?;

                block_hash = blockstore.get_block_hash(&block);
                storage.chain().cache_block_chainwork(
                    &block_hash,
                    &block.header,
                    connect_height,
                )?;

                if !try_activate_heavier_fork(
                    storage,
                    blockstore,
                    protocol,
                    &block_hash,
                    utxo_set,
                    self.event_publisher.as_ref(),
                    self.mempool.as_deref(),
                )? {
                    // Side-chain block stored; active tip unchanged.
                }
            }

            stored_any = true;
            if utxo_set.is_empty() {
                let chain_height = storage.chain().get_height().ok().flatten().unwrap_or(0);
                let header_height = storage.blocks().highest_stored_height().ok().flatten();
                if !crate::node::run_loop::node_is_in_ibd(chain_height, header_height)
                    && let Err(e) = storage.persist_chain_utxo_stats()
                {
                    tracing::warn!("Failed to persist UTXO stats after connect: {e}");
                }
            }
            #[cfg(feature = "utxo-commitments")]
            {
                let chain_height = storage.chain().get_height().ok().flatten().unwrap_or(0);
                let header_height = storage.blocks().highest_stored_height().ok().flatten();
                if storage.chain().get_tip_hash().ok().flatten() == Some(block_hash)
                    && !crate::node::run_loop::node_is_in_ibd(chain_height, header_height)
                {
                    if tokio::runtime::Handle::try_current().is_ok() {
                        crate::storage::tip_commitment::spawn_tip_commitment_advance(
                            Arc::clone(storage),
                            block.header.prev_block_hash,
                            block_hash,
                            chain_height,
                        );
                    } else if let Ok(Some(undo)) = storage.blocks().get_undo_log(&block_hash) {
                        if let Err(e) = storage.advance_tip_utxo_commitment(
                            &block.header.prev_block_hash,
                            &block_hash,
                            chain_height,
                            &undo,
                        ) {
                            tracing::warn!("tip UTXO commitment advance failed: {e}");
                        }
                    } else if let Err(e) = storage.refresh_tip_utxo_commitment() {
                        tracing::warn!("tip UTXO commitment refresh failed: {e}");
                    }
                }
            }
            if let Some(ref metrics) = metrics {
                metrics.update_storage(|m| {
                    m.block_count += 1;
                    m.transaction_count += block.transactions.len();
                });
                metrics.update_performance(|m| {
                    let time_ms = processing_time.as_secs_f64() * 1000.0;
                    m.avg_block_processing_time_ms =
                        (m.avg_block_processing_time_ms * 0.9) + (time_ms * 0.1);
                    if processing_time.as_secs_f64() > 0.0 {
                        m.blocks_per_second = 1.0 / processing_time.as_secs_f64();
                    }
                });
            }

            info!(
                "Block validated and stored at height {} (took {:?})",
                connect_height, processing_time
            );

            let children = self
                .fork_hold
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take_children(&block_hash);
            for child in children {
                pending.push_back((child.block, child.witnesses));
            }
        }

        Ok(stored_any || held_any)
    }

    /// Connect a block from wire bytes (P2P run loop, regtest mining RPC, integration tests).
    pub fn connect_block_wire(
        &mut self,
        blockstore: &BlockStore,
        protocol: &BitcoinProtocolEngine,
        storage: &Arc<Storage>,
        wire: &[u8],
        connect_height: u64,
        utxo_set: &mut UtxoSet,
    ) -> Result<bool> {
        self.process_block(
            blockstore,
            protocol,
            Some(storage),
            wire,
            connect_height,
            utxo_set,
            None,
            None,
        )
    }

    /// Serialize a mined block with witnesses and connect via [`Self::connect_block_wire`].
    pub fn connect_mined_block(
        &mut self,
        blockstore: &BlockStore,
        protocol: &BitcoinProtocolEngine,
        storage: &Arc<Storage>,
        block: &Block,
        witnesses: &[Vec<blvm_protocol::segwit::Witness>],
        connect_height: u64,
        utxo_set: &mut UtxoSet,
    ) -> Result<bool> {
        let wire =
            blvm_protocol::serialization::serialize_block_with_witnesses(block, witnesses, true);
        self.connect_block_wire(
            blockstore,
            protocol,
            storage,
            &wire,
            connect_height,
            utxo_set,
        )
    }
}

/// Whether a block that [`SyncCoordinator::connect_mined_block`] accepted is on
/// the active chain. Connect also accepts blocks it only stores on a side chain
/// or parks, and another block may already extend one that was connected.
pub(crate) fn mined_block_is_active(storage: &Storage, hash: &blvm_protocol::Hash) -> Result<bool> {
    #[cfg(feature = "production")]
    {
        let (mut cursor, tip_height) = storage.chain().get_tip_hash_and_height()?;
        if cursor == *hash {
            return Ok(true);
        }
        let blocks = storage.blocks();
        let Some(height) = blocks.get_height_by_hash(hash)? else {
            return Ok(false);
        };
        for _ in height..tip_height {
            let Some(header) = blocks.get_header(&cursor)? else {
                return Ok(false);
            };
            cursor = header.prev_block_hash;
        }
        Ok(cursor == *hash)
    }
    // Without fork choice every accepted block is connected.
    #[cfg(not(feature = "production"))]
    {
        let _ = (storage, hash);
        Ok(true)
    }
}

impl Default for InMemoryBlockProvider {
    fn default() -> Self {
        Self::new()
    }
}

impl InMemoryBlockProvider {
    /// Create a new in-memory block provider
    pub fn new() -> Self {
        Self {
            blocks: std::collections::HashMap::new(),
            headers: std::collections::HashMap::new(),
            block_count: 0,
        }
    }

    fn calculate_block_hash(&self, block: &Block) -> [u8; 32] {
        let mut hash = [0u8; 32];
        hash[0] = block.header.version as u8;
        hash[1] = block.transactions.len() as u8;
        hash
    }

    fn calculate_header_hash(&self, header: &BlockHeader) -> [u8; 32] {
        let mut hash = [0u8; 32];
        hash[0] = header.version as u8;
        hash[1] = header.timestamp as u8;
        hash
    }
}

impl BlockProvider for InMemoryBlockProvider {
    fn get_block(&self, hash: &[u8; 32]) -> Result<Option<Block>> {
        Ok(self.blocks.get(hash).cloned())
    }

    fn get_block_header(&self, hash: &[u8; 32]) -> Result<Option<BlockHeader>> {
        Ok(self.headers.get(hash).cloned())
    }

    fn get_best_header(&self) -> Result<Option<BlockHeader>> {
        Ok(self.headers.values().last().cloned())
    }

    fn store_block(&mut self, block: &Block) -> Result<()> {
        let hash = self.calculate_block_hash(block);
        self.blocks.insert(hash, block.clone());
        self.block_count += 1;
        Ok(())
    }

    fn store_block_header(&mut self, header: &BlockHeader) -> Result<()> {
        let hash = self.calculate_header_hash(header);
        self.headers.insert(hash, header.clone());
        Ok(())
    }

    fn get_block_count(&self) -> Result<u64> {
        Ok(self.block_count)
    }
}

/// Mock block provider for testing
pub struct MockBlockProvider {
    blocks: HashMap<[u8; 32], Block>,
    headers: HashMap<[u8; 32], BlockHeader>,
    best_header: Option<BlockHeader>,
    block_count: u64,
}

impl Default for MockBlockProvider {
    fn default() -> Self {
        Self::new()
    }
}

impl MockBlockProvider {
    /// Create a new mock block provider
    pub fn new() -> Self {
        Self {
            blocks: HashMap::new(),
            headers: HashMap::new(),
            best_header: None,
            block_count: 0,
        }
    }

    fn calculate_block_hash(&self, block: &Block) -> [u8; 32] {
        let mut hash = [0u8; 32];
        hash[0] = block.header.version as u8;
        hash[1] = block.transactions.len() as u8;
        hash
    }

    /// Test mock: approximate header hash from header fields (not consensus hash).
    fn calculate_header_hash(&self, header: &BlockHeader) -> [u8; 32] {
        let mut hash = [0u8; 32];
        hash[0] = header.version as u8;
        hash[1] = header.timestamp as u8;
        hash
    }

    /// Add block (for testing)
    pub fn add_block(&mut self, block: Block) {
        let hash = self.calculate_block_hash(&block);
        self.blocks.insert(hash, block);
        self.block_count += 1;
    }

    /// Add header (for testing)
    pub fn add_header(&mut self, header: BlockHeader) {
        let hash = self.calculate_header_hash(&header);
        self.headers.insert(hash, header.clone());
        if self.best_header.is_none() {
            self.best_header = Some(header);
        }
    }

    /// Set best header (for testing)
    pub fn set_best_header(&mut self, header: BlockHeader) {
        self.best_header = Some(header);
    }

    /// Set block count (for testing)
    pub fn set_block_count(&mut self, count: u64) {
        self.block_count = count;
    }
}

impl BlockProvider for MockBlockProvider {
    fn get_block(&self, hash: &[u8; 32]) -> Result<Option<Block>> {
        Ok(self.blocks.get(hash).cloned())
    }

    fn get_block_header(&self, hash: &[u8; 32]) -> Result<Option<BlockHeader>> {
        Ok(self.headers.get(hash).cloned())
    }

    fn get_best_header(&self) -> Result<Option<BlockHeader>> {
        Ok(self.best_header.clone())
    }

    fn store_block(&mut self, block: &Block) -> Result<()> {
        let hash = self.calculate_block_hash(block);
        self.blocks.insert(hash, block.clone());
        self.block_count += 1;
        Ok(())
    }

    fn store_block_header(&mut self, header: &BlockHeader) -> Result<()> {
        let hash = self.calculate_header_hash(header);
        self.headers.insert(hash, header.clone());
        self.best_header = Some(header.clone());
        Ok(())
    }

    fn get_block_count(&self) -> Result<u64> {
        Ok(self.block_count)
    }
}

/// Run UTXO commitments initial sync.
///
/// `peers` is `(ip, peer_id)`. ASN comes from `config.asn_map_path` when that file
/// is set. `sync_mode` and `verification_level` come from `config`, not from
/// `ConsensusConfig::default()`.
#[cfg(feature = "utxo-commitments")]
pub async fn run_utxo_commitments_initial_sync(
    network_manager: std::sync::Arc<crate::network::NetworkManager>,
    headers: &[blvm_protocol::BlockHeader],
    peers: Vec<(std::net::IpAddr, String)>,
    config: &blvm_protocol::utxo_commitments::config::UtxoCommitmentsConfig,
    network: blvm_consensus::types::Network,
    storage: std::sync::Arc<crate::storage::Storage>,
) -> anyhow::Result<blvm_protocol::utxo_commitments::data_structures::UtxoCommitment> {
    use crate::network::utxo_commitments_client::UtxoCommitmentsClient;
    use blvm_protocol::utxo_commitments::initial_sync::InitialSync;
    use blvm_protocol::utxo_commitments::peer_consensus::{AsnTable, PeerInfo};

    let asn_table = match &config.asn_map_path {
        Some(path) => AsnTable::load(path).map_err(anyhow::Error::msg)?,
        None => AsnTable::default(),
    };
    let peers = peers
        .into_iter()
        .map(|(ip, peer_id)| (PeerInfo::from_address(ip, &asn_table), peer_id))
        .collect::<Vec<_>>();

    let client = UtxoCommitmentsClient::new(std::sync::Arc::clone(&network_manager));
    let mut initial_sync = InitialSync::from_config(config.clone(), network);
    if let Some(protocol) = network_manager.protocol_engine() {
        initial_sync = initial_sync.with_protocol_engine(protocol);
    }
    initial_sync = initial_sync
        .with_sequence_prev_mtp(storage.blocks().sequence_prev_mtp_lookup())
        .with_difficulty_ancestor(storage.blocks().difficulty_ancestor_lookup());
    crate::network::utxo_commitments_client::begin_snapshot_capture(std::sync::Arc::clone(
        &storage,
    ))?;
    let commitment = match initial_sync
        .execute_initial_sync(&peers, headers, &client)
        .await
    {
        Ok(commitment) => commitment,
        Err(err) => {
            if let Err(clear_err) =
                crate::network::utxo_commitments_client::cancel_snapshot_capture()
            {
                tracing::error!("UTXO snapshot cancel did not clear the tree: {clear_err}");
            }
            return Err(err.into());
        }
    };
    let muhash = crate::network::utxo_commitments_client::finish_snapshot_capture()
        .ok_or_else(|| anyhow::anyhow!("UTXO snapshot capture produced no MuHash"))?;
    record_accepted_snapshot(&commitment, muhash, config, &storage);
    Ok(commitment)
}
#[cfg(feature = "utxo-commitments")]
/// Tree that holds the downloaded set while genesis replay is still running.
pub const COMMITMENT_SNAPSHOT_TREE: &str = "utxo_commitment_snapshot";
#[cfg(feature = "utxo-commitments")]
static REPLAY_TARGET: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(u64::MAX);
#[cfg(feature = "utxo-commitments")]
#[derive(Clone)]
struct AcceptedSnapshot {
    height: u64,
    block_hash: [u8; 32],
    merkle_root: [u8; 32],
    muhash: [u8; 32],
    total_supply: u64,
    utxo_count: u64,
}
#[cfg(feature = "utxo-commitments")]
static ACCEPTED_SNAPSHOT: std::sync::Mutex<Option<AcceptedSnapshot>> = std::sync::Mutex::new(None);
#[cfg(feature = "utxo-commitments")]
static SNAPSHOT_STORAGE: std::sync::Mutex<Option<std::sync::Arc<crate::storage::Storage>>> =
    std::sync::Mutex::new(None);
#[cfg(feature = "utxo-commitments")]
static SNAPSHOT_OVERLAY: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
#[cfg(feature = "utxo-commitments")]
fn clear_snapshot_tree() {
    let storage = SNAPSHOT_STORAGE.lock().expect("snapshot storage").clone();
    let Some(storage) = storage else {
        return;
    };
    if let Ok(tree) = storage.open_tree(COMMITMENT_SNAPSHOT_TREE) {
        let _ = tree.clear();
    }
}
#[cfg(feature = "utxo-commitments")]
fn record_accepted_snapshot(
    commitment: &blvm_protocol::utxo_commitments::data_structures::UtxoCommitment,
    muhash: [u8; 32],
    config: &blvm_protocol::utxo_commitments::config::UtxoCommitmentsConfig,
    storage: &std::sync::Arc<crate::storage::Storage>,
) {
    use blvm_protocol::utxo_commitments::config::{SyncMode, VerificationLevel};
    let snap = AcceptedSnapshot {
        height: commitment.block_height,
        block_hash: commitment.block_hash,
        merkle_root: commitment.merkle_root,
        muhash,
        total_supply: commitment.total_supply,
        utxo_count: commitment.utxo_count,
    };
    let replay = config.sync_mode == SyncMode::Hybrid
        || config.verification_level == VerificationLevel::Paranoid;
    *SNAPSHOT_STORAGE.lock().expect("snapshot storage") = Some(std::sync::Arc::clone(storage));
    let validated_through = storage
        .chain()
        .get_engine_validation_tip()
        .ok()
        .flatten()
        .unwrap_or(0);
    if replay && validated_through > snap.height {
        tracing::error!(
            "UTXO snapshot height {} is already behind engine validation tip {validated_through}; not serving the snapshot because genesis replay will not cross that height again",
            snap.height
        );
        SNAPSHOT_OVERLAY.store(false, std::sync::atomic::Ordering::Relaxed);
        clear_snapshot_tree();
    } else {
        if replay {
            REPLAY_TARGET.store(snap.height, std::sync::atomic::Ordering::Relaxed);
        }
        SNAPSHOT_OVERLAY.store(false, std::sync::atomic::Ordering::Relaxed);
    }
    *ACCEPTED_SNAPSHOT.lock().expect("accepted snapshot") = Some(snap);
}
#[cfg(feature = "utxo-commitments")]
pub fn replay_height_pending(height: u64) -> bool {
    REPLAY_TARGET.load(std::sync::atomic::Ordering::Relaxed) == height
}
#[cfg(feature = "utxo-commitments")]
pub fn note_replay_muhash(height: u64, digest: &[u8; 32]) {
    let snap = ACCEPTED_SNAPSHOT.lock().expect("accepted snapshot").clone();
    let Some(snap) = snap else {
        return;
    };
    if snap.height != height {
        return;
    }
    REPLAY_TARGET.store(u64::MAX, std::sync::atomic::Ordering::Relaxed);
    let matched = compare_snapshot_with_replay(
        snap.muhash.as_slice(),
        digest,
        &snap.merkle_root,
        &snap.merkle_root,
    );
    SNAPSHOT_OVERLAY.store(false, std::sync::atomic::Ordering::Relaxed);
    clear_snapshot_tree();
    if !matched {
        tracing::error!(
            "genesis replay MuHash at height {height} disagrees with the UTXO snapshot; serving the validated chain"
        );
    }
}
#[cfg(feature = "utxo-commitments")]
/// The engine fold moved past the snapshot without landing on it.
pub fn note_replay_skipped(through: u64) {
    let target = REPLAY_TARGET.load(std::sync::atomic::Ordering::Relaxed);
    if target == u64::MAX || through <= target {
        return;
    }
    REPLAY_TARGET.store(u64::MAX, std::sync::atomic::Ordering::Relaxed);
    SNAPSHOT_OVERLAY.store(false, std::sync::atomic::Ordering::Relaxed);
    clear_snapshot_tree();
    tracing::error!(
        "genesis replay reached height {through} without a MuHash compare at snapshot height {target}; serving the validated chain"
    );
}
#[cfg(feature = "utxo-commitments")]
pub fn stored_commitment_at(
    storage: &crate::storage::Storage,
    height: u64,
    block_hash: [u8; 32],
) -> anyhow::Result<Option<blvm_protocol::utxo_commitments::data_structures::UtxoCommitment>> {
    {
        let snap = ACCEPTED_SNAPSHOT.lock().expect("accepted snapshot");
        if let Some(snap) = snap.as_ref()
            && snap.height == height
            && snap.block_hash == block_hash
        {
            return Ok(Some(
                blvm_protocol::utxo_commitments::data_structures::UtxoCommitment::new(
                    snap.merkle_root,
                    snap.total_supply,
                    snap.utxo_count,
                    snap.height,
                    snap.block_hash,
                ),
            ));
        }
    }
    let Some(store) = storage.commitments() else {
        return Ok(None);
    };
    Ok(store.get_commitment(&block_hash)?.filter(|commitment| {
        commitment.block_height == height && commitment.block_hash == block_hash
    }))
}
#[cfg(feature = "utxo-commitments")]
pub fn snapshot_serves(height: u64, block_hash: [u8; 32]) -> bool {
    let matches = ACCEPTED_SNAPSHOT
        .lock()
        .expect("accepted snapshot")
        .as_ref()
        .is_some_and(|snap| snap.height == height && snap.block_hash == block_hash);
    matches && SNAPSHOT_OVERLAY.load(std::sync::atomic::Ordering::Relaxed)
}
#[cfg(feature = "utxo-commitments")]
pub fn snapshot_coin_records(
    storage: &crate::storage::Storage,
    height: u64,
    block_hash: [u8; 32],
) -> Option<Vec<blvm_protocol::UtxoCoinWire>> {
    if !snapshot_serves(height, block_hash) {
        return None;
    }
    let tree = storage.open_tree(COMMITMENT_SNAPSHOT_TREE).ok()?;
    let codec = storage.utxo_value_codec();
    let mut coins = Vec::new();
    for row in tree.iter() {
        let (key, bytes) = row.ok()?;
        if key.len() != 40 {
            continue;
        }
        let mut key_bytes = [0u8; 40];
        key_bytes.copy_from_slice(&key);
        let outpoint = crate::storage::disk_utxo::key_to_outpoint(&key_bytes);
        let utxo = crate::storage::utxo_value_codec::decode_utxo_with_codec(codec, &bytes).ok()?;
        let coin_height = u32::try_from(utxo.height).ok()?;
        coins.push(blvm_protocol::UtxoCoinWire {
            txid: outpoint.hash,
            vout: outpoint.index,
            height: coin_height,
            coinbase: utxo.is_coinbase,
            amount: utxo.value,
            script: utxo.script_pubkey.as_ref().to_vec(),
        });
    }
    coins.sort_by(|left, right| left.txid.cmp(&right.txid).then(left.vout.cmp(&right.vout)));
    if coins.is_empty() { None } else { Some(coins) }
}
#[cfg(feature = "utxo-commitments")]
pub fn snapshot_is_current_tip(
    snapshot_height: u64,
    snapshot_hash: &[u8; 32],
    tip_height: u64,
    tip_hash: &[u8; 32],
) -> bool {
    snapshot_height == tip_height && snapshot_hash == tip_hash
}

#[cfg(feature = "utxo-commitments")]
pub fn snapshot_confirmations(tip_height: u64, coin_height: u64) -> i64 {
    if coin_height > tip_height {
        0
    } else {
        (tip_height - coin_height + 1) as i64
    }
}

#[cfg(feature = "utxo-commitments")]
pub fn commitment_snapshot_utxo(
    storage: &crate::storage::Storage,
    outpoint: &blvm_protocol::OutPoint,
) -> Option<blvm_protocol::UTXO> {
    if !utxo_commitment_serving_allowed()
        || !SNAPSHOT_OVERLAY.load(std::sync::atomic::Ordering::Relaxed)
    {
        return None;
    }
    let (snapshot_height, snapshot_hash) = {
        let snap = ACCEPTED_SNAPSHOT.lock().expect("accepted snapshot");
        let snap = snap.as_ref()?;
        (snap.height, snap.block_hash)
    };
    let tip_height = storage.chain().get_height().ok().flatten()?;
    let header = storage
        .blocks()
        .get_header_at_height(tip_height)
        .ok()
        .flatten()?;
    let tip_hash = blvm_consensus::block::block_header_hash(&header);
    if !snapshot_is_current_tip(snapshot_height, &snapshot_hash, tip_height, &tip_hash) {
        return None;
    }
    let tree = storage.open_tree(COMMITMENT_SNAPSHOT_TREE).ok()?;
    let key = crate::storage::disk_utxo::outpoint_to_key(outpoint);
    let bytes = tree.get(&key).ok().flatten()?;
    crate::storage::utxo_value_codec::decode_utxo_with_codec(storage.utxo_value_codec(), &bytes)
        .ok()
}

/// Wallet and RPC serving stay on until a background replay or a tip cross-check disagrees.
#[cfg(feature = "utxo-commitments")]
static UTXO_COMMITMENT_SERVING: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(true);

#[cfg(feature = "utxo-commitments")]
pub fn utxo_commitment_serving_allowed() -> bool {
    UTXO_COMMITMENT_SERVING.load(std::sync::atomic::Ordering::Relaxed)
}

/// Compare the snapshot MuHash and Merkle root with the state a genesis replay
/// produced at the snapshot height. A mismatch stops wallet and RPC serving.
#[cfg(feature = "utxo-commitments")]
pub fn compare_snapshot_with_replay(
    snapshot_muhash: &[u8],
    replay_muhash: &[u8],
    snapshot_root: &[u8; 32],
    replay_root: &[u8; 32],
) -> bool {
    if snapshot_muhash == replay_muhash && snapshot_root == replay_root {
        return true;
    }
    tracing::error!(
        "UTXO snapshot does not match genesis replay; stopping wallet and RPC serving of that state"
    );
    UTXO_COMMITMENT_SERVING.store(false, std::sync::atomic::Ordering::Relaxed);
    false
}

/// A tip cross-check disagreed with one reachable peer. Stop serving the snapshot.
#[cfg(feature = "utxo-commitments")]
pub fn note_tip_cross_check_mismatch() {
    tracing::error!(
        "UTXO tip cross-check disagreed with a peer; stopping wallet and RPC serving of snapshot state"
    );
    UTXO_COMMITMENT_SERVING.store(false, std::sync::atomic::Ordering::Relaxed);
}

/// Start a UTXO commitment sync when `[utxo_commitments]` is present and the mode is not genesis.
///
/// Called from `Node::start` after components are up. Peer attestation is not a proof.
#[cfg(feature = "utxo-commitments")]
pub fn spawn_utxo_commitment_sync(
    config: blvm_protocol::utxo_commitments::config::UtxoCommitmentsConfig,
    network_manager: std::sync::Arc<crate::network::NetworkManager>,
    storage: std::sync::Arc<crate::storage::Storage>,
    network: blvm_consensus::types::Network,
) {
    use blvm_protocol::utxo_commitments::config::SyncMode;

    if config.sync_mode == SyncMode::Genesis {
        tracing::info!("UTXO commitment sync mode is genesis; not requesting a peer commitment");
        return;
    }
    tokio::spawn(async move {
        let height = storage.chain().get_height().ok().flatten().unwrap_or(0);
        let blocks = storage.blocks();
        let mut headers = Vec::new();
        for h in 0..=height {
            match blocks.get_header_at_height(h) {
                Ok(Some(header)) => headers.push(header),
                Ok(None) => break,
                Err(e) => {
                    tracing::error!("UTXO commitment sync stopped loading headers at {h}: {e}");
                    return;
                }
            }
        }
        let peers = network_manager
            .peer_states()
            .read()
            .await
            .keys()
            .map(|addr| (addr.ip(), format!("tcp:{addr}")))
            .collect::<Vec<_>>();
        match run_utxo_commitments_initial_sync(
            std::sync::Arc::clone(&network_manager),
            &headers,
            peers,
            &config,
            network,
            std::sync::Arc::clone(&storage),
        )
        .await
        {
            Ok(commitment) => {
                tracing::info!(
                    "UTXO commitment peer sync returned height {} count {}",
                    commitment.block_height,
                    commitment.utxo_count
                );
                watch_tip_commitment(network_manager, storage, commitment).await;
            }
            Err(e) => tracing::error!("UTXO commitment peer sync failed: {e}"),
        }
    });
}
#[cfg(feature = "utxo-commitments")]
async fn watch_tip_commitment(
    network_manager: std::sync::Arc<crate::network::NetworkManager>,
    storage: std::sync::Arc<crate::storage::Storage>,
    commitment: blvm_protocol::utxo_commitments::data_structures::UtxoCommitment,
) {
    let client = crate::network::utxo_commitments_client::UtxoCommitmentsClient::new(
        network_manager.clone(),
    );
    loop {
        if !utxo_commitment_serving_allowed() {
            break;
        }
        let Some(local) = accepted_commitment() else {
            break;
        };
        let outcome = poll_commitment_replies(&client, &network_manager, &local).await;
        if !SNAPSHOT_OVERLAY.load(std::sync::atomic::Ordering::Relaxed) {
            match outcome {
                InitialCrossCheck::Match => {
                    SNAPSHOT_OVERLAY.store(true, std::sync::atomic::Ordering::Relaxed);
                }
                InitialCrossCheck::Mismatch => {
                    stop_snapshot_serving();
                    return;
                }
                InitialCrossCheck::Silence => {
                    tokio::time::sleep(std::time::Duration::from_secs(600)).await;
                    continue;
                }
            }
        } else if outcome == InitialCrossCheck::Mismatch {
            stop_snapshot_serving();
            return;
        }
        let tip = storage.chain().get_height().ok().flatten().unwrap_or(0);
        let height = tip.saturating_sub(6);
        if let Some(header) = storage.blocks().get_header_at_height(height).ok().flatten() {
            let block_hash = blvm_consensus::block::block_header_hash(&header);
            let same_snapshot = local.block_height == height && local.block_hash == block_hash;
            if !same_snapshot {
                let earlier = stored_commitment_at(&storage, height, block_hash)
                    .ok()
                    .flatten()
                    .or_else(|| {
                        if commitment.block_height == height && commitment.block_hash == block_hash
                        {
                            Some(commitment.clone())
                        } else {
                            None
                        }
                    });
                if let Some(earlier) = earlier
                    && poll_commitment_replies(&client, &network_manager, &earlier).await
                        == InitialCrossCheck::Mismatch
                {
                    stop_snapshot_serving();
                    return;
                }
            }
        }
        tokio::time::sleep(std::time::Duration::from_secs(600)).await;
    }
}

#[cfg(feature = "utxo-commitments")]
#[derive(Clone, Copy, PartialEq, Eq)]
enum InitialCrossCheck {
    Match,
    Mismatch,
    Silence,
}

#[cfg(feature = "utxo-commitments")]
fn apply_initial_cross_check(outcome: InitialCrossCheck) -> bool {
    match outcome {
        InitialCrossCheck::Match => {
            SNAPSHOT_OVERLAY.store(true, std::sync::atomic::Ordering::Relaxed);
            true
        }
        InitialCrossCheck::Mismatch => {
            stop_snapshot_serving();
            false
        }
        InitialCrossCheck::Silence => false,
    }
}

#[cfg(feature = "utxo-commitments")]
fn accepted_commitment() -> Option<blvm_protocol::utxo_commitments::data_structures::UtxoCommitment>
{
    let snap = ACCEPTED_SNAPSHOT.lock().expect("accepted snapshot");
    snap.as_ref().map(|snap| {
        blvm_protocol::utxo_commitments::data_structures::UtxoCommitment::new(
            snap.merkle_root,
            snap.total_supply,
            snap.utxo_count,
            snap.height,
            snap.block_hash,
        )
    })
}

#[cfg(feature = "utxo-commitments")]
fn stop_snapshot_serving() {
    note_tip_cross_check_mismatch();
    SNAPSHOT_OVERLAY.store(false, std::sync::atomic::Ordering::Relaxed);
    clear_snapshot_tree();
}

#[cfg(feature = "utxo-commitments")]
async fn poll_commitment_replies(
    client: &crate::network::utxo_commitments_client::UtxoCommitmentsClient,
    network_manager: &crate::network::NetworkManager,
    local: &blvm_protocol::utxo_commitments::data_structures::UtxoCommitment,
) -> InitialCrossCheck {
    use blvm_protocol::utxo_commitments::verification::tip_cross_check_matches;
    let peers: Vec<String> = network_manager
        .peer_states()
        .read()
        .await
        .keys()
        .map(|addr| format!("tcp:{addr}"))
        .take(10)
        .collect();
    let mut matched = false;
    for peer in peers {
        match client
            .request_tip_commitment(&peer, local.block_height, local.block_hash)
            .await
        {
            Ok(remote) => {
                if !tip_cross_check_matches(local, &remote) {
                    return InitialCrossCheck::Mismatch;
                }
                matched = true;
            }
            Err(_) => {}
        }
    }
    if matched {
        InitialCrossCheck::Match
    } else {
        InitialCrossCheck::Silence
    }
}

/// True when the stored block at this network's height-in-coinbase activation
/// is the known BIP34 block. Connect uses this to skip the duplicate-txid
/// lookup in the window after that block.
pub(crate) fn bip34_activation_hash_matches<F>(
    network: blvm_protocol::types::Network,
    mut hash_at_height: F,
) -> bool
where
    F: FnMut(u64) -> Option<blvm_protocol::Hash>,
{
    let activation = match network {
        blvm_protocol::types::Network::Mainnet => {
            blvm_protocol::constants::BIP34_ACTIVATION_MAINNET
        }
        blvm_protocol::types::Network::Testnet => {
            blvm_protocol::constants::BIP34_ACTIVATION_TESTNET
        }
        _ => return false,
    };
    hash_at_height(activation).is_some_and(|hash| {
        blvm_protocol::bip_validation::is_known_bip34_block(network, activation, &hash)
    })
}

pub(crate) fn bip34_activation_hash_matches_blockstore(
    blockstore: &BlockStore,
    network: blvm_protocol::types::Network,
) -> bool {
    bip34_activation_hash_matches(network, |height| {
        blockstore.get_hash_by_height(height).ok().flatten()
    })
}

/// True when a created txid already has an unspent output on disk.
/// Live `from_disk` connect loads only spent inputs, so `connect_block` cannot
/// see that collision in the sparse map.
pub(crate) fn bip30_created_txid_is_live(
    storage: &Storage,
    protocol: &BitcoinProtocolEngine,
    block: &Block,
    height: u64,
) -> Result<bool> {
    bip30_created_txid_is_live_after_prefix(
        storage,
        protocol,
        block,
        height,
        &std::collections::HashSet::new(),
        &std::collections::HashSet::new(),
    )
}

/// Same BIP30 test, after earlier fork blocks have spent or created coins that
/// are not yet on disk.
///
/// `fork_created` holds outputs earlier fork blocks created that are still
/// unspent. A txid is live only while one of those outputs remains, or while
/// the disk store still has an unspent output after `fork_spent`.
pub(crate) fn bip30_created_txid_is_live_after_prefix(
    storage: &Storage,
    protocol: &BitcoinProtocolEngine,
    block: &Block,
    height: u64,
    fork_spent: &std::collections::HashSet<([u8; 32], u32)>,
    fork_created: &std::collections::HashSet<([u8; 32], u32)>,
) -> Result<bool> {
    let network = protocol.get_protocol_version().consensus_network();
    let bip34_hash_matches = bip34_activation_hash_matches(network, |height| {
        storage.blocks().get_hash_by_height(height).ok().flatten()
    });
    let skip =
        blvm_protocol::bip_validation::bip30_lookup_skippable(network, height, bip34_hash_matches);
    if skip {
        return Ok(false);
    }
    let block_hash = blvm_protocol::block::block_header_hash(&block.header);
    if blvm_protocol::bip_validation::is_bip30_repeat_block(height, &block_hash) {
        return Ok(false);
    }
    let activation = blvm_consensus::activation::ForkActivationTable::from_network(network);
    if !blvm_consensus::activation::IsForkActive::is_fork_active(
        &activation,
        blvm_consensus::types::ForkId::Bip30,
        height,
    ) {
        return Ok(false);
    }
    for tx in &block.transactions {
        let txid = blvm_protocol::block::calculate_tx_id(tx);
        if fork_created
            .iter()
            .any(|(created_txid, _)| created_txid == &txid)
        {
            return Ok(true);
        }
        if storage.chain_txid_is_unspent_after_spends(&txid, fork_spent)? {
            return Ok(true);
        }
    }
    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use blvm_protocol::{Block, BlockHeader, Transaction};

    #[cfg(feature = "utxo-commitments")]
    static SERVING_FLAG_TEST: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn memory_set_connect_does_not_move_the_tip_when_the_store_fails() {
        assert!(memory_set_store_before_tip(Err(anyhow::anyhow!("store"))).is_err());
        assert!(memory_set_store_before_tip(Ok(())).is_ok());
    }

    #[test]
    fn chainstate_undo_does_not_move_the_tip_when_the_batch_fails() {
        assert!(chainstate_undo_before_tip(Err(anyhow::anyhow!("batch"))).is_err());
        assert!(chainstate_undo_before_tip(Ok(())).is_ok());
    }

    #[test]
    fn matching_witness_list_is_not_cloned() {
        let wire = vec![vec![7u8; 72]; 4];
        assert!(stored_copy_of_matching_witnesses(&wire).is_none());
    }

    #[test]
    fn fork_choice_entry_is_not_cloned() {
        let block = vec![7u8; 32];
        let witnesses = vec![vec![9u8; 72], vec![8u8; 33]];
        assert!(cloned_fork_choice_entry(&block, &witnesses).is_none());
    }

    #[test]
    fn test_sync_coordinator_new() {
        let coordinator = SyncCoordinator::new();
        assert_eq!(coordinator.progress(), 0.0);
    }

    #[test]
    fn test_in_memory_block_provider_round_trip() {
        let mut provider = InMemoryBlockProvider::new();
        let block = Block {
            header: BlockHeader {
                version: 1,
                prev_block_hash: [0u8; 32],
                merkle_root: [1u8; 32],
                timestamp: 1_231_006_505,
                bits: 0x0f00ffff,
                nonce: 0,
            },
            transactions: vec![Transaction {
                version: 1,
                inputs: vec![].into(),
                outputs: vec![].into(),
                lock_time: 0,
            }]
            .into_boxed_slice(),
        };
        provider.store_block(&block).unwrap();
        let hash = provider.calculate_block_hash(&block);
        assert!(provider.get_block(&hash).unwrap().is_some());
        assert_eq!(provider.get_block_count().unwrap(), 1);
    }

    #[test]
    fn test_mock_block_provider_best_header() {
        let mut provider = MockBlockProvider::new();
        let header = BlockHeader {
            version: 1,
            prev_block_hash: [0u8; 32],
            merkle_root: [2u8; 32],
            timestamp: 1_231_006_505,
            bits: 0x0f00ffff,
            nonce: 0,
        };
        provider.add_header(header.clone());
        assert_eq!(
            provider.get_best_header().unwrap().unwrap().timestamp,
            header.timestamp
        );
        provider.set_block_count(5);
        assert_eq!(provider.get_block_count().unwrap(), 5);
    }

    fn fork_block(prev: [u8; 32], merkle: u8) -> Block {
        Block {
            header: BlockHeader {
                version: 1,
                prev_block_hash: prev,
                merkle_root: [merkle; 32],
                timestamp: 1_700_000_000,
                bits: 0x207fffff,
                nonce: u64::from(merkle),
            },
            transactions: vec![Transaction {
                version: 1,
                inputs: vec![].into(),
                outputs: vec![].into(),
                lock_time: 0,
            }]
            .into_boxed_slice(),
        }
    }

    /// The child of a heavier fork can arrive before its parent body is indexed.
    /// It stays held, then comes back in parent-before-child order.
    #[test]
    fn child_body_waits_until_the_parent_body_is_indexed() {
        let parent = [0x11u8; 32];
        let sibling = fork_block(parent, 2);
        let sibling_hash = blvm_consensus::block::block_header_hash(&sibling.header);
        let child = fork_block(sibling_hash, 3);
        let grandchild = fork_block(blvm_consensus::block::block_header_hash(&child.header), 4);

        let mut hold = ForkBodyHold::default();
        assert!(hold.park(sibling_hash, child.clone(), Vec::new()));
        assert!(hold.park(
            blvm_consensus::block::block_header_hash(&child.header),
            grandchild.clone(),
            Vec::new()
        ));
        assert!(
            hold.take_children(&parent).is_empty(),
            "the active parent has no held body"
        );

        let ready = hold.take_children(&sibling_hash);
        assert_eq!(ready.len(), 1);
        assert_eq!(ready[0].block.header.merkle_root, child.header.merkle_root);
        let child_hash = blvm_consensus::block::block_header_hash(&ready[0].block.header);
        let next = hold.take_children(&child_hash);
        assert_eq!(next.len(), 1);
        assert_eq!(
            next[0].block.header.merkle_root,
            grandchild.header.merkle_root
        );
        assert!(hold.take_children(&child_hash).is_empty());

        let mut full = ForkBodyHold::default();
        for i in 0..FORK_BODY_HOLD_LIMIT {
            assert!(full.park(parent, fork_block(parent, i as u8 + 1), Vec::new()));
        }
        assert!(full.park(parent, fork_block(parent, 0xab), Vec::new()));
        assert!(
            full.park(parent, fork_block(parent, 2), Vec::new()),
            "the same child is already held and must not take another slot"
        );
        let held = full.take_children(&parent);
        assert_eq!(held.len(), FORK_BODY_HOLD_LIMIT);
        assert!(
            held.iter()
                .any(|item| item.block.header.merkle_root == [0xab; 32]),
            "the newest child stays"
        );
        assert!(
            held.iter()
                .all(|item| item.block.header.merkle_root != [1; 32]),
            "the oldest child is the one dropped"
        );

        for i in 0..FORK_BODY_HOLD_LIMIT {
            assert!(full.park(parent, fork_block(parent, i as u8 + 1), Vec::new()));
        }
        assert!(full.park(parent, fork_block(parent, 0xcd), Vec::new()));
        let refilled = full.take_children(&parent);
        assert_eq!(
            refilled.len(),
            FORK_BODY_HOLD_LIMIT,
            "taking the held blocks has to free their slots"
        );
    }

    #[cfg(feature = "utxo-commitments")]
    #[test]
    fn snapshot_replay_mismatch_stops_serving() {
        let _guard = SERVING_FLAG_TEST.lock().expect("serving tests");
        let root = [9u8; 32];
        assert!(compare_snapshot_with_replay(&[1, 2], &[1, 2], &root, &root));
        assert!(utxo_commitment_serving_allowed());
        assert!(!compare_snapshot_with_replay(&[1, 2], &[3], &root, &root));
        assert!(!utxo_commitment_serving_allowed());
        UTXO_COMMITMENT_SERVING.store(true, std::sync::atomic::Ordering::Relaxed);
    }

    #[cfg(feature = "utxo-commitments")]
    #[test]
    fn tip_cross_check_mismatch_stops_serving() {
        let _guard = SERVING_FLAG_TEST.lock().expect("serving tests");
        UTXO_COMMITMENT_SERVING.store(true, std::sync::atomic::Ordering::Relaxed);
        note_tip_cross_check_mismatch();
        assert!(!utxo_commitment_serving_allowed());
        UTXO_COMMITMENT_SERVING.store(true, std::sync::atomic::Ordering::Relaxed);
    }

    #[cfg(feature = "utxo-commitments")]
    #[test]
    fn snapshot_is_current_tip() {
        let hash = [7u8; 32];
        let other = [8u8; 32];
        assert!(super::snapshot_is_current_tip(10, &hash, 10, &hash));
        assert!(!super::snapshot_is_current_tip(10, &hash, 11, &hash));
        assert!(!super::snapshot_is_current_tip(10, &hash, 10, &other));
        assert_eq!(super::snapshot_confirmations(10, 10), 1);
        assert_eq!(super::snapshot_confirmations(10, 8), 3);
        assert_eq!(super::snapshot_confirmations(10, 11), 0);
    }

    #[cfg(feature = "utxo-commitments")]
    #[test]
    fn overlay_waits_for_one_matching_reply() {
        let _guard = SERVING_FLAG_TEST.lock().expect("serving tests");
        SNAPSHOT_OVERLAY.store(false, std::sync::atomic::Ordering::Relaxed);
        UTXO_COMMITMENT_SERVING.store(true, std::sync::atomic::Ordering::Relaxed);
        assert!(!apply_initial_cross_check(InitialCrossCheck::Silence));
        assert!(!SNAPSHOT_OVERLAY.load(std::sync::atomic::Ordering::Relaxed));
        assert!(utxo_commitment_serving_allowed());
        assert!(apply_initial_cross_check(InitialCrossCheck::Match));
        assert!(SNAPSHOT_OVERLAY.load(std::sync::atomic::Ordering::Relaxed));
        assert!(!apply_initial_cross_check(InitialCrossCheck::Mismatch));
        assert!(!SNAPSHOT_OVERLAY.load(std::sync::atomic::Ordering::Relaxed));
        assert!(!utxo_commitment_serving_allowed());
        UTXO_COMMITMENT_SERVING.store(true, std::sync::atomic::Ordering::Relaxed);
        SNAPSHOT_OVERLAY.store(false, std::sync::atomic::Ordering::Relaxed);
    }

    fn bip30_live_coin_fixture() -> (tempfile::TempDir, crate::storage::Storage, Block, [u8; 32]) {
        let dir = tempfile::tempdir().unwrap();
        let storage = crate::storage::Storage::new(dir.path()).unwrap();
        let duplicate = Transaction {
            version: 1,
            inputs: vec![blvm_protocol::TransactionInput {
                prevout: blvm_protocol::OutPoint {
                    hash: [0x55; 32],
                    index: 0,
                },
                script_sig: vec![],
                sequence: 0xffff_ffff,
            }]
            .into(),
            outputs: vec![blvm_protocol::TransactionOutput {
                value: 900,
                script_pubkey: vec![0x51].into(),
            }]
            .into(),
            lock_time: 0,
        };
        // The helper keys off the created txid, so pin the live coin to that id.
        let created = blvm_protocol::block::calculate_tx_id(&duplicate);
        storage
            .utxos()
            .add_utxo(
                &blvm_protocol::OutPoint {
                    hash: created,
                    index: 0,
                },
                &blvm_protocol::UTXO {
                    value: 1_000,
                    script_pubkey: vec![0x51].into(),
                    height: 1,
                    is_coinbase: false,
                },
            )
            .unwrap();
        let block = Block {
            header: BlockHeader {
                version: 1,
                prev_block_hash: [0u8; 32],
                merkle_root: [1u8; 32],
                timestamp: 1_231_006_505,
                bits: 0x1d00ffff,
                nonce: 0,
            },
            transactions: vec![duplicate].into(),
        };
        (dir, storage, block, created)
    }

    #[test]
    fn bip30_prefix_reports_a_live_duplicate_on_regtest() {
        let (_dir, storage, block, _) = bip30_live_coin_fixture();
        let protocol =
            blvm_protocol::BitcoinProtocolEngine::new(blvm_protocol::ProtocolVersion::Regtest)
                .unwrap();
        assert!(
            bip30_created_txid_is_live_after_prefix(
                &storage,
                &protocol,
                &block,
                1,
                &std::collections::HashSet::new(),
                &std::collections::HashSet::new(),
            )
            .unwrap()
        );
    }

    #[test]
    fn bip30_prefix_skips_lookup_after_the_known_mainnet_bip34_block() {
        let (_dir, storage, block, _) = bip30_live_coin_fixture();
        let bip34_hash = [
            0xb8, 0x08, 0x08, 0x9c, 0x75, 0x6a, 0xdd, 0x15, 0x91, 0xb1, 0xd1, 0x7b, 0xab, 0x44,
            0xbb, 0xa3, 0xfe, 0xd9, 0xe0, 0x2f, 0x94, 0x2a, 0xb4, 0x89, 0x4b, 0x02, 0x00, 0x00,
            0x00, 0x00, 0x00, 0x00,
        ];
        storage
            .blocks()
            .store_height(
                blvm_protocol::constants::BIP34_ACTIVATION_MAINNET,
                &bip34_hash,
            )
            .unwrap();
        let protocol =
            blvm_protocol::BitcoinProtocolEngine::new(blvm_protocol::ProtocolVersion::BitcoinV1)
                .unwrap();
        let skip_height = blvm_protocol::constants::BIP34_ACTIVATION_MAINNET + 1;
        assert!(
            !bip30_created_txid_is_live_after_prefix(
                &storage,
                &protocol,
                &block,
                skip_height,
                &std::collections::HashSet::new(),
                &std::collections::HashSet::new(),
            )
            .unwrap(),
            "mainnet lookup is skippable after the known BIP34 block"
        );
        assert!(
            bip30_created_txid_is_live_after_prefix(
                &storage,
                &protocol,
                &block,
                blvm_protocol::bip_validation::BIP34_IMPLIES_BIP30_LIMIT,
                &std::collections::HashSet::new(),
                &std::collections::HashSet::new(),
            )
            .unwrap(),
            "lookup is mandatory again at BIP34_IMPLIES_BIP30_LIMIT"
        );
    }

    #[test]
    fn bip34_activation_hash_matches_blockstore_reads_the_stored_activation_hash() {
        let dir = tempfile::tempdir().unwrap();
        let storage = crate::storage::Storage::new(dir.path()).unwrap();
        let known = [
            0xb8, 0x08, 0x08, 0x9c, 0x75, 0x6a, 0xdd, 0x15, 0x91, 0xb1, 0xd1, 0x7b, 0xab, 0x44,
            0xbb, 0xa3, 0xfe, 0xd9, 0xe0, 0x2f, 0x94, 0x2a, 0xb4, 0x89, 0x4b, 0x02, 0x00, 0x00,
            0x00, 0x00, 0x00, 0x00,
        ];
        assert!(!bip34_activation_hash_matches_blockstore(
            storage.blocks().as_ref(),
            blvm_protocol::types::Network::Mainnet,
        ));
        storage
            .blocks()
            .store_height(blvm_protocol::constants::BIP34_ACTIVATION_MAINNET, &known)
            .unwrap();
        assert!(bip34_activation_hash_matches_blockstore(
            storage.blocks().as_ref(),
            blvm_protocol::types::Network::Mainnet,
        ));
    }

    #[test]
    fn bip34_activation_hash_matches_only_the_known_mainnet_block() {
        let known = [
            0xb8, 0x08, 0x08, 0x9c, 0x75, 0x6a, 0xdd, 0x15, 0x91, 0xb1, 0xd1, 0x7b, 0xab, 0x44,
            0xbb, 0xa3, 0xfe, 0xd9, 0xe0, 0x2f, 0x94, 0x2a, 0xb4, 0x89, 0x4b, 0x02, 0x00, 0x00,
            0x00, 0x00, 0x00, 0x00,
        ];
        assert!(bip34_activation_hash_matches(
            blvm_protocol::types::Network::Mainnet,
            |height| {
                (height == blvm_protocol::constants::BIP34_ACTIVATION_MAINNET).then_some(known)
            },
        ));
        assert!(!bip34_activation_hash_matches(
            blvm_protocol::types::Network::Mainnet,
            |_| Some([0x11; 32]),
        ));
        assert!(!bip34_activation_hash_matches(
            blvm_protocol::types::Network::Regtest,
            |_| Some(known),
        ));
    }

    #[test]
    fn bip30_prefix_treats_a_fork_created_txid_as_live_only_while_an_output_remains() {
        let (_dir, storage, block, created) = bip30_live_coin_fixture();
        let protocol =
            blvm_protocol::BitcoinProtocolEngine::new(blvm_protocol::ProtocolVersion::Regtest)
                .unwrap();
        let mut fork_created = std::collections::HashSet::new();
        fork_created.insert((created, 0));
        assert!(
            bip30_created_txid_is_live_after_prefix(
                &storage,
                &protocol,
                &block,
                1,
                &std::collections::HashSet::new(),
                &fork_created,
            )
            .unwrap()
        );
        fork_created.remove(&(created, 0));
        let mut fork_spent = std::collections::HashSet::new();
        fork_spent.insert((created, 0));
        assert!(
            !bip30_created_txid_is_live_after_prefix(
                &storage,
                &protocol,
                &block,
                1,
                &fork_spent,
                &fork_created,
            )
            .unwrap(),
            "a fork-created txid is reusable after every output is spent"
        );
    }
}
