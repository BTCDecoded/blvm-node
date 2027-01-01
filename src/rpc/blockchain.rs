//! Blockchain RPC methods
//!
//! Implements blockchain-related JSON-RPC methods for querying blockchain state.

use crate::config::RequestTimeoutConfig;
use crate::node::block_processor::{prepare_block_validation_context, validate_block_with_context};
use crate::node::event_publisher::EventPublisher;
use crate::node::mempool::MempoolManager;
use crate::rpc::errors::{
    BLOCK_HASH_PARAM_REQUIRED_MSG, BLOCK_NOT_FOUND_MSG, BlockNotFoundError,
    HEIGHT_PARAM_REQUIRED_MSG, RpcError, STORAGE_NOT_AVAILABLE_MSG, TIP_BLOCK_NOT_FOUND_MSG,
};
use crate::rpc::params::{param_str_required, param_u64, param_u64_default};
use crate::storage::Storage;
use crate::storage::assumeutxo::AssumeUtxoManager;
use crate::utils::{
    CACHE_REFRESH_TIP, POLL_INTERVAL_WAIT_FOR_BLOCK, storage_timeout_from_config,
    with_custom_timeout,
};
use anyhow::Result;
use serde_json::{Number, Value, json};
use std::collections::HashSet;
use std::path::Path;
use std::sync::Arc;
#[cfg(test)]
use std::sync::atomic::{AtomicU64, Ordering};
use tracing::{debug, warn};

#[cfg(test)]
static TXOUTSET_SCANS: AtomicU64 = AtomicU64::new(0);
#[cfg(test)]
static TXOUTSET_SCAN_WATCH: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

#[cfg(test)]
pub(crate) fn watch_txoutset_scans(storage: &Storage) {
    TXOUTSET_SCANS.store(0, Ordering::SeqCst);
    TXOUTSET_SCAN_WATCH.store(storage as *const Storage as usize, Ordering::SeqCst);
}

#[cfg(test)]
pub(crate) fn txoutset_scans() -> u64 {
    TXOUTSET_SCANS.load(Ordering::SeqCst)
}

#[cfg(test)]
fn note_txoutset_scan(storage: &Storage) {
    if TXOUTSET_SCAN_WATCH.load(Ordering::SeqCst) == storage as *const Storage as usize {
        TXOUTSET_SCANS.fetch_add(1, Ordering::SeqCst);
    }
}

const ZERO_HASH_STR: &str = "0000000000000000000000000000000000000000000000000000000000000000";

/// `initialblockdownload` and `verificationprogress` from chain height versus stored headers.
///
/// `None` means no header height is stored (`node_is_in_ibd`). Progress is chain/headers while
/// the chain has not passed that tip, `1.0` when both sides are zero, and `0.0` otherwise.
pub(crate) fn ibd_sync_fields(chain_height: u64, header_height: Option<u64>) -> (bool, f64) {
    let in_ibd = crate::node::run_loop::node_is_in_ibd(chain_height, header_height);
    let progress = match header_height {
        Some(headers) if headers > 0 && chain_height <= headers => {
            chain_height as f64 / headers as f64
        }
        Some(0) if chain_height == 0 => 1.0,
        _ => 0.0,
    };
    (in_ibd, progress)
}

fn non_coinbase_fee_sats(
    block: &blvm_protocol::Block,
    undo: &blvm_consensus::reorganization::BlockUndoLog,
) -> Vec<Option<u64>> {
    let mut spent: std::collections::HashMap<blvm_protocol::OutPoint, u64> =
        std::collections::HashMap::new();
    for entry in &undo.entries {
        if let Some(prev) = &entry.previous_utxo
            && let Ok(value) = u64::try_from(prev.value)
        {
            spent.insert(entry.outpoint, value);
        }
    }
    let mut fees = Vec::new();
    for tx in block.transactions.iter().skip(1) {
        let mut inputs = 0u64;
        let mut known = true;
        for input in &tx.inputs {
            match spent.get(&input.prevout) {
                Some(value) => inputs = inputs.saturating_add(*value),
                None => {
                    known = false;
                    break;
                }
            }
        }
        if !known {
            fees.push(None);
            continue;
        }
        let outputs: u64 = tx
            .outputs
            .iter()
            .filter_map(|output| u64::try_from(output.value).ok())
            .sum();
        fees.push(Some(inputs.saturating_sub(outputs)));
    }
    fees
}

thread_local! {
    static CACHED_TIP_HEIGHT: crate::rpc::cache::ThreadLocalTimedCache<u64> =
        crate::rpc::cache::ThreadLocalTimedCache::new();
    static CACHED_TIP_HASH_HEX: crate::rpc::cache::ThreadLocalKeyedCache<String, ([u8; 32], u64)> =
        crate::rpc::cache::ThreadLocalKeyedCache::new();
    static CACHED_DIFFICULTY: crate::rpc::cache::ThreadLocalKeyedCache<f64, (u64, u64)> =
        crate::rpc::cache::ThreadLocalKeyedCache::new();
}

/// Decode a Bitcoin RPC / explorer block hash hex string to internal digest order.
fn decode_hash32(hex: &str) -> Result<[u8; 32], RpcError> {
    crate::storage::hashing::hash_from_rpc_hex(hex)
        .map_err(|e| RpcError::invalid_hash_format(hex, Some(32), Some(&e)))
}

fn encode_hash32_rpc(hash: &[u8; 32]) -> String {
    crate::storage::hashing::hash_to_rpc_hex(hash)
}

fn require_address_index(storage: &Storage, method: &str) -> Result<()> {
    let index_on = storage
        .transactions()
        .get_index_stats()
        .map(|stats| stats.address_index_enabled)
        .unwrap_or(false);
    if index_on {
        Ok(())
    } else {
        Err(anyhow::anyhow!("{method}: address index is not enabled"))
    }
}

fn txindex_synced(storage: &Storage, tip_height: u64) -> bool {
    for height in 0..=tip_height {
        let Ok(Some(hash)) = storage.blocks().get_hash_by_height(height) else {
            return false;
        };
        let Ok(Some(block)) = storage.blocks().get_block(&hash) else {
            return false;
        };
        for tx in block.transactions.iter() {
            let txid = blvm_protocol::block::calculate_tx_id(tx);
            if storage
                .transactions()
                .get_transaction(&txid)
                .ok()
                .flatten()
                .is_none()
            {
                return false;
            }
        }
    }
    true
}

fn filter_index_synced(storage: &Storage, tip_height: u64) -> bool {
    let Ok(Some(tip_hash)) = storage.chain().get_tip_hash() else {
        return false;
    };
    if tip_hash == blvm_protocol::Hash::default() {
        return false;
    }
    if !crate::storage::basic_filter_index::headers_trusted(storage).unwrap_or(false) {
        return false;
    }
    if let Ok(Some(indexed)) = crate::storage::basic_filter_index::indexed_tip(storage)
        && indexed.height == tip_height
        && indexed.hash == tip_hash
    {
        return true;
    }
    let floor = match crate::storage::basic_filter_index::indexed_tip(storage) {
        Ok(Some(indexed))
            if storage
                .blocks()
                .get_hash_by_height(indexed.height)
                .ok()
                .flatten()
                == Some(indexed.hash) =>
        {
            indexed.height
        }
        _ => 0,
    };
    // Missing headers are at the tip until the index catches up, so stop there.
    for height in (floor..=tip_height).rev() {
        let Ok(Some(hash)) = storage.blocks().get_hash_by_height(height) else {
            return false;
        };
        if storage
            .blocks()
            .get_filter_header(&hash)
            .ok()
            .flatten()
            .is_none()
        {
            return false;
        }
    }
    true
}

fn in_money_range(value: i64) -> bool {
    const MAX_MONEY: i64 = 21_000_000 * 100_000_000;
    (0..=MAX_MONEY).contains(&value)
}

/// One `invalidateblock` or `reconsiderblock` at a time. A reconsider keeps
/// running after its caller times out, so a retry must wait for it.
static CHAIN_EDIT: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Blockchain RPC methods
#[derive(Clone)]
pub struct BlockchainRpc {
    storage: Option<Arc<Storage>>,
    /// Protocol engine for network/chain information
    protocol: Option<Arc<blvm_protocol::BitcoinProtocolEngine>>,
    /// Event publisher for BlockDisconnected/ChainReorg (reorg resolution)
    event_publisher: Option<Arc<EventPublisher>>,
    /// Request timeout config (storage/network/rpc timeouts)
    request_timeouts: Option<RequestTimeoutConfig>,
    /// Mempool updated after invalidate and reconsider
    mempool: Option<Arc<MempoolManager>>,
}

impl BlockchainRpc {
    pub(crate) fn chain_tip_height(&self) -> Option<u64> {
        self.storage
            .as_ref()
            .and_then(|storage| storage.chain().get_height().ok().flatten())
    }
}

impl Default for BlockchainRpc {
    fn default() -> Self {
        Self::new()
    }
}

impl BlockchainRpc {
    /// Create a new blockchain RPC handler
    pub fn new() -> Self {
        Self {
            storage: None,
            protocol: None,
            event_publisher: None,
            request_timeouts: None,
            mempool: None,
        }
    }

    /// Create with dependencies
    pub fn with_dependencies(storage: Arc<Storage>) -> Self {
        Self {
            storage: Some(storage),
            protocol: None,
            event_publisher: None,
            request_timeouts: None,
            mempool: None,
        }
    }

    /// Return a reference to storage or a consistent RPC error if not set.
    /// Use in RPC methods that require storage instead of repeating ok_or_else.
    pub fn require_storage(&self) -> Result<&Arc<Storage>, RpcError> {
        self.storage
            .as_ref()
            .ok_or_else(RpcError::storage_not_available)
    }

    /// Set event publisher for BlockDisconnected/ChainReorg notifications
    pub fn with_event_publisher(mut self, event_publisher: Option<Arc<EventPublisher>>) -> Self {
        self.event_publisher = event_publisher;
        self
    }

    /// Set request timeout config (storage/network/rpc timeouts from config)
    pub fn with_request_timeouts(mut self, config: Option<RequestTimeoutConfig>) -> Self {
        self.request_timeouts = config;
        self
    }

    /// Attach the mempool so invalidate and reconsider can update it.
    pub fn with_mempool(mut self, mempool: Option<Arc<MempoolManager>>) -> Self {
        self.mempool = mempool;
        self
    }

    /// Create with dependencies including protocol engine
    pub fn with_dependencies_and_protocol(
        storage: Arc<Storage>,
        protocol: Arc<blvm_protocol::BitcoinProtocolEngine>,
    ) -> Self {
        Self {
            storage: Some(storage),
            protocol: Some(protocol),
            event_publisher: None,
            request_timeouts: None,
            mempool: None,
        }
    }

    fn storage_timeout(&self) -> std::time::Duration {
        storage_timeout_from_config(self.request_timeouts.as_ref())
    }

    /// Chain name from the protocol, else the network stored with the chain.
    fn get_chain_name(&self) -> &str {
        self.known_chain_name().unwrap_or("regtest") // No protocol and no stored chain
    }

