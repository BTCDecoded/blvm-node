//! Mempool RPC Methods
//!
//! Implements mempool-related JSON-RPC methods:
//! - getmempoolinfo
//! - getrawmempool
//! - savemempool

use crate::node::mempool::MempoolManager;
use crate::rpc::errors::RpcResult;
use crate::rpc::params::{param_bool_default, param_str, param_str_required};
use crate::storage::Storage;
use blvm_protocol::Hash;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use tracing::debug;

fn wire_len(mempool: &MempoolManager, hash: &Hash, tx: &blvm_protocol::Transaction) -> usize {
    let witnesses = mempool.get_transaction_witnesses(hash);
    crate::rpc::txwire::tx_wire(tx, witnesses.as_deref())
        .bytes
        .len()
}

/// What one pooled transaction contributes to an entry.
#[derive(Clone)]
struct EntryFacts {
    size: usize,
    wtxid: String,
    fee: u64,
    modified_fee: u64,
    replaceable: bool,
}

/// Facts already computed while answering one request.
#[derive(Default)]
struct EntryCache {
    facts: HashMap<Hash, EntryFacts>,
    prevouts: blvm_protocol::UtxoSet,
}

fn btc(sats: u64) -> f64 {
    sats as f64 / 100_000_000.0
}

fn sorted_rpc_hashes(hashes: Vec<Hash>) -> Vec<String> {
    let mut out: Vec<String> = hashes
        .iter()
        .map(crate::storage::hashing::hash_to_rpc_hex)
        .collect();
    out.sort_unstable();
    out
}

fn require_pooled(mempool: &MempoolManager, hash: &Hash) -> RpcResult<()> {
    if mempool.contains_transaction(hash) {
        Ok(())
    } else {
        Err(crate::rpc::errors::RpcError::new(
            crate::rpc::errors::RpcErrorCode::TxNotFound,
            "Transaction not in mempool",
        ))
    }
}

/// A transaction is BIP125-replaceable when it or an in-pool ancestor signals RBF.
#[cfg(test)]
fn reports_bip125_replaceable(
    tx: &blvm_protocol::Transaction,
    ancestors: impl IntoIterator<Item = blvm_protocol::Transaction>,
) -> bool {
    use blvm_protocol::mempool::signals_rbf;
    signals_rbf(tx) || ancestors.into_iter().any(|ancestor| signals_rbf(&ancestor))
}

/// Walk parent or child edges already stored on the pool. `descendants` follows children.
fn follow_pool_edges(mempool: &MempoolManager, roots: Vec<Hash>, descendants: bool) -> Vec<Hash> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    let mut stack = roots;
    while let Some(hash) = stack.pop() {
        if !seen.insert(hash) {
            continue;
        }
        let next = if descendants {
            mempool.descendant_hashes(&hash)
        } else {
            mempool.dependency_hashes(&hash)
        };
        stack.extend(next);
        out.push(hash);
    }
    out
}

/// Mempool RPC methods
#[derive(Clone)]
pub struct MempoolRpc {
    mempool: Option<Arc<MempoolManager>>,
    storage: Option<Arc<Storage>>,
}

impl MempoolRpc {
    /// Create a new mempool RPC handler
    pub fn new() -> Self {
        Self {
            mempool: None,
            storage: None,
        }
    }

    /// Create with dependencies
    pub fn with_dependencies(mempool: Arc<MempoolManager>, storage: Arc<Storage>) -> Self {
        Self {
            mempool: Some(mempool),
            storage: Some(storage),
        }
    }

