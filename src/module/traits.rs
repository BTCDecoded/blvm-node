//! Module system traits and interfaces
//!
//! Defines the core traits that modules and the node use to communicate.

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::Arc;
use thiserror::Error;

use crate::module::ipc::protocol::{EventPayload, ModuleMessage};
use crate::{Block, BlockHeader, Hash, Transaction};

/// Module lifecycle state
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ModuleState {
    /// Module is stopped/not running
    Stopped,
    /// Module is initializing
    Initializing,
    /// Module is running normally
    Running,
    /// Module is stopping
    Stopping,
    /// Module has crashed or errored
    Error(String),
}

/// Module metadata describing module identity and capabilities
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModuleMetadata {
    /// Module name (unique identifier)
    pub name: String,
    /// Module version (semantic versioning)
    pub version: String,
    /// Human-readable description
    pub description: String,
    /// Module author
    pub author: String,
    /// Capabilities this module declares it can use
    pub capabilities: Vec<String>,
    /// Core JSON-RPC methods this module intends to override at runtime.
    /// Validated against `OVERRIDABLE_CORE_RPC_METHODS` at load time.
    #[serde(default)]
    pub rpc_overrides: Vec<String>,
    /// Required dependencies (module names with versions)
    /// Hard dependencies - module cannot load without them
    pub dependencies: HashMap<String, String>,
    /// Optional dependencies (module names with versions)
    /// Soft dependencies - module can work without them
    pub optional_dependencies: HashMap<String, String>,
    /// Module entry point (binary name or path)
    pub entry_point: String,
    /// `0` is the published-binary sandbox. `2` is Unix-only. Omitted manifests are `0`.
    #[serde(default)]
    pub ipc_protocol: u32,
}

/// Module information for discovery
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModuleInfo {
    /// Module ID (unique identifier, format: {module_name}_{uuid})
    pub module_id: String,
    /// Module name (from metadata)
    pub module_name: String,
    /// Module version
    pub version: String,
    /// Module capabilities
    pub capabilities: Vec<String>,
    /// Module status
    pub status: ModuleState,
    /// API version (for compatibility checking)
    pub api_version: u32,
}

/// Module trait that all modules must implement
///
/// This trait is implemented by module binaries (separate processes),
/// not directly by Rust code in the node. The IPC layer translates
/// between this trait interface and the actual module process.
#[async_trait]
pub trait Module: Send + Sync {
    /// Initialize the module with given context
    ///
    /// Called when module is first loaded. Module should validate
    /// configuration and prepare for operation.
    async fn init(&mut self, context: ModuleContext) -> Result<(), ModuleError>;

    /// Start the module
    ///
    /// Module should begin its main processing loop here.
    async fn start(&mut self) -> Result<(), ModuleError>;

    /// Stop the module (graceful shutdown)
    ///
    /// Module should clean up resources and stop processing.
    async fn stop(&mut self) -> Result<(), ModuleError>;

    /// Shutdown the module (forced shutdown)
    ///
    /// Called when node is shutting down or module is being removed.
    /// Module must terminate immediately.
    async fn shutdown(&mut self) -> Result<(), ModuleError>;

    /// Get module metadata
    fn metadata(&self) -> &ModuleMetadata;

    /// Get current module state
    fn state(&self) -> ModuleState;
}

/// Context provided to modules for communication with node
///
/// This is the interface modules use to communicate with the base node.
/// All communication goes through IPC, so this is essentially a handle
/// to the IPC connection.
#[derive(Debug, Clone)]
pub struct ModuleContext {
    /// Module ID (unique identifier for this module instance)
    pub module_id: String,
    /// IPC socket path (Unix domain socket path for communication)
    pub socket_path: String,
    /// Module data directory (where module can store its state)
    pub data_dir: String,
    /// Module configuration (key-value pairs from config file)
    pub config: HashMap<String, String>,
}

impl ModuleContext {
    /// Create a new module context
    pub fn new(
        module_id: String,
        socket_path: String,
        data_dir: String,
        config: HashMap<String, String>,
    ) -> Self {
        Self {
            module_id,
            socket_path,
            data_dir,
            config,
        }
    }

    /// Get a configuration value
    pub fn get_config(&self, key: &str) -> Option<&String> {
        self.config.get(key)
    }

    /// Get a configuration value with default
    pub fn get_config_or(&self, key: &str, default: &str) -> String {
        self.config
            .get(key)
            .map(|s| s.as_str())
            .unwrap_or(default)
            .to_string()
    }
}

/// Node API trait - interface for modules to query node state
///
/// This trait defines what APIs modules can call on the node.
/// Implemented by the node side, used by modules through IPC.
#[async_trait]
pub trait NodeAPI: Send + Sync {
    /// Get a block by hash
    async fn get_block(&self, hash: &Hash) -> Result<Option<Block>, ModuleError>;

    /// Get a block header by hash
    async fn get_block_header(&self, hash: &Hash) -> Result<Option<BlockHeader>, ModuleError>;

    /// Get a transaction by hash
    async fn get_transaction(&self, hash: &Hash) -> Result<Option<Transaction>, ModuleError>;

    /// Check if a transaction exists
    async fn has_transaction(&self, hash: &Hash) -> Result<bool, ModuleError>;

    /// Get current chain tip (highest block hash)
    async fn get_chain_tip(&self) -> Result<Hash, ModuleError>;

    /// Get current block height
    async fn get_block_height(&self) -> Result<u64, ModuleError>;

    /// Block location of a confirmed transaction from the tx index.
    ///
    /// `None` when the txid is not in the index. Confirmations are
    /// `get_block_height() - block_height + 1` in the caller.
    async fn get_tx_metadata(&self, _txid: &Hash) -> Result<Option<TxBlockMetadata>, ModuleError> {
        Ok(None)
    }

    /// Positive mempool fee rates, summarized. Empty pool is zeros.
    /// This is a pool statistic, not a confirmation-target fee estimate.
    /// Callers that need an estimate use [`NodeAPI::get_fee_estimate`].
    async fn get_mempool_fee_rate_summary(&self) -> Result<MempoolFeeRateSummary, ModuleError> {
        Ok(MempoolFeeRateSummary::default())
    }

    /// Get UTXO by outpoint (read-only, cannot modify)
    async fn get_utxo(
        &self,
        outpoint: &crate::OutPoint,
    ) -> Result<Option<crate::UTXO>, ModuleError>;

    /// Subscribe to node events
    ///
    /// Returns a receiver that will receive event messages
    async fn subscribe_events(
        &self,
        event_types: Vec<EventType>,
    ) -> Result<tokio::sync::mpsc::Receiver<ModuleMessage>, ModuleError>;