    /// The node's chain, if a protocol is configured or a network is stored with the chain.
    fn known_chain_name(&self) -> Option<&'static str> {
        if let Some(ref p) = self.protocol {
            return Some(match p.get_protocol_version() {
                blvm_protocol::ProtocolVersion::BitcoinV1 => "mainnet",
                blvm_protocol::ProtocolVersion::Testnet3 => "testnet",
                blvm_protocol::ProtocolVersion::Regtest => "regtest",
                blvm_protocol::ProtocolVersion::Signet => "signet",
                blvm_protocol::ProtocolVersion::Testnet4 => "testnet4",
            });
        }
        // Production RPC servers build BlockchainRpc without a protocol (rpc/mod.rs), so fall
        // back to the network stored with the chain, as core_chain_field does.
        if let Some(ref storage) = self.storage
            && let Ok(Some(info)) = storage.chain().load_chain_info()
        {
            return Some(match info.chain_params.network.as_str() {
                "testnet" => "testnet",
                "testnet4" => "testnet4",
                "regtest" => "regtest",
                "signet" => "signet",
                _ => "mainnet",
            });
        }
        None
    }

    fn witness_address_on_this_chain(
        address_network: blvm_protocol::address::Network,
        chain: &str,
    ) -> bool {
        use blvm_protocol::address::Network;
        match address_network {
            Network::Mainnet => chain == "mainnet",
            Network::Testnet | Network::Testnet4 | Network::Signet => {
                matches!(chain, "testnet" | "testnet4" | "signet")
            }
            Network::Regtest => chain == "regtest",
        }
    }

    /// Base58Check version byte: 0x00/0x05 are mainnet; 0x6f/0xc4 are shared by
    /// testnet, testnet4, signet and regtest.
    fn base58_address_on_this_chain(version: u8, chain: &str) -> bool {
        match version {
            0x00 | 0x05 => chain == "mainnet",
            0x6f | 0xc4 => matches!(chain, "testnet" | "testnet4" | "signet" | "regtest"),
            _ => false,
        }
    }

    /// Core-compatible `chain` field for getblockchaininfo (`main`, `test`, `regtest`).
    fn core_chain_field(&self) -> &str {
        if let Some(ref storage) = self.storage
            && let Ok(Some(info)) = storage.chain().load_chain_info()
        {
            return match info.chain_params.network.as_str() {
                "mainnet" => "main",
                "testnet" => "test",
                "testnet4" => "testnet4",
                "regtest" => "regtest",
                "signet" => "signet",
                _ => "main",
            };
        }
        match self.get_chain_name() {
            "mainnet" => "main",
            "testnet" => "test",
            "testnet4" => "testnet4",
            "regtest" => "regtest",
            "signet" => "signet",
            _ => "main",
        }
    }

    /// Calculate difficulty from bits (compact target format).
    /// Uses blvm-consensus difficulty_from_bits (MAX_TARGET / target).
    fn calculate_difficulty(bits: u64) -> f64 {
        blvm_protocol::pow::difficulty_from_bits(bits).unwrap_or(1.0)
    }

    /// Median time of the header at `height` and up to 10 ancestors.
    ///
    /// This is the block's own median, not the tip window in `recent_headers`.
    fn median_time_through_height(&self, storage: &Storage, height: u64, fallback: u64) -> u64 {
        match storage.blocks().headers_back_from(height, 11) {
            Ok(headers) if !headers.is_empty() => {
                blvm_protocol::bip113::get_median_time_past(&headers)
            }
            _ => fallback,
        }
    }

    fn block_subsidy(&self, height: u64) -> Result<u64> {
        let network = crate::storage::resolve_consensus_network(
            self.protocol.as_deref(),
            self.storage.as_deref(),
        )?;
        Ok(
            blvm_protocol::ConsensusProof::new().get_block_subsidy_for_network(height, network)
                as u64,
        )
    }

    /// Wire-format block sizes for RPC (stripped, total with witness when stored, BIP141 weight).
    fn compute_block_wire_sizes(
        block: &blvm_protocol::Block,
        witnesses: Option<&[Vec<blvm_protocol::segwit::Witness>]>,
    ) -> (usize, usize, u64) {
        use blvm_protocol::serialization::serialize_block_with_witnesses;
        use blvm_protocol::serialization::transaction::serialize_transaction;

        let stripped_size: usize = block
            .transactions
            .iter()
            .map(|tx| serialize_transaction(tx).len())
            .sum::<usize>()
            + 80;

        let block_size = if let Some(ws) = witnesses {
            let wire = serialize_block_with_witnesses(block, ws, true);
            wire.len().max(stripped_size)
        } else {
            stripped_size
        };

        let block_weight = (3 * stripped_size + block_size) as u64;
        (stripped_size, block_size, block_weight)
    }

    /// The chain this RPC serves, when the protocol or the stored chain names it.
    fn chain_network(&self) -> Option<blvm_protocol::address::Network> {
        use blvm_protocol::address::Network;
        self.known_chain_name().map(|chain| match chain {
            "testnet" => Network::Testnet,
            "testnet4" => Network::Testnet4,
            "regtest" => Network::Regtest,
            "signet" => Network::Signet,
            _ => Network::Mainnet,
        })
    }

    /// Resolve RPC address param: hex scriptPubKey or Bech32/Base58 address string.
    fn resolve_script_pubkey_param(&self, address: &str) -> Result<Vec<u8>, RpcError> {
        if let Ok(script) = hex::decode(address)
            && !script.is_empty()
        {
            return Ok(script);
        }
        let network = self
            .chain_network()
            .ok_or_else(|| RpcError::invalid_params("node network is not known"))?;
        crate::rpc::rawtx::address_string_to_script_pubkey(address, network)
    }

    /// Count, money total, MuHash, and unique unspent-tx count of the chain UTXO set.
    ///
    /// A snapshot with rows is the chain. The `utxos` table is the chain only
    /// when that snapshot is absent. `transactions` matches Core: one increment
    /// per txid that still has at least one unspent output.
    fn chain_txout_figures(storage: &Storage) -> Result<(u64, u128, [u8; 32], u64)> {
        storage.chain_txout_figures()
    }

    /// Calculate confirmations for a block
    fn calculate_confirmations(block_height: u64, tip_height: u64) -> i64 {
        if block_height > tip_height {
            return 0;
        }
        (tip_height - block_height + 1) as i64
    }

    /// Format chainwork as hex string (32 bytes, Core `GetHex` / RPC order)
    fn format_chainwork(work: blvm_consensus::pow::U256) -> String {
        work.gbt_target_hex()
    }

    fn buried_softfork(height: u64, activation: u64) -> Value {
        json!({
            "type": "buried",
            "active": height >= activation,
            "height": activation
        })
    }

    fn configured_pq_heights(&self) -> (Option<u64>, Option<u64>, Option<u64>) {
        let protocol = self.protocol.as_ref();
        (
            protocol.and_then(|p| p.hashcover_activation_height()),
            protocol.and_then(|p| p.hashstone_activation_height()),
            protocol.and_then(|p| p.panic_activation_height()),
        )
    }

    fn softforks_json(&self, height: u64) -> Value {
        use blvm_consensus::activation::ForkActivationTable;
        use blvm_consensus::types::Network;
        let network = match self.core_chain_field() {
            "test" => Network::Testnet,
            "testnet4" => Network::Testnet4,
            "regtest" => Network::Regtest,
            "signet" => Network::Signet,
            _ => Network::Mainnet,
        };
        let table = ForkActivationTable::from_network(network);
        let mut softforks = json!({
            "segwit": Self::buried_softfork(height, table.segwit),
            "taproot": Self::buried_softfork(height, table.taproot)
        });
        let (hashcover, hashstone, panic) = self.configured_pq_heights();
        // Hashstone and PANIC both enable P2MR. Report the earliest height that turns it on.
        let p2mr_height = [hashcover, hashstone, panic].into_iter().flatten().min();
        if let Some(map) = softforks.as_object_mut() {
            if let Some(p2mr_height) = p2mr_height {
                map.insert(
                    "p2mr".to_string(),
                    Self::buried_softfork(height, p2mr_height),
                );
            }
            if let Some(hashstone_height) = hashstone {
                let row = Self::buried_softfork(height, hashstone_height);
                map.insert("hashstone".to_string(), row.clone());
                map.insert("p521".to_string(), row);
            }
            if let Some(panic_height) = panic {
                let row = Self::buried_softfork(height, panic_height);
                map.insert("panic".to_string(), row.clone());
                map.insert("csmux".to_string(), row);
            }
        }
        softforks
    }

    /// Core-style deployment dump for the current tip.
    pub async fn get_deployment_info(&self) -> Result<Value> {
        #[cfg(debug_assertions)]
        debug!("RPC: getdeploymentinfo");

        if self.protocol.is_none()
            && self
                .storage
                .as_ref()
                .and_then(|storage| storage.chain().load_chain_info().ok().flatten())
                .is_none()
        {
            return Err(anyhow::anyhow!("chain is not initialized"));
        }

        let (best_hash, height) = if let Some(ref storage) = self.storage {
            storage.chain().get_tip_hash_and_height()?
        } else {
            ([0u8; 32], 0)
        };
        Ok(json!({
            "hash": encode_hash32_rpc(&best_hash),
            "height": height,
            "deployments": self.softforks_json(height)
        }))
    }

    /// Get blockchain information
    ///
    /// Includes softfork information based on feature flags from blvm-protocol
    pub async fn get_blockchain_info(&self) -> Result<Value> {
        #[cfg(debug_assertions)]
        debug!("RPC: getblockchaininfo");

        if self.protocol.is_none()
            && self
                .storage
                .as_ref()
                .and_then(|storage| storage.chain().load_chain_info().ok().flatten())
                .is_none()
        {
            return Err(anyhow::anyhow!("chain is not initialized"));
        }

        let softforks = self.softforks_json(0);

        if let Some(ref storage) = self.storage {
            let (best_hash, height) = storage.chain().get_tip_hash_and_height()?;
            let stored_headers = storage.blocks().highest_stored_height().ok().flatten();
            if let Ok(Some(gap)) = storage.blocks().stored_height_gap() {
                tracing::warn!(
                    "block height index has a gap at {gap}; later blocks sit past the contiguous prefix"
                );
            }
            let header_height = stored_headers.unwrap_or(height);
            let (in_ibd, verification_progress) = ibd_sync_fields(height, stored_headers);
            let softforks = self.softforks_json(height);

            let best_hash_hex = CACHED_TIP_HASH_HEX.with(|c| {
                c.get_or_refresh(CACHE_REFRESH_TIP, &(best_hash, height), || {
                    encode_hash32_rpc(&best_hash)
                })
            });

            // Calculate difficulty from tip header (single lookup)
            let difficulty = if let Ok(Some(tip_header)) = storage.chain().get_tip_header() {
                Self::calculate_difficulty(tip_header.bits)
            } else {
                1.0
            };

            let mediantime = self.median_time_through_height(storage, height, 0);

            let chainwork = storage
                .chain()
                .get_chainwork(&best_hash)?
                .unwrap_or_else(blvm_consensus::pow::U256::zero);
            // CRITICAL FIX: Removed calculate_total_work() fallback - it iterates over ALL blocks
            // (357k+ iterations) causing 3+ minute RPC delays. If chainwork isn't cached,
            // return 0 instead of doing expensive calculation.
            let chainwork_hex = Self::format_chainwork(chainwork);

            Ok(json!({
                "chain": self.core_chain_field(),
                "blocks": height,
                "headers": header_height,
                "bestblockhash": best_hash_hex,
                "difficulty": difficulty,
                "mediantime": mediantime,
                "verificationprogress": verification_progress,
                "initialblockdownload": in_ibd,
                "chainwork": chainwork_hex,
                "size_on_disk": if let Some(ref storage) = self.storage {
                    storage.disk_size().unwrap_or(0)
                } else {
                    0
                },
                "pruned": if let Some(ref storage) = self.storage {
                    storage.is_pruning_enabled()
                } else {
                    false
                },
                "pruneheight": if let Some(ref storage) = self.storage {
                    if let Some(pruning_manager) = storage.pruning() {
                        pruning_manager.get_stats().last_prune_height.unwrap_or(0)
                    } else {
                        0
                    }
                } else {
                    0
                },
                "automatic_pruning": if let Some(ref storage) = self.storage {
                    if let Some(pruning_manager) = storage.pruning() {
                        pruning_manager.config.auto_prune
                    } else {
                        false
                    }
                } else {
                    false
                },
                "softforks": softforks,
                "warnings": ""
            }))
        } else {
            // Graceful degradation: return default values when storage unavailable
            tracing::debug!(
                "getblockchaininfo called but storage not available, returning default values"
            );
            let (in_ibd, verification_progress) = ibd_sync_fields(0, None);
            Ok(json!({
                "chain": self.core_chain_field(),
                "blocks": 0,
                "headers": 0,
                "bestblockhash": "0000000000000000000000000000000000000000000000000000000000000000",
                "difficulty": 1.0,
                "mediantime": 1231006505,
                "verificationprogress": verification_progress,
                "initialblockdownload": in_ibd,
                "chainwork": "0000000000000000000000000000000000000000000000000000000000000000",
                "size_on_disk": 0,
                "pruned": false,
                "pruneheight": 0,
                "automatic_pruning": false,
                "softforks": softforks,
                "warnings": format!("{} - returning default values", STORAGE_NOT_AVAILABLE_MSG.split('.').next().unwrap_or(STORAGE_NOT_AVAILABLE_MSG))
            }))
        }
    }

    /// Get block by hash
    pub async fn get_block(&self, hash: &str) -> Result<Value> {
        self.get_block_with_verbosity(hash, 1).await
    }

    /// `verbosity` 0 is the block hex. Any other value is the JSON object.
    pub async fn get_block_with_verbosity(&self, hash: &str, verbosity: u64) -> Result<Value> {
        debug!("RPC: getblock {}", hash);

        let hash_array = decode_hash32(hash).map_err(|e| anyhow::anyhow!("{e}"))?;

        // Try to get block from storage with graceful degradation
        if let Some(ref storage) = self.storage {
            // Use timeout to prevent hanging on slow storage (wrap sync operation)
            let timeout_dur = self.storage_timeout();
            match with_custom_timeout(
                async {
                    tokio::task::spawn_blocking({
                        let storage = storage.clone();
                        move || storage.blocks().get_block(&hash_array)
                    })
                    .await
                },
                timeout_dur,
            )
            .await
            {
                Ok(Ok(Ok(Some(block)))) => {
                    if verbosity == 0 {
                        use blvm_protocol::serialization::serialize_block_with_witnesses;
                        let witnesses = storage
                            .blocks()
                            .get_witness(&hash_array)
                            .ok()
                            .flatten()
                            .unwrap_or_default();
                        let bytes = serialize_block_with_witnesses(&block, &witnesses, true);
                        return Ok(Value::String(hex::encode(bytes)));
                    }
                    // Block found - calculate all required fields (similar to get_block_header)
                    let block_height = storage.blocks().get_height_by_hash(&hash_array)?;

                    let tip_height = CACHED_TIP_HEIGHT.with(|c| {
                        c.get_or_refresh(CACHE_REFRESH_TIP, || {
                            storage
                                .chain()
                                .get_height()
                                .map(|h| h.unwrap_or(0))
                                .unwrap_or(0)
                        })
                    });

                    let confirmations = block_height
                        .map(|h| Self::calculate_confirmations(h, tip_height))
                        .unwrap_or(0);

                    let witnesses = storage.blocks().get_witness(&hash_array).ok().flatten();
                    let (stripped_size, block_size, block_weight) =
                        Self::compute_block_wire_sizes(&block, witnesses.as_deref());

                    let mediantime = match block_height {
                        Some(height) => {
                            self.median_time_through_height(storage, height, block.header.timestamp)
                        }
                        None => block.header.timestamp,
                    };

                    // Calculate difficulty
                    let difficulty = Self::calculate_difficulty(block.header.bits);

                    // Get transaction IDs
                    let tx_ids: Vec<String> = block
                        .transactions
                        .iter()
                        .map(|tx| {
                            let tx_hash = blvm_protocol::block::calculate_tx_id(tx);
                            encode_hash32_rpc(&tx_hash)
                        })
                        .collect();

                    // Get next block hash
                    let next_blockhash = block_height.and_then(|h| {
                        storage
                            .blocks()
                            .get_hash_by_height(h + 1)
                            .ok()
                            .flatten()
                            .map(|h| encode_hash32_rpc(&h))
                    });

                    // Get chainwork
                    let chainwork = if let Some(_height) = block_height {
                        storage
                            .chain()
                            .get_chainwork(&hash_array)?
                            .map(Self::format_chainwork)
                            .unwrap_or_else(|| ZERO_HASH_STR.to_string())
                    } else {
                        ZERO_HASH_STR.to_string()
                    };

                    return Ok(json!({
                        "hash": hash,
                        "confirmations": confirmations,
                        "size": block_size,
                        "strippedsize": stripped_size,
                        "weight": block_weight,
                        "height": block_height.unwrap_or(0),
                        "version": block.header.version,
                        "versionHex": format!("{:08x}", block.header.version),
                        "merkleroot": encode_hash32_rpc(&block.header.merkle_root),
                        "tx": tx_ids,
                        "time": block.header.timestamp,
                        "mediantime": mediantime,
                        "nonce": block.header.nonce as u32,
                        "bits": format!("{:08x}", block.header.bits),
                        "difficulty": difficulty,
                        "chainwork": chainwork,
                        "nTx": block.transactions.len(),
                        "previousblockhash": encode_hash32_rpc(&block.header.prev_block_hash),
                        "nextblockhash": next_blockhash,
                    }));
                }
                Ok(Ok(Ok(None))) => {
                    // Block not found - return error (server will map to RpcError::block_not_found)
                    return Err(BlockNotFoundError::new(hash).into());
                }
                Ok(Ok(Err(e))) => {
                    // Storage error - log and fall through to graceful degradation
                    warn!("Storage error getting block {}: {}", hash, e);
                }
                Ok(Err(_)) => {
                    // Task join error - log and fall through
                    warn!("Task error getting block {}", hash);
                }
                Err(_) => {
                    // Timeout - log and fall through to graceful degradation
                    warn!("Timeout getting block {} from storage", hash);
                }
            }
        }

        // Graceful degradation: return error if storage unavailable or block not found
        // (Don't return fake data - that's misleading)
        Err(anyhow::anyhow!(
            "{BLOCK_NOT_FOUND_MSG} or storage unavailable"
        ))
    }

    /// Get block hash by height
    pub async fn get_block_hash(&self, height: u64) -> Result<Value> {
        debug!("RPC: getblockhash {}", height);

        if let Some(ref storage) = self.storage {
            match storage.blocks().get_hash_by_height(height) {
                Ok(Some(hash)) => Ok(Value::String(encode_hash32_rpc(&hash))),
                Ok(None) => Err(BlockNotFoundError::new(format!("at height {height}")).into()),
                Err(err) => Err(anyhow::anyhow!("getblockhash: storage read failed: {err}")),
            }
        } else {
            Err(anyhow::anyhow!("Storage not available"))
        }
    }

    /// Get block header
    ///
    /// Params: ["blockhash", verbose (optional, default: true)]
    pub async fn get_block_header(&self, hash: &str, verbose: bool) -> Result<Value> {
        debug!("RPC: getblockheader {} verbose={}", hash, verbose);

        if let Some(ref storage) = self.storage {
            let hash_array = decode_hash32(hash)?;

            if let Ok(Some(header)) = storage.blocks().get_header(&hash_array) {
                if verbose {
                    let Some(block_height) = storage.blocks().get_height_by_hash(&hash_array)?
                    else {
                        return Err(anyhow::anyhow!(
                            "getblockheader: header has no height index"
                        ));
                    };

                    let tip_height = CACHED_TIP_HEIGHT.with(|c| {
                        c.get_or_refresh(CACHE_REFRESH_TIP, || {
                            storage
                                .chain()
                                .get_height()
                                .map(|h| h.unwrap_or(0))
                                .unwrap_or(0)
                        })
                    });

                    let confirmations = Self::calculate_confirmations(block_height, tip_height);
                    let mediantime =
                        self.median_time_through_height(storage, block_height, header.timestamp);

                    // Calculate difficulty
                    let difficulty = Self::calculate_difficulty(header.bits);

                    let n_tx = storage
                        .blocks()
                        .get_block_metadata(&hash_array)?
                        .map(|m| m.n_tx as usize)
                        .unwrap_or(0);

                    // Find next block hash
                    let next_blockhash = storage
                        .blocks()
                        .get_hash_by_height(block_height + 1)
                        .ok()
                        .flatten()
                        .map(|h| encode_hash32_rpc(&h));

                    let chainwork = storage
                        .chain()
                        .get_chainwork(&hash_array)?
                        .map(Self::format_chainwork)
                        .unwrap_or_else(|| ZERO_HASH_STR.to_string());

                    Ok(json!({
                        "hash": hash,
                        "confirmations": confirmations,
                        "height": block_height,
                        "version": header.version,
                        "versionHex": format!("{:08x}", header.version),
                        "merkleroot": encode_hash32_rpc(&header.merkle_root),
                        "time": header.timestamp,
                        "mediantime": mediantime,
                        "nonce": header.nonce as u32,
                        "bits": format!("{:08x}", header.bits),
                        "difficulty": difficulty,
                        "chainwork": chainwork,
                        "nTx": n_tx,
                        "previousblockhash": encode_hash32_rpc(&header.prev_block_hash),
                        "nextblockhash": next_blockhash
                    }))
                } else {
                    use blvm_protocol::serialization::serialize_block_header;
                    let header_bytes = serialize_block_header(&header);
                    Ok(Value::String(hex::encode(header_bytes)))
                }
            } else if let Err(err) = storage.blocks().get_header(&hash_array) {
                Err(anyhow::anyhow!(
                    "getblockheader: storage read failed: {err}"
                ))
            } else {
                Err(BlockNotFoundError::new("").into())
            }
        } else {
            Err(anyhow::anyhow!(STORAGE_NOT_AVAILABLE_MSG))
        }
    }

    /// Get best block hash
    ///
    /// Params: []
    pub async fn get_best_block_hash(&self) -> Result<Value> {
        #[cfg(debug_assertions)]
        debug!("RPC: getbestblockhash");

        if let Some(ref storage) = self.storage {
            let current_height = storage.chain().get_height()?.unwrap_or(0);

            if let Ok(Some(hash)) = storage.chain().get_tip_hash() {
                let hex_str = CACHED_TIP_HASH_HEX.with(|c| {
                    c.get_or_refresh(CACHE_REFRESH_TIP, &(hash, current_height), || {
                        encode_hash32_rpc(&hash)
                    })
                });
                Ok(Value::String(hex_str))
            } else {
                Err(anyhow::anyhow!(TIP_BLOCK_NOT_FOUND_MSG))
            }
        } else {
            Err(anyhow::anyhow!(STORAGE_NOT_AVAILABLE_MSG))
        }
    }

    /// Get block count
    ///
    /// Params: []
    pub async fn get_block_count(&self) -> Result<Value> {
        #[cfg(debug_assertions)]
        debug!("RPC: getblockcount");

        if let Some(ref storage) = self.storage {
            let height = storage.chain().get_height()?.unwrap_or(0);

            Ok(Value::Number(Number::from(height)))
        } else {
            Err(anyhow::anyhow!(STORAGE_NOT_AVAILABLE_MSG))
        }
    }

    /// Get current difficulty
    ///
    /// Params: []
    pub async fn get_difficulty(&self) -> Result<Value> {
        #[cfg(debug_assertions)]
        debug!("RPC: getdifficulty");

        if let Some(ref storage) = self.storage {
            let current_height = storage.chain().get_height()?.unwrap_or(0);
            let bits = storage
                .chain()
                .get_tip_header()
                .ok()
                .flatten()
                .map(|h| h.bits);
            let difficulty = CACHED_DIFFICULTY.with(|c| {
                c.get_or_refresh(
                    CACHE_REFRESH_TIP,
                    &(current_height, bits.unwrap_or(0)),
                    || bits.map(Self::calculate_difficulty).unwrap_or(1.0),
                )
            });
            Ok(Value::Number(
                Number::from_f64(difficulty).unwrap_or_else(|| Number::from(1)),
            ))
        } else {
            Ok(Value::Number(Number::from_f64(1.0).unwrap()))
        }
    }

    /// Get UTXO set information
    ///
    /// Params: []
    pub async fn get_txoutset_info(&self) -> Result<Value> {
        debug!("RPC: gettxoutsetinfo");

        if let Some(ref storage) = self.storage {
            let (height, best_hash) = {
                let (hash, h) = storage.chain().get_tip_hash_and_height()?;
                (h, hash)
            };

            // Stats are reusable only when they were counted from the store
            // that is the chain now. An unmarked entry is the table. A
            // checkpoint with rows must not answer from that entry.
            let snapshot_is_chain = storage.open_engine_resume_snapshot()?.is_some();
            let marked_snapshot = storage
                .chain()
                .utxo_stats_from_snapshot(&best_hash)
                .unwrap_or(false);
            if let Ok(Some(stats)) = storage.chain().get_latest_utxo_stats()
                && snapshot_is_chain == marked_snapshot
            {
                Ok(json!({
                    "height": stats.height,
                    "bestblock": encode_hash32_rpc(&best_hash),
                    "transactions": stats.transactions,
                    "txouts": stats.txouts,
                    "bogosize": stats.txouts * 180,
                    "muhash": encode_hash32_rpc(&stats.muhash),
                    "disk_size": storage.disk_size().unwrap_or(0),
                    "total_amount": stats.total_amount as f64 / 100_000_000.0
                }))
            } else {
                let storage_for_figures = Arc::clone(storage);
                let best_hash_scan = best_hash;
                let (txouts, total_amount, muhash, transactions) = tokio::task::spawn_blocking(
                    move || -> anyhow::Result<(u64, u128, [u8; 32], u64)> {
                        static SCAN: std::sync::Mutex<()> = std::sync::Mutex::new(());
                        let _guard = SCAN.lock().unwrap_or_else(|e| e.into_inner());
                        let snapshot_is_chain =
                            storage_for_figures.open_engine_resume_snapshot()?.is_some();
                        let marked_snapshot = storage_for_figures
                            .chain()
                            .utxo_stats_from_snapshot(&best_hash_scan)
                            .unwrap_or(false);
                        if let Ok(Some(stats)) = storage_for_figures.chain().get_latest_utxo_stats()
                            && snapshot_is_chain == marked_snapshot
                        {
                            return Ok((
                                stats.txouts,
                                stats.total_amount,
                                stats.muhash,
                                stats.transactions,
                            ));
                        }
                        #[cfg(test)]
                        note_txoutset_scan(&storage_for_figures);
                        let figures = Self::chain_txout_figures(&storage_for_figures)?;
                        let stats = crate::storage::chainstate::UTXOStats {
                            height,
                            txouts: figures.0,
                            total_amount: figures.1,
                            muhash: figures.2,
                            transactions: figures.3,
                        };
                        storage_for_figures
                            .chain()
                            .store_utxo_stats(&best_hash_scan, &stats)?;
                        storage_for_figures
                            .chain()
                            .set_utxo_stats_from_snapshot(&best_hash_scan, snapshot_is_chain)?;
                        Ok(figures)
                    },
                )
                .await
                .map_err(|e| anyhow::anyhow!("gettxoutsetinfo join: {e}"))??;

                Ok(json!({
                    "height": height,
                    "bestblock": encode_hash32_rpc(&best_hash),
                    "transactions": transactions,
                    "txouts": txouts,
                    "bogosize": txouts * 180,
                    "muhash": encode_hash32_rpc(&muhash),
                    "disk_size": storage.disk_size().unwrap_or(0),
                    "total_amount": total_amount as f64 / 100_000_000.0
                }))
            }
        } else {
            Ok(json!({
                "height": 0,
                "bestblock": ZERO_HASH_STR,
                "transactions": 0,
                "txouts": 0,
                "bogosize": 0,
                "muhash": ZERO_HASH_STR,
                "disk_size": 0,
                "total_amount": 0.0
            }))
        }
    }

    /// Load UTXO set from snapshot file (loadtxoutset)
    ///
    /// Params: ["path"] or ["path", "base_blockhash"]
    /// Writes the snapshot into chain storage and moves the tip to the snapshot block.
    pub async fn load_txout_set(&self, params: &Value) -> Result<Value> {
        debug!("RPC: loadtxoutset");

        let storage = self.require_storage()?;
        let path_str = params
            .get(0)
            .and_then(|p| p.as_str())
            .ok_or_else(|| RpcError::invalid_params("loadtxoutset requires path (string)"))?;

        let path = Path::new(path_str);
        // Reject a missing or uncompiled snapshot before touching chainstate.
        // Production tests build BlockchainRpc without a protocol engine.
        let network = if let Some(name) = self.known_chain_name() {
            name
        } else {
            match storage.chain().consensus_network().ok() {
                Some(blvm_protocol::types::Network::Testnet) => "testnet",
                Some(blvm_protocol::types::Network::Testnet4) => "testnet4",
                Some(blvm_protocol::types::Network::Regtest) => "regtest",
                Some(blvm_protocol::types::Network::Signet) => "signet",
                _ => "mainnet",
            }
        };
        let manager = AssumeUtxoManager::new_for_network(".", network);
        let (utxo_set, metadata) = manager
            .load_snapshot_from_path(path)
            .map_err(|e| RpcError::internal_error(e.to_string()))?;
        let Some(expected) = crate::storage::assumeutxo::assumeutxo_data_for_blockhash(
            network,
            &metadata.block_hash,
        ) else {
            return Err(RpcError::invalid_params(
                "snapshot block hash is not a compiled AssumeUTXO entry",
            )
            .into());
        };
        if expected.height != metadata.block_height {
            return Err(RpcError::invalid_params(
                "snapshot height does not match the compiled entry",
            )
            .into());
        }
        if let Some(expected_hash) = expected.hash_serialized {
            let computed = AssumeUtxoManager::calculate_utxo_hash(&utxo_set)
                .map_err(|e| RpcError::internal_error(e.to_string()))?;
            if computed != expected_hash {
                return Err(RpcError::invalid_params(
                    "snapshot UTXO hash does not match the compiled entry",
                )
                .into());
            }
        } else {
            return Err(RpcError::invalid_params("compiled AssumeUTXO entry has no hash").into());
        }

        if let Some(base) = params.get(1).filter(|value| !value.is_null()) {
            let base_hex = base
                .as_str()
                .ok_or_else(|| RpcError::invalid_params("base block hash must be a string"))?;
            let base_hash = decode_hash32(base_hex)?;
            if base_hash != metadata.block_hash {
                return Err(RpcError::invalid_params(
                    "base block hash does not match the snapshot",
                )
                .into());
            }
        }

        let tip_header = storage
            .blocks()
            .get_header(&metadata.block_hash)?
            .ok_or_else(|| RpcError::invalid_params("snapshot block header is not stored"))?;

        if storage
            .chain()
            .load_chain_info()
            .map_err(|e| RpcError::internal_error(e.to_string()))?
            .is_none()
        {
            let Some(protocol) = self.protocol.as_ref() else {
                return Err(
                    RpcError::internal_error("AssumeUTXO requires initialized chainstate").into(),
                );
            };
            let np = protocol.get_network_params();
            storage
                .chain()
                .initialize_from_network_metadata(
                    &np.genesis_block.header,
                    &np.network_name,
                    np.max_target as u64,
                    np.halving_interval,
                )
                .map_err(|e| RpcError::internal_error(e.to_string()))?;
        }

        storage
            .activate_assumeutxo_snapshot(&utxo_set, &metadata, Some(&tip_header))
            .map_err(|e| RpcError::internal_error(e.to_string()))?;

        Ok(json!({
            "base_blockhash": encode_hash32_rpc(&metadata.block_hash),
            "height": metadata.block_height,
            "txout_count": metadata.utxo_count,
            "utxo_hash": hex::encode(metadata.utxo_hash),
        }))
    }

    /// Verify blockchain database
    ///
    /// Params: [checklevel (optional, default: 3), numblocks (optional, default: 288)]
    ///
    /// Bitcoin Core checklevel semantics:
    /// - Level 0: Check block exists
    /// - Level 1: Check block can be deserialized
    /// - Level 2: Check merkle root
    /// - Level 3: Check block header linkage (prev_block_hash)
    /// - Level 4: Full UTXO validation (requires rewinding UTXO set with undo logs)
    ///
    /// Note: Level 4 requires undo logs to be stored during initial sync. Without undo logs,
    /// level 4 validation will report an error and fall back to level 3 checks.
    pub async fn verify_chain(
        &self,
        checklevel: Option<u64>,
        numblocks: Option<u64>,
    ) -> Result<Value> {
        debug!(
            "RPC: verifychain checklevel={:?} numblocks={:?}",
            checklevel, numblocks
        );

        if let Some(ref storage) = self.storage {
            let check_level = checklevel.unwrap_or(3);
            let tip_height = storage.chain().get_height()?.unwrap_or(0);
            if tip_height == 0 {
                return Ok(json!(true)); // Empty chain is valid
            }
            let start_height = verify_chain_start_height(tip_height, numblocks);

            let mut errors = Vec::new();
            let blockstore = storage.blocks();

            // For level 4 (full UTXO validation), we need to rewind the UTXO set
            // to the state before start_height, then reconnect blocks.
            // This requires undo logs to be available.
            #[cfg(feature = "production")]
            let mut utxo_set_for_level4: Option<blvm_protocol::UtxoSet> = None;
            #[cfg(feature = "production")]
            let engine_arc_opt = self.protocol.as_ref();

            #[cfg(feature = "production")]
            if check_level >= 4 {
                if let Some(_engine_arc) = engine_arc_opt {
                    // Load the current tip UTXO set
                    let mut utxo_set = storage
                        .load_chain_utxo_set()
                        .map_err(|e| anyhow::anyhow!("Failed to get UTXO set: {e}"))?;

                    // Rewind UTXO set from tip down to start_height using undo logs.
                    // Apply disconnect semantics matching blvm_consensus::reorganization::disconnect_block:
                    // One pass per entry: remove new_utxo then restore previous_utxo.
                    // This handles same-block create→spend correctly (restore wins over remove).
                    let mut rewind_failed = false;
                    for height in (start_height..=tip_height).rev() {
                        if let Ok(Some(block_hash)) = storage.blocks().get_hash_by_height(height) {
                            match blockstore.get_undo_log(&block_hash) {
                                Ok(Some(undo_log)) => {
                                    for entry in undo_log.entries.iter() {
                                        // Remove created output (if this entry created one)
                                        if entry.new_utxo.is_some() {
                                            utxo_set.remove(&entry.outpoint);
                                        }
                                        // Restore spent input (if this entry spent one)
                                        if let Some(ref prev_utxo) = entry.previous_utxo {
                                            utxo_set.insert(entry.outpoint, prev_utxo.clone());
                                        }
                                    }
                                }
                                Ok(None) => {
                                    // No undo log available - cannot do level 4 validation
                                    errors.push(format!(
                                        "Level 4 validation requires undo logs; missing for height {height}"
                                    ));
                                    rewind_failed = true;
                                    break;
                                }
                                Err(e) => {
                                    errors.push(format!(
                                        "Failed to load undo log for height {height}: {e}"
                                    ));
                                    rewind_failed = true;
                                    break;
                                }
                            }
                        }
                    }

                    if !rewind_failed {
                        utxo_set_for_level4 = Some(utxo_set);
                    }
                } else {
                    errors.push("Level 4 validation requires protocol engine".to_string());
                }
            }

            // Verify blocks from start_height to tip
            for height in start_height..=tip_height {
                if let Ok(Some(block_hash)) = storage.blocks().get_hash_by_height(height) {
                    if let Ok(Some(block)) = storage.blocks().get_block(&block_hash) {
                        // Check level 3+: Verify block header linkage
                        if check_level >= 3 && height > 0 {
                            match storage.blocks().get_hash_by_height(height - 1) {
                                Ok(Some(prev_hash))
                                    if block.header.prev_block_hash == prev_hash => {}
                                Ok(Some(prev_hash)) => {
                                    errors.push(format!(
                                        "Block at height {} has incorrect prev_block_hash: expected {}, got {}",
                                        height,
                                        hex::encode(prev_hash),
                                        hex::encode(block.header.prev_block_hash)
                                    ));
                                    if check_level >= 4 {
                                        break;
                                    }
                                }
                                _ => {
                                    errors.push(format!(
                                        "Block at height {height} has no stored parent"
                                    ));
                                }
                            }
                        }

                        // Check level 2+: Verify merkle root
                        if check_level >= 2 {
                            use blvm_protocol::block::compute_block_tx_ids;
                            use blvm_protocol::mining::calculate_merkle_root_from_tx_ids;

                            let tx_ids = compute_block_tx_ids(&block);
                            if let Ok(calculated_root) = calculate_merkle_root_from_tx_ids(&tx_ids)
                                && calculated_root != block.header.merkle_root
                            {
                                errors.push(format!(
                                    "Block at height {height} has incorrect merkle root"
                                ));
                                if check_level >= 4 {
                                    break;
                                }
                            }
                        }

                        // Check level 4: Full UTXO validation (reconnect block)
                        // Uses per-block height MTP (not tip-relative) for proper replay
                        #[cfg(feature = "production")]
                        if check_level >= 4
                            && let Some(ref mut utxo_set) = utxo_set_for_level4
                            && let Some(engine_arc) = engine_arc_opt
                        {
                            let protocol_version = engine_arc.get_protocol_version();

                            // Load witnesses for this block
                            let witnesses =
                                match crate::node::block_processor::load_witnesses_for_block(
                                    blockstore.as_ref(),
                                    &block,
                                    height,
                                    protocol_version,
                                ) {
                                    Ok(w) => w,
                                    Err(e) => {
                                        errors.push(format!(
                                            "Block at height {height} witness load error: {e}"
                                        ));
                                        break;
                                    }
                                };

                            // Get MTP headers at this block's height (not tip-relative)
                            let mtp_headers = blockstore
                                .headers_before_height_for_mtp(height)
                                .ok()
                                .filter(|h| !h.is_empty());

                            let median_time_past = mtp_headers
                                .as_ref()
                                .map(|h| blvm_protocol::bip113::get_median_time_past(h))
                                .unwrap_or(0);

                            let network_time = crate::utils::current_timestamp();

                            // Create validation context with correct per-height MTP
                            let mut context =
                                match blvm_protocol::validation::ProtocolValidationContext::new(
                                    protocol_version,
                                    height,
                                ) {
                                    Ok(c) => c,
                                    Err(e) => {
                                        errors.push(format!(
                                            "Block at height {height} context error: {e}"
                                        ));
                                        break;
                                    }
                                };
                            context.median_time_past = median_time_past;
                            context.network_time = network_time;

                            // Validate and connect block. The connect context
                            // carries the stored BIP34 hash match so BIP30
                            // lookup can skip in the window after that block.
                            match engine_arc.validate_block_with_protocol_and_witnesses(
                                &block, &witnesses, utxo_set, height, &context,
                            ) {
                                Ok(blvm_protocol::ValidationResult::Valid) => {}
                                Ok(blvm_protocol::ValidationResult::Invalid(reason)) => {
                                    errors.push(format!(
                                        "Block at height {height} invalid: {reason}"
                                    ));
                                    break;
                                }
                                Err(e) => {
                                    errors.push(format!(
                                        "Block at height {height} validation error: {e}"
                                    ));
                                    break;
                                }
                            }
                            let mut consensus_ctx = engine_arc.connect_block_validation_context(
                                mtp_headers.as_deref(),
                                network_time,
                            );
                            consensus_ctx.difficulty_ancestor =
                                Some(blockstore.difficulty_ancestor_lookup());
                            consensus_ctx.bip34_hash_matches =
                                crate::node::sync::bip34_activation_hash_matches_blockstore(
                                    blockstore.as_ref(),
                                    engine_arc.get_protocol_version().consensus_network(),
                                );
                            let owned_utxo = std::mem::take(utxo_set);
                            match blvm_consensus::block::connect_block(
                                &block,
                                &witnesses,
                                owned_utxo,
                                height,
                                &consensus_ctx,
                            ) {
                                Ok((blvm_protocol::ValidationResult::Valid, new_utxo, _)) => {
                                    *utxo_set = new_utxo;
                                }
                                Ok((blvm_protocol::ValidationResult::Invalid(reason), _, _)) => {
                                    errors.push(format!(
                                        "Block at height {height} invalid: {reason}"
                                    ));
                                    break;
                                }
                                Err(e) => {
                                    errors.push(format!(
                                        "Block at height {height} validation error: {e}"
                                    ));
                                    break;
                                }
                            }
                        }
                    } else {
                        errors.push(format!("Block at height {height} not found in storage"));
                        if check_level >= 4 {
                            break;
                        }
                    }
                } else {
                    errors.push(format!("Block hash at height {height} not found"));
                    if check_level >= 4 {
                        break;
                    }
                }
            }

            if errors.is_empty() {
                Ok(Value::Bool(true))
            } else {
                Ok(json!({
                    "valid": false,
                    "errors": errors,
                    "checked_blocks": (tip_height - start_height + 1)
                }))
            }
        } else {
            Err(anyhow::anyhow!(STORAGE_NOT_AVAILABLE_MSG))
        }
    }

    /// Get chain tips
    ///
    /// Returns information about all known chain tips.
    /// Params: [] (no parameters)
    pub async fn get_chain_tips(&self) -> Result<Value> {
        #[cfg(debug_assertions)]
        debug!("RPC: getchaintips");

        if let Some(ref storage) = self.storage {
            let (tip_hash, _tip_height) = storage.chain().get_tip_hash_and_height()?;
            let index = storage.chain().block_index();

            let indexed_tips = index.chain_tips()?;
            let mut tips = Vec::with_capacity(indexed_tips.len().max(1));

            if indexed_tips.is_empty() {
                if tip_hash != blvm_protocol::Hash::default() {
                    let height = storage.chain().get_height()?.unwrap_or(0);
                    tips.push(json!({
                        "height": height,
                        "hash": encode_hash32_rpc(&tip_hash),
                        "branchlen": 0,
                        "status": "active"
                    }));
                }
            } else {
                for (hash, entry) in indexed_tips {
                    let branchlen = index.branch_length(&hash, &tip_hash)?;
                    let status = if storage.chain().is_invalid(&hash).unwrap_or(false)
                        || entry.status == crate::storage::block_index::BlockIndexStatus::Invalid
                    {
                        "invalid"
                    } else if hash == tip_hash {
                        "active"
                    } else {
                        "valid-fork"
                    };

                    tips.push(json!({
                        "height": entry.height,
                        "hash": encode_hash32_rpc(&hash),
                        "branchlen": branchlen,
                        "status": status
                    }));
                }
                tips.sort_by(|a, b| {
                    let ha = a.get("height").and_then(|v| v.as_u64()).unwrap_or(0);
                    let hb = b.get("height").and_then(|v| v.as_u64()).unwrap_or(0);
                    hb.cmp(&ha)
                });
            }

            Ok(json!(tips))
        } else {
            Ok(json!([]))
        }
    }

    /// Get chain transaction statistics
    ///
    /// Params: ["nblocks"] (optional, default: 1 month of blocks)
    pub async fn get_chain_tx_stats(&self, params: &Value) -> Result<Value> {
        #[cfg(debug_assertions)]
        debug!("RPC: getchaintxstats");

        let nblocks = if params.as_array().is_none_or(|items| items.is_empty()) {
            None
        } else {
            Some(param_u64_default(params, 0, 4320))
        };

        if let Some(ref storage) = self.storage {
            let tip_height = storage.chain().get_height()?.unwrap_or(0);

            let start_height = chain_tx_stats_start_height(tip_height, nblocks);

            let range_size = (tip_height - start_height + 1) as usize;

            // Use headers instead of full blocks (much faster - headers are ~80 bytes vs MB for blocks)
            let storage_for_stats = Arc::clone(storage);
            let (timestamps, tx_counts, total_tx_count) = tokio::task::spawn_blocking(move || {
                let mut timestamps = Vec::with_capacity(range_size);
                let mut tx_counts = Vec::with_capacity(range_size);
                for height in start_height..=tip_height {
                    if let Ok(Some(hash)) = storage_for_stats.blocks().get_hash_by_height(height)
                        && let Ok(Some(header)) = storage_for_stats.blocks().get_header(&hash)
                    {
                        timestamps.push(header.timestamp);
                        let n_tx = storage_for_stats
                            .blocks()
                            .get_block_metadata(&hash)
                            .ok()
                            .flatten()
                            .map(|m| m.n_tx as u64)
                            .unwrap_or(0);
                        tx_counts.push(n_tx);
                    }
                }
                // Cumulative tx count at chain tip (not limited to the stats window).
                let total_tx_count: u64 = (0..=tip_height)
                    .filter_map(|height| {
                        storage_for_stats
                            .blocks()
                            .get_hash_by_height(height)
                            .ok()
                            .flatten()
                            .and_then(|hash| {
                                storage_for_stats
                                    .blocks()
                                    .get_block_metadata(&hash)
                                    .ok()
                                    .flatten()
                                    .map(|m| m.n_tx as u64)
                            })
                    })
                    .sum();
                (timestamps, tx_counts, total_tx_count)
            })
            .await
            .map_err(|e| anyhow::anyhow!("getchaintxstats join: {e}"))?;

            if timestamps.is_empty() {
                return Ok(json!({
                    "time": 0,
                    "txcount": 0,
                    "window_final_block_height": tip_height,
                    "window_block_count": 0,
                    "window_tx_count": 0,
                    "window_interval": 0,
                    "txrate": 0.0
                }));
            }

            let first_timestamp = timestamps[0];
            let last_timestamp = timestamps[timestamps.len() - 1];
            let window_interval = last_timestamp.saturating_sub(first_timestamp);
            let window_tx_count: u64 = tx_counts.iter().sum();
            let window_block_count = timestamps.len() as u64;

            let txrate = if window_interval > 0 {
                window_tx_count as f64 / window_interval as f64
            } else {
                0.0
            };

            Ok(json!({
                "time": last_timestamp,
                "txcount": total_tx_count,
                "window_final_block_height": tip_height,
                "window_block_count": window_block_count,
                "window_tx_count": window_tx_count,
                "window_interval": window_interval,
                "txrate": txrate
            }))
        } else {
            Ok(json!({
                "time": 0,
                "txcount": 0,
                "window_final_block_height": 0,
                "window_block_count": 0,
                "window_tx_count": 0,
                "window_interval": 0,
                "txrate": 0.0
            }))
        }
    }

    /// Get block statistics
    ///
    /// Params: ["hash_or_height"] (block hash or height)
    pub async fn get_block_stats(&self, params: &Value) -> Result<Value> {
        debug!("RPC: getblockstats");

        let hash_or_height: Option<String> = params
            .get(0)
            .and_then(|p| p.as_u64().map(|h| h.to_string()))
            .or_else(|| {
                params
                    .get(0)
                    .and_then(|p| p.as_str())
                    .map(|s| s.to_string())
            });
        let hash_or_height = hash_or_height.as_deref();

        if let Some(ref storage) = self.storage {
            let block_hash = if let Some(hoh) = hash_or_height {
                // Try to parse as height first
                if let Ok(height) = hoh.parse::<u64>() {
                    storage
                        .blocks()
                        .get_hash_by_height(height)?
                        .ok_or_else(|| {
                            anyhow::Error::from(BlockNotFoundError::new(format!(
                                "at height {height}"
                            )))
                        })?
                } else {
                    decode_hash32(hoh).map_err(|e| anyhow::anyhow!("Invalid block hash: {e}"))?
                }
            } else {
                // Default to tip
                storage
                    .chain()
                    .get_tip_hash()?
                    .ok_or_else(|| anyhow::anyhow!("Chain not initialized"))?
            };

            if let Ok(Some(block)) = storage.blocks().get_block(&block_hash) {
                let tx_count = block.transactions.len();

                let witnesses = storage.blocks().get_witness(&block_hash).ok().flatten();
                let (stripped_size, block_size, block_weight) =
                    Self::compute_block_wire_sizes(&block, witnesses.as_deref());

                // Get block height
                let height = storage
                    .blocks()
                    .get_height_by_hash(&block_hash)?
                    .unwrap_or(0);

                // Count inputs and outputs
                let input_count: usize = block.transactions.iter().map(|tx| tx.inputs.len()).sum();
                let output_count: usize =
                    block.transactions.iter().map(|tx| tx.outputs.len()).sum();
                let spent_prevouts: usize = block
                    .transactions
                    .iter()
                    .skip(1)
                    .map(|tx| tx.inputs.len())
                    .sum();
                let utxo_increase = output_count as i64 - spent_prevouts as i64;

                let total_out = u64::try_from(crate::storage::chainstate::utxo_money_total(
                    block.transactions.iter().flat_map(|tx| {
                        tx.outputs
                            .iter()
                            .map(|out| out.value)
                            .filter(|value| *value >= 0)
                    }),
                )?)
                .unwrap_or(u64::MAX);

                // Calculate block subsidy
                let subsidy = self.block_subsidy(height)?;

                // Total fees = coinbase outputs minus block subsidy (satoshis).
                let total_fees = if !block.transactions.is_empty() {
                    let coinbase_outputs =
                        u64::try_from(crate::storage::chainstate::utxo_money_total(
                            block.transactions[0]
                                .outputs
                                .iter()
                                .map(|out| out.value)
                                .filter(|value| *value >= 0),
                        )?)
                        .unwrap_or(u64::MAX);
                    coinbase_outputs.saturating_sub(subsidy)
                } else {
                    0
                };

                let tx_vsize = |index: usize, tx: &blvm_protocol::Transaction| -> u64 {
                    let witness = witnesses
                        .as_ref()
                        .and_then(|all| all.get(index))
                        .map(|stack| stack.as_slice());
                    let (_, _, _, vsize) =
                        crate::rpc::rawtx::RawTxRpc::calculate_segwit_sizes(tx, witness);
                    (vsize as u64).max(1)
                };
                let non_coinbase_vsize: u64 = block
                    .transactions
                    .iter()
                    .enumerate()
                    .skip(1)
                    .map(|(index, tx)| tx_vsize(index, tx))
                    .sum();
                let avgfeerate = if non_coinbase_vsize > 0 {
                    total_fees as f64 / non_coinbase_vsize as f64 * 1000.0 / 100_000_000.0
                } else {
                    0.0
                };
                #[cfg(feature = "production")]
                let tx_fees = storage
                    .blocks()
                    .get_undo_log(&block_hash)
                    .ok()
                    .flatten()
                    .map(|undo| non_coinbase_fee_sats(&block, &undo))
                    .unwrap_or_default();
                #[cfg(not(feature = "production"))]
                let tx_fees: Vec<Option<u64>> = Vec::new();
                let mut sorted_fees: Vec<u64> = tx_fees.iter().copied().flatten().collect();
                sorted_fees.sort_unstable();
                let min_fee_sats = sorted_fees.first().copied().unwrap_or(0);
                let max_fee_sats = sorted_fees.last().copied().unwrap_or(0);
                let median_fee_sats = if sorted_fees.is_empty() {
                    0
                } else {
                    sorted_fees[sorted_fees.len() / 2]
                };
                let fee_btc = |sats: u64| sats as f64 / 100_000_000.0;
                let mut rates: Vec<f64> = block
                    .transactions
                    .iter()
                    .enumerate()
                    .skip(1)
                    .zip(tx_fees.iter())
                    .filter_map(|((index, tx), fee)| {
                        fee.map(|fee| {
                            fee as f64 / tx_vsize(index, tx) as f64 * 1000.0 / 100_000_000.0
                        })
                    })
                    .collect();
                rates.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
                let rate_at = |pct: usize| -> f64 {
                    if rates.is_empty() {
                        0.0
                    } else {
                        rates[pct * (rates.len() - 1) / 100]
                    }
                };
                let min_feerate = rates.first().copied().unwrap_or(0.0);
                let max_feerate = rates.last().copied().unwrap_or(0.0);
                let tx_sizes: Vec<usize> = block
                    .transactions
                    .iter()
                    .enumerate()
                    .map(|(index, tx)| {
                        let witness = witnesses.as_ref().and_then(|all| all.get(index));
                        if let Some(witness) = witness
                            && witness.iter().any(|stack| !stack.is_empty())
                                && let Ok(bytes) = blvm_protocol::serialization::transaction::serialize_transaction_with_witness(tx, witness) {
                                    return bytes.len();
                                }
                        blvm_protocol::serialization::transaction::serialize_transaction(tx).len()
                    })
                    .collect();
                let mut ordered_sizes = tx_sizes.clone();
                ordered_sizes.sort_unstable();
                let mintxsize = ordered_sizes.first().copied().unwrap_or(0);
                let maxtxsize = ordered_sizes.last().copied().unwrap_or(0);
                let mediantxsize = ordered_sizes
                    .get(ordered_sizes.len() / 2)
                    .copied()
                    .unwrap_or(0);
                let swtxs = witnesses
                    .as_ref()
                    .map(|all| {
                        all.iter()
                            .filter(|stacks| stacks.iter().any(|stack| !stack.is_empty()))
                            .count()
                    })
                    .unwrap_or(0);
                let segwit_tx = |index: usize| {
                    witnesses
                        .as_ref()
                        .and_then(|all| all.get(index))
                        .is_some_and(|stacks| stacks.iter().any(|stack| !stack.is_empty()))
                };
                let swtotal_size: usize = tx_sizes
                    .iter()
                    .enumerate()
                    .filter(|(index, _)| segwit_tx(*index))
                    .map(|(_, size)| *size)
                    .sum();
                let swtotal_weight: u64 = block
                    .transactions
                    .iter()
                    .enumerate()
                    .filter(|(index, _)| segwit_tx(*index))
                    .map(|(index, tx)| {
                        let witness = witnesses
                            .as_ref()
                            .and_then(|all| all.get(index))
                            .map(|stacks| stacks.as_slice());
                        let (_, _, weight, _) =
                            crate::rpc::rawtx::RawTxRpc::calculate_segwit_sizes(tx, witness);
                        weight
                    })
                    .sum();

                Ok(json!({
                    "avgfee": if tx_count > 1 { total_fees as f64 / (tx_count - 1) as f64 / 100_000_000.0 } else { 0.0 },
                    "avgfeerate": avgfeerate,
                    "avgtxsize": if tx_count > 0 { block_size / tx_count } else { 0 },
                    "blockhash": encode_hash32_rpc(&block_hash),
                    "feerate_percentiles": [rate_at(10), rate_at(25), rate_at(50), rate_at(75), rate_at(90)],
                    "height": height,
                    "ins": input_count,
                    "maxfee": fee_btc(max_fee_sats),
                    "maxfeerate": max_feerate,
                    "maxtxsize": maxtxsize,
                    "medianfee": fee_btc(median_fee_sats),
                    "mediantime": self.median_time_through_height(storage, height, block.header.timestamp),
                    "mediantxsize": mediantxsize,
                    "minfee": fee_btc(min_fee_sats),
                    "minfeerate": min_feerate,
                    "mintxsize": mintxsize,
                    "outs": output_count,
                    "subsidy": subsidy,
                    "swtotal_size": swtotal_size,
                    "swtotal_weight": swtotal_weight,
                    "swtxs": swtxs,
                    "time": block.header.timestamp,
                    "total_out": total_out,
                    "total_size": block_size,
                    "total_weight": block_weight,
                    "totalfee": total_fees as f64 / 100_000_000.0,
                    "txs": tx_count,
                    "utxo_increase": utxo_increase,
                    "utxo_size_inc": 0
                }))
            } else {
                Err(BlockNotFoundError::new("").into())
            }
        } else {
            Err(anyhow::anyhow!(STORAGE_NOT_AVAILABLE_MSG))
        }
    }

    /// Prune blockchain
    ///
    /// Params: ["height"] (height to prune up to)
    pub async fn prune_blockchain(&self, params: &Value) -> Result<Value> {
        debug!("RPC: pruneblockchain");

        let height = params
            .get(0)
            .and_then(|p| p.as_u64())
            .ok_or_else(|| anyhow::anyhow!(HEIGHT_PARAM_REQUIRED_MSG))?;

        if let Some(ref storage) = self.storage {
            let tip_height = storage.chain().get_height()?.unwrap_or(0);

            // Check if IBD is in progress (height == 0 indicates no blocks synced)
            let is_ibd = tip_height == 0;

            if height >= tip_height {
                return Err(anyhow::anyhow!(
                    "Cannot prune to height >= tip height ({height} >= {tip_height})"
                ));
            }

            // Get pruning manager
            if let Some(pruning_manager) = storage.pruning() {
                // Perform pruning
                let stats = pruning_manager.prune_to_height(height, tip_height, is_ibd)?;

                // Flush storage to persist changes
                storage.flush()?;

                Ok(json!({
                    "pruned_height": height,
                    "blocks_pruned": stats.blocks_pruned,
                    "blocks_kept": stats.blocks_kept,
                    "headers_kept": stats.headers_kept,
                    "storage_freed_bytes": stats.storage_freed,
                }))
            } else {
                Err(anyhow::anyhow!(
                    "Pruning is not enabled. Configure pruning in node configuration."
                ))
            }
        } else {
            Err(anyhow::anyhow!(STORAGE_NOT_AVAILABLE_MSG))
        }
    }

    /// Get pruning information
    ///
    /// Params: []
    pub async fn get_prune_info(&self, _params: &Value) -> Result<Value> {
        debug!("RPC: getpruneinfo");

        if let Some(ref storage) = self.storage {
            let tip_height = storage.chain().get_height()?.unwrap_or(0);
            let is_pruning_enabled = storage.is_pruning_enabled();

            if let Some(pruning_manager) = storage.pruning() {
                let stats = pruning_manager.get_stats();
                let config = &pruning_manager.config;

                // Determine pruning mode
                let mode_str = match &config.mode {
                    crate::config::PruningMode::Disabled => "disabled",
                    crate::config::PruningMode::Normal => "normal",
                    crate::config::PruningMode::Aggressive => "aggressive",
                };

                Ok(json!({
                    "pruning_enabled": is_pruning_enabled,
                    "mode": mode_str,
                    "auto_prune": config.auto_prune,
                    "auto_prune_interval": crate::config::AUTO_PRUNE_INTERVAL,
                    "keep_blocks": config.keep_window(),
                    "current_height": tip_height,
                    "last_prune_height": stats.last_prune_height,
                    "total_blocks_pruned": stats.blocks_pruned,
                    "total_blocks_kept": stats.blocks_kept,
                    "total_headers_kept": stats.headers_kept,
                    "total_storage_freed_bytes": stats.storage_freed,
                }))
            } else {
                Ok(json!({
                    "pruning_enabled": false,
                    "mode": "disabled",
                    "auto_prune": false,
                    "current_height": tip_height,
                }))
            }
        } else {
            // Graceful degradation
            Ok(json!({
                "pruning_enabled": false,
                "mode": "disabled",
                "note": STORAGE_NOT_AVAILABLE_MSG
            }))
        }
    }

    /// Disconnect `target` and every descendant that is still the active chain.
    /// One walk from the tip collects that chain; each block is undone once.
    fn disconnect_invalid_block(
        &self,
        storage: &Storage,
        target: &blvm_protocol::Hash,
    ) -> Result<Vec<blvm_protocol::Hash>> {
        let Some(tip) = storage.chain().get_tip_hash()? else {
            return Ok(Vec::new());
        };
        let mut chain = Vec::new();
        let mut cursor = tip;
        let mut seen = HashSet::new();
        let mut found = false;
        loop {
            if !seen.insert(cursor) {
                break;
            }
            chain.push(cursor);
            if cursor == *target {
                found = true;
                break;
            }
            let Some(header) = storage.blocks().get_header(&cursor)? else {
                break;
            };
            if header.prev_block_hash == [0u8; 32] || header.prev_block_hash == cursor {
                break;
            }
            cursor = header.prev_block_hash;
        }
        if !found {
            return Err(anyhow::anyhow!(
                "invalidateblock target is not in the active chain"
            ));
        }
        // Check every block before disconnecting any, so a pruned block cannot stop the walk halfway.
        for hash in &chain {
            if !storage.blocks().has_undo_log(hash)? {
                return Err(anyhow::anyhow!(
                    "missing undo log for block {}; it may be pruned. Nothing was changed",
                    crate::storage::hashing::hash_to_rpc_hex(hash)
                ));
            }
        }
        let header = storage
            .blocks()
            .get_header(target)?
            .ok_or_else(|| anyhow::anyhow!("missing header for invalidated block"))?;
        let tip_height = storage.chain().get_height()?.unwrap_or(0);
        let depth = chain.len() as u64;
        if tip_height < depth {
            if tip_height + 1 != depth {
                return Err(anyhow::anyhow!(
                    "invalidateblock stopped at genesis before the target"
                ));
            }
            // Genesis has no parent to move the tip to. Keep the original
            // behavior: undo its coins in place and leave the tip on it.
            let undo = storage
                .blocks()
                .get_undo_log(target)?
                .ok_or_else(|| anyhow::anyhow!("missing undo log for invalidated block"))?;
            if depth > 1 {
                crate::node::reorg_executor::commit_invalidation(
                    storage,
                    &chain[..chain.len() - 1],
                    0,
                    *target,
                )?;
            }
            if let Some((_, tree)) = storage.open_engine_resume_snapshot()? {
                use crate::node::reorg_executor as reorg;
                let delta = reorg::snapshot_batch_coin_delta(&[&undo], &[]);
                reorg::commit_utxo_snapshot_delta(
                    tree.as_ref(),
                    storage.utxo_value_codec(),
                    &[&undo],
                    &[],
                    None,
                    None,
                )?;
                storage.note_chain_coins_changed();
                reorg::record_snapshot_coin_delta(storage, delta, None)?;
                reorg::rewind_snapshot_height(storage, 0)?;
                tree.remove(reorg::SNAPSHOT_REORG_ROLLBACK_KEY)?;
            } else {
                for entry in &undo.entries {
                    if entry.new_utxo.is_some() {
                        storage.utxos().remove_utxo(&entry.outpoint)?;
                    }
                    if let Some(prev) = &entry.previous_utxo
                        && !crate::storage::ibd_engine::types::is_provably_unspendable(
                            &prev.script_pubkey,
                        )
                    {
                        storage.utxos().add_utxo(&entry.outpoint, prev.as_ref())?;
                    }
                }
            }
            return Ok(chain);
        }
        let parent = header.prev_block_hash;
        if storage.blocks().get_header(&parent)?.is_none() {
            return Err(anyhow::anyhow!(
                "missing parent header for invalidated block"
            ));
        }
        crate::node::reorg_executor::commit_invalidation(
            storage,
            &chain,
            tip_height - depth,
            parent,
        )?;
        Ok(chain)
    }

    /// Invalidate block
    ///
    /// Params: ["blockhash"] (block hash to invalidate)
    ///
    /// Walks the active chain back to a stored header and disconnects it.
    /// A walk that misses the target returns an error. An undo error is returned.
    pub async fn invalidate_block(&self, params: &Value) -> Result<Value> {
        debug!("RPC: invalidateblock");

        let blockhash = params
            .get(0)
            .and_then(|p| p.as_str())
            .ok_or_else(|| anyhow::anyhow!(BLOCK_HASH_PARAM_REQUIRED_MSG))?;

        let hash =
            decode_hash32(blockhash).map_err(|e| anyhow::anyhow!("Invalid block hash: {e}"))?;

        if let Some(ref storage) = self.storage {
            let _edit = CHAIN_EDIT.lock().await;
            let disconnected = self.disconnect_invalid_block(storage, &hash)?;
            storage.chain().mark_invalid(&hash)?;
            self.update_mempool_after_invalidate(storage, &disconnected);

            // Publish BlockDisconnected for payment reorg handling
            let height = storage
                .blocks()
                .get_height_by_hash(&hash)
                .ok()
                .flatten()
                .unwrap_or(0);
            if let Some(ref ep) = self.event_publisher {
                ep.publish_block_disconnected(&hash, height).await;

                if let Ok(Some(new_tip)) = storage.chain().get_tip_hash()
                    && new_tip != hash
                {
                    ep.publish_chain_reorg(&hash, &new_tip).await;
                }
            }

            // The invalidation is committed. A fork that fails to activate
            // leaves the node on the parent.
            if !disconnected.is_empty()
                && let Err(error) = self.activate_best_valid_tip(storage)
            {
                warn!("invalidateblock: no other fork activated: {error:#}");
            }

            Ok(Value::Null)
        } else {
            // Graceful degradation: return informative error instead of failing silently
            Err(anyhow::anyhow!(STORAGE_NOT_AVAILABLE_MSG))
        }
    }

    /// Reconsider block
    ///
    /// Params: ["blockhash"] (block hash to reconsider)
    pub async fn reconsider_block(&self, params: &Value) -> Result<Value> {
        debug!("RPC: reconsiderblock");

        let blockhash = params
            .get(0)
            .and_then(|p| p.as_str())
            .ok_or_else(|| anyhow::anyhow!(BLOCK_HASH_PARAM_REQUIRED_MSG))?;

        let hash =
            decode_hash32(blockhash).map_err(|e| anyhow::anyhow!("Invalid block hash: {e}"))?;

        if let Some(ref storage) = self.storage {
            let rpc = self.clone();
            let storage = Arc::clone(storage);
            let edit = CHAIN_EDIT.lock().await;
            tokio::task::spawn_blocking(move || {
                let _edit = edit;
                rpc.reset_block_failure_flags(&storage, &hash)?;
                rpc.activate_best_valid_tip(&storage)
            })
            .await
            .map_err(|e| anyhow::anyhow!("reconsiderblock task failed: {e}"))??;
            Ok(Value::Null)
        } else {
            // Graceful degradation: return informative error instead of failing silently
            Err(anyhow::anyhow!(STORAGE_NOT_AVAILABLE_MSG))
        }
    }

    fn update_mempool_after_invalidate(
        &self,
        storage: &Storage,
        disconnected: &[blvm_protocol::Hash],
    ) {
        let Some(pool) = self.mempool.as_ref() else {
            return;
        };
        if let Some(storage_arc) = self.storage.as_ref() {
            pool.set_storage(Arc::clone(storage_arc));
        }
        if disconnected.len() <= 10 {
            // Re-admit against the post-invalidate chain view. Installing an empty
            // in-memory set would hide restored coins from admission.
            for hash in disconnected.iter().rev() {
                let loaded = storage.blocks().get_block_and_witnesses(hash);
                let (block, witnesses) = match loaded {
                    Ok(Some(pair)) => pair,
                    _ => match storage.blocks().get_block(hash) {
                        Ok(Some(block)) => {
                            let empty = block
                                .transactions
                                .iter()
                                .map(|tx| tx.inputs.iter().map(|_| Vec::new()).collect())
                                .collect();
                            (block, empty)
                        }
                        _ => continue,
                    },
                };
                for (tx_index, tx) in block.transactions.iter().enumerate() {
                    if blvm_protocol::transaction::is_coinbase(tx) {
                        continue;
                    }
                    let wits = witnesses.get(tx_index).cloned();
                    let _ = pool.add_transaction_with_witness(tx.clone(), wits);
                }
            }
        }
        pool.evict_transactions_missing_inputs(storage);
    }

    /// Clear the invalid mark on `hash`, its descendants, and its ancestors.
    /// Other branches that fork off an ancestor keep their marks.
    fn reset_block_failure_flags(
        &self,
        storage: &Storage,
        hash: &blvm_protocol::Hash,
    ) -> Result<()> {
        use crate::storage::block_index::BlockIndexStatus;
        use std::collections::HashMap;

        let mut marked: HashSet<_> = storage.chain().get_invalid_blocks()?.into_iter().collect();
        let entries = storage.chain().block_index().all_entries()?;
        marked.extend(
            entries
                .iter()
                .filter(|(_, entry)| entry.status == BlockIndexStatus::Invalid)
                .map(|(candidate, _)| *candidate),
        );
        if marked.is_empty() {
            return Ok(());
        }

        let mut parents = HashMap::with_capacity(entries.len());
        let mut children: HashMap<_, Vec<_>> = HashMap::with_capacity(entries.len());
        for (candidate, entry) in entries {
            parents.insert(candidate, entry.prev_hash);
            children.entry(entry.prev_hash).or_default().push(candidate);
        }

        // Collect descendants before adding ancestors, or every block below
        // genesis would count as related.
        let mut related = HashSet::from([*hash]);
        let mut stack = vec![*hash];
        while let Some(parent) = stack.pop() {
            for child in children.get(&parent).into_iter().flatten() {
                if related.insert(*child) {
                    stack.push(*child);
                }
            }
        }

        let mut cursor = *hash;
        while let Some(&prev) = parents.get(&cursor) {
            if prev == [0u8; 32] || !related.insert(prev) {
                break;
            }
            cursor = prev;
        }

        let clear: Vec<_> = marked.intersection(&related).copied().collect();
        storage.chain().reconsider_many(&clear)
    }

    fn activate_best_valid_tip(&self, storage: &Storage) -> Result<()> {
        #[cfg(feature = "production")]
        {
            let Some(protocol) = self.protocol.as_ref() else {
                return Ok(());
            };
            let (active, _) = storage.chain().get_tip_hash_and_height()?;
            let mut failure = None;
            for tip in Self::heavier_valid_tips(storage, &active)? {
                let mut utxo_set = blvm_protocol::UtxoSet::default();
                let mempool = self.mempool.as_ref().map(|pool| pool.as_ref());
                match crate::node::reorg_executor::try_activate_heavier_fork(
                    storage,
                    storage.blocks().as_ref(),
                    protocol,
                    &tip,
                    &mut utxo_set,
                    self.event_publisher.as_ref(),
                    mempool,
                ) {
                    Ok(true) => return Ok(()),
                    Ok(false) => {}
                    Err(error) => {
                        warn!("could not activate {}: {error:#}", encode_hash32_rpc(&tip));
                        failure.get_or_insert(error);
                    }
                }
            }
            if let Some(error) = failure {
                return Err(error);
            }
        }
        #[cfg(not(feature = "production"))]
        {
            let _ = storage;
        }
        Ok(())
    }

    /// Ends of valid branches with more work than `active`, heaviest first.
    /// A block whose children are all invalid or bodiless ends its branch.
    #[cfg(feature = "production")]
    fn heavier_valid_tips(
        storage: &Storage,
        active: &blvm_protocol::Hash,
    ) -> Result<Vec<blvm_protocol::Hash>> {
        use crate::node::chain_selector::chainwork_at;
        use std::collections::HashMap;

        let invalid: HashSet<_> = storage.chain().get_invalid_blocks()?.into_iter().collect();
        let parents: HashMap<_, _> = storage
            .chain()
            .block_index()
            .all_entries()?
            .into_iter()
            .map(|(hash, entry)| (hash, entry.prev_hash))
            .collect();
        let referenced: HashSet<_> = parents.values().copied().collect();
        let active_work = chainwork_at(storage, active)?;

        let mut candidates = Vec::new();
        let mut visited = HashSet::new();
        for leaf in parents.keys().filter(|hash| !referenced.contains(*hash)) {
            // Step down past blocks that cannot end a branch.
            let mut cursor = *leaf;
            while cursor != *active && visited.insert(cursor) {
                let Some(&parent) = parents.get(&cursor) else {
                    break;
                };
                let work = chainwork_at(storage, &cursor)?;
                if work <= active_work {
                    break;
                }
                if invalid.contains(&cursor) || !storage.blocks().has_block(&cursor)? {
                    cursor = parent;
                    continue;
                }
                match Self::lowest_invalid_ancestor(storage, &parent, &invalid)? {
                    Some(below) => cursor = below,
                    None => {
                        candidates.push((cursor, work));
                        break;
                    }
                }
            }
        }
        // Equal work falls back to hash order, so the choice is repeatable.
        candidates.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
        Ok(candidates.into_iter().map(|(hash, _)| hash).collect())
    }

    /// Walk stored headers from `start` down to the active chain. Returns the
    /// parent of the lowest invalid block on the way.
    #[cfg(feature = "production")]
    fn lowest_invalid_ancestor(
        storage: &Storage,
        start: &blvm_protocol::Hash,
        invalid: &HashSet<blvm_protocol::Hash>,
    ) -> Result<Option<blvm_protocol::Hash>> {
        let mut below = None;
        if invalid.is_empty() {
            return Ok(below);
        }
        let tip_height = storage.chain().get_height()?.unwrap_or(0);
        let mut cursor = *start;
        let mut seen = HashSet::new();
        while cursor != [0u8; 32] && seen.insert(cursor) {
            let bad = invalid.contains(&cursor);
            // Entries above the tip can be headers that were never connected.
            if !bad
                && let Some(height) = storage.blocks().get_height_by_hash(&cursor)?
                && height <= tip_height
                && storage.blocks().get_hash_by_height(height)? == Some(cursor)
            {
                break;
            }
            let header = storage.blocks().get_header(&cursor)?;
            cursor = header.map_or([0u8; 32], |header| header.prev_block_hash);
            if bad {
                below = Some(cursor);
            }
        }
        Ok(below)
    }

    /// Wait for new block
    ///
    /// Params: ["timeout"] (optional, timeout in seconds, default: immediate check only)
    ///
    /// When timeout is set, polls until tip changes or timeout. Without timeout, returns current tip immediately.
    pub async fn wait_for_new_block(&self, params: &Value) -> Result<Value> {
        debug!("RPC: waitfornewblock");

        let timeout_secs = param_u64(params, 0);
        let storage = self.require_storage().map_err(|e| anyhow::anyhow!("{e}"))?;

        let initial_tip = storage.chain().get_tip_hash()?;
        let initial_tip_clone = initial_tip;

        if timeout_secs.is_none() {
            if let Some(ref tip_hash) = initial_tip {
                let tip_height = storage.chain().get_height()?.unwrap_or(0);
                return Ok(json!({
                    "hash": encode_hash32_rpc(tip_hash),
                    "height": tip_height
                }));
            }
            return Err(anyhow::anyhow!("Chain not initialized"));
        }

        let deadline = tokio::time::Instant::now()
            + tokio::time::Duration::from_secs(timeout_secs.unwrap_or(0).min(86_400));
        let poll_interval = POLL_INTERVAL_WAIT_FOR_BLOCK;

        while tokio::time::Instant::now() < deadline {
            let current = storage.chain().get_tip_hash()?;
            match (&initial_tip_clone, &current) {
                (Some(init), Some(cur)) if init != cur => {
                    let tip_height = storage.chain().get_height()?.unwrap_or(0);
                    return Ok(json!({
                        "hash": encode_hash32_rpc(cur),
                        "height": tip_height
                    }));
                }
                (None, Some(cur)) => {
                    let tip_height = storage.chain().get_height()?.unwrap_or(0);
                    return Ok(json!({
                        "hash": encode_hash32_rpc(cur),
                        "height": tip_height
                    }));
                }
                _ => {}
            }
            tokio::time::sleep(poll_interval).await;
        }

        if let Some(tip_hash) = storage.chain().get_tip_hash()? {
            let tip_height = storage.chain().get_height()?.unwrap_or(0);
            Ok(json!({
                "hash": encode_hash32_rpc(&tip_hash),
                "height": tip_height
            }))
        } else {
            Err(anyhow::anyhow!("Chain not initialized"))
        }
    }

    /// Wait for specific block
    ///
    /// Params: ["blockhash", "timeout"] (block hash, optional timeout in seconds)
    ///
    /// When timeout is set, polls until block appears or timeout. Without timeout, checks immediately.
    pub async fn wait_for_block(&self, params: &Value) -> Result<Value> {
        debug!("RPC: waitforblock");

        let blockhash =
            param_str_required(params, 0, "waitforblock").map_err(|e| anyhow::anyhow!("{e}"))?;

        let timeout_secs = param_u64(params, 1);
        let hash =
            decode_hash32(&blockhash).map_err(|e| anyhow::anyhow!("Invalid block hash: {e}"))?;

        let storage = self.require_storage().map_err(|e| anyhow::anyhow!("{e}"))?;

        if timeout_secs.is_none() {
            if let Ok(Some(_block)) = storage.blocks().get_block(&hash) {
                let height = storage.blocks().get_height_by_hash(&hash)?.unwrap_or(0);
                return Ok(json!({
                    "hash": blockhash,
                    "height": height
                }));
            }
            return Err(BlockNotFoundError::new("").into());
        }

        let deadline = tokio::time::Instant::now()
            + tokio::time::Duration::from_secs(timeout_secs.unwrap_or(0).min(86_400));
        let poll_interval = POLL_INTERVAL_WAIT_FOR_BLOCK;

        while tokio::time::Instant::now() < deadline {
            if let Ok(Some(_block)) = storage.blocks().get_block(&hash) {
                let height = storage.blocks().get_height_by_hash(&hash)?.unwrap_or(0);
                return Ok(json!({
                    "hash": blockhash,
                    "height": height
                }));
            }
            tokio::time::sleep(poll_interval).await;
        }

        Err(BlockNotFoundError::new("").into())
    }

    /// Wait for block height
    ///
    /// Params: ["height", "timeout"] (block height, optional timeout in seconds)
    ///
    /// When timeout is set, polls until block at height exists or timeout. Without timeout, checks immediately.
    pub async fn wait_for_block_height(&self, params: &Value) -> Result<Value> {
        debug!("RPC: waitforblockheight");

        let height = params
            .get(0)
            .and_then(|p| p.as_u64())
            .ok_or_else(|| anyhow::anyhow!(HEIGHT_PARAM_REQUIRED_MSG))?;

        let timeout_secs = param_u64(params, 1);

        let storage = self.require_storage().map_err(|e| anyhow::anyhow!("{e}"))?;

        if timeout_secs.is_none() {
            let tip_height = storage.chain().get_height()?.unwrap_or(0);
            if height <= tip_height {
                if let Ok(Some(hash)) = storage.blocks().get_hash_by_height(height) {
                    return Ok(json!({
                        "hash": encode_hash32_rpc(&hash),
                        "height": height
                    }));
                }
                return Err(BlockNotFoundError::new(format!("at height {height}")).into());
            }
            return Err(anyhow::anyhow!(
                "Block at height {height} not yet available (tip: {tip_height})"
            ));
        }

        let deadline = tokio::time::Instant::now()
            + tokio::time::Duration::from_secs(timeout_secs.unwrap_or(0).min(86_400));
        let poll_interval = POLL_INTERVAL_WAIT_FOR_BLOCK;

        while tokio::time::Instant::now() < deadline {
            let tip_height = storage.chain().get_height()?.unwrap_or(0);
            if height <= tip_height
                && let Ok(Some(hash)) = storage.blocks().get_hash_by_height(height)
            {
                return Ok(json!({
                    "hash": encode_hash32_rpc(&hash),
                    "height": height
                }));
            }
            tokio::time::sleep(poll_interval).await;
        }

        let tip_height = storage.chain().get_height()?.unwrap_or(0);
        Err(anyhow::anyhow!(
            "Block at height {height} not yet available (tip: {tip_height})"
        ))
    }

    /// Get block filter (BIP158)
    ///
    /// Params: ["blockhash", "filtertype"] (block hash, filter type, default: 0 = Basic)
    pub async fn get_block_filter(&self, params: &Value) -> Result<Value> {
        debug!("RPC: getblockfilter");

        let blockhash = params
            .get(0)
            .and_then(|p| p.as_str())
            .ok_or_else(|| anyhow::anyhow!(BLOCK_HASH_PARAM_REQUIRED_MSG))?;

        let filtertype = param_u64_default(params, 1, 0); // Default: Basic filter

        if filtertype != 0 {
            return Err(anyhow::anyhow!("Only filter type 0 (Basic) is supported"));
        }

        let hash =
            decode_hash32(blockhash).map_err(|e| anyhow::anyhow!("Invalid block hash: {e}"))?;

        if let Some(ref storage) = self.storage {
            let Some((filter, header)) =
                crate::storage::basic_filter_index::lookup_or_build(storage, &hash)?
            else {
                return Err(BlockNotFoundError::new("").into());
            };
            Ok(json!({
                "filter": hex::encode(filter),
                "header": hex::encode(header),
            }))
        } else {
            // Graceful degradation: return informative error instead of failing silently
            Err(anyhow::anyhow!(STORAGE_NOT_AVAILABLE_MSG))
        }
    }

    /// Get index information
    ///
    /// Params: [] (no parameters)
    pub async fn get_index_info(&self, _params: &Value) -> Result<Value> {
        debug!("RPC: getindexinfo");

        let storage = self.require_storage()?;

        // Get index statistics
        let index_stats = storage
            .transactions()
            .get_index_stats()
            .map_err(|e| RpcError::internal_error(format!("Failed to get index stats: {e}")))?;

        let best_block_height = storage.chain().get_height()?.unwrap_or(0);
        let storage_for_sync = Arc::clone(storage);
        let (tx_synced, filter_synced) = tokio::task::spawn_blocking(move || {
            (
                txindex_synced(&storage_for_sync, best_block_height),
                filter_index_synced(&storage_for_sync, best_block_height),
            )
        })
        .await
        .map_err(|e| anyhow::anyhow!("getindexinfo join: {e}"))?;

        // Return available indexes with statistics
        Ok(json!({
            "txindex": {
                "synced": tx_synced,
                "best_block_height": best_block_height,
                "total_transactions": index_stats.total_transactions,
                "address_index_enabled": index_stats.address_index_enabled,
                "value_index_enabled": index_stats.value_index_enabled,
                "indexed_addresses": index_stats.indexed_addresses,
                "indexed_value_buckets": index_stats.indexed_value_buckets,
            },
            "basic block filter index": {
                "synced": filter_synced,
                "best_block_height": best_block_height
            }
        }))
    }

    /// Get transaction IDs for an address
    ///
    /// Params: [address (string, hex-encoded script_pubkey)]
    /// Returns: Array of transaction IDs (hex strings)
    pub async fn getaddresstxids(&self, params: &Value) -> Result<Value> {
        debug!("RPC: getaddresstxids");

        let storage = self.require_storage()?;

        // Parse address parameter
        let address = params
            .get(0)
            .and_then(|p| p.as_str())
            .ok_or_else(|| RpcError::missing_parameter("address", Some("string")))?;

        // Decode address to script_pubkey (hex script or Bech32/Base58 address).
        let script_pubkey = self.resolve_script_pubkey_param(address)?;
        require_address_index(storage, "getaddresstxids")?;

        // Get transactions for this address
        let transactions = storage
            .transactions()
            .get_transactions_by_address(&script_pubkey)
            .map_err(|e| RpcError::internal_error(format!("Failed to query address: {e}")))?;

        // Extract transaction IDs
        let txids: Vec<String> = transactions
            .iter()
            .map(|tx| {
                let tx_hash = blvm_protocol::block::calculate_tx_id(tx);
                encode_hash32_rpc(&tx_hash)
            })
            .collect();

        Ok(json!(txids))
    }

    /// Get balance for an address
    ///
    /// Params: [address (string, hex-encoded script_pubkey)]
    /// Returns: Balance information
    pub async fn getaddressbalance(&self, params: &Value) -> Result<Value> {
        debug!("RPC: getaddressbalance");

        let storage = self.require_storage()?;

        // Parse address parameter
        let address = params
            .get(0)
            .and_then(|p| p.as_str())
            .ok_or_else(|| RpcError::missing_parameter("address", Some("string")))?;

        // Decode address to script_pubkey (hex script or Bech32/Base58 address).
        let script_pubkey = self.resolve_script_pubkey_param(address)?;
        require_address_index(storage, "getaddressbalance")?;

        // Get transactions for this address
        let transactions = storage
            .transactions()
            .get_transactions_by_address(&script_pubkey)
            .map_err(|e| RpcError::internal_error(format!("Failed to query address: {e}")))?;

        let mut balance: i64 = 0;
        let mut received: i64 = 0;
        let mut sent: i64 = 0;

        for tx in &transactions {
            use blvm_protocol::block::calculate_tx_id;
            let txid = calculate_tx_id(tx);

            for (idx, output) in tx.outputs.iter().enumerate() {
                if output.script_pubkey == script_pubkey {
                    received += output.value;
                    let outpoint = blvm_protocol::OutPoint {
                        hash: txid,
                        index: idx as u32,
                    };
                    if storage
                        .read_chain_prevout(&outpoint)
                        .ok()
                        .flatten()
                        .is_some()
                    {
                        balance += output.value;
                    } else {
                        sent += output.value;
                    }
                }
            }
        }

        Ok(json!({
            "balance": balance,
            "received": received,
            "sent": sent,
        }))
    }

    /// Get comprehensive blockchain state in a single call
    ///
    /// Params: []
    /// Returns: Combined information from getblockchaininfo, getbestblockhash, getblockcount, getdifficulty
    pub async fn get_blockchain_state(&self) -> Result<Value> {
        debug!("RPC: getblockchainstate");

        if let Some(ref storage) = self.storage {
            let (tip_hash, height) = storage.chain().get_tip_hash_and_height()?;
            let tip_header = storage.chain().get_tip_header()?.unwrap_or({
                // Return genesis block header as fallback
                blvm_protocol::BlockHeader {
                    version: 1,
                    prev_block_hash: [0u8; 32],
                    merkle_root: [0u8; 32],
                    timestamp: 1231006505,
                    bits: 0x1d00ffff,
                    nonce: 0,
                }
            });

            let difficulty = Self::calculate_difficulty(tip_header.bits);
            let chainwork = storage
                .chain()
                .get_chainwork(&tip_hash)?
                .map(Self::format_chainwork)
                .unwrap_or_else(|| ZERO_HASH_STR.to_string());

            let stored_headers = storage.blocks().highest_stored_height()?;
            if let Ok(Some(gap)) = storage.blocks().stored_height_gap() {
                tracing::warn!(
                    "block height index has a gap at {gap}; later blocks sit past the contiguous prefix"
                );
            }
            let headers = stored_headers.unwrap_or(height).max(height);
            let (in_ibd, verification_progress) = ibd_sync_fields(height, stored_headers);
            let mediantime = self.median_time_through_height(storage, height, tip_header.timestamp);
            let softforks = self.softforks_json(height);
            Ok(json!({
                "chain": self.get_chain_name(),
                "blocks": height,
                "headers": headers,
                "bestblockhash": encode_hash32_rpc(&tip_hash),
                "difficulty": difficulty,
                "mediantime": mediantime,
                "verificationprogress": verification_progress,
                "initialblockdownload": in_ibd,
                "chainwork": chainwork,
                "size_on_disk": storage.disk_size().unwrap_or(0),
                "pruned": storage.is_pruning_enabled(),
                "softforks": softforks,
                "warnings": ""
            }))
        } else {
            let (in_ibd, verification_progress) = ibd_sync_fields(0, None);
            let softforks = self.softforks_json(0);
            Ok(json!({
                "chain": self.get_chain_name(),
                "blocks": 0,
                "headers": 0,
                "bestblockhash": ZERO_HASH_STR,
                "difficulty": 1.0,
                "mediantime": 0,
                "verificationprogress": verification_progress,
                "initialblockdownload": in_ibd,
                "chainwork": ZERO_HASH_STR,
                "size_on_disk": 0,
                "pruned": false,
                "softforks": softforks,
                "warnings": ""
            }))
        }
    }

    /// Validate a Bitcoin address and return detailed information
    ///
    /// Params: ["address"]
    /// Returns: Address validation result with script type, network, etc.
    pub async fn validate_address(&self, params: &Value) -> Result<Value> {
        debug!("RPC: validateaddress");

        let address = crate::rpc::validation::validate_string_param(
            params,
            0,
            "address",
            Some(crate::rpc::validation::MAX_ADDRESS_STRING_LENGTH),
        )
        .map_err(anyhow::Error::new)?;

        use crate::rpc::rawtx::address_string_to_script_pubkey;
        use blvm_protocol::address::BitcoinAddress;

        if let Ok(decoded) = BitcoinAddress::decode(&address) {
            // Fail closed: with no protocol and no stored chain (e.g. a fresh datadir before the
            // genesis chain_info is written) the node's network is unknown, so no address is valid.
            if self
                .known_chain_name()
                .is_none_or(|chain| !Self::witness_address_on_this_chain(decoded.network, chain))
            {
                return Ok(json!({
                    "isvalid": false,
                    "address": address,
                }));
            }
            let Some(network) = self.chain_network() else {
                return Ok(json!({
                    "isvalid": false,
                    "address": address,
                }));
            };
            let Ok(script_pubkey) = address_string_to_script_pubkey(&address, network) else {
                return Ok(json!({
                    "isvalid": false,
                    "address": address,
                }));
            };
            let is_witness = true;
            let is_script = decoded.witness_version == 0 && decoded.witness_program.len() == 32;
            let script_type = match (decoded.witness_version, decoded.witness_program.len()) {
                (0, 20) => "witness_v0_keyhash",
                (0, 32) => "witness_v0_scripthash",
                (1, 32) => "witness_v1_taproot",
                (2, 32) => "witness_v2_p2mr",
                _ => "witness_unknown",
            };
            return Ok(json!({
                "isvalid": true,
                "address": address,
                "scriptPubKey": hex::encode(&script_pubkey),
                "isscript": is_script,
                "iswitness": is_witness,
                "witness_version": decoded.witness_version,
                "witness_program": hex::encode(&decoded.witness_program),
                "script_type": script_type,
            }));
        }

        let Some(network) = self.chain_network() else {
            return Ok(json!({
                "isvalid": false,
                "address": address,
            }));
        };
        if let Ok(script_pubkey) = address_string_to_script_pubkey(&address, network) {
            let version =
                crate::rpc::rawtx::base58check_decode(&address).and_then(|d| d.first().copied());
            // Fail closed on an unknown chain, as for witness addresses above.
            if self.known_chain_name().is_none_or(|chain| {
                !version.is_some_and(|v| Self::base58_address_on_this_chain(v, chain))
            }) {
                return Ok(json!({
                    "isvalid": false,
                    "address": address,
                }));
            }
            let is_p2sh = address.starts_with('3') || address.starts_with('2');
            let script_type = if is_p2sh { "scripthash" } else { "pubkeyhash" };
            return Ok(json!({
                "isvalid": true,
                "address": address,
                "scriptPubKey": hex::encode(&script_pubkey),
                "isscript": is_p2sh,
                "iswitness": false,
                "witness_version": null,
                "witness_program": null,
                "script_type": script_type,
            }));
        }

        Ok(json!({
            "isvalid": false,
            "address": address,
        }))
    }

    /// Get comprehensive address information
    ///
    /// Params: ["address"]
    /// Returns: Address balance, transaction count, UTXO count, etc.
    pub async fn get_address_info(&self, params: &Value) -> Result<Value> {
        debug!("RPC: getaddressinfo");

        let address = params
            .get(0)
            .and_then(|p| p.as_str())
            .ok_or_else(|| RpcError::missing_parameter("address", Some("string")))?;

        // Decode address to script_pubkey (hex script or Bech32/Base58 address).
        let script_pubkey = self.resolve_script_pubkey_param(address)?;

        if let Some(ref storage) = self.storage {
            let index_on = storage
                .transactions()
                .get_index_stats()
                .map(|stats| stats.address_index_enabled)
                .unwrap_or(false);
            if !index_on {
                return Err(anyhow::anyhow!(
                    "getaddressinfo: address index is not enabled"
                ));
            }
            // Get transactions for this address
            let transactions = storage
                .transactions()
                .get_transactions_by_address(&script_pubkey)
                .map_err(|e| RpcError::internal_error(format!("Failed to query address: {e}")))?;

            let tx_count = transactions.len();

            // Calculate balance and UTXO count
            let mut balance: i64 = 0;
            let mut utxo_count = 0;
            let mut received: i64 = 0;
            let mut utxos = Vec::new();

            for tx in &transactions {
                use blvm_protocol::block::calculate_tx_id;
                let txid = calculate_tx_id(tx);

                for (idx, output) in tx.outputs.iter().enumerate() {
                    if output.script_pubkey.as_slice() == script_pubkey.as_slice()
                        && in_money_range(output.value)
                    {
                        received += output.value;
                        let outpoint = blvm_protocol::OutPoint {
                            hash: txid,
                            index: idx as u32,
                        };
                        match storage.read_chain_prevout(&outpoint) {
                            Ok(Some(_)) => {
                                balance += output.value;
                                utxo_count += 1;
                                utxos.push(json!({
                                    "txid": encode_hash32_rpc(&txid),
                                    "vout": idx,
                                    "value": output.value,
                                }));
                            }
                            Ok(None) => {}
                            Err(err) => {
                                return Err(anyhow::anyhow!(
                                    "getaddressinfo: utxo read failed: {err}"
                                ));
                            }
                        }
                    }
                }
            }
            let sent = storage
                .transactions()
                .spent_value_for_script(&script_pubkey)
                .unwrap_or(0);
            let script_type = crate::rpc::rawtx::script_pubkey_type(&script_pubkey);
            let isscript = script_type == "scripthash" || script_type == "witness_v0_scripthash";
            let (witness_version, witness_program) = match script_type {
                "witness_v0_keyhash" | "witness_v0_scripthash" if script_pubkey.len() >= 2 => {
                    let n = script_pubkey[1] as usize;
                    if script_pubkey.len() >= 2 + n {
                        (
                            Value::from(0),
                            Value::String(hex::encode(&script_pubkey[2..2 + n])),
                        )
                    } else {
                        (Value::Null, Value::Null)
                    }
                }
                "witness_v1_taproot" if script_pubkey.len() >= 34 => (
                    Value::from(1),
                    Value::String(hex::encode(&script_pubkey[2..34])),
                ),
                "witness_v2_p2mr" if script_pubkey.len() >= 34 => (
                    Value::from(2),
                    Value::String(hex::encode(&script_pubkey[2..34])),
                ),
                _ => (Value::Null, Value::Null),
            };

            Ok(json!({
                "address": address,
                "scriptPubKey": hex::encode(&script_pubkey),
                "ismine": false,
                "iswatchonly": false,
                "isscript": isscript,
                "iswitness": script_type.starts_with("witness"),
                "witness_version": witness_version,
                "witness_program": witness_program,
                "script_type": script_type,
                "pubkey": Value::Null,
                "embedded": Value::Null,
                "iscompressed": Value::Null,
                "label": "",
                "timestamp": Value::Null,
                "hdkeypath": Value::Null,
                "hdseedid": Value::Null,
                "hdmasterfingerprint": Value::Null,
                "labels": [],
                "balance": balance as f64 / 100_000_000.0,
                "received": received as f64 / 100_000_000.0,
                "sent": sent as f64 / 100_000_000.0,
                "tx_count": tx_count,
                "utxo_count": utxo_count,
                "utxos": utxos
            }))
        } else {
            Err(anyhow::anyhow!(
                "getaddressinfo: address index is not enabled"
            ))
        }
    }
}