    /// Get mempool information
    ///
    /// Params: []
    pub async fn getmempoolinfo(&self, _params: &Value) -> RpcResult<Value> {
        #[cfg(debug_assertions)]
        debug!("RPC: getmempoolinfo");

        if let Some(ref mempool) = self.mempool {
            let size = mempool.size();
            use blvm_protocol::block::calculate_tx_id;
            let bytes: usize = mempool
                .get_transactions()
                .iter()
                .map(|tx| {
                    let hash = calculate_tx_id(tx);
                    wire_len(mempool, &hash, tx)
                })
                .sum();
            let relay = mempool.min_relay_fee_btc_per_kvb();
            let policy = mempool.effective_policy();

            Ok(json!({
                "loaded": true,
                "size": size,
                "bytes": bytes,
                "usage": bytes,
                "maxmempool": mempool.max_mempool_bytes(),
                "mempoolminfee": relay,
                "minrelaytxfee": relay,
                "policy": {
                    "require_standard": policy.require_standard,
                    "max_op_return_script_bytes": policy.max_op_return_script_bytes
                }
            }))
        } else {
            // Graceful degradation: return empty mempool info when mempool unavailable
            tracing::debug!(
                "getmempoolinfo called but mempool not available, returning empty mempool"
            );
            Ok(json!({
                "loaded": false,
                "size": 0,
                "bytes": 0,
                "usage": 0,
                "maxmempool": 300u64.saturating_mul(1_048_576),
                "mempoolminfee": 0.00001,
                "minrelaytxfee": 0.00001,
                "note": "Mempool not available - returning empty mempool"
            }))
        }
    }

    /// Get all transaction IDs in mempool
    ///
    /// Params: [verbose (optional, default: false)]
    pub async fn getrawmempool(&self, params: &Value) -> RpcResult<Value> {
        #[cfg(debug_assertions)]
        debug!("RPC: getrawmempool");

        let verbose = param_bool_default(params, 0, false);

        if let Some(ref mempool) = self.mempool {
            let transactions = mempool.get_transactions();
            use blvm_protocol::block::calculate_tx_id;

            if verbose {
                let mut result = serde_json::Map::new();
                let mut cache = EntryCache::default();
                for tx in transactions {
                    let txid = calculate_tx_id(&tx);
                    result.insert(
                        crate::storage::hashing::hash_to_rpc_hex(&txid),
                        self.build_mempool_entry_json(mempool, &txid, &tx, &mut cache),
                    );
                }
                Ok(json!(result))
            } else {
                let txids: Vec<String> = transactions
                    .iter()
                    .map(|tx| crate::storage::hashing::hash_to_rpc_hex(&calculate_tx_id(tx)))
                    .collect();
                Ok(json!(txids))
            }
        } else if verbose {
            Ok(json!({}))
        } else {
            Ok(json!([]))
        }
    }

    /// Save mempool to disk (for node restart persistence)
    ///
    /// Params: []
    pub async fn savemempool(&self, _params: &Value) -> RpcResult<Value> {
        debug!("RPC: savemempool");

        if let Some(mempool) = &self.mempool {
            use crate::utils::env_or_default;
            let data_dir = env_or_default("DATA_DIR", "data");
            let mempool_path = mempool
                .configured_persistence_path()
                .map(std::path::PathBuf::from)
                .unwrap_or_else(|| std::path::Path::new(&data_dir).join("mempool.dat"));

            if let Some(parent) = mempool_path.parent() {
                tokio::fs::create_dir_all(parent).await.map_err(|e| {
                    crate::rpc::errors::RpcError::internal_error(format!(
                        "Failed to create mempool directory: {e}"
                    ))
                })?;
            }

            // Arc implements Deref, so we can call methods directly
            if let Err(e) = mempool.save_to_disk(&mempool_path) {
                return Err(crate::rpc::errors::RpcError::internal_error(format!(
                    "Failed to save mempool: {e}"
                )));
            }

            Ok(Value::Null)
        } else {
            Err(crate::rpc::errors::RpcError::internal_error(
                "Mempool not initialized".to_string(),
            ))
        }
    }