    // === Mempool API Methods ===
    /// Get all transaction hashes in mempool
    async fn get_mempool_transactions(&self) -> Result<Vec<Hash>, ModuleError>;

    /// Get a transaction from mempool by hash
    async fn get_mempool_transaction(
        &self,
        tx_hash: &Hash,
    ) -> Result<Option<Transaction>, ModuleError>;

    /// Get mempool size information
    async fn get_mempool_size(&self) -> Result<MempoolSize, ModuleError>;

    // === Network API Methods ===
    /// Get network statistics
    async fn get_network_stats(&self) -> Result<NetworkStats, ModuleError>;

    /// Get list of connected peers
    async fn get_network_peers(&self) -> Result<Vec<PeerInfo>, ModuleError>;

    // === Chain API Methods ===
    /// Get chain information (tip, height, difficulty, etc.)
    async fn get_chain_info(&self) -> Result<ChainInfo, ModuleError>;

    /// CTV payment facts for this node: network, tip height, compiled `ctv`,
    /// fork-table activation, and the mempool relay floor.
    ///
    /// Default fails closed so a mock that does not implement the read cannot
    /// report CTV active.
    async fn get_ctv_payment_context(&self) -> Result<CtvPaymentContext, ModuleError> {
        Err(ModuleError::OperationError(
            "CTV payment context unavailable".to_string(),
        ))
    }

    /// Get block by height
    async fn get_block_by_height(&self, height: u64) -> Result<Option<Block>, ModuleError>;

    /// Block body plus per-transaction witnesses. Default `Ok(None)` so older mocks compile.
    /// The live node loads both from the block store.
    async fn get_block_and_witnesses(
        &self,
        _hash: &Hash,
    ) -> Result<Option<(Block, Vec<Vec<blvm_protocol::segwit::Witness>>)>, ModuleError> {
        Ok(None)
    }

    // === Lightning API Methods (for Lightning module) ===
    /// Get Lightning node connection info
    async fn get_lightning_node_url(&self) -> Result<Option<String>, ModuleError>;

    /// Get Lightning node information
    async fn get_lightning_info(&self) -> Result<Option<LightningInfo>, ModuleError>;

    // === Payment API Methods ===
    /// Get payment state by payment ID
    async fn get_payment_state(
        &self,
        payment_id: &str,
    ) -> Result<Option<PaymentState>, ModuleError>;

    // === Additional Mempool API Methods ===
    /// Check if a transaction is in the mempool
    async fn check_transaction_in_mempool(&self, tx_hash: &Hash) -> Result<bool, ModuleError>;

    /// Get fee estimate for target confirmation blocks
    /// Returns fee rate in satoshis per vbyte
    async fn get_fee_estimate(&self, target_blocks: u32) -> Result<u64, ModuleError>;

    // === Module RPC Endpoint Registration ===
    /// Register a JSON-RPC endpoint
    /// Method name must have module prefix (e.g., "lightning_*", "stratum_*")
    /// Cannot override core endpoints (whitelist enforced)
    async fn register_rpc_endpoint(
        &self,
        method: String,
        description: String,
    ) -> Result<(), ModuleError>;

    /// Unregister an RPC endpoint (on module shutdown)
    async fn unregister_rpc_endpoint(&self, method: &str) -> Result<(), ModuleError>;

    /// Override a core RPC method with a module handler.
    ///
    /// `method` must be listed in `OVERRIDABLE_CORE_RPC_METHODS`; otherwise the node rejects
    /// the request.  The description is informational (shown in `getrpcinfo`).
    async fn register_core_rpc_override(
        &self,
        method: String,
        description: String,
    ) -> Result<(), ModuleError>;

    /// Release a previously registered core RPC override.
    async fn unregister_core_rpc_override(&self, method: &str) -> Result<(), ModuleError>;

    // === Timers and Scheduled Tasks ===
    /// Register a periodic timer
    /// Returns a timer ID that can be used to cancel
    /// Callback is async and can call NodeAPI methods
    async fn register_timer(
        &self,
        interval_seconds: u64,
        callback: Arc<dyn crate::module::timers::manager::TimerCallback>,
    ) -> Result<crate::module::timers::manager::TimerId, ModuleError>;

    /// Cancel a registered timer
    async fn cancel_timer(
        &self,
        timer_id: crate::module::timers::manager::TimerId,
    ) -> Result<(), ModuleError>;

    /// Schedule a one-time task
    /// Callback is async and can call NodeAPI methods
    async fn schedule_task(
        &self,
        delay_seconds: u64,
        callback: Arc<dyn crate::module::timers::manager::TaskCallback>,
    ) -> Result<crate::module::timers::manager::TaskId, ModuleError>;

    /// Create a timer from a spec. The owner is the calling module.
    async fn timer_create(
        &self,
        _spec: crate::module::timers::types::TimerSpec,
        _mode: crate::module::timers::types::CreateMode,
    ) -> Result<crate::module::timers::types::TimerInfo, ModuleError> {
        Err(ModuleError::OperationError(
            "timer service is not available".to_string(),
        ))
    }

    /// Cancel one of the caller's timers. A foreign id is `NotFound`.
    async fn timer_cancel(
        &self,
        _target: crate::module::timers::types::TimerTarget,
    ) -> Result<(), ModuleError> {
        Err(ModuleError::OperationError(
            "timer service is not available".to_string(),
        ))
    }

    async fn timer_pause(
        &self,
        _target: crate::module::timers::types::TimerTarget,
    ) -> Result<(), ModuleError> {
        Err(ModuleError::OperationError(
            "timer service is not available".to_string(),
        ))
    }

    async fn timer_resume(
        &self,
        _target: crate::module::timers::types::TimerTarget,
    ) -> Result<(), ModuleError> {
        Err(ModuleError::OperationError(
            "timer service is not available".to_string(),
        ))
    }

    async fn timer_trigger(
        &self,
        _target: crate::module::timers::types::TimerTarget,
    ) -> Result<(), ModuleError> {
        Err(ModuleError::OperationError(
            "timer service is not available".to_string(),
        ))
    }

    async fn timer_get(
        &self,
        _target: crate::module::timers::types::TimerTarget,
    ) -> Result<crate::module::timers::types::TimerInfo, ModuleError> {
        Err(ModuleError::OperationError(
            "timer service is not available".to_string(),
        ))
    }

    async fn timer_list(
        &self,
    ) -> Result<Vec<crate::module::timers::types::TimerInfo>, ModuleError> {
        Err(ModuleError::OperationError(
            "timer service is not available".to_string(),
        ))
    }