#[cfg(test)]
mod txoutset_tests {
    use super::*;
    use blvm_protocol::opcodes::OP_1;
    use blvm_protocol::{OutPoint, UTXO};

    #[tokio::test]
    async fn txoutset_total_rejects_a_negative_value() {
        let temp = tempfile::TempDir::new().unwrap();
        let storage = Arc::new(Storage::new(temp.path()).unwrap());
        storage
            .utxos()
            .add_utxo(
                &OutPoint {
                    hash: [1u8; 32],
                    index: 0,
                },
                &UTXO {
                    value: 50_000,
                    script_pubkey: vec![OP_1].into(),
                    height: 0,
                    is_coinbase: false,
                },
            )
            .unwrap();
        storage
            .utxos()
            .add_utxo(
                &OutPoint {
                    hash: [9u8; 32],
                    index: 0,
                },
                &UTXO {
                    value: -1,
                    script_pubkey: vec![OP_1].into(),
                    height: 0,
                    is_coinbase: false,
                },
            )
            .unwrap();

        let err = BlockchainRpc::with_dependencies(storage)
            .get_txoutset_info()
            .await
            .unwrap_err();
        assert!(err.to_string().contains("outside the money range"), "{err}");
    }

    #[tokio::test]
    async fn txoutset_total_counts_a_snapshot_coin_the_table_does_not_hold() {
        let temp = tempfile::TempDir::new().unwrap();
        let storage = Arc::new(Storage::new(temp.path()).unwrap());
        let tree = storage.open_tree("ibd_utxos_ckpt_a").unwrap();
        let prevout = OutPoint {
            hash: [3u8; 32],
            index: 0,
        };
        let utxo = UTXO {
            value: 50_000,
            script_pubkey: vec![OP_1].into(),
            height: 1,
            is_coinbase: false,
        };
        let key = crate::storage::disk_utxo::outpoint_to_key(&prevout);
        let bytes = crate::storage::utxo_value_codec::encode_utxo_with_codec(
            storage.utxo_value_codec(),
            &utxo,
        )
        .unwrap();
        tree.insert(&key, &bytes).unwrap();

        let info = BlockchainRpc::with_dependencies(storage)
            .get_txoutset_info()
            .await
            .unwrap();
        let sats = (info["total_amount"].as_f64().unwrap() * 100_000_000.0).round() as u128;
        assert_eq!(info["txouts"], 1);
        assert_eq!(sats, 50_000);
    }