    /// Load a mempool dump into the live pool.
    ///
    /// Params: [] or [filepath]. A Core version 1 or 2 file is loaded. The
    /// older length-prefixed dump is still accepted. A file that is neither
    /// leaves the pool unchanged.
    pub async fn importmempool(&self, params: &Value) -> RpcResult<Value> {
        let path = param_str(params, 0)
            .map(std::path::PathBuf::from)
            .or_else(|| {
                self.mempool.as_ref().and_then(|mempool| {
                    mempool
                        .configured_persistence_path()
                        .map(std::path::PathBuf::from)
                })
            })
            .unwrap_or_else(|| std::path::PathBuf::from("data/mempool.dat"));
        let Some(mempool) = &self.mempool else {
            return Err(crate::rpc::errors::RpcError::internal_error(
                "Mempool not initialized".to_string(),
            ));
        };
        mempool.load_from_disk(&path).map_err(|err| {
            crate::rpc::errors::RpcError::internal_error(format!("importmempool failed: {err}"))
        })?;
        Ok(Value::Null)
    }

    /// Get mempool ancestors for a transaction
    ///
    /// Params: ["txid", verbose (optional, default: false)]
    pub async fn getmempoolancestors(&self, params: &Value) -> RpcResult<Value> {
        debug!("RPC: getmempoolancestors");

        let txid = param_str_required(params, 0, "getmempoolancestors")?;

        let verbose = param_bool_default(params, 1, false);

        let hash = crate::storage::hashing::hash_from_rpc_hex(&txid).map_err(|e| {
            crate::rpc::errors::RpcError::invalid_hash_format(&txid, Some(32), Some(&e))
        })?;

        if let Some(ref mempool) = self.mempool {
            // Find ancestors: transactions that this transaction depends on (spends their outputs)
            require_pooled(mempool, &hash)?;
            let ancestors = self.get_ancestors(mempool, &hash);

            if verbose {
                // Return detailed ancestor information
                let mut result = serde_json::Map::new();
                let mut cache = EntryCache::default();
                for ancestor_hash in ancestors {
                    if let Some(ancestor_tx) = mempool.get_transaction(&ancestor_hash) {
                        let ancestor_txid =
                            crate::storage::hashing::hash_to_rpc_hex(&ancestor_hash);
                        result.insert(
                            ancestor_txid,
                            self.build_mempool_entry_json(
                                mempool,
                                &ancestor_hash,
                                &ancestor_tx,
                                &mut cache,
                            ),
                        );
                    }
                }
                Ok(json!(result))
            } else {
                // Return just transaction IDs
                let txids: Vec<String> = ancestors
                    .iter()
                    .map(crate::storage::hashing::hash_to_rpc_hex)
                    .collect();
                Ok(json!(txids))
            }
        } else if verbose {
            Ok(json!({}))
        } else {
            Ok(json!([]))
        }
    }

    /// Get mempool descendants for a transaction
    ///
    /// Params: ["txid", verbose (optional, default: false)]
    pub async fn getmempooldescendants(&self, params: &Value) -> RpcResult<Value> {
        debug!("RPC: getmempooldescendants");

        let txid = param_str_required(params, 0, "getmempooldescendants")?;

        let verbose = param_bool_default(params, 1, false);

        let hash = crate::storage::hashing::hash_from_rpc_hex(&txid).map_err(|e| {
            crate::rpc::errors::RpcError::invalid_hash_format(&txid, Some(32), Some(&e))
        })?;

        if let Some(ref mempool) = self.mempool {
            require_pooled(mempool, &hash)?;
            let descendants = self.get_descendants(mempool, &hash);

            if verbose {
                // Return detailed descendant information
                let mut result = serde_json::Map::new();
                let mut cache = EntryCache::default();
                for descendant_hash in descendants {
                    if let Some(descendant_tx) = mempool.get_transaction(&descendant_hash) {
                        let descendant_txid =
                            crate::storage::hashing::hash_to_rpc_hex(&descendant_hash);
                        result.insert(
                            descendant_txid,
                            self.build_mempool_entry_json(
                                mempool,
                                &descendant_hash,
                                &descendant_tx,
                                &mut cache,
                            ),
                        );
                    }
                }
                Ok(json!(result))
            } else {
                // Return just transaction IDs
                let txids: Vec<String> = descendants
                    .iter()
                    .map(crate::storage::hashing::hash_to_rpc_hex)
                    .collect();
                Ok(json!(txids))
            }
        } else if verbose {
            Ok(json!({}))
        } else {
            Ok(json!([]))
        }
    }