    // === Metrics and Telemetry ===
    /// Report a metric to the node
    async fn report_metric(
        &self,
        metric: crate::module::metrics::manager::Metric,
    ) -> Result<(), ModuleError>;

    /// Get module metrics (for RPC/metrics endpoint)
    async fn get_module_metrics(
        &self,
        module_id: &str,
    ) -> Result<Vec<crate::module::metrics::manager::Metric>, ModuleError>;

    /// Get aggregated metrics from all modules
    async fn get_all_metrics(
        &self,
    ) -> Result<
        std::collections::HashMap<String, Vec<crate::module::metrics::manager::Metric>>,
        ModuleError,
    >;

    // === Filesystem API Methods ===
    /// Read a file from the module's data directory
    /// Path must be within the module's sandboxed data directory
    async fn read_file(&self, path: String) -> Result<Vec<u8>, ModuleError>;

    /// Write data to a file in the module's data directory
    /// Path must be within the module's sandboxed data directory
    async fn write_file(&self, path: String, data: Vec<u8>) -> Result<(), ModuleError>;

    /// Delete a file from the module's data directory
    async fn delete_file(&self, path: String) -> Result<(), ModuleError>;

    /// List directory contents
    async fn list_directory(&self, path: String) -> Result<Vec<String>, ModuleError>;

    /// Create a directory in the module's data directory
    async fn create_directory(&self, path: String) -> Result<(), ModuleError>;

    /// Get file metadata (size, type, timestamps)
    async fn get_file_metadata(
        &self,
        path: String,
    ) -> Result<crate::module::ipc::protocol::FileMetadata, ModuleError>;

    /// Initialize filesystem and storage access for a module
    /// Called when a module connects to set up per-module sandbox and storage
    async fn initialize_module(
        &self,
        module_id: String,
        module_data_dir: std::path::PathBuf,
        base_data_dir: std::path::PathBuf,
    ) -> Result<(), ModuleError>;

    // === Module Discovery API Methods ===
    /// Discover all available modules
    /// Returns list of module information for all loaded modules
    async fn discover_modules(&self) -> Result<Vec<ModuleInfo>, ModuleError>;

    /// Get information about a specific module
    /// Returns None if module is not loaded
    async fn get_module_info(&self, module_id: &str) -> Result<Option<ModuleInfo>, ModuleError>;

    /// Check if a module is available (loaded and running)
    async fn is_module_available(&self, module_id: &str) -> Result<bool, ModuleError>;

    // === Module Event Publishing ===
    /// Publish an event (modules can publish to other modules)
    /// Event will be delivered to all modules subscribed to the event type
    async fn publish_event(
        &self,
        event_type: EventType,
        payload: EventPayload,
    ) -> Result<(), ModuleError>;

    // === Module-to-Module Communication ===
    /// Call an API method on another module
    ///
    /// # Arguments
    /// * `target_module_id` - ID of the target module (or None to use method routing)
    /// * `method` - API method name
    /// * `params` - Serialized parameters (typically JSON)
    ///
    /// # Returns
    /// Serialized response data
    async fn call_module(
        &self,
        target_module_id: Option<&str>,
        method: &str,
        params: Vec<u8>,
    ) -> Result<Vec<u8>, ModuleError>;

    /// Register a module API for other modules to call
    ///
    /// # Arguments
    /// * `api` - The API implementation
    async fn register_module_api(
        &self,
        api: Arc<dyn crate::module::inter_module::api::ModuleAPI>,
    ) -> Result<(), ModuleError>;

    /// Unregister a module API
    async fn unregister_module_api(&self) -> Result<(), ModuleError>;

    /// Register a subprocess module API descriptor (methods forwarded over IPC).
    async fn register_subprocess_module_api(
        &self,
        module_id: &str,
        methods: Vec<String>,
        api_version: u32,
    ) -> Result<(), ModuleError> {
        let _ = (module_id, methods, api_version);
        Err(ModuleError::OperationError(
            "register_subprocess_module_api not supported".to_string(),
        ))
    }

    /// Unregister a subprocess module API when the module disconnects.
    async fn unregister_subprocess_module_api(&self, module_id: &str) -> Result<(), ModuleError> {
        let _ = module_id;
        Ok(())
    }

    // === Network Integration ===
    /// Send mesh packet to a module (for network layer integration)
    /// This allows the network layer to route mesh packets to the mesh module
    async fn send_mesh_packet_to_module(
        &self,
        module_id: &str,
        packet_data: Vec<u8>,
        peer_addr: String,
    ) -> Result<(), ModuleError>;

    /// Send mesh packet to a network peer
    /// This allows modules to send mesh packets to network peers
    async fn send_mesh_packet_to_peer(
        &self,
        peer_addr: String,
        packet_data: Vec<u8>,
    ) -> Result<(), ModuleError>;

    /// Send an **opaque payload** to a network peer (transport address string; see `send_to_peer` / `send_to_peer_by_transport`).
    ///
    /// Used by Stratum V2 (TLV on P2P) and any module that needs raw bytes to a `SocketAddr` or `tcp:`/`quinn:`/`iroh:` address.
    /// Dedicated miner TCP is owned by **`blvm-stratum-v2`**; this path is P2P and similar transports.
    async fn send_peer_transport_payload(
        &self,
        peer_addr: String,
        payload: Vec<u8>,
    ) -> Result<(), ModuleError>;

    // === Module Health & Monitoring ===
    /// Get health status of a module
    async fn get_module_health(
        &self,
        module_id: &str,
    ) -> Result<Option<crate::module::process::monitor::ModuleHealth>, ModuleError>;

    /// Get health status of all modules
    async fn get_all_module_health(
        &self,
    ) -> Result<Vec<(String, crate::module::process::monitor::ModuleHealth)>, ModuleError>;

    /// Report module health (for modules to self-report)
    async fn report_module_health(
        &self,
        health: crate::module::process::monitor::ModuleHealth,
    ) -> Result<(), ModuleError>;

    // === Mining API Methods ===
    /// Get block template (GBT equivalent)
    ///
    /// Returns a block template suitable for mining.
    /// Uses the same tested blvm-consensus mining function as RPC getblocktemplate.
    ///
    /// # Arguments
    /// * `rules` - Consensus rules to apply (e.g., ["segwit"])
    /// * `coinbase_script` - Optional coinbase script (for custom coinbase)
    /// * `coinbase_address` - Optional coinbase address (for custom coinbase)
    ///
    /// # Returns
    /// BlockTemplate with header, coinbase transaction, and selected transactions
    async fn get_block_template(
        &self,
        rules: Vec<String>,
        coinbase_script: Option<Vec<u8>>,
        coinbase_address: Option<String>,
    ) -> Result<blvm_protocol::mining::BlockTemplate, ModuleError>;