    #[tokio::test]
    async fn txoutset_scan_does_not_load_the_full_set() {
        let temp = tempfile::TempDir::new().unwrap();
        let storage = Arc::new(Storage::new(temp.path()).unwrap());
        storage
            .utxos()
            .add_utxo(
                &OutPoint {
                    hash: [5u8; 32],
                    index: 0,
                },
                &UTXO {
                    value: 1,
                    script_pubkey: vec![OP_1].into(),
                    height: 0,
                    is_coinbase: false,
                },
            )
            .unwrap();
        crate::storage::utxostore::reset_get_all_utxos_calls();
        let info = BlockchainRpc::with_dependencies(storage)
            .get_txoutset_info()
            .await
            .unwrap();
        assert_eq!(info["txouts"], 1);
        assert_eq!(crate::storage::utxostore::get_all_utxos_calls(), 0);
    }

    #[tokio::test]
    async fn txoutset_after_disk_stats_does_not_load_the_full_set() {
        use blvm_protocol::BlockHeader;

        let temp = tempfile::TempDir::new().unwrap();
        let storage = Arc::new(Storage::new(temp.path()).unwrap());
        storage
            .chain()
            .initialize(&BlockHeader {
                version: 1,
                prev_block_hash: [0u8; 32],
                merkle_root: [0u8; 32],
                timestamp: 1_600_000_000,
                bits: 0,
                nonce: 1,
            })
            .unwrap();
        storage
            .utxos()
            .add_utxo(
                &OutPoint {
                    hash: [6u8; 32],
                    index: 0,
                },
                &UTXO {
                    value: 1,
                    script_pubkey: vec![OP_1].into(),
                    height: 0,
                    is_coinbase: false,
                },
            )
            .unwrap();
        storage.persist_chain_utxo_stats().unwrap();
        crate::storage::utxostore::reset_get_all_utxos_calls();
        let info = BlockchainRpc::with_dependencies(storage)
            .get_txoutset_info()
            .await
            .unwrap();
        assert_eq!(info["txouts"], 1);
        assert_eq!(crate::storage::utxostore::get_all_utxos_calls(), 0);
    }