    /// Get specific mempool entry
    ///
    /// Params: ["txid"]
    pub async fn getmempoolentry(&self, params: &Value) -> RpcResult<Value> {
        debug!("RPC: getmempoolentry");

        let txid = param_str_required(params, 0, "getmempoolentry")?;

        let hash = crate::storage::hashing::hash_from_rpc_hex(&txid).map_err(|e| {
            crate::rpc::errors::RpcError::invalid_hash_format(&txid, Some(32), Some(&e))
        })?;

        if let Some(ref mempool) = self.mempool {
            if let Some(tx) = mempool.get_transaction(&hash) {
                Ok(self.build_mempool_entry_json(mempool, &hash, &tx, &mut EntryCache::default()))
            } else {
                Err(crate::rpc::errors::RpcError::invalid_params(format!(
                    "Transaction {txid} not found in mempool"
                )))
            }
        } else {
            Err(crate::rpc::errors::RpcError::internal_error(
                "Mempool not initialized".to_string(),
            ))
        }
    }

    fn entry_facts(
        &self,
        mempool: &MempoolManager,
        hash: &Hash,
        tx: &blvm_protocol::Transaction,
        cache: &mut EntryCache,
    ) -> EntryFacts {
        if let Some(facts) = cache.facts.get(hash) {
            return facts.clone();
        }
        let fee = self.mempool_tx_fee_sat(tx, mempool, &mut cache.prevouts);
        let modified_fee = (fee as i64)
            .saturating_add(mempool.get_fee_delta(hash))
            .max(0) as u64;
        let witnesses = mempool.get_transaction_witnesses(hash);
        let wire = crate::rpc::txwire::tx_wire(tx, witnesses.as_deref());
        let facts = EntryFacts {
            size: wire.bytes.len(),
            wtxid: wire.hash_hex,
            fee,
            modified_fee,
            replaceable: blvm_protocol::mempool::signals_rbf(tx),
        };
        cache.facts.insert(*hash, facts.clone());
        facts
    }

    /// Size, modified fee, and replaceability of `own` plus `relatives`.
    fn package_totals(
        &self,
        mempool: &MempoolManager,
        own: &EntryFacts,
        relatives: &[Hash],
        cache: &mut EntryCache,
    ) -> (usize, u64, bool) {
        let (mut size, mut fee, mut replaceable) = (own.size, own.modified_fee, own.replaceable);
        for hash in relatives {
            let facts = match cache.facts.get(hash) {
                Some(facts) => facts.clone(),
                None => match mempool.get_transaction(hash) {
                    Some(tx) => self.entry_facts(mempool, hash, &tx, cache),
                    None => continue,
                },
            };
            size += facts.size;
            fee = fee.saturating_add(facts.modified_fee);
            replaceable |= facts.replaceable;
        }
        (size, fee, replaceable)
    }