    /// Multi-output coinbase template (Commons Pool / Stage 3a).
    ///
    /// Default: not implemented so older mocks and published callers keep
    /// compiling. The live node fits subsidy+fees and appends BIP141.
    /// Does not bind a Bitcoin header (H8).
    async fn get_block_template_with_outputs(
        &self,
        _rules: Vec<String>,
        _coinbase_script: Option<Vec<u8>>,
        _coinbase_outputs: Vec<(i64, Vec<u8>)>,
    ) -> Result<blvm_protocol::mining::BlockTemplate, ModuleError> {
        Err(ModuleError::OperationError(
            "get_block_template_with_outputs is not implemented for this NodeAPI".to_string(),
        ))
    }

    /// Stage 3b: miner-declared mempool subset + Commons outputs.
    ///
    /// Default: not implemented so older mocks keep compiling.
    /// Empty `declared_txids` is coinbase-only. Stratum calls this and
    /// falls back to `get_block_template` if the mock/pin lacks it.
    async fn get_block_template_declared(
        &self,
        _rules: Vec<String>,
        _coinbase_script: Option<Vec<u8>>,
        _coinbase_outputs: Vec<(i64, Vec<u8>)>,
        _declared_txids: Vec<Hash>,
    ) -> Result<blvm_protocol::mining::BlockTemplate, ModuleError> {
        Err(ModuleError::OperationError(
            "get_block_template_declared is not implemented for this NodeAPI".to_string(),
        ))
    }

    /// Submit a parsed transaction to the node mempool (JD ProvideMissing).
    ///
    /// `Ok(true)` = added. `Ok(false)` = already in the mempool. Policy or
    /// consensus reject is `Err`. Default: not implemented so older mocks
    /// compile. Does not invent a second mempool.
    async fn submit_mempool_transaction(
        &self,
        _tx: Transaction,
        _witnesses: Option<Vec<blvm_protocol::Witness>>,
    ) -> Result<bool, ModuleError> {
        Err(ModuleError::OperationError(
            "submit_mempool_transaction is not implemented for this NodeAPI".to_string(),
        ))
    }

    /// Submit a solved block
    ///
    /// Submits a fully solved block to the network.
    /// The block must be valid and meet the difficulty target.
    ///
    /// # Arguments
    /// * `block` - The solved block to submit
    ///
    /// # Returns
    /// SubmitBlockResult indicating acceptance, rejection, or duplicate
    async fn submit_block(&self, block: Block) -> Result<SubmitBlockResult, ModuleError>;

    /// Queue **`bincode`‑serialized `Block`** bytes for processing on the same path as P2P
    /// `BlockReceived` / in‑process FIBRE (pending block queue → validation).
    ///
    /// Loadable modules (e.g. **`blvm-fibre`**) use this for UDP‑assembled blocks. Default:
    /// not supported (returns an error).
    async fn queue_received_block_bytes(&self, _block_bytes: Vec<u8>) -> Result<(), ModuleError> {
        Err(ModuleError::OperationError(
            "queue_received_block_bytes is not implemented for this NodeAPI".to_string(),
        ))
    }

    /// Advertise `NODE_FIBRE` (`1 << 26`) on this node's version message while the caller is loaded.
    /// Other bits are rejected. The node records the bit under the calling module's name.
    async fn set_advertised_service_bits(&self, _bits: u64) -> Result<(), ModuleError> {
        Err(ModuleError::OperationError(
            "set_advertised_service_bits is not implemented for this NodeAPI".to_string(),
        ))
    }

    /// Drop service bits previously set by `module_name`. Used on unload and crash.
    async fn clear_module_service_bits(&self, _module_name: &str) -> Result<(), ModuleError> {
        Ok(())
    }

    /// Merge block hashes into the node's denylist for serving full `block` messages on the network
    /// (e.g. `getdata`). Additive; callers may include selective-sync, policy/compliance, or tests.
    /// Peers receive `notfound` for these hashes instead of a full block.
    async fn merge_block_serve_denylist(&self, block_hashes: &[Hash]) -> Result<(), ModuleError>;

    /// Bounded snapshot of the block serve denylist (for status and debugging).
    async fn get_block_serve_denylist_snapshot(
        &self,
    ) -> Result<BlockServeDenylistSnapshot, ModuleError>;

    async fn clear_block_serve_denylist(&self) -> Result<(), ModuleError>;

    async fn replace_block_serve_denylist(&self, block_hashes: &[Hash]) -> Result<(), ModuleError>;

    /// Merge txids into the denylist for serving full `tx` on `getdata` (additive).
    async fn merge_tx_serve_denylist(&self, tx_hashes: &[Hash]) -> Result<(), ModuleError>;

    async fn get_tx_serve_denylist_snapshot(&self) -> Result<TxServeDenylistSnapshot, ModuleError>;

    async fn clear_tx_serve_denylist(&self) -> Result<(), ModuleError>;

    async fn replace_tx_serve_denylist(&self, tx_hashes: &[Hash]) -> Result<(), ModuleError>;

    /// Sync coordinator phase and progress (requires sync coordinator on the node API).
    async fn get_sync_status(&self) -> Result<SyncStatus, ModuleError>;

    /// Ban a peer by socket address string. `ban_duration_seconds: None` means permanent.
    async fn ban_peer(
        &self,
        peer_addr: &str,
        ban_duration_seconds: Option<u64>,
    ) -> Result<(), ModuleError>;

    /// When enabled, refuse all full-block `getdata` answers (operational maintenance).
    async fn set_block_serve_maintenance_mode(&self, enabled: bool) -> Result<(), ModuleError>;

    /// Replace this module's estimator names. Default keeps sibling `NodeAPI` impls compiling.
    async fn register_fee_estimators(
        &self,
        _module_id: &str,
        _specs: Vec<crate::module::ipc::protocol::FeeEstimatorSpecWire>,
    ) -> Result<crate::module::ipc::protocol::FeeEstimatorRegistrationWire, ModuleError> {
        Err(ModuleError::OperationError(
            "register_fee_estimators is not implemented for this NodeAPI".to_string(),
        ))
    }

    /// Push one external fee table. Returns the bumped generation.
    async fn submit_fee_table(
        &self,
        _module_id: &str,
        _table: crate::module::ipc::protocol::ExternalFeeTableWire,
    ) -> Result<u64, ModuleError> {
        Err(ModuleError::OperationError(
            "submit_fee_table is not implemented for this NodeAPI".to_string(),
        ))
    }