    #[test]
    fn disk_connect_persists_streamed_utxo_stats() {
        let sync = include_str!("../node/sync.rs");
        let run_loop = include_str!("../node/run_loop.rs");
        assert!(
            sync.contains("storage.persist_chain_utxo_stats()"),
            "disk connect must persist streamed UTXO stats"
        );
        assert!(
            run_loop.contains("node.storage.persist_chain_utxo_stats()"),
            "run loop must persist streamed UTXO stats when the memory set is empty"
        );
        let wire = include_str!("../network/wire_dispatch.rs");
        assert!(
            wire.contains("ProtocolMessage::GetUTXOSet(_)"),
            "wire dispatch must deliver GetUTXOSet"
        );
        assert!(
            wire.contains("ProtocolMessage::GetUTXOProof(_)"),
            "wire dispatch must deliver GetUTXOProof"
        );
    }

    #[tokio::test]
    async fn overlapping_uncached_txoutset_calls_scan_once() {
        use blvm_protocol::BlockHeader;

        let temp = tempfile::TempDir::new().unwrap();
        let storage = Arc::new(Storage::new(temp.path()).unwrap());
        storage
            .chain()
            .initialize(&BlockHeader {
                version: 1,
                prev_block_hash: [0u8; 32],
                merkle_root: [0u8; 32],
                timestamp: 1_600_000_000,
                bits: 0,
                nonce: 1,
            })
            .unwrap();
        storage
            .utxos()
            .add_utxo(
                &OutPoint {
                    hash: [7u8; 32],
                    index: 0,
                },
                &UTXO {
                    value: 1,
                    script_pubkey: vec![OP_1].into(),
                    height: 0,
                    is_coinbase: false,
                },
            )
            .unwrap();
        super::watch_txoutset_scans(&storage);
        let rpc = Arc::new(BlockchainRpc::with_dependencies(Arc::clone(&storage)));
        let first = {
            let rpc = Arc::clone(&rpc);
            tokio::spawn(async move { rpc.get_txoutset_info().await })
        };
        let second = {
            let rpc = Arc::clone(&rpc);
            tokio::spawn(async move { rpc.get_txoutset_info().await })
        };
        let first = first.await.unwrap().unwrap();
        let second = second.await.unwrap().unwrap();
        assert_eq!(first["txouts"], 1);
        assert_eq!(second["txouts"], 1);
        assert_eq!(super::txoutset_scans(), 1);
    }