    /// Build a Core-shaped mempool entry with package fee totals.
    fn build_mempool_entry_json(
        &self,
        mempool: &MempoolManager,
        hash: &Hash,
        tx: &blvm_protocol::Transaction,
        cache: &mut EntryCache,
    ) -> Value {
        let own = self.entry_facts(mempool, hash, tx, cache);
        let parents = mempool.dependency_hashes(hash);
        let children = mempool.descendant_hashes(hash);
        let ancestors = follow_pool_edges(mempool, parents.clone(), false);
        let descendants = follow_pool_edges(mempool, children.clone(), true);
        let (ancestor_size, ancestor_fees, replaceable) =
            self.package_totals(mempool, &own, &ancestors, cache);
        let (descendant_size, descendant_fees, _) =
            self.package_totals(mempool, &own, &descendants, cache);

        let base_fee_btc = btc(own.fee);
        let modified_fee_btc = btc(own.modified_fee);
        let ancestor_fees_btc = btc(ancestor_fees);
        let descendant_fees_btc = btc(descendant_fees);

        json!({
            "size": own.size,
            "fee": base_fee_btc,
            "modifiedfee": modified_fee_btc,
            "time": mempool.accepted_at(hash),
            "height": mempool.admission_height(hash),
            "descendantcount": descendants.len() + 1,
            "descendantsize": descendant_size,
            "descendantfees": descendant_fees_btc,
            "ancestorcount": ancestors.len() + 1,
            "ancestorsize": ancestor_size,
            "ancestorfees": ancestor_fees_btc,
            "wtxid": own.wtxid,
            "fees": {
                "base": base_fee_btc,
                "modified": modified_fee_btc,
                "ancestor": ancestor_fees_btc,
                "descendant": descendant_fees_btc
            },
            "depends": sorted_rpc_hashes(parents),
            "spentby": sorted_rpc_hashes(children),
            "bip125-replaceable": replaceable
        })
    }

    fn mempool_tx_fee_sat(
        &self,
        tx: &blvm_protocol::Transaction,
        mempool: &MempoolManager,
        prevouts: &mut blvm_protocol::UtxoSet,
    ) -> u64 {
        let Some(ref storage) = self.storage else {
            return 0;
        };
        for input in &tx.inputs {
            if prevouts.contains_key(&input.prevout) {
                continue;
            }
            if let Ok(Some(utxo)) = storage.read_chain_prevout(&input.prevout) {
                prevouts.insert(input.prevout, Arc::new(utxo));
            }
        }
        mempool.calculate_transaction_fee(tx, prevouts)
    }

    /// Ancestors of `tx_hash`, following every in-pool parent edge.
    fn get_ancestors(&self, mempool: &MempoolManager, tx_hash: &Hash) -> Vec<Hash> {
        follow_pool_edges(mempool, mempool.dependency_hashes(tx_hash), false)
    }

    /// Descendants of `tx_hash`, following every in-pool child edge.
    fn get_descendants(&self, mempool: &MempoolManager, tx_hash: &Hash) -> Vec<Hash> {
        follow_pool_edges(mempool, mempool.descendant_hashes(tx_hash), true)
    }
}

impl Default for MempoolRpc {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod replaceable_tests {
    use super::reports_bip125_replaceable;
    use blvm_protocol::{OutPoint, Transaction, TransactionInput, TransactionOutput};

    fn tx_with_sequence(sequence: u64) -> Transaction {
        Transaction {
            version: 2,
            inputs: blvm_protocol::tx_inputs![TransactionInput {
                prevout: OutPoint {
                    hash: [1u8; 32],
                    index: 0,
                },
                script_sig: vec![],
                sequence,
            }],
            outputs: blvm_protocol::tx_outputs![TransactionOutput {
                value: 1_000,
                script_pubkey: vec![0x51],
            }],
            lock_time: 0,
        }
    }

    #[test]
    fn child_of_a_replaceable_parent_is_replaceable() {
        let parent = tx_with_sequence(0xfffffffd);
        let child = tx_with_sequence(0xffffffff);
        assert!(reports_bip125_replaceable(&child, [parent]));
        assert!(!reports_bip125_replaceable(&child, []));
    }
}

#[cfg(test)]
mod verbose_pool_tests {
    use super::MempoolRpc;
    use crate::node::mempool::MempoolManager;
    use crate::storage::Storage;
    use blvm_protocol::opcodes::OP_1;
    use blvm_protocol::{
        OutPoint, Transaction, TransactionInput, TransactionOutput, UTXO, UtxoSet,
    };
    use serde_json::json;
    use std::sync::Arc;