    /// Native fee columns. `view` is `combined`, `history`, or `mempool`.
    async fn get_fee_table(
        &self,
        _view: &str,
        _mode: &str,
        _targets: &[u32],
    ) -> Result<crate::module::ipc::protocol::NativeFeeTableWire, ModuleError> {
        Err(ModuleError::OperationError(
            "get_fee_table is not implemented for this NodeAPI".to_string(),
        ))
    }

    /// GET a URL through the node broker. Returns status and body.
    async fn http_get(
        &self,
        _url: &str,
        _accept: Option<&str>,
        _timeout_ms: u32,
    ) -> Result<(u16, Vec<u8>), ModuleError> {
        Err(ModuleError::OperationError(
            "http_get is not implemented for this NodeAPI".to_string(),
        ))
    }

    /// POST a body through the node broker. Returns status and body.
    async fn http_post(
        &self,
        _url: &str,
        _content_type: &str,
        _body: Vec<u8>,
        _authorization: Option<&str>,
        _timeout_ms: u32,
    ) -> Result<(u16, Vec<u8>), ModuleError> {
        Err(ModuleError::OperationError(
            "http_post is not implemented for this NodeAPI".to_string(),
        ))
    }

    /// Write unsolicited bytes onto a hosted stream connection owned by this module.
    async fn stream_send(&self, _conn_id: u64, _bytes: Vec<u8>) -> Result<(), ModuleError> {
        Err(ModuleError::OperationError(
            "stream_send is not implemented for this NodeAPI".to_string(),
        ))
    }
}