    #[tokio::test]
    async fn txoutset_ignores_cached_stats_when_a_snapshot_is_the_chain() {
        use crate::storage::chainstate::UTXOStats;
        use blvm_protocol::BlockHeader;

        let temp = tempfile::TempDir::new().unwrap();
        let storage = Arc::new(Storage::new(temp.path()).unwrap());
        storage
            .chain()
            .initialize(&BlockHeader {
                version: 1,
                prev_block_hash: [0u8; 32],
                merkle_root: [0u8; 32],
                timestamp: 1_600_000_000,
                bits: 0,
                nonce: 1,
            })
            .unwrap();
        let tip = storage.chain().get_tip_hash().unwrap().unwrap();
        storage
            .chain()
            .store_utxo_stats(
                &tip,
                &UTXOStats {
                    height: 0,
                    txouts: 9,
                    total_amount: 1,
                    muhash: [0u8; 32],
                    transactions: 9,
                },
            )
            .unwrap();
        let tree = storage.open_tree("ibd_utxos_ckpt_a").unwrap();
        let prevout = OutPoint {
            hash: [4u8; 32],
            index: 0,
        };
        let utxo = UTXO {
            value: 50_000,
            script_pubkey: vec![OP_1].into(),
            height: 1,
            is_coinbase: false,
        };
        let key = crate::storage::disk_utxo::outpoint_to_key(&prevout);
        let bytes = crate::storage::utxo_value_codec::encode_utxo_with_codec(
            storage.utxo_value_codec(),
            &utxo,
        )
        .unwrap();
        tree.insert(&key, &bytes).unwrap();

        let info = BlockchainRpc::with_dependencies(storage)
            .get_txoutset_info()
            .await
            .unwrap();
        let sats = (info["total_amount"].as_f64().unwrap() * 100_000_000.0).round() as u128;
        assert_eq!(info["txouts"], 1);
        assert_eq!(sats, 50_000);
    }