    #[tokio::test]
    async fn entry_views_agree_and_list_direct_relatives() {
        use crate::storage::hashing::hash_to_rpc_hex as hx;
        let temp = tempfile::TempDir::new().unwrap();
        let storage = Arc::new(Storage::new(temp.path()).unwrap());
        let mempool = Arc::new(MempoolManager::new());
        let mut policy = crate::config::mempool::MempoolPolicyConfig::default();
        policy.require_standard = false;
        policy.min_tx_fee = 0;
        policy.min_relay_fee_rate = 0;
        mempool.set_policy_config(Some(policy));
        let mut prevout = OutPoint {
            hash: [3u8; 32],
            index: 0,
        };
        let utxo = UTXO {
            value: 50_000,
            script_pubkey: vec![OP_1].into(),
            height: 1,
            is_coinbase: false,
        };
        storage.utxos().add_utxo(&prevout, &utxo).unwrap();
        let mut set = UtxoSet::default();
        set.insert(prevout, Arc::new(utxo));
        mempool.set_utxo_set_arc(Arc::new(tokio::sync::Mutex::new(set)));

        let mut ids = Vec::new();
        for value in [40_000, 30_000, 20_000] {
            let tx = Transaction {
                version: 1,
                inputs: vec![TransactionInput {
                    prevout,
                    script_sig: Vec::new(),
                    // Only the root signals replaceability.
                    sequence: if ids.is_empty() { 0 } else { 0xffff_ffff },
                }]
                .into(),
                outputs: vec![TransactionOutput {
                    value,
                    script_pubkey: vec![OP_1],
                }]
                .into(),
                lock_time: 0,
            };
            assert!(mempool.add_transaction(tx.clone()).unwrap());
            let id = blvm_protocol::block::calculate_tx_id(&tx);
            ids.push(id);
            prevout = OutPoint { hash: id, index: 0 };
        }
        assert!(mempool.prioritise_transaction(&ids[0], 5_000));
        let rpc = MempoolRpc::with_dependencies(mempool, storage);

        let all = rpc.getrawmempool(&json!([true])).await.unwrap();
        for id in &ids {
            let entry = rpc.getmempoolentry(&json!([hx(id)])).await.unwrap();
            assert_eq!(entry, all[hx(id)]);
            assert_eq!(entry["bip125-replaceable"], true);
        }
        let (root, middle, leaf) = (&all[hx(&ids[0])], &all[hx(&ids[1])], &all[hx(&ids[2])]);
        assert_eq!(root["descendantfees"], json!(0.00035));
        assert_eq!(leaf["ancestorfees"], json!(0.00035));
        assert_eq!(root["descendantcount"], 3);
        assert_eq!(leaf["ancestorcount"], 3);
        assert_eq!(root["spentby"], json!([hx(&ids[1])]));
        assert_eq!(root["depends"], json!([]));
        assert_eq!(middle["depends"], json!([hx(&ids[0])]));
        assert_eq!(middle["spentby"], json!([hx(&ids[2])]));
        assert_eq!(leaf["depends"], json!([hx(&ids[1])]));

        let missing = json!(["00".repeat(32)]);
        for result in [
            rpc.getmempoolancestors(&missing).await,
            rpc.getmempooldescendants(&missing).await,
        ] {
            assert_eq!(
                result.unwrap_err().code,
                crate::rpc::errors::RpcErrorCode::TxNotFound
            );
        }
        let none = rpc
            .getmempoolancestors(&json!([hx(&ids[0])]))
            .await
            .unwrap();
        assert_eq!(none, json!([]));
    }