/// Event types that modules can subscribe to
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum EventType {
    // === Core Blockchain Events ===
    /// New block connected to chain
    NewBlock,
    /// New transaction in mempool
    NewTransaction,
    /// Block disconnected (chain reorg)
    BlockDisconnected,
    /// Chain reorganization occurred
    ChainReorg,

    // === Payment Events (for Lightning module) ===
    /// F5 reserved. Nothing publishes this. The slot keeps the bincode index.
    ReservedPaymentRequestCreated,
    /// F5 reserved. Nothing publishes this. The slot keeps the bincode index.
    ReservedPaymentSettled,
    /// F5 reserved. Nothing publishes this. The slot keeps the bincode index.
    ReservedPaymentFailed,
    /// F5 reserved. Nothing publishes this. The slot keeps the bincode index.
    ReservedPaymentVerified,
    /// F5 reserved. Nothing publishes this. The slot keeps the bincode index.
    ReservedPaymentRouteFound,
    /// F5 reserved. Nothing publishes this. The slot keeps the bincode index.
    ReservedPaymentRouteFailed,
    /// F5 reserved. Nothing publishes this. The slot keeps the bincode index.
    ReservedChannelOpened,
    /// F5 reserved. Nothing publishes this. The slot keeps the bincode index.
    ReservedChannelClosed,

    // === Mining Events (for Stratum V2 module) ===
    /// Block mined successfully
    BlockMined,
    /// Block template updated
    BlockTemplateUpdated,
    /// Mining difficulty changed
    MiningDifficultyChanged,
    /// F5 reserved. Nothing publishes this. The slot keeps the bincode index.
    ReservedMiningJobCreated,

    // === Mesh Networking Events ===
    /// Mesh packet received from network
    MeshPacketReceived,
    // === Stratum V2 Events ===
    /// Stratum V2 message received from network
    StratumV2MessageReceived,
    /// F5 reserved. Nothing publishes this. The slot keeps the bincode index.
    ReservedShareSubmitted,
    /// F5 reserved. Nothing publishes this. The slot keeps the bincode index.
    ReservedMergeMiningReward,
    /// F5 reserved. Nothing publishes this. The slot keeps the bincode index.
    ReservedMiningPoolConnected,
    /// F5 reserved. Nothing publishes this. The slot keeps the bincode index.
    ReservedMiningPoolDisconnected,

    // === Governance Events (for Governance module) ===
    /// F5 reserved. Nothing publishes this. The slot keeps the bincode index.
    ReservedGovernanceProposalCreated,
    /// F5 reserved. Nothing publishes this. The slot keeps the bincode index.
    ReservedGovernanceProposalVoted,
    /// F5 reserved. Nothing publishes this. The slot keeps the bincode index.
    ReservedGovernanceProposalMerged,
    /// F5 reserved. Nothing publishes this. The slot keeps the bincode index.
    ReservedWebhookSent,
    /// F5 reserved. Nothing publishes this. The slot keeps the bincode index.
    ReservedWebhookFailed,
    /// F5 reserved. Nothing publishes this. The slot keeps the bincode index.
    ReservedGovernanceForkDetected,

    // === Network Events (for Mesh module) ===
    /// Peer connected
    PeerConnected,
    /// Peer disconnected
    PeerDisconnected,
    /// Peer banned
    PeerBanned,
    /// Peer unbanned
    PeerUnbanned,
    /// Network message received
    MessageReceived,
    /// Network message sent
    MessageSent,
    /// F5 reserved. Nothing publishes this. The slot keeps the bincode index.
    ReservedBroadcastStarted,
    /// F5 reserved. Nothing publishes this. The slot keeps the bincode index.
    ReservedBroadcastCompleted,
    /// F5 reserved. Nothing publishes this. The slot keeps the bincode index.
    ReservedRouteDiscovered,
    /// F5 reserved. Nothing publishes this. The slot keeps the bincode index.
    ReservedRouteFailed,
    /// F5 reserved. Nothing publishes this. The slot keeps the bincode index.
    ReservedConnectionAttempt,
    /// F5 reserved. Nothing publishes this. The slot keeps the bincode index.
    ReservedAddressDiscovered,
    /// F5 reserved. Nothing publishes this. The slot keeps the bincode index.
    ReservedAddressExpired,
    /// F5 reserved. Nothing publishes this. The slot keeps the bincode index.
    ReservedNetworkPartition,
    /// F5 reserved. Nothing publishes this. The slot keeps the bincode index.
    ReservedNetworkReconnected,
    /// F5 reserved. Nothing publishes this. The slot keeps the bincode index.
    ReservedDoSAttackDetected,
    /// F5 reserved. Nothing publishes this. The slot keeps the bincode index.
    ReservedRateLimitExceeded,

    // === Consensus Events ===
    /// Block validation started
    BlockValidationStarted,
    /// Block validation completed (success/failure)
    BlockValidationCompleted,
    /// F5 reserved. Nothing publishes this. The slot keeps the bincode index.
    ReservedScriptVerificationStarted,
    /// F5 reserved. Nothing publishes this. The slot keeps the bincode index.
    ReservedScriptVerificationCompleted,
    /// F5 reserved. Nothing publishes this. The slot keeps the bincode index.
    ReservedUTXOValidationStarted,
    /// F5 reserved. Nothing publishes this. The slot keeps the bincode index.
    ReservedUTXOValidationCompleted,
    /// Network difficulty adjusted
    DifficultyAdjusted,
    /// F5 reserved. Nothing publishes this. The slot keeps the bincode index.
    ReservedSoftForkActivated,
    /// F5 reserved. Nothing publishes this. The slot keeps the bincode index.
    ReservedSoftForkLockedIn,
    /// F5 reserved. Nothing publishes this. The slot keeps the bincode index.
    ReservedConsensusRuleViolation,

    // === Sync Events ===
    /// Headers sync started
    HeadersSyncStarted,
    /// Headers sync progress update
    HeadersSyncProgress,
    /// Headers sync completed
    HeadersSyncCompleted,
    /// Block sync started (IBD)
    BlockSyncStarted,
    /// Block sync progress update
    BlockSyncProgress,
    /// Block sync completed
    BlockSyncCompleted,
    /// Sync state changed (Initial → Headers → Blocks → Synced)
    SyncStateChanged,

    // === Mempool Events ===
    /// Transaction added to mempool
    MempoolTransactionAdded,
    /// Transaction removed from mempool
    MempoolTransactionRemoved,
    /// Mempool size threshold exceeded
    MempoolThresholdExceeded,
    /// Fee rate changed (derived from mempool)
    FeeRateChanged,
    /// Mempool cleared
    MempoolCleared,

    // === Storage Events ===
    /// F5 reserved. Nothing publishes this. The slot keeps the bincode index.
    ReservedStorageRead,
    /// F5 reserved. Nothing publishes this. The slot keeps the bincode index.
    ReservedStorageWrite,
    /// F5 reserved. Nothing publishes this. The slot keeps the bincode index.
    ReservedStorageQuery,
    /// F5 reserved. Nothing publishes this. The slot keeps the bincode index.
    ReservedDatabaseBackupStarted,
    /// F5 reserved. Nothing publishes this. The slot keeps the bincode index.
    ReservedDatabaseBackupCompleted,

    // === Module Lifecycle Events ===
    /// Module loaded successfully
    ModuleLoaded,
    /// Module unloaded
    ModuleUnloaded,
    /// Module reloaded
    ModuleReloaded,
    /// F5 reserved. Nothing publishes this. The slot keeps the bincode index.
    ReservedModuleStarted,
    /// F5 reserved. Nothing publishes this. The slot keeps the bincode index.
    ReservedModuleStopped,
    /// Module crashed
    ModuleCrashed,
    /// Module health status changed
    ModuleHealthChanged,
    /// Module state changed
    ModuleStateChanged,

    // === Configuration Events ===
    /// Node configuration loaded/changed
    /// Modules can subscribe to this to react to config changes
    ConfigLoaded,

    // === Node Lifecycle Events ===
    /// Node is shutting down (modules should clean up gracefully)
    NodeShutdown,
    /// Node shutdown completed
    NodeShutdownCompleted,
    /// Node startup completed (all components initialized)
    NodeStartupCompleted,

    // === Maintenance Events ===
    /// F5 reserved. Nothing publishes this. The slot keeps the bincode index.
    ReservedMaintenanceStarted,
    /// F5 reserved. Nothing publishes this. The slot keeps the bincode index.
    ReservedMaintenanceCompleted,
    /// Data maintenance requested (unified cleanup/flush event)
    /// Modules should clean up old data and/or flush pending writes
    /// Urgency level indicates how urgent the operation is
    DataMaintenance,
    /// Health check performed (modules can report their health)
    HealthCheck,

    // === Resource Management Events ===
    /// Disk space is low (modules should clean up data)
    DiskSpaceLow,
    /// F5 reserved. Nothing publishes this. The slot keeps the bincode index.
    ReservedResourceLimitWarning,

    // === Dandelion++ Events ===
    /// F5 reserved. Nothing publishes this. The slot keeps the bincode index.
    ReservedDandelionStemStarted,
    /// F5 reserved. Nothing publishes this. The slot keeps the bincode index.
    ReservedDandelionStemAdvanced,
    /// F5 reserved. Nothing publishes this. The slot keeps the bincode index.
    ReservedDandelionFluffed,
    /// F5 reserved. Nothing publishes this. The slot keeps the bincode index.
    ReservedDandelionStemPathExpired,

    // === Compact Blocks Events ===
    /// F5 reserved. Nothing publishes this. The slot keeps the bincode index.
    ReservedCompactBlockReceived,
    /// F5 reserved. Nothing publishes this. The slot keeps the bincode index.
    ReservedBlockReconstructionStarted,
    /// F5 reserved. Nothing publishes this. The slot keeps the bincode index.
    ReservedBlockReconstructionCompleted,

    // === FIBRE Events ===
    /// F5 reserved. Nothing publishes this. The slot keeps the bincode index.
    ReservedFibreBlockEncoded,
    /// F5 reserved. Nothing publishes this. The slot keeps the bincode index.
    ReservedFibreBlockSent,
    /// P2P peer gained a companion UDP endpoint (NODE_FIBRE after handshake; modules e.g. blvm-fibre)
    CompanionUdpPeerRegistered,
    /// Companion UDP peer removed (disconnect; peer had NODE_FIBRE)
    CompanionUdpPeerUnregistered,

    // === Package Relay Events ===
    /// F5 reserved. Nothing publishes this. The slot keeps the bincode index.
    ReservedPackageReceived,
    /// F5 reserved. Nothing publishes this. The slot keeps the bincode index.
    ReservedPackageRejected,

    // === UTXO Commitments Events ===
    /// F5 reserved. Nothing publishes this. The slot keeps the bincode index.
    ReservedUtxoCommitmentReceived,
    /// F5 reserved. Nothing publishes this. The slot keeps the bincode index.
    ReservedUtxoCommitmentVerified,

    // === Ban List Sharing Events ===
    /// Ban list shared with peer
    BanListShared,
    /// Ban list received from peer
    BanListReceived,

    // === Extended module / mining events ===
    /// F5 reserved. Nothing publishes this. The slot keeps the bincode index.
    ReservedSelectiveSyncPolicyApplied,
    /// F5 reserved. Nothing publishes this. The slot keeps the bincode index.
    ReservedActionExecuted,
    /// F5 reserved. Nothing publishes this. The slot keeps the bincode index.
    ReservedModulePurchaseCompleted,
    /// F5 reserved. Nothing publishes this. The slot keeps the bincode index.
    ReservedStratumClientConnected,
    /// F5 reserved. Nothing publishes this. The slot keeps the bincode index.
    ReservedStratumClientDisconnected,
    /// F5 reserved. Nothing publishes this. The slot keeps the bincode index.
    ReservedIBDBlockFiltered,

    // === Module Registry Events ===
    /// Module discovered
    ModuleDiscovered,
    /// Module installed
    ModuleInstalled,
    /// Module updated
    ModuleUpdated,
    /// Module removed
    ModuleRemoved,
    /// Inbound BIP70 bytes on the node peer socket. Subscribers only.
    PeerPayment,
    /// A module-published event. The node stamps `source_module`. Modules cannot publish any other type.
    ModuleEvent,
    /// First native fee table for a tip. Appended so `ModuleEvent` stays at index 118.
    FeeTableReady,
}