    #[tokio::test]
    async fn txoutset_reuses_the_snapshot_count_it_just_stored() {
        use blvm_protocol::BlockHeader;

        let temp = tempfile::TempDir::new().unwrap();
        let storage = Arc::new(Storage::new(temp.path()).unwrap());
        storage
            .chain()
            .initialize(&BlockHeader {
                version: 1,
                prev_block_hash: [0u8; 32],
                merkle_root: [0u8; 32],
                timestamp: 1_600_000_000,
                bits: 0,
                nonce: 1,
            })
            .unwrap();
        let tree = storage.open_tree("ibd_utxos_ckpt_a").unwrap();
        let prevout = OutPoint {
            hash: [8u8; 32],
            index: 0,
        };
        let utxo = UTXO {
            value: 50_000,
            script_pubkey: vec![OP_1].into(),
            height: 1,
            is_coinbase: false,
        };
        let key = crate::storage::disk_utxo::outpoint_to_key(&prevout);
        let bytes = crate::storage::utxo_value_codec::encode_utxo_with_codec(
            storage.utxo_value_codec(),
            &utxo,
        )
        .unwrap();
        tree.insert(&key, &bytes).unwrap();

        let rpc = BlockchainRpc::with_dependencies(Arc::clone(&storage));
        let first = rpc.get_txoutset_info().await.unwrap();
        assert_eq!(first["txouts"], 1);

        let replaced = UTXO {
            value: 1,
            script_pubkey: vec![OP_1].into(),
            height: 1,
            is_coinbase: false,
        };
        let replaced_bytes = crate::storage::utxo_value_codec::encode_utxo_with_codec(
            storage.utxo_value_codec(),
            &replaced,
        )
        .unwrap();
        tree.insert(&key, &replaced_bytes).unwrap();

        let second = rpc.get_txoutset_info().await.unwrap();
        let sats = (second["total_amount"].as_f64().unwrap() * 100_000_000.0).round() as u128;
        assert_eq!(second["txouts"], 1);
        assert_eq!(sats, 50_000, "{second}");
    }
}