    #[tokio::test]
    async fn verbose_mempool_prices_the_spent_prevout() {
        use blvm_protocol::block::calculate_tx_id;

        let temp = tempfile::TempDir::new().unwrap();
        let storage = Arc::new(Storage::new(temp.path()).unwrap());
        let mempool = Arc::new(MempoolManager::new());
        let mut policy = crate::config::mempool::MempoolPolicyConfig::default();
        policy.require_standard = false;
        policy.min_tx_fee = 0;
        policy.min_relay_fee_rate = 0;
        mempool.set_policy_config(Some(policy));
        let funding = OutPoint {
            hash: [3u8; 32],
            index: 0,
        };
        let utxo = UTXO {
            value: 50_000,
            script_pubkey: vec![OP_1].into(),
            height: 1,
            is_coinbase: false,
        };
        storage.utxos().add_utxo(&funding, &utxo).unwrap();
        storage
            .utxos()
            .insert_undecodable_utxo(&OutPoint {
                hash: [9u8; 32],
                index: 1,
            })
            .unwrap();
        let mut set = UtxoSet::default();
        set.insert(funding, Arc::new(utxo));
        mempool.set_utxo_set_arc(Arc::new(tokio::sync::Mutex::new(set)));
        let tx = Transaction {
            version: 1,
            inputs: vec![TransactionInput {
                prevout: funding,
                script_sig: Vec::new(),
                sequence: blvm_protocol::constants::SEQUENCE_FINAL as u64,
            }]
            .into(),
            outputs: vec![TransactionOutput {
                value: 40_000,
                script_pubkey: vec![OP_1],
            }]
            .into(),
            lock_time: 0,
        };
        assert!(mempool.add_transaction(tx.clone()).unwrap());
        let info = MempoolRpc::with_dependencies(mempool, storage)
            .getrawmempool(&json!([true]))
            .await
            .unwrap();
        let txid = crate::storage::hashing::hash_to_rpc_hex(&calculate_tx_id(&tx));
        let fee = info[&txid]["fee"].as_f64().unwrap();
        assert!((fee - 0.0001).abs() < 1e-12, "{fee}");
    }

    fn fan_out_pool(
        dir: &std::path::Path,
    ) -> (Arc<MempoolManager>, MempoolRpc, [blvm_protocol::Hash; 3]) {
        let storage = Arc::new(Storage::new(dir).unwrap());
        let mempool = Arc::new(MempoolManager::new());
        mempool.set_policy_config(Some(crate::config::mempool::MempoolPolicyConfig {
            require_standard: false,
            min_tx_fee: 0,
            min_relay_fee_rate: 0,
            ..Default::default()
        }));
        let funding = OutPoint {
            hash: [3u8; 32],
            index: 0,
        };
        let utxo = UTXO {
            value: 100_000,
            script_pubkey: vec![OP_1].into(),
            height: 1,
            is_coinbase: false,
        };
        storage.utxos().add_utxo(&funding, &utxo).unwrap();
        let mut set = UtxoSet::default();
        set.insert(funding, Arc::new(utxo));
        mempool.set_utxo_set_arc(Arc::new(tokio::sync::Mutex::new(set)));
        let add = |inputs: &[OutPoint], outputs: &[i64], sequence: u64| {
            let tx = Transaction {
                version: 1,
                inputs: inputs
                    .iter()
                    .map(|prevout| TransactionInput {
                        prevout: *prevout,
                        script_sig: Vec::new(),
                        sequence,
                    })
                    .collect::<Vec<_>>()
                    .into(),
                outputs: outputs
                    .iter()
                    .map(|value| TransactionOutput {
                        value: *value,
                        script_pubkey: vec![OP_1],
                    })
                    .collect::<Vec<_>>()
                    .into(),
                lock_time: 0,
            };
            assert!(mempool.add_transaction(tx.clone()).unwrap());
            blvm_protocol::block::calculate_tx_id(&tx)
        };
        let root = add(&[funding], &[30_000, 30_000, 30_000], 0xffff_ffff);
        let out = |hash, index| OutPoint { hash, index };
        let left = add(&[out(root, 0)], &[25_000], 0);
        let right = add(&[out(root, 1), out(root, 2)], &[55_000], 0xffff_ffff);
        let rpc = MempoolRpc::with_dependencies(Arc::clone(&mempool), storage);
        (mempool, rpc, [root, left, right])
    }