/// Module system errors
#[derive(Debug, Error)]
pub enum ModuleError {
    #[error("IPC communication error: {0}")]
    IpcError(String),

    #[error("Module initialization failed: {0}")]
    InitializationError(String),

    #[error("Module operation failed: {0}")]
    OperationError(String),

    #[error("Permission denied: {0}")]
    PermissionDenied(String),

    #[error("Module not found: {0}")]
    ModuleNotFound(String),

    #[error("Module dependency missing: {0}")]
    DependencyMissing(String),

    #[error("Invalid module manifest: {0}")]
    InvalidManifest(String),

    #[error("Module version incompatible: {0}")]
    VersionIncompatible(String),

    #[error("Module crashed: {0}")]
    ModuleCrashed(String),

    #[error("Serialization error: {0}")]
    SerializationError(String),

    #[error("Rate limit exceeded: {0}")]
    RateLimitExceeded(String),

    #[error("Timeout waiting for module response")]
    Timeout,

    #[error("Resource limit exceeded: {0}")]
    ResourceLimitExceeded(String),

    #[error("Cryptographic error: {0}")]
    CryptoError(String),

    // Module extension errors (CLI, RPC, migration, config handlers)
    #[error("Config error: {0}")]
    Config(String),

    #[error("RPC error: {0}")]
    Rpc(String),

    #[error("Migration error: {0}")]
    Migration(String),

    #[error("CLI error: {0}")]
    Cli(String),

    #[error("{0}")]
    Other(String),
}

impl From<serde_json::Error> for ModuleError {
    fn from(e: serde_json::Error) -> Self {
        ModuleError::SerializationError(e.to_string())
    }
}

impl From<bincode::Error> for ModuleError {
    fn from(e: bincode::Error) -> Self {
        ModuleError::SerializationError(e.to_string())
    }
}

impl From<anyhow::Error> for ModuleError {
    fn from(e: anyhow::Error) -> Self {
        ModuleError::OperationError(e.to_string())
    }
}

impl ModuleError {
    /// Wrap an error with a context message. Use instead of
    /// `ModuleError::OperationError(format!("{msg}: {e}"))` for consistent formatting.
    pub fn op_err<E: std::fmt::Display>(msg: &str, e: E) -> Self {
        ModuleError::OperationError(format!("{msg}: {e}"))
    }
}

impl From<String> for ModuleError {
    fn from(s: String) -> Self {
        ModuleError::Other(s)
    }
}

impl From<&str> for ModuleError {
    fn from(s: &str) -> Self {
        ModuleError::Other(s.to_string())
    }
}

/// Module API error message constants. Use these with `ModuleError::OperationError(s.into())`
/// or `.to_string()` so wording stays consistent and i18n-friendly.
pub mod module_error_msg {
    pub const CHAIN_NOT_INITIALIZED: &str = "Chain not initialized";
    pub const CHAIN_NOT_YET_INITIALIZED: &str = "Chain not yet initialized";
    pub const EVENT_MANAGER_NOT_AVAILABLE: &str = "Event manager not available";
    pub const IPC_SERVER_NOT_AVAILABLE: &str = "IPC server not available";
    pub const MEMPOOL_MANAGER_NOT_AVAILABLE: &str = "Mempool manager not available";
    pub const METRICS_MANAGER_NOT_AVAILABLE: &str = "Metrics manager not available";
    pub const MODULE_API_REGISTRY_NOT_AVAILABLE: &str = "Module API registry not available";
    pub const MODULE_ID_NOT_SET: &str = "Module ID not set";
    pub const MODULE_ID_NOT_SET_FOR_METRICS: &str = "Module ID not set for metrics reporting";
    pub const MODULE_ID_NOT_SET_FOR_TASK: &str = "Module ID not set for task scheduling";
    pub const MODULE_ID_NOT_SET_FOR_TIMER: &str = "Module ID not set for timer registration";
    pub const MODULE_MANAGER_NOT_AVAILABLE: &str = "Module manager not available";
    pub const MODULE_REGISTRY_NOT_AVAILABLE: &str = "Module registry not available";
    pub const MODULE_ROUTER_NOT_AVAILABLE: &str = "Module router not available";
    pub const NETWORK_MANAGER_NOT_AVAILABLE: &str = "Network manager not available";
    pub const NO_CHAIN_TIP: &str = "No chain tip";
    pub const PAYMENT_STATE_MACHINE_NOT_AVAILABLE: &str = "Payment state machine not available";
    pub const RPC_SERVER_NOT_AVAILABLE: &str = "RPC server not available";
    pub const TIMER_MANAGER_NOT_AVAILABLE: &str = "Timer manager not available";

    // IPC / invocation
    pub const INVOCATION_RESPONSE_CHANNEL_CLOSED: &str = "Invocation response channel closed";
    pub const MODULE_CONNECTION_CLOSED: &str = "Module connection closed";
    pub const MODULE_DID_NOT_RESPOND_CLI_60S: &str =
        "Module did not respond to CLI invocation within 60 seconds";
    pub const MODULE_DID_NOT_RESPOND_RPC_60S: &str =
        "Module did not respond to RPC invocation within 60 seconds";
    pub const MODULE_RETURNED_SUCCESS_BUT_NO_PAYLOAD: &str =
        "Module returned success but no payload";
    pub const MODULE_RETURNED_WRONG_PAYLOAD_TYPE_RPC: &str =
        "Module returned wrong payload type for RPC";
    pub const NO_MODULE_WITH_CLI_NAME_LOADED: &str = "No module with CLI name '{}' is loaded";
    pub const TASK_SCHEDULING_REQUIRES_CALLBACK_IPC: &str = "Task scheduling requires callback which cannot be serialized over IPC. Use module-side task management.";
    pub const TIMER_CANCELLATION_NOT_SUPPORTED_IPC: &str =
        "Timer cancellation not supported over IPC. Use module-side timer management.";
    pub const TIMER_REGISTRATION_REQUIRES_CALLBACK_IPC: &str = "Timer registration requires callback which cannot be serialized over IPC. Use module-side timer management.";