#[cfg(test)]
#[path = "blockchain_block_stats_tests.rs"]
mod block_stats_tests;

/// First height `getchaintxstats` includes.
/// An omitted count covers 4320 blocks ending at the tip.
pub(crate) fn chain_tx_stats_start_height(tip_height: u64, nblocks: Option<u64>) -> u64 {
    let nblocks = nblocks.unwrap_or(4320);
    if tip_height >= nblocks {
        tip_height - nblocks + 1
    } else {
        0
    }
}

/// First height `verifychain` checks.
/// An omitted count checks 288 blocks ending at the tip. `0` starts at genesis.
pub(crate) fn verify_chain_start_height(tip_height: u64, num_blocks: Option<u64>) -> u64 {
    match num_blocks.unwrap_or(288) {
        0 => 0,
        n => tip_height.saturating_sub(n.saturating_sub(1)),
    }
}

#[cfg(test)]
mod verify_chain_span_tests {
    use super::chain_tx_stats_start_height;
    use super::verify_chain_start_height;

    #[test]
    fn omitted_count_checks_288_blocks_and_zero_checks_the_whole_chain() {
        let tip = 10_000u64;
        let omitted = verify_chain_start_height(tip, None);
        assert_eq!(tip - omitted + 1, 288);
        assert_eq!(verify_chain_start_height(tip, Some(0)), 0);
        assert_eq!(verify_chain_start_height(tip, Some(1)), tip);
    }

    #[test]
    fn omitted_chain_tx_stats_covers_one_month() {
        let tip = 10_000u64;
        let omitted = chain_tx_stats_start_height(tip, None);
        assert_eq!(tip - omitted + 1, 4320);
        let explicit = chain_tx_stats_start_height(tip, Some(144));
        assert_eq!(tip - explicit + 1, 144);
    }
}

#[cfg(test)]
mod validate_address_network_tests {
    use super::BlockchainRpc;
    use crate::storage::Storage;
    use blvm_protocol::address::{BitcoinAddress, Network};
    use blvm_protocol::{BitcoinProtocolEngine, ProtocolVersion};
    use serde_json::json;
    use std::sync::Arc;

    #[tokio::test]
    async fn mainnet_rejects_a_testnet_witness_address() {
        let temp = tempfile::TempDir::new().unwrap();
        let storage = Arc::new(Storage::new(temp.path()).unwrap());
        let protocol = Arc::new(BitcoinProtocolEngine::new(ProtocolVersion::BitcoinV1).unwrap());
        let rpc = BlockchainRpc::with_dependencies_and_protocol(storage, protocol);
        let program = vec![0x11u8; 20];
        let testnet = BitcoinAddress::new(Network::Testnet, 0, program.clone())
            .unwrap()
            .encode()
            .unwrap();
        let mainnet = BitcoinAddress::new(Network::Mainnet, 0, program)
            .unwrap()
            .encode()
            .unwrap();
        let rejected = rpc.validate_address(&json!([testnet])).await.unwrap();
        assert_eq!(rejected["isvalid"], false);
        let accepted = rpc.validate_address(&json!([mainnet])).await.unwrap();
        assert_eq!(accepted["isvalid"], true);
    }

    #[tokio::test]
    async fn version_zero_program_of_the_wrong_length_is_invalid() {
        let temp = tempfile::TempDir::new().unwrap();
        let storage = Arc::new(Storage::new(temp.path()).unwrap());
        let protocol = Arc::new(BitcoinProtocolEngine::new(ProtocolVersion::BitcoinV1).unwrap());
        let rpc = BlockchainRpc::with_dependencies_and_protocol(storage, protocol);
        let p2wsh = BitcoinAddress::new(Network::Mainnet, 0, vec![0x22u8; 32])
            .unwrap()
            .encode()
            .unwrap();
        assert_eq!(
            rpc.validate_address(&json!([p2wsh])).await.unwrap()["isvalid"],
            true
        );
        let wrong_length = "bc1qzyg3zyg3zyg3zyg3zyg3zyg3zyg3zyg3zymalz5m";
        assert_eq!(
            rpc.validate_address(&json!([wrong_length])).await.unwrap()["isvalid"],
            false
        );
    }
}

#[cfg(test)]
mod chain_tx_stats_tests {
    use super::BlockchainRpc;
    use crate::storage::Storage;
    use blvm_protocol::{Block, BlockHeader, Transaction, TransactionInput, TransactionOutput};
    use serde_json::json;
    use std::sync::Arc;

    fn coinbase_block(prev: [u8; 32], nonce: u64, value: i64) -> Block {
        let tx = Transaction {
            version: 1,
            inputs: blvm_protocol::tx_inputs![TransactionInput {
                prevout: blvm_protocol::OutPoint {
                    hash: [0u8; 32],
                    index: 0xffffffff,
                },
                script_sig: vec![0x51],
                sequence: 0xffffffff,
            }],
            outputs: blvm_protocol::tx_outputs![TransactionOutput {
                value,
                script_pubkey: vec![0x51],
            }],
            lock_time: 0,
        };
        let txid = blvm_protocol::block::calculate_tx_id(&tx);
        Block {
            header: BlockHeader {
                version: 1,
                prev_block_hash: prev,
                merkle_root: txid,
                timestamp: 1_700_000_000 + nonce,
                bits: 0x1d00ffff,
                nonce,
            },
            transactions: vec![tx].into(),
        }
    }

    #[tokio::test]
    async fn nblocks_one_still_returns_the_full_tip_txcount() {
        let temp = tempfile::TempDir::new().unwrap();
        let storage = Arc::new(Storage::new(temp.path()).unwrap());
        let genesis = coinbase_block([0u8; 32], 1, 50);
        let genesis_hash = storage.blocks().get_block_hash(&genesis);
        storage.blocks().store_block(&genesis).unwrap();
        storage.blocks().store_height(0, &genesis_hash).unwrap();
        storage.chain().initialize(&genesis.header).unwrap();

        let tip = coinbase_block(genesis_hash, 2, 49);
        let tip_hash = storage.blocks().get_block_hash(&tip);
        storage.blocks().store_block(&tip).unwrap();
        storage.blocks().store_height(1, &tip_hash).unwrap();
        storage
            .chain()
            .update_tip(&tip_hash, &tip.header, 1)
            .unwrap();

        let rpc = BlockchainRpc::with_dependencies(storage);
        let stats = rpc.get_chain_tx_stats(&json!([1])).await.unwrap();
        assert_eq!(stats["window_block_count"], 1);
        assert_eq!(stats["txcount"], 2);
    }
}