    #[tokio::test]
    async fn entries_sort_relatives_and_clamp_negative_fees() {
        use crate::storage::hashing::hash_to_rpc_hex as hx;
        let temp = tempfile::TempDir::new().unwrap();
        let (mempool, rpc, [root, left, right]) = fan_out_pool(temp.path());
        assert!(mempool.prioritise_transaction(&left, -50_000));
        let all = rpc.getrawmempool(&json!([true])).await.unwrap();
        let entry = &all[hx(&root)];
        let mut children = vec![hx(&left), hx(&right)];
        children.sort();
        assert_eq!(entry["spentby"], json!(children));
        assert_eq!(all[hx(&right)]["depends"], json!([hx(&root)]));
        assert_eq!(all[hx(&left)]["modifiedfee"], json!(0.0));
        assert_eq!(entry["descendantfees"], json!(0.00015));
        // Replaceability flows down from parents only.
        assert_eq!(entry["bip125-replaceable"], false);
        assert_eq!(all[hx(&left)]["bip125-replaceable"], true);
        assert_eq!(all[hx(&right)]["bip125-replaceable"], false);
        let total: u64 = [root, left, right]
            .iter()
            .map(|id| all[hx(id)]["size"].as_u64().unwrap())
            .sum();
        assert_eq!(entry["descendantsize"], total);

        let below = rpc
            .getmempooldescendants(&json!([hx(&root), true]))
            .await
            .unwrap();
        assert_eq!(below[hx(&left)], all[hx(&left)]);
        assert_eq!(below[hx(&right)], all[hx(&right)]);
        let above = rpc
            .getmempoolancestors(&json!([hx(&left), true]))
            .await
            .unwrap();
        assert_eq!(above[hx(&root)], *entry);
    }

    #[tokio::test]
    async fn unknown_relatives_error_in_verbose_mode_only_with_a_mempool() {
        let temp = tempfile::TempDir::new().unwrap();
        let (_, rpc, _) = fan_out_pool(temp.path());
        let missing = json!(["00".repeat(32), true]);
        assert!(rpc.getmempoolancestors(&missing).await.is_err());
        assert!(rpc.getmempooldescendants(&missing).await.is_err());
        let bare = MempoolRpc::new();
        assert_eq!(bare.getmempoolancestors(&missing).await.unwrap(), json!({}));
        assert_eq!(
            bare.getmempooldescendants(&missing).await.unwrap(),
            json!({})
        );
    }

    #[tokio::test]
    async fn importmempool_uses_the_current_time() {
        use crate::node::core_mempool_dat::{decode, encode};
        let temp = tempfile::TempDir::new().unwrap();
        let (mempool, rpc, [root, ..]) = fan_out_pool(temp.path());
        let now = mempool.accepted_at(&root);
        let path = temp.path().join("mempool.dat");
        mempool.save_to_disk(&path).unwrap();
        let mut dump = decode(&std::fs::read(&path).unwrap()).unwrap();
        for entry in &mut dump.txs {
            assert!(entry.time >= now as i64);
            entry.time = 1;
        }
        std::fs::write(&path, encode(&dump).unwrap()).unwrap();
        mempool.clear();
        assert_eq!(mempool.size(), 0);
        rpc.importmempool(&json!([path.to_str().unwrap()]))
            .await
            .unwrap();
        assert_eq!(mempool.size(), 3);
        assert!(mempool.accepted_at(&root) >= now);
    }
}