    // Registry / module fetch
    pub const BINARY_HASH_MUST_BE_32_BYTES: &str = "Binary hash must be 32 bytes";
    pub const EXPECTED_MODULE_MESSAGE: &str = "Expected Module message";
    pub const HASH_MUST_BE_32_BYTES: &str = "Hash must be 32 bytes";
    pub const IROH_TRANSPORT_NOT_SUPPORTED_MODULE_FETCHING: &str =
        "Iroh transport not yet supported for module fetching";
    pub const MANIFEST_HASH_MUST_BE_32_BYTES: &str = "Manifest hash must be 32 bytes";
    pub const MISSING_BINARY_HASH_FIELD: &str = "Missing 'binary_hash' field";
    pub const MISSING_HASH_FIELD: &str = "Missing 'hash' field";
    pub const MISSING_MANIFEST_FIELD: &str = "Missing 'manifest' field";
    pub const MISSING_MANIFEST_HASH_FIELD: &str = "Missing 'manifest_hash' field";
    pub const MISSING_NAME_FIELD: &str = "Missing 'name' field";
    pub const MISSING_VERSION_FIELD: &str = "Missing 'version' field";
    pub const NETWORK_MANAGER_NOT_SET_P2P_FETCHING: &str =
        "Network manager not set for P2P fetching";
    pub const REQUEST_ID_MISMATCH: &str = "Request ID mismatch";
    pub const RESPONSE_CHANNEL_CLOSED: &str = "Response channel closed";
}

// === API Response Types ===

/// Mempool size information
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MempoolSize {
    /// Number of transactions in mempool
    pub transaction_count: usize,
    /// Total size in bytes
    pub size_bytes: usize,
    /// Total fee in sats
    pub total_fee_sats: u64,
}

/// Network statistics
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NetworkStats {
    /// Number of connected peers
    pub peer_count: usize,
    /// Network hash rate (hashes per second)
    pub hash_rate: f64,
    /// Bytes sent
    pub bytes_sent: u64,
    /// Bytes received
    pub bytes_received: u64,
}

/// Peer information
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PeerInfo {
    /// Peer address
    pub addr: String,
    /// Transport type
    pub transport_type: String,
    /// Services flags
    pub services: u64,
    /// Protocol version
    pub version: u32,
    /// Connected since (timestamp)
    pub connected_since: u64,
}

/// Chain information
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChainInfo {
    /// Current chain tip hash
    pub tip_hash: Hash,
    /// Current block height
    pub height: u64,
    /// Current difficulty, the same float `getdifficulty` returns.
    pub difficulty: f64,
    /// Chain work
    pub chain_work: u64,
    /// Is synced
    pub is_synced: bool,
}

/// Node facts a payment module needs before it issues or verifies a CTV covenant.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CtvPaymentContext {
    /// Consensus network name: `mainnet`, `testnet`, `testnet4`, `regtest`, or `signet`.
    pub network: String,
    /// Current tip height.
    pub height: u64,
    /// This binary was built with `ctv`.
    pub ctv_compiled: bool,
    /// `ctv_compiled` and the fork table says CTV is active at `height`.
    pub ctv_active: bool,
    /// Mempool min relay fee in sat/kvB. An unset policy uses `100`.
    pub min_relay_fee_sat_per_kvb: u64,
}

/// IPC `CallModule` method that returns bincode [`CtvPaymentContext`].
///
/// Published module binaries bake `RequestPayload` discriminants, so this read
/// stays on the existing `CallModule` request. Permission is `read_chain_state`.
pub const CTV_PAYMENT_CONTEXT_METHOD: &str = "node.get_ctv_payment_context";

/// Bounded snapshot of block hashes on the full-block serve denylist.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlockServeDenylistSnapshot {
    pub total_count: u64,
    /// True when `hashes` is shorter than `total_count` due to the snapshot cap.
    pub truncated: bool,
    pub hashes: Vec<Hash>,
}

/// Bounded snapshot of txids on the full-transaction serve denylist.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TxServeDenylistSnapshot {
    pub total_count: u64,
    pub truncated: bool,
    pub hashes: Vec<Hash>,
}

/// Sync coordinator view for modules (mirrors internal [`crate::node::sync::SyncState`] labels).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SyncStatus {
    pub phase: String,
    pub progress: f64,
    pub is_synced: bool,
    pub error_message: Option<String>,
}

/// Maximum hashes returned in one denylist snapshot over IPC (each hash is 32 bytes).
pub const SERVE_DENYLIST_SNAPSHOT_MAX_HASHES: usize = 4096;

/// Lightning node information
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LightningInfo {
    /// Lightning node URL
    pub node_url: String,
    /// Node public key
    pub node_pubkey: Vec<u8>,
    /// Number of channels
    pub channel_count: usize,
    /// Total channel capacity (sats)
    pub total_capacity_sats: u64,
}

/// Confirmed-transaction location from the tx index. No body, no script scan.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TxBlockMetadata {
    pub block_hash: Hash,
    pub block_height: u64,
}

/// Average and median of positive mempool fee rates (sat/vB).
/// A pool statistic, not a fee estimate.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct MempoolFeeRateSummary {
    /// How many positive rates were summarized.
    pub sample_count: usize,
    pub avg_sat_vb: u64,
    pub median_sat_vb: u64,
}

/// Payment state
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PaymentState {
    /// Payment ID
    pub payment_id: String,
    /// Payment status
    pub status: String, // "pending", "confirmed", "failed"
    /// Amount in sats
    pub amount_sats: u64,
    /// Transaction hash (if confirmed)
    pub tx_hash: Option<Hash>,
    /// Confirmations (if confirmed)
    pub confirmations: Option<u32>,
    /// Failure reason when status is failed.
    #[serde(default)]
    pub reason: Option<String>,
}

/// Result of block submission
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum SubmitBlockResult {
    /// Block was accepted
    Accepted,
    /// Block was rejected with reason
    Rejected(String),
    /// Block was already submitted (duplicate)
    Duplicate,
}
