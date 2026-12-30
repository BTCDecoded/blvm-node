//! Transaction index implementation
//!
//! Provides fast lookup of transactions by hash and maintains transaction metadata.

use crate::config::{IndexingConfig, IndexingStrategy};
use crate::storage::database::{Database, Tree};
use crate::storage::hashing::sha256;
use anyhow::{Context, Result};
use blvm_protocol::{Hash, Transaction};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::sync::Arc;
use std::thread::{self, JoinHandle};

/// Address output entry (internal helper)
#[derive(Debug, Clone)]
struct AddressOutputEntry {
    tx_hash: Hash,
    output_index: u32,
}

/// Value entry (internal helper)
#[derive(Debug, Clone)]
struct ValueEntry {
    tx_hash: Hash,
    output_index: u32,
    value: u64,
}

/// Background work: index advanced fields for an entire block off the hot path.
struct BackgroundBlockJob {
    block: blvm_protocol::Block,
    block_hash: Hash,
    block_height: u64,
}

/// One disconnected block whose transactions leave the index.
#[cfg(any(test, feature = "production"))]
pub(crate) struct DisconnectedBlockIndex {
    pub(crate) block_hash: Hash,
    /// Witnesses by transaction position. `None` when they are unknown.
    pub(crate) witnesses: Option<Vec<Vec<blvm_protocol::segwit::Witness>>>,
    /// Spent scripts from the undo log.
    pub(crate) spent_scripts: std::collections::HashMap<blvm_protocol::OutPoint, Vec<u8>>,
}

/// Indexing statistics for monitoring
#[derive(Debug, Clone)]
pub struct IndexStats {
    pub total_transactions: usize,
    pub address_index_enabled: bool,
    pub value_index_enabled: bool,
    pub indexed_addresses: usize,
    pub indexed_value_buckets: usize,
}

/// Transaction metadata
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TxMetadata {
    pub tx_hash: Hash,
    pub block_hash: Hash,
    pub block_height: u64,
    pub tx_index: u32,
    pub size: u32,
    pub weight: u32,
}

/// Transaction index storage manager
pub struct TxIndex {
    #[allow(dead_code)]
    db: Arc<dyn Database>,
    tx_by_hash: Arc<dyn Tree>,
    tx_by_wtxid: Arc<dyn Tree>,
    tx_by_block: Arc<dyn Tree>,
    tx_metadata: Arc<dyn Tree>,
    address_tx_index: Arc<dyn Tree>,
    address_output_index: Arc<dyn Tree>,
    address_input_index: Arc<dyn Tree>,
    value_index: Arc<dyn Tree>,
    enable_address_index: bool,
    enable_value_index: bool,
    strategy: IndexingStrategy,
    max_indexed_addresses: usize,
    enable_compression: bool,
    background_indexing: bool,
    indexed_addresses: Arc<std::sync::Mutex<HashSet<[u8; 32]>>>,
    /// Keeps deferred indexers and spend records apart from removal.
    removal_lock: Arc<std::sync::Mutex<()>>,
    background_tx: Option<crossbeam_channel::Sender<BackgroundBlockJob>>,
    _background_worker: Option<JoinHandle<()>>,
}

impl TxIndex {
    /// Create a new transaction index (advanced indexing disabled).
    pub fn new(db: Arc<dyn Database>) -> Result<Self> {
        Self::with_config(db, IndexingConfig::default())
    }

    /// Create a transaction index with address/value toggles only (eager strategy).
    pub fn with_indexing(
        db: Arc<dyn Database>,
        enable_address_index: bool,
        enable_value_index: bool,
    ) -> Result<Self> {
        Self::with_config(
            db,
            IndexingConfig {
                enable_address_index,
                enable_value_index,
                ..IndexingConfig::default()
            },
        )
    }

    /// Create a transaction index from full `[storage.indexing]` config.
    pub fn with_config(db: Arc<dyn Database>, config: IndexingConfig) -> Result<Self> {
        let tx_by_hash = Arc::from(db.open_tree("tx_by_hash")?);
        let tx_by_wtxid = Arc::from(db.open_tree("tx_by_wtxid")?);
        let tx_by_block = Arc::from(db.open_tree("tx_by_block")?);
        let tx_metadata = Arc::from(db.open_tree("tx_metadata")?);
        let address_tx_index = Arc::from(db.open_tree("address_tx_index")?);
        let address_output_index = Arc::from(db.open_tree("address_output_index")?);
        let address_input_index = Arc::from(db.open_tree("address_input_index")?);
        let value_index = Arc::from(db.open_tree("value_index")?);

        let removal_lock = Arc::new(std::sync::Mutex::new(()));
        let mut background_tx = None;
        let mut background_worker = None;

        if config.strategy == IndexingStrategy::Lazy
            && config.background_indexing
            && (config.enable_address_index || config.enable_value_index)
        {
            const TXINDEX_BG_QUEUE_CAP: usize = 64;
            let (tx, rx) = crossbeam_channel::bounded::<BackgroundBlockJob>(TXINDEX_BG_QUEUE_CAP);
            let worker_index = Self {
                db: Arc::clone(&db),
                tx_by_hash: Arc::clone(&tx_by_hash),
                tx_by_wtxid: Arc::clone(&tx_by_wtxid),
                tx_by_block: Arc::clone(&tx_by_block),
                tx_metadata: Arc::clone(&tx_metadata),
                address_tx_index: Arc::clone(&address_tx_index),
                address_output_index: Arc::clone(&address_output_index),
                address_input_index: Arc::clone(&address_input_index),
                value_index: Arc::clone(&value_index),
                enable_address_index: config.enable_address_index,
                enable_value_index: config.enable_value_index,
                strategy: IndexingStrategy::Eager,
                max_indexed_addresses: config.max_indexed_addresses,
                enable_compression: config.enable_compression,
                background_indexing: false,
                indexed_addresses: Arc::new(std::sync::Mutex::new(HashSet::new())),
                removal_lock: Arc::clone(&removal_lock),
                background_tx: None,
                _background_worker: None,
            };
            background_worker = Some(thread::Builder::new().name("txindex-bg".into()).spawn(
                move || {
                    while let Ok(job) = rx.recv() {
                        if let Err(e) = worker_index.index_block_advanced(
                            &job.block,
                            &job.block_hash,
                            job.block_height,
                        ) {
                            tracing::warn!(
                                "Background transaction indexing failed at height {}: {}",
                                job.block_height,
                                e
                            );
                        }
                    }
                },
            )?);
            background_tx = Some(tx);
        }

        Ok(Self {
            db,
            tx_by_hash,
            tx_by_wtxid,
            tx_by_block,
            tx_metadata,
            address_tx_index,
            address_output_index,
            address_input_index,
            value_index,
            enable_address_index: config.enable_address_index,
            enable_value_index: config.enable_value_index,
            strategy: config.strategy,
            max_indexed_addresses: config.max_indexed_addresses,
            enable_compression: config.enable_compression,
            background_indexing: config.background_indexing,
            indexed_addresses: Arc::new(std::sync::Mutex::new(HashSet::new())),
            removal_lock,
            background_tx,
            _background_worker: background_worker,
        })
    }

    /// Index a block (basic metadata always; advanced per strategy / background settings).
    pub fn index_block(
        &self,
        block: &blvm_protocol::Block,
        block_hash: &Hash,
        block_height: u64,
    ) -> Result<()> {
        for (tx_index, tx) in block.transactions.iter().enumerate() {
            self.index_transaction(tx, block_hash, block_height, tx_index as u32)?;
        }

        if self.strategy == IndexingStrategy::Lazy
            && self.background_indexing
            && (self.enable_address_index || self.enable_value_index)
            && let Some(ref tx) = self.background_tx
        {
            let _ = tx.send(BackgroundBlockJob {
                block: block.clone(),
                block_hash: *block_hash,
                block_height,
            });
        }

        Ok(())
    }

    fn index_block_advanced(
        &self,
        block: &blvm_protocol::Block,
        block_hash: &Hash,
        block_height: u64,
    ) -> Result<()> {
        for (tx_index, tx) in block.transactions.iter().enumerate() {
            let tx_hash = blvm_protocol::block::calculate_tx_id(tx);
            let _guard = self.removal_lock.lock().unwrap_or_else(|e| e.into_inner());
            // The block may have been disconnected while this job waited.
            if self
                .get_metadata(&tx_hash)?
                .is_none_or(|metadata| metadata.block_hash != *block_hash)
            {
                continue;
            }
            self.index_transaction_advanced(tx, block_hash, block_height, tx_index as u32)?;
        }
        Ok(())
    }

    /// Index a transaction (hash metadata + optional eager advanced indexes).
    pub fn index_transaction(
        &self,
        tx: &Transaction,
        block_hash: &Hash,
        block_height: u64,
        tx_index: u32,
    ) -> Result<()> {
        self.index_transaction_basic(tx, block_hash, block_height, tx_index)?;

        if self.strategy == IndexingStrategy::Eager {
            self.index_transaction_advanced(tx, block_hash, block_height, tx_index)?;
        }

        Ok(())
    }

    fn index_transaction_basic(
        &self,
        tx: &Transaction,
        block_hash: &Hash,
        block_height: u64,
        tx_index: u32,
    ) -> Result<()> {
        let tx_hash = blvm_protocol::block::calculate_tx_id(tx);
        let tx_data = bincode::serialize(tx)?;

        let mut size = self.calculate_tx_size(tx);
        let mut weight = self.calculate_tx_weight(tx);
        // `index_wtxid` stores the witness size. Reindexing the same transaction
        // must not replace that with the stripped size.
        if let Some(existing) = self.get_metadata(&tx_hash)?
            && existing.size > size
        {
            size = existing.size;
            weight = existing.weight;
        }
        let metadata = TxMetadata {
            tx_hash,
            block_hash: *block_hash,
            block_height,
            tx_index,
            size,
            weight,
        };
        let metadata_data = bincode::serialize(&metadata)?;
        let block_key = self.block_tx_key(block_hash, tx_index);

        crate::storage::database::commit_keyed(&[
            (
                self.tx_by_hash.as_ref(),
                tx_hash.as_slice(),
                Some(tx_data.as_slice()),
            ),
            (
                self.tx_metadata.as_ref(),
                tx_hash.as_slice(),
                Some(metadata_data.as_slice()),
            ),
            (
                self.tx_by_block.as_ref(),
                block_key.as_slice(),
                Some(tx_hash.as_slice()),
            ),
        ])
    }

    fn index_transaction_advanced(
        &self,
        tx: &Transaction,
        _block_hash: &Hash,
        _block_height: u64,
        _tx_index: u32,
    ) -> Result<()> {
        let tx_hash = blvm_protocol::block::calculate_tx_id(tx);
        if self.enable_address_index {
            self.index_addresses(tx, &tx_hash)?;
        }
        if self.enable_value_index {
            self.index_values(tx, &tx_hash)?;
        }
        Ok(())
    }

    fn can_add_address_key(&self, address_hash: &[u8; 32]) -> Result<bool> {
        if self.max_indexed_addresses == 0 {
            return Ok(true);
        }
        if self.address_tx_index.get(address_hash)?.is_some() {
            return Ok(true);
        }
        Ok(self.address_tx_index.len()? < self.max_indexed_addresses)
    }

    fn encode_index_blob(&self, data: &[u8]) -> Result<Vec<u8>> {
        #[cfg(feature = "compression")]
        {
            if self.enable_compression {
                return zstd::encode_all(data, 3)
                    .context("Transaction index blob compression failed");
            }
        }
        #[cfg(not(feature = "compression"))]
        let _ = self.enable_compression;
        Ok(data.to_vec())
    }

    fn decode_index_blob(&self, data: &[u8]) -> Result<Vec<u8>> {
        #[cfg(feature = "compression")]
        {
            if self.enable_compression && Self::is_zstd(data) {
                return crate::storage::zstd_limit::decode_bounded(data)
                    .context("Transaction index blob decompression failed");
            }
        }
        Ok(data.to_vec())
    }

    #[cfg(feature = "compression")]
    fn is_zstd(data: &[u8]) -> bool {
        data.len() >= 4 && data[0..4] == [0x28, 0xB5, 0x2F, 0xFD]
    }

    fn tree_insert_encoded(&self, tree: &Arc<dyn Tree>, key: &[u8], payload: &[u8]) -> Result<()> {
        let encoded = self.encode_index_blob(payload)?;
        tree.insert(key, &encoded)
    }

    fn tree_get_decoded(&self, tree: &Arc<dyn Tree>, key: &[u8]) -> Result<Option<Vec<u8>>> {
        match tree.get(key)? {
            Some(data) => Ok(Some(self.decode_index_blob(&data)?)),
            None => Ok(None),
        }
    }

    fn index_addresses(&self, tx: &Transaction, tx_hash: &Hash) -> Result<()> {
        use std::collections::HashMap;

        let mut address_tx_updates: HashMap<[u8; 32], HashSet<Hash>> = HashMap::new();
        let mut address_output_updates: HashMap<[u8; 32], HashSet<(Hash, u32)>> = HashMap::new();

        for (output_index, output) in tx.outputs.iter().enumerate() {
            let address_hash = sha256(&output.script_pubkey);
            address_tx_updates
                .entry(address_hash)
                .or_default()
                .insert(*tx_hash);
            address_output_updates
                .entry(address_hash)
                .or_default()
                .insert((*tx_hash, output_index as u32));
        }

        for (address_hash, new_tx_hashes) in address_tx_updates {
            if !self.can_add_address_key(&address_hash)? {
                continue;
            }
            let mut existing_txs = self.get_address_transactions(&address_hash)?;
            let existing_set: HashSet<Hash> = existing_txs.iter().copied().collect();
            let mut updated = false;
            for hash in new_tx_hashes {
                if !existing_set.contains(&hash) {
                    existing_txs.push(hash);
                    updated = true;
                }
            }
            if updated {
                let tx_list_data = bincode::serialize(&existing_txs)?;
                self.tree_insert_encoded(&self.address_tx_index, &address_hash, &tx_list_data)?;
                self.mark_address_indexed(address_hash);
            }
        }

        for (address_hash, new_outputs) in address_output_updates {
            if !self.can_add_address_key(&address_hash)? {
                continue;
            }
            let existing_outputs = self.get_address_outputs(&address_hash)?;
            let existing_set: HashSet<(Hash, u32)> = existing_outputs
                .iter()
                .map(|o| (o.tx_hash, o.output_index))
                .collect();
            let mut updated_outputs = existing_outputs;
            let mut updated = false;
            for (hash, output_index) in new_outputs {
                if !existing_set.contains(&(hash, output_index)) {
                    updated_outputs.push(AddressOutputEntry {
                        tx_hash: hash,
                        output_index,
                    });
                    updated = true;
                }
            }
            if updated {
                #[derive(Serialize, Deserialize)]
                struct AddressOutputSer {
                    tx_hash: Hash,
                    output_index: u32,
                }
                let output_list: Vec<AddressOutputSer> = updated_outputs
                    .iter()
                    .map(|o| AddressOutputSer {
                        tx_hash: o.tx_hash,
                        output_index: o.output_index,
                    })
                    .collect();
                let output_list_data = bincode::serialize(&output_list)?;
                self.tree_insert_encoded(
                    &self.address_output_index,
                    &address_hash,
                    &output_list_data,
                )?;
            }
        }

        Ok(())
    }

    fn mark_address_indexed(&self, address_hash: [u8; 32]) {
        if let Ok(mut set) = self.indexed_addresses.lock() {
            set.insert(address_hash);
        }
    }

    fn index_values(&self, tx: &Transaction, tx_hash: &Hash) -> Result<()> {
        use std::collections::HashMap;

        fn value_to_bucket(value: u64) -> u64 {
            if value == 0 {
                return 0;
            }
            let log10 = (value as f64).log10().floor() as u64;
            (log10 + 1) * 1000
        }

        let mut bucket_updates: HashMap<u64, Vec<(Hash, u32, u64)>> = HashMap::new();
        for (output_index, output) in tx.outputs.iter().enumerate() {
            let Some(value) = indexed_output_sats(output.value) else {
                continue;
            };
            let bucket = value_to_bucket(value);
            bucket_updates
                .entry(bucket)
                .or_default()
                .push((*tx_hash, output_index as u32, value));
        }

        for (bucket, new_entries) in bucket_updates {
            let mut existing_entries = self.get_value_entries(&bucket)?;
            let existing_set: HashSet<(Hash, u32)> = existing_entries
                .iter()
                .map(|e| (e.tx_hash, e.output_index))
                .collect();
            let mut updated = false;
            for (hash, output_index, value) in new_entries {
                if !existing_set.contains(&(hash, output_index)) {
                    existing_entries.push(ValueEntry {
                        tx_hash: hash,
                        output_index,
                        value,
                    });
                    updated = true;
                }
            }
            if updated {
                #[derive(Serialize, Deserialize)]
                struct ValueEntrySer {
                    tx_hash: Hash,
                    output_index: u32,
                    value: u64,
                }
                let entry_list: Vec<ValueEntrySer> = existing_entries
                    .iter()
                    .map(|e| ValueEntrySer {
                        tx_hash: e.tx_hash,
                        output_index: e.output_index,
                        value: e.value,
                    })
                    .collect();
                let entries_data = bincode::serialize(&entry_list)?;
                let bucket_key = bucket.to_be_bytes();
                self.tree_insert_encoded(&self.value_index, &bucket_key, &entries_data)?;
            }
        }

        Ok(())
    }

    fn get_address_transactions(&self, address_hash: &[u8; 32]) -> Result<Vec<Hash>> {
        if let Some(data) = self.tree_get_decoded(&self.address_tx_index, address_hash)? {
            let txs: Vec<Hash> = bincode::deserialize(&data)?;
            Ok(txs)
        } else {
            Ok(Vec::new())
        }
    }

    fn get_address_outputs(&self, address_hash: &[u8; 32]) -> Result<Vec<AddressOutputEntry>> {
        #[derive(Serialize, Deserialize)]
        struct AddressOutput {
            tx_hash: Hash,
            output_index: u32,
        }

        if let Some(data) = self.tree_get_decoded(&self.address_output_index, address_hash)? {
            let outputs: Vec<AddressOutput> = bincode::deserialize(&data)?;
            Ok(outputs
                .into_iter()
                .map(|o| AddressOutputEntry {
                    tx_hash: o.tx_hash,
                    output_index: o.output_index,
                })
                .collect())
        } else {
            Ok(Vec::new())
        }
    }

    fn get_value_entries(&self, bucket: &u64) -> Result<Vec<ValueEntry>> {
        let bucket_key = bucket.to_be_bytes();
        if let Some(data) = self.tree_get_decoded(&self.value_index, &bucket_key)? {
            #[derive(Serialize, Deserialize)]
            struct ValueEntrySer {
                tx_hash: Hash,
                output_index: u32,
                value: u64,
            }
            let entries: Vec<ValueEntrySer> = bincode::deserialize(&data)?;
            Ok(entries
                .into_iter()
                .map(|e| ValueEntry {
                    tx_hash: e.tx_hash,
                    output_index: e.output_index,
                    value: e.value,
                })
                .collect())
        } else {
            Ok(Vec::new())
        }
    }

    fn ensure_address_indexed(&self, script_pubkey: &[u8]) -> Result<()> {
        if !self.enable_address_index || self.strategy != IndexingStrategy::Lazy {
            return Ok(());
        }

        let address_hash = sha256(script_pubkey);
        // Spend records add transaction links before any lookup, so only
        // indexed outputs show that this address was filled.
        if !self.get_address_outputs(&address_hash)?.is_empty() {
            self.mark_address_indexed(address_hash);
            return Ok(());
        }

        for item in self.tx_by_hash.iter() {
            let (key, data) = item?;
            let mut tx_hash = [0u8; 32];
            if key.len() != 32 {
                continue;
            }
            tx_hash.copy_from_slice(&key);
            let raw = data;
            let tx: Transaction = bincode::deserialize(&raw)?;
            if tx.outputs.iter().any(|o| o.script_pubkey == script_pubkey) {
                let _guard = self.removal_lock.lock().unwrap_or_else(|e| e.into_inner());
                // The scan may still show a transaction removed since it began.
                if self.has_transaction(&tx_hash)? {
                    self.index_addresses(&tx, &tx_hash)?;
                }
            }
        }

        self.mark_address_indexed(address_hash);
        Ok(())
    }

    fn ensure_value_index_populated(&self, min_value: u64, max_value: u64) -> Result<()> {
        if !self.enable_value_index || self.strategy != IndexingStrategy::Lazy {
            return Ok(());
        }

        for item in self.tx_by_hash.iter() {
            let (key, data) = item?;
            let mut tx_hash = [0u8; 32];
            if key.len() != 32 {
                continue;
            }
            tx_hash.copy_from_slice(&key);
            let raw = data;
            let tx: Transaction = bincode::deserialize(&raw)?;
            if tx.outputs.iter().any(|o| {
                indexed_output_sats(o.value)
                    .is_some_and(|sats| sats >= min_value && sats <= max_value)
            }) {
                let _guard = self.removal_lock.lock().unwrap_or_else(|e| e.into_inner());
                if self.has_transaction(&tx_hash)? {
                    self.index_values(&tx, &tx_hash)?;
                }
            }
        }
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn insert_undecodable_transaction(&self, tx_hash: &Hash) -> Result<()> {
        self.tx_by_hash
            .insert(tx_hash.as_slice(), b"not-a-transaction")?;
        Ok(())
    }

    /// Get transaction by hash
    pub fn get_transaction(&self, tx_hash: &Hash) -> Result<Option<Transaction>> {
        if let Some(data) = self.tx_by_hash.get(tx_hash.as_slice())? {
            let tx: Transaction = bincode::deserialize(&data)?;
            Ok(Some(tx))
        } else {
            Ok(None)
        }
    }

    /// Resolve a witness txid to the stored transaction. Falls back to txid lookup.
    pub fn get_transaction_by_wtxid(&self, wtxid: &Hash) -> Result<Option<(Hash, Transaction)>> {
        if let Some(txid_bytes) = self.tx_by_wtxid.get(wtxid.as_slice())?
            && txid_bytes.len() == 32
        {
            let mut txid = [0u8; 32];
            txid.copy_from_slice(&txid_bytes);
            if let Some(tx) = self.get_transaction(&txid)? {
                return Ok(Some((txid, tx)));
            }
        }
        Ok(self.get_transaction(wtxid)?.map(|tx| (*wtxid, tx)))
    }

    /// True when `index_wtxid` recorded a witness for this transaction. Entries
    /// written before it stored the witness size report false.
    pub(crate) fn recorded_witness(&self, txid: &Hash, tx: &Transaction) -> bool {
        matches!(self.get_metadata(txid), Ok(Some(meta)) if meta.size > self_stripped_size(tx))
    }

    /// True when a witness request must not be answered with a stripped copy.
    ///
    /// `index_wtxid` keeps `txid -> txid` only when the transaction had no
    /// witness. Once the wtxid map is in use, a missing identity key means the
    /// witness is unknown or was pruned. An index that never stored wtxids still
    /// relies on the recorded size alone.
    pub(crate) fn witness_request_needs_witness(&self, txid: &Hash, tx: &Transaction) -> bool {
        if self.recorded_witness(txid, tx) {
            return true;
        }
        match self.tx_by_wtxid.contains_key(txid.as_slice()) {
            Ok(true) => false,
            Ok(false) => matches!(self.tx_by_wtxid.is_empty(), Ok(false)),
            Err(_) => false,
        }
    }

    /// Restore the stripped size an index wrote before it recorded witnesses.
    #[cfg(test)]
    pub(crate) fn store_stripped_size_for_test(&self, tx: &Transaction) -> Result<()> {
        let txid = blvm_protocol::block::calculate_tx_id(tx);
        let Some(mut metadata) = self.get_metadata(&txid)? else {
            return Ok(());
        };
        metadata.size = self_stripped_size(tx);
        metadata.weight = metadata.size.saturating_mul(4);
        let metadata_data = bincode::serialize(&metadata)?;
        self.tx_metadata
            .insert(txid.as_slice(), metadata_data.as_slice())?;
        Ok(())
    }

    /// Record wtxid → txid after witnesses are known.
    pub fn index_wtxid(
        &self,
        tx: &Transaction,
        witnesses: Option<&[blvm_protocol::segwit::Witness]>,
    ) -> Result<()> {
        let txid = blvm_protocol::block::calculate_tx_id(tx);
        let converted: Option<Vec<Vec<Vec<u8>>>> = witnesses.map(|w| {
            w.iter()
                .map(|stack| stack.iter().map(|item| item.to_vec()).collect())
                .collect()
        });
        let wtxid = crate::network::txhash::calculate_wtxid(tx, converted.as_deref());
        if wtxid != txid
            && let Some(existing) = self.tx_by_wtxid.get(txid.as_slice())?
            && existing.as_slice() == txid.as_slice()
        {
            let _ = self.tx_by_wtxid.remove(txid.as_slice());
        }
        self.tx_by_wtxid.insert(wtxid.as_slice(), txid.as_slice())?;
        if let Some(mut metadata) = self.get_metadata(&txid)? {
            metadata.size = Self::witness_tx_size(tx, witnesses);
            metadata.weight = Self::witness_tx_weight(tx, witnesses);
            let metadata_data = bincode::serialize(&metadata)?;
            self.tx_metadata
                .insert(txid.as_slice(), metadata_data.as_slice())?;
        }
        Ok(())
    }

    fn witness_tx_size(
        tx: &Transaction,
        witnesses: Option<&[blvm_protocol::segwit::Witness]>,
    ) -> u32 {
        match witnesses {
            Some(stacks) => {
                blvm_protocol::serialization::serialize_transaction_with_witness(tx, stacks)
                    .map(|bytes| bytes.len() as u32)
                    .unwrap_or_else(|_| self_stripped_size(tx))
            }
            None => self_stripped_size(tx),
        }
    }

    fn witness_tx_weight(
        tx: &Transaction,
        witnesses: Option<&[blvm_protocol::segwit::Witness]>,
    ) -> u32 {
        let weight = blvm_protocol::segwit::transaction_weight_from_stacks(tx, witnesses)
            .unwrap_or_else(|_| u64::from(Self::witness_tx_size(tx, witnesses)).saturating_mul(4));
        u32::try_from(weight).unwrap_or(u32::MAX)
    }

    /// Get transaction metadata
    pub fn get_metadata(&self, tx_hash: &Hash) -> Result<Option<TxMetadata>> {
        if let Some(data) = self.tx_metadata.get(tx_hash.as_slice())? {
            let metadata: TxMetadata = bincode::deserialize(&data)?;
            Ok(Some(metadata))
        } else {
            Ok(None)
        }
    }

    /// Get all transactions in a block
    pub fn get_block_transactions(&self, block_hash: &Hash) -> Result<Vec<Transaction>> {
        let mut transactions = Vec::new();
        let mut tx_index = 0u32;

        loop {
            let block_key = self.block_tx_key(block_hash, tx_index);
            if let Some(tx_hash_data) = self.tx_by_block.get(&block_key)? {
                if tx_hash_data.len() != 32 {
                    return Err(anyhow::anyhow!(
                        "tx_by_block row {tx_index} is {} bytes, expected 32",
                        tx_hash_data.len()
                    ));
                }
                let mut tx_hash = [0u8; 32];
                tx_hash.copy_from_slice(&tx_hash_data);
                if let Some(tx) = self.get_transaction(&tx_hash)? {
                    transactions.push(tx);
                    tx_index += 1;
                } else {
                    break;
                }
            } else {
                break;
            }
        }

        Ok(transactions)
    }

    /// Check if transaction exists
    pub fn has_transaction(&self, tx_hash: &Hash) -> Result<bool> {
        self.tx_by_hash.contains_key(tx_hash.as_slice())
    }

    /// True when `hash` is a stored txid or wtxid. Does not deserialize the body.
    pub fn has_transaction_or_wtxid(&self, hash: &Hash) -> Result<bool> {
        if self.tx_by_hash.contains_key(hash.as_slice())? {
            return Ok(true);
        }
        self.tx_by_wtxid.contains_key(hash.as_slice())
    }

    /// Get transaction count
    pub fn transaction_count(&self) -> Result<usize> {
        self.tx_by_hash.len()
    }

    /// Get indexing statistics (for monitoring)
    pub fn get_index_stats(&self) -> Result<IndexStats> {
        Ok(IndexStats {
            total_transactions: self.tx_by_hash.len()?,
            address_index_enabled: self.enable_address_index,
            value_index_enabled: self.enable_value_index,
            indexed_addresses: if self.enable_address_index {
                self.address_tx_index.len()?
            } else {
                0
            },
            indexed_value_buckets: if self.enable_value_index {
                self.value_index.len()?
            } else {
                0
            },
        })
    }

    /// Get transactions by block height range
    pub fn get_transactions_by_height_range(
        &self,
        start_height: u64,
        end_height: u64,
        blockstore: &crate::storage::blockstore::BlockStore,
    ) -> Result<Vec<Transaction>> {
        let mut transactions = Vec::new();
        for height in start_height..=end_height {
            if let Ok(Some(block_hash)) = blockstore.get_hash_by_height(height)
                && let Ok(block_txs) = self.get_block_transactions(&block_hash)
            {
                transactions.extend(block_txs);
            }
        }
        Ok(transactions)
    }

    /// Get transactions by address (script pubkey)
    pub fn get_transactions_by_address(&self, script_pubkey: &[u8]) -> Result<Vec<Transaction>> {
        if !self.enable_address_index {
            return Ok(Vec::new());
        }

        if self.strategy == IndexingStrategy::Lazy && !self.background_indexing {
            self.ensure_address_indexed(script_pubkey)?;
        }

        let address_hash = sha256(script_pubkey);
        let tx_hashes = self.get_address_transactions(&address_hash)?;
        let mut transactions = Vec::new();
        for tx_hash in tx_hashes {
            if let Some(tx) = self.get_transaction(&tx_hash)? {
                transactions.push(tx);
            }
        }
        Ok(transactions)
    }

    /// Record that `tx_hash` spends `value` sats from `script_pubkey`.
    pub fn note_spend(&self, script_pubkey: &[u8], value: i64, tx_hash: &Hash) -> Result<()> {
        self.record_spend(script_pubkey, value, tx_hash, true)
    }

    /// Replace the total that `tx_hash` spends from `script_pubkey`.
    /// Recording the same total again changes nothing.
    #[cfg(any(test, feature = "production"))]
    pub(crate) fn set_spend(&self, script_pubkey: &[u8], value: i64, tx_hash: &Hash) -> Result<()> {
        self.record_spend(script_pubkey, value, tx_hash, false)
    }

    fn record_spend(
        &self,
        script_pubkey: &[u8],
        value: i64,
        tx_hash: &Hash,
        add: bool,
    ) -> Result<()> {
        if !self.enable_address_index {
            return Ok(());
        }
        if !(0..=21_000_000 * 100_000_000).contains(&value) {
            return Ok(());
        }
        let address_hash = sha256(script_pubkey);
        let _guard = self.removal_lock.lock().unwrap_or_else(|e| e.into_inner());
        if !self.can_add_address_key(&address_hash)? {
            return Ok(());
        }
        let mut spends = self.spend_entries(&address_hash)?;
        let mut changed = true;
        if let Some((_, recorded)) = spends.iter_mut().find(|(hash, _)| hash == tx_hash) {
            let total = if add {
                recorded.saturating_add(value)
            } else {
                value
            };
            changed = *recorded != total;
            *recorded = total;
        } else {
            spends.push((*tx_hash, value));
        }
        if changed {
            let data = bincode::serialize(&spends)?;
            self.tree_insert_encoded(&self.address_input_index, &address_hash, &data)?;
        }
        let mut txs = self.get_address_transactions(&address_hash)?;
        if !txs.contains(tx_hash) {
            txs.push(*tx_hash);
            let tx_list = bincode::serialize(&txs)?;
            self.tree_insert_encoded(&self.address_tx_index, &address_hash, &tx_list)?;
        }
        Ok(())
    }

    /// Sum of in-range input values recorded for this script.
    pub fn spent_value_for_script(&self, script_pubkey: &[u8]) -> Result<i64> {
        if !self.enable_address_index {
            return Ok(0);
        }
        let address_hash = sha256(script_pubkey);
        let spends = self.spend_entries(&address_hash)?;
        Ok(spends
            .into_iter()
            .filter(|(_, value)| *value >= 0 && *value <= 21_000_000 * 100_000_000)
            .map(|(_, value)| value)
            .fold(0i64, i64::saturating_add))
    }

    fn spend_entries(&self, address_hash: &[u8; 32]) -> Result<Vec<(Hash, i64)>> {
        match self.tree_get_decoded(&self.address_input_index, address_hash)? {
            Some(data) if !data.is_empty() => Ok(bincode::deserialize(&data).unwrap_or_default()),
            _ => Ok(Vec::new()),
        }
    }

    /// Get transactions by output value range
    pub fn get_transactions_by_value_range(
        &self,
        min_value: u64,
        max_value: u64,
    ) -> Result<Vec<Transaction>> {
        if !self.enable_value_index {
            return Ok(Vec::new());
        }

        if self.strategy == IndexingStrategy::Lazy && !self.background_indexing {
            self.ensure_value_index_populated(min_value, max_value)?;
        }

        fn value_to_bucket(value: u64) -> u64 {
            if value == 0 {
                return 0;
            }
            let log10 = (value as f64).log10().floor() as u64;
            (log10 + 1) * 1000
        }

        let min_bucket = value_to_bucket(min_value);
        let max_bucket = value_to_bucket(max_value);
        let mut tx_hashes = HashSet::new();

        for bucket in (min_bucket..=max_bucket).step_by(1000) {
            let entries = self.get_value_entries(&bucket)?;
            for entry in entries {
                if entry.value >= min_value && entry.value <= max_value {
                    tx_hashes.insert(entry.tx_hash);
                }
            }
        }

        let mut transactions = Vec::new();
        for tx_hash in tx_hashes {
            if let Some(tx) = self.get_transaction(&tx_hash)? {
                transactions.push(tx);
            }
        }
        Ok(transactions)
    }

    /// Remove transaction from index
    pub fn remove_transaction(&self, tx_hash: &Hash) -> Result<()> {
        let _guard = self.removal_lock.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(metadata) = self.get_metadata(tx_hash)? {
            let block_key = self.block_tx_key(&metadata.block_hash, metadata.tx_index);
            self.tx_by_block.remove(&block_key)?;
        }
        if let Some(tx) = self.get_transaction(tx_hash)? {
            self.drop_output_indexes(&tx, tx_hash)?;
            self.drop_spend_indexes(&tx, tx_hash)?;
            let wtxid = crate::network::txhash::calculate_wtxid(&tx, None);
            let _ = self.tx_by_wtxid.remove(wtxid.as_slice());
        }
        let stale_wtxids: Vec<Vec<u8>> = self
            .tx_by_wtxid
            .iter()
            .filter_map(|row| {
                let (key, value) = row.ok()?;
                (value.as_slice() == tx_hash.as_slice()).then_some(key)
            })
            .collect();
        for wtxid in stale_wtxids {
            let _ = self.tx_by_wtxid.remove(&wtxid);
        }
        self.tx_by_hash.remove(tx_hash.as_slice())?;
        self.tx_metadata.remove(tx_hash.as_slice())?;
        let _ = self.tx_by_wtxid.remove(tx_hash.as_slice());
        Ok(())
    }

    #[cfg(feature = "production")]
    pub(crate) fn address_index_enabled(&self) -> bool {
        self.enable_address_index
    }

    /// Whether any transaction row is stored for `block_hash`.
    #[cfg(any(test, feature = "production"))]
    pub(crate) fn has_block_rows(&self, block_hash: &Hash) -> Result<bool> {
        let first = self.block_tx_key(block_hash, 0);
        let last = self.block_tx_key(block_hash, u32::MAX);
        Ok(!self
            .tx_by_block
            .range_keys_limit(&first, &last, 1)?
            .is_empty())
    }

    /// Remove the transactions of disconnected blocks and return how many went.
    #[cfg(test)]
    pub(crate) fn remove_disconnected_blocks(
        &self,
        blocks: &[DisconnectedBlockIndex],
    ) -> Result<usize> {
        let hashes: Vec<Hash> = blocks.iter().map(|b| b.block_hash).collect();
        let mut next = blocks.iter();
        self.remove_disconnected_blocks_with(&hashes, |_| {
            let block = next.next().expect("one context per block");
            DisconnectedBlockIndex {
                block_hash: block.block_hash,
                witnesses: block.witnesses.clone(),
                spent_scripts: block.spent_scripts.clone(),
            }
        })
    }

    /// Remove the transactions of disconnected blocks and return how many went.
    ///
    /// `context` is asked for one block at a time, so memory stays near the
    /// size of a single block however long the range is.
    ///
    /// Safe to run again after an interruption. A row that cannot be decoded
    /// is logged and left in place, so it cannot block recovery.
    #[cfg(any(test, feature = "production"))]
    pub(crate) fn remove_disconnected_blocks_with(
        &self,
        blocks: &[Hash],
        mut context: impl FnMut(&Hash) -> DisconnectedBlockIndex,
    ) -> Result<usize> {
        let _guard = self.removal_lock.lock().unwrap_or_else(|e| e.into_inner());
        let mut unknown_wtxids: HashSet<Hash> = HashSet::new();
        let mut unreadable: HashSet<Vec<u8>> = HashSet::new();
        // Secondary rows go before any body, so a parent in this group can
        // still supply its spent script.
        for hash in blocks {
            let block = context(hash);
            for (key, value) in self.block_rows(&block.block_hash)? {
                let (Ok(txid), Ok(index)) = (
                    <Hash>::try_from(value.as_slice()),
                    <[u8; 4]>::try_from(&key[32..]),
                ) else {
                    tracing::warn!("skipping malformed tx_by_block row");
                    unreadable.insert(key);
                    continue;
                };
                if let Some(data) = self.tx_metadata.get(txid.as_slice())? {
                    match bincode::deserialize::<TxMetadata>(&data) {
                        Ok(metadata) if metadata.block_hash != block.block_hash => {
                            // Another block owns this txid now.
                            self.tx_by_block.remove(&key)?;
                            continue;
                        }
                        Ok(_) => {}
                        Err(error) => {
                            tracing::warn!("skipping unreadable tx metadata: {error}");
                            unreadable.insert(key);
                            continue;
                        }
                    }
                }
                let Some(data) = self.tx_by_hash.get(txid.as_slice())? else {
                    continue;
                };
                let tx = match bincode::deserialize::<Transaction>(&data) {
                    Ok(tx) => tx,
                    Err(error) => {
                        tracing::warn!("skipping unreadable indexed transaction: {error}");
                        unreadable.insert(key);
                        continue;
                    }
                };
                let witnesses = block
                    .witnesses
                    .as_ref()
                    .and_then(|all| all.get(u32::from_be_bytes(index) as usize));
                let mut found = false;
                if let Some(witnesses) = witnesses {
                    let converted: Vec<Vec<Vec<u8>>> = witnesses
                        .iter()
                        .map(|stack| stack.iter().map(|item| item.to_vec()).collect())
                        .collect();
                    let wtxid = crate::network::txhash::calculate_wtxid(&tx, Some(&converted));
                    if self
                        .tx_by_wtxid
                        .get(wtxid.as_slice())?
                        .is_some_and(|owner| owner.as_slice() == txid.as_slice())
                    {
                        self.tx_by_wtxid.remove(wtxid.as_slice())?;
                        found = true;
                    }
                }
                if !found {
                    unknown_wtxids.insert(txid);
                }

                skip_undecodable(self.drop_output_indexes(&tx, &txid))?;
                if self.enable_address_index {
                    for input in tx.inputs.iter() {
                        let address_hash = match block.spent_scripts.get(&input.prevout) {
                            Some(script) => sha256(script),
                            None => {
                                let Ok(Some(parent)) = self.get_transaction(&input.prevout.hash)
                                else {
                                    continue;
                                };
                                let Some(prev) = parent.outputs.get(input.prevout.index as usize)
                                else {
                                    continue;
                                };
                                sha256(&prev.script_pubkey)
                            }
                        };
                        skip_undecodable(self.drop_spend(&address_hash, &txid))?;
                    }
                }
                self.tx_by_wtxid.remove(txid.as_slice())?;
            }
        }

        if !unknown_wtxids.is_empty() {
            let mut stale = Vec::new();
            for row in self.tx_by_wtxid.iter() {
                let (key, value) = row?;
                if <Hash>::try_from(value.as_slice())
                    .is_ok_and(|owner| unknown_wtxids.contains(&owner))
                {
                    stale.push(key);
                }
            }
            for key in stale {
                self.tx_by_wtxid.remove(&key)?;
            }
        }

        // Without a shared transaction these apply in order. The block row
        // goes last so a retry finds the transaction again.
        let mut removed = 0;
        for hash in blocks {
            for (key, txid) in self.block_rows(hash)? {
                if unreadable.contains(&key) {
                    continue;
                }
                crate::storage::database::commit_keyed(&[
                    (self.tx_by_hash.as_ref(), txid.as_slice(), None),
                    (self.tx_metadata.as_ref(), txid.as_slice(), None),
                    (self.tx_by_block.as_ref(), key.as_slice(), None),
                ])?;
                removed += 1;
            }
        }
        Ok(removed)
    }

    #[cfg(any(test, feature = "production"))]
    fn block_rows(&self, block_hash: &Hash) -> Result<Vec<(Vec<u8>, Vec<u8>)>> {
        let first = self.block_tx_key(block_hash, 0);
        let last = self.block_tx_key(block_hash, u32::MAX);
        self.tx_by_block.range(&first, &last).collect()
    }

    #[cfg(any(test, feature = "production"))]
    fn drop_spend(&self, address_hash: &[u8; 32], tx_hash: &Hash) -> Result<()> {
        let mut spends = self.spend_entries(address_hash)?;
        let before = spends.len();
        spends.retain(|(hash, _)| hash != tx_hash);
        if spends.len() != before {
            if spends.is_empty() {
                self.address_input_index.remove(address_hash)?;
            } else {
                let data = bincode::serialize(&spends)?;
                self.tree_insert_encoded(&self.address_input_index, address_hash, &data)?;
            }
        }
        let mut txs = self.get_address_transactions(address_hash)?;
        let before = txs.len();
        txs.retain(|hash| hash != tx_hash);
        if txs.len() != before {
            if txs.is_empty() {
                self.address_tx_index.remove(address_hash)?;
            } else {
                let data = bincode::serialize(&txs)?;
                self.tree_insert_encoded(&self.address_tx_index, address_hash, &data)?;
            }
        }
        Ok(())
    }

    fn drop_output_indexes(&self, tx: &Transaction, tx_hash: &Hash) -> Result<()> {
        if self.enable_address_index {
            for output in &tx.outputs {
                let address_hash = sha256(&output.script_pubkey);
                let mut txs = self.get_address_transactions(&address_hash)?;
                txs.retain(|hash| hash != tx_hash);
                if txs.is_empty() {
                    let _ = self.address_tx_index.remove(&address_hash);
                } else {
                    let tx_list = bincode::serialize(&txs)?;
                    self.tree_insert_encoded(&self.address_tx_index, &address_hash, &tx_list)?;
                }
                let mut outputs = self.get_address_outputs(&address_hash)?;
                outputs.retain(|entry| entry.tx_hash != *tx_hash);
                if outputs.is_empty() {
                    let _ = self.address_output_index.remove(&address_hash);
                } else {
                    #[derive(Serialize, Deserialize)]
                    struct AddressOutputSer {
                        tx_hash: Hash,
                        output_index: u32,
                    }
                    let output_list: Vec<AddressOutputSer> = outputs
                        .iter()
                        .map(|o| AddressOutputSer {
                            tx_hash: o.tx_hash,
                            output_index: o.output_index,
                        })
                        .collect();
                    let data = bincode::serialize(&output_list)?;
                    self.tree_insert_encoded(&self.address_output_index, &address_hash, &data)?;
                }
            }
        }
        if self.enable_value_index {
            for (output_index, output) in tx.outputs.iter().enumerate() {
                let Some(value) = indexed_output_sats(output.value) else {
                    continue;
                };
                let bucket = if value == 0 {
                    0
                } else {
                    let log10 = (value as f64).log10().floor() as u64;
                    (log10 + 1) * 1000
                };
                let mut entries = self.get_value_entries(&bucket)?;
                entries.retain(|entry| {
                    !(entry.tx_hash == *tx_hash && entry.output_index == output_index as u32)
                });
                let bucket_key = bucket.to_be_bytes();
                if entries.is_empty() {
                    let _ = self.value_index.remove(&bucket_key);
                } else {
                    #[derive(Serialize)]
                    struct ValueEntrySer {
                        tx_hash: Hash,
                        output_index: u32,
                        value: u64,
                    }
                    let serialized: Vec<ValueEntrySer> = entries
                        .iter()
                        .map(|e| ValueEntrySer {
                            tx_hash: e.tx_hash,
                            output_index: e.output_index,
                            value: e.value,
                        })
                        .collect();
                    let data = bincode::serialize(&serialized)?;
                    self.tree_insert_encoded(&self.value_index, &bucket_key, &data)?;
                }
            }
        }
        Ok(())
    }

    fn drop_spend_indexes(&self, tx: &Transaction, tx_hash: &Hash) -> Result<()> {
        if !self.enable_address_index {
            return Ok(());
        }
        for input in &tx.inputs {
            let Some(parent) = self.get_transaction(&input.prevout.hash)? else {
                continue;
            };
            let Some(prev) = parent.outputs.get(input.prevout.index as usize) else {
                continue;
            };
            let address_hash = sha256(&prev.script_pubkey);
            let mut spends = self.spend_entries(&address_hash)?;
            spends.retain(|(hash, _)| hash != tx_hash);
            if spends.is_empty() {
                let _ = self.address_input_index.remove(&address_hash);
            } else {
                let data = bincode::serialize(&spends)?;
                self.tree_insert_encoded(&self.address_input_index, &address_hash, &data)?;
            }
        }
        Ok(())
    }

    /// Clear all transactions
    pub fn clear(&self) -> Result<()> {
        self.tx_by_hash.clear()?;
        self.tx_by_block.clear()?;
        self.tx_metadata.clear()?;
        self.tx_by_wtxid.clear()?;

        if self.enable_address_index {
            self.address_tx_index.clear()?;
            self.address_output_index.clear()?;
            self.address_input_index.clear()?;
        }

        if self.enable_value_index {
            self.value_index.clear()?;
        }

        if let Ok(mut set) = self.indexed_addresses.lock() {
            set.clear();
        }

        Ok(())
    }

    fn calculate_tx_size(&self, tx: &Transaction) -> u32 {
        self_stripped_size(tx)
    }

    fn calculate_tx_weight(&self, tx: &Transaction) -> u32 {
        self.calculate_tx_size(tx) * 4
    }

    fn block_tx_key(&self, block_hash: &Hash, tx_index: u32) -> Vec<u8> {
        let mut key = Vec::new();
        key.extend_from_slice(block_hash.as_slice());
        key.extend_from_slice(&tx_index.to_be_bytes());
        key
    }
}

/// A corrupt secondary index row must not block recovery.
#[cfg(any(test, feature = "production"))]
fn skip_undecodable(result: Result<()>) -> Result<()> {
    match result {
        Err(error) if error.downcast_ref::<bincode::Error>().is_some() => {
            tracing::warn!("skipping unreadable secondary index row: {error}");
            Ok(())
        }
        other => other,
    }
}

fn self_stripped_size(tx: &Transaction) -> u32 {
    blvm_protocol::serialization::serialize_transaction(tx).len() as u32
}

/// Output value inside the money range. A value outside that range is not indexed.
fn indexed_output_sats(value: i64) -> Option<u64> {
    if (0..=blvm_protocol::constants::MAX_MONEY).contains(&value) {
        Some(value as u64)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::database::{DatabaseBackend, create_database};
    use blvm_protocol::{OutPoint, Transaction, TransactionInput, TransactionOutput};
    use tempfile::TempDir;

    fn sample_tx(script: &[u8], value: u64) -> Transaction {
        Transaction {
            version: 2,
            inputs: vec![TransactionInput {
                prevout: OutPoint {
                    hash: [1u8; 32],
                    index: 0,
                },
                script_sig: vec![],
                sequence: 0xffffffff,
            }]
            .into(),
            outputs: vec![TransactionOutput {
                value: value as i64,
                script_pubkey: script.to_vec(),
            }]
            .into(),
            lock_time: 0,
        }
    }

    fn open_index(config: IndexingConfig) -> (TempDir, TxIndex) {
        let dir = TempDir::new().unwrap();
        let db = Arc::from(create_database(dir.path(), DatabaseBackend::Heed3, None).unwrap());
        let index = TxIndex::with_config(db, config).unwrap();
        (dir, index)
    }

    #[test]
    fn short_block_tx_row_is_an_error() {
        let (_dir, index) = open_index(IndexingConfig::default());
        let block_hash = [3u8; 32];
        let key = index.block_tx_key(&block_hash, 0);
        index.tx_by_block.insert(&key, &[0xff]).unwrap();
        let err = index
            .get_block_transactions(&block_hash)
            .expect_err("a one-byte tx hash must not panic");
        assert!(err.to_string().contains("expected 32"), "{err}");
    }

    #[test]
    fn eager_indexes_address_on_connect() {
        let (_dir, index) = open_index(IndexingConfig {
            enable_address_index: true,
            strategy: IndexingStrategy::Eager,
            ..Default::default()
        });
        let script = vec![0x51];
        let tx = sample_tx(&script, 50_000);
        let block_hash = [2u8; 32];
        index.index_transaction(&tx, &block_hash, 1, 0).unwrap();
        let txs = index.get_transactions_by_address(&script).unwrap();
        assert_eq!(txs.len(), 1);
    }

    #[test]
    fn lazy_defers_address_index_until_query() {
        let (_dir, index) = open_index(IndexingConfig {
            enable_address_index: true,
            strategy: IndexingStrategy::Lazy,
            background_indexing: false,
            ..Default::default()
        });
        let script = vec![0x52];
        let tx = sample_tx(&script, 50_000);
        let block_hash = [3u8; 32];
        index.index_transaction(&tx, &block_hash, 1, 0).unwrap();
        assert!(
            index
                .get_address_transactions(&sha256(&script))
                .unwrap()
                .is_empty()
        );
        let txs = index.get_transactions_by_address(&script).unwrap();
        assert_eq!(txs.len(), 1);
        assert_eq!(
            index
                .get_address_transactions(&sha256(&script))
                .unwrap()
                .len(),
            1
        );
    }

    #[test]
    fn max_indexed_addresses_caps_new_keys() {
        let (_dir, index) = open_index(IndexingConfig {
            enable_address_index: true,
            strategy: IndexingStrategy::Eager,
            max_indexed_addresses: 1,
            ..Default::default()
        });
        let tx1 = sample_tx(&[0x61], 1);
        let tx2 = sample_tx(&[0x62], 2);
        let block_hash = [4u8; 32];
        index.index_transaction(&tx1, &block_hash, 1, 0).unwrap();
        index.index_transaction(&tx2, &block_hash, 1, 1).unwrap();
        assert_eq!(index.get_index_stats().unwrap().indexed_addresses, 1);
    }

    fn tx_with_value(script: &[u8], value: i64) -> Transaction {
        use blvm_protocol::constants::SEQUENCE_FINAL;

        Transaction {
            version: 2,
            inputs: vec![TransactionInput {
                prevout: OutPoint {
                    hash: [1u8; 32],
                    index: 0,
                },
                script_sig: vec![],
                sequence: SEQUENCE_FINAL as u64,
            }]
            .into(),
            outputs: vec![TransactionOutput {
                value,
                script_pubkey: script.to_vec(),
            }]
            .into(),
            lock_time: 0,
        }
    }

    #[test]
    fn value_index_ignores_a_negative_output() {
        use blvm_protocol::opcodes::{OP_1, OP_2};

        for strategy in [IndexingStrategy::Eager, IndexingStrategy::Lazy] {
            let (_dir, index) = open_index(IndexingConfig {
                enable_value_index: true,
                strategy,
                background_indexing: false,
                ..Default::default()
            });
            let positive = tx_with_value(&[OP_1], 50_000);
            let negative = tx_with_value(&[OP_2], -1);
            let block_hash = [5u8; 32];
            index
                .index_transaction(&positive, &block_hash, 1, 0)
                .unwrap();
            index
                .index_transaction(&negative, &block_hash, 1, 1)
                .unwrap();

            let in_range = index
                .get_transactions_by_value_range(40_000, 60_000)
                .unwrap();
            assert_eq!(in_range.len(), 1);
            assert_eq!(in_range[0].outputs[0].value, 50_000);

            let wrapped = index
                .get_transactions_by_value_range(u64::MAX, u64::MAX)
                .unwrap();
            assert!(wrapped.is_empty());
        }
    }

    #[test]
    fn a_second_spend_record_does_not_add_the_value_again() {
        let (_dir, index) = open_index(IndexingConfig {
            enable_address_index: true,
            strategy: IndexingStrategy::Eager,
            ..Default::default()
        });
        let script = vec![0x51];
        let tx_hash = [0x44u8; 32];
        index.note_spend(&script, 50_000, &tx_hash).unwrap();
        index.note_spend(&script, 25_000, &tx_hash).unwrap();
        assert_eq!(index.spent_value_for_script(&script).unwrap(), 75_000);
    }

    #[test]
    fn clear_drops_the_wtxid_map() {
        let (_dir, index) = open_index(IndexingConfig::default());
        let tx = sample_tx(&[0x51], 50_000);
        let block_hash = [6u8; 32];
        index.index_transaction(&tx, &block_hash, 1, 0).unwrap();
        index.index_wtxid(&tx, None).unwrap();
        let txid = blvm_protocol::block::calculate_tx_id(&tx);
        assert!(index.get_transaction_by_wtxid(&txid).unwrap().is_some());
        index.clear().unwrap();
        assert!(index.tx_by_wtxid.iter().next().is_none());
        assert!(index.get_transaction_by_wtxid(&txid).unwrap().is_none());
    }

    #[test]
    fn index_wtxid_stores_the_witness_hash_and_weight() {
        let (_dir, index) = open_index(IndexingConfig::default());
        let tx = sample_tx(&[0x51], 50_000);
        let block_hash = [7u8; 32];
        index.index_transaction(&tx, &block_hash, 1, 0).unwrap();
        let witnesses = vec![vec![vec![0x01, 0x02]]];
        index.index_wtxid(&tx, Some(&witnesses)).unwrap();
        let converted: Vec<Vec<Vec<u8>>> = witnesses
            .iter()
            .map(|stack| stack.iter().map(|item| item.to_vec()).collect())
            .collect();
        let wtxid = crate::network::txhash::calculate_wtxid(&tx, Some(&converted));
        let txid = blvm_protocol::block::calculate_tx_id(&tx);
        assert_ne!(wtxid, txid);
        let (found_txid, _) = index.get_transaction_by_wtxid(&wtxid).unwrap().unwrap();
        assert_eq!(found_txid, txid);
        let metadata = index.get_metadata(&txid).unwrap().unwrap();
        assert_eq!(
            metadata.weight,
            TxIndex::witness_tx_weight(&tx, Some(&witnesses))
        );
    }

    #[test]
    fn reindexing_keeps_a_recorded_witness_size() {
        let (_dir, index) = open_index(IndexingConfig::default());
        let tx = sample_tx(&[0x51], 50_000);
        let block_hash = [7u8; 32];
        let txid = blvm_protocol::block::calculate_tx_id(&tx);
        index.index_transaction(&tx, &block_hash, 1, 0).unwrap();
        index
            .index_wtxid(&tx, Some(&[vec![vec![0x01, 0x02]]]))
            .unwrap();
        assert!(index.recorded_witness(&txid, &tx));
        index.index_transaction(&tx, &block_hash, 1, 0).unwrap();
        assert!(index.recorded_witness(&txid, &tx));
    }

    #[test]
    fn has_transaction_or_wtxid_follows_index_and_remove() {
        let (_dir, index) = open_index(IndexingConfig::default());
        let tx = sample_tx(&[0x51], 50_000);
        let witnesses = vec![vec![vec![0x01, 0x02]]];
        let txid = blvm_protocol::block::calculate_tx_id(&tx);
        let wtxid = crate::network::txhash::calculate_wtxid(&tx, Some(&witnesses));
        assert_ne!(wtxid, txid);
        assert!(!index.has_transaction_or_wtxid(&txid).unwrap());
        assert!(!index.has_transaction_or_wtxid(&wtxid).unwrap());

        index.index_transaction(&tx, &[7u8; 32], 1, 0).unwrap();
        assert!(index.has_transaction_or_wtxid(&txid).unwrap());
        assert!(!index.has_transaction_or_wtxid(&wtxid).unwrap());
        index.index_wtxid(&tx, Some(&witnesses)).unwrap();
        assert!(index.has_transaction_or_wtxid(&wtxid).unwrap());

        index.remove_transaction(&txid).unwrap();
        assert!(!index.has_transaction_or_wtxid(&txid).unwrap());
        assert!(!index.has_transaction_or_wtxid(&wtxid).unwrap());
    }

    #[test]
    fn has_transaction_or_wtxid_does_not_decode_the_body() {
        let (_dir, index) = open_index(IndexingConfig::default());
        let txid = [0x31u8; 32];
        index.insert_undecodable_transaction(&txid).unwrap();
        assert!(index.get_transaction(&txid).is_err());
        assert!(index.has_transaction_or_wtxid(&txid).unwrap());
    }

    #[test]
    fn remove_transaction_drops_the_spend_row() {
        let (_dir, index) = open_index(IndexingConfig {
            enable_address_index: true,
            strategy: IndexingStrategy::Eager,
            ..Default::default()
        });
        let script = vec![0x51];
        let parent = sample_tx(&script, 50_000);
        let parent_txid = blvm_protocol::block::calculate_tx_id(&parent);
        index.index_transaction(&parent, &[8u8; 32], 1, 0).unwrap();
        let spend = Transaction {
            version: 2,
            inputs: vec![TransactionInput {
                prevout: OutPoint {
                    hash: parent_txid,
                    index: 0,
                },
                script_sig: vec![],
                sequence: 0xffffffff,
            }]
            .into(),
            outputs: vec![TransactionOutput {
                value: 49_000,
                script_pubkey: vec![0x52],
            }]
            .into(),
            lock_time: 0,
        };
        let spend_txid = blvm_protocol::block::calculate_tx_id(&spend);
        index.index_transaction(&spend, &[9u8; 32], 2, 0).unwrap();
        index.note_spend(&script, 50_000, &spend_txid).unwrap();
        assert_eq!(index.spent_value_for_script(&script).unwrap(), 50_000);
        index.remove_transaction(&spend_txid).unwrap();
        assert_eq!(index.spent_value_for_script(&script).unwrap(), 0);
        assert!(index.get_transaction(&spend_txid).unwrap().is_none());
        assert!(index.get_transaction(&parent_txid).unwrap().is_some());
    }

    fn gone(block_hash: Hash) -> DisconnectedBlockIndex {
        DisconnectedBlockIndex {
            block_hash,
            witnesses: None,
            spent_scripts: Default::default(),
        }
    }

    fn full_index() -> (TempDir, TxIndex) {
        open_index(IndexingConfig {
            enable_address_index: true,
            enable_value_index: true,
            strategy: IndexingStrategy::Eager,
            ..Default::default()
        })
    }

    fn rows_left(index: &TxIndex) -> usize {
        [
            &index.tx_by_hash,
            &index.tx_by_wtxid,
            &index.tx_by_block,
            &index.tx_metadata,
            &index.address_tx_index,
            &index.address_output_index,
            &index.address_input_index,
            &index.value_index,
        ]
        .iter()
        .map(|tree| tree.iter().count())
        .sum()
    }

    #[test]
    fn removing_a_block_clears_every_table() {
        use blvm_protocol::block::calculate_tx_id;
        for known_witnesses in [true, false] {
            let (_dir, index) = full_index();
            let block = [2u8; 32];
            let parent = sample_tx(&[0x51], 50_000);
            let mut child = sample_tx(&[0x52], 40_000);
            child.inputs[0].prevout.hash = calculate_tx_id(&parent);
            let witnesses = vec![vec![vec![0x01, 0x02]]];
            for (i, tx) in [&parent, &child].into_iter().enumerate() {
                index.index_transaction(tx, &block, 1, i as u32).unwrap();
                index.index_wtxid(tx, Some(&witnesses)).unwrap();
            }
            // The parent's own input comes from a transaction that was never indexed.
            index
                .note_spend(&[0x53], 60_000, &calculate_tx_id(&parent))
                .unwrap();
            index
                .note_spend(&[0x51], 50_000, &calculate_tx_id(&child))
                .unwrap();

            let mut removal = gone(block);
            removal
                .spent_scripts
                .insert(parent.inputs[0].prevout, vec![0x53]);
            if known_witnesses {
                removal.witnesses = Some(vec![witnesses.clone(), witnesses.clone()]);
            }
            assert!(index.has_block_rows(&block).unwrap());
            assert_eq!(index.remove_disconnected_blocks(&[removal]).unwrap(), 2);
            assert_eq!(rows_left(&index), 0);
            assert!(!index.has_block_rows(&block).unwrap());
            assert_eq!(index.remove_disconnected_blocks(&[gone(block)]).unwrap(), 0);
        }
    }

    #[test]
    fn removal_finishes_after_an_interruption_and_spares_other_owners() {
        let backends = [
            DatabaseBackend::Heed3,
            #[cfg(feature = "rocksdb")]
            DatabaseBackend::RocksDB,
            #[cfg(feature = "redb")]
            DatabaseBackend::Redb,
        ];
        for backend in backends {
            let dir = TempDir::new().unwrap();
            let db = Arc::from(create_database(dir.path(), backend, None).unwrap());
            check_interrupted_removal(&TxIndex::new(db).unwrap());
        }
    }

    fn check_interrupted_removal(index: &TxIndex) {
        use blvm_protocol::block::calculate_tx_id;
        let (old, new) = ([2u8; 32], [3u8; 32]);
        let txs: Vec<Transaction> = (0..4).map(|i| sample_tx(&[0x51], 1_000 + i)).collect();
        let ids: Vec<Hash> = txs.iter().map(calculate_tx_id).collect();
        for (i, tx) in txs.iter().enumerate() {
            index.index_transaction(tx, &old, 1, i as u32).unwrap();
        }
        index.index_transaction(&txs[0], &new, 1, 0).unwrap();
        index.tx_by_hash.remove(&ids[1]).unwrap();
        index.tx_by_hash.remove(&ids[2]).unwrap();
        index.tx_metadata.remove(&ids[2]).unwrap();

        assert_eq!(index.remove_disconnected_blocks(&[gone(old)]).unwrap(), 3);
        assert!(!index.has_block_rows(&old).unwrap());
        assert_eq!(
            index.get_metadata(&ids[0]).unwrap().unwrap().block_hash,
            new
        );
        assert_eq!(rows_left(&index), 3);
    }

    #[test]
    fn removal_skips_unreadable_rows() {
        use blvm_protocol::block::calculate_tx_id;
        let (_dir, index) = full_index();
        let block = [2u8; 32];
        let bad = sample_tx(&[0x51], 1_000);
        let good = sample_tx(&[0x52], 2_000);
        index.index_transaction(&bad, &block, 1, 0).unwrap();
        index.index_transaction(&good, &block, 1, 1).unwrap();
        index
            .insert_undecodable_transaction(&calculate_tx_id(&bad))
            .unwrap();
        index
            .tx_by_block
            .insert(&index.block_tx_key(&block, 2), &[0xff])
            .unwrap();
        index
            .address_tx_index
            .insert(&sha256(&[0x52]), &[0xff])
            .unwrap();
        assert_eq!(index.remove_disconnected_blocks(&[gone(block)]).unwrap(), 1);
        assert!(!index.has_transaction(&calculate_tx_id(&good)).unwrap());
    }

    #[test]
    fn a_late_background_job_does_not_restore_removed_rows() {
        let (_dir, index) = open_index(IndexingConfig {
            enable_address_index: true,
            strategy: IndexingStrategy::Lazy,
            ..Default::default()
        });
        let hash = [2u8; 32];
        let block = blvm_protocol::Block {
            header: blvm_protocol::BlockHeader {
                version: 1,
                prev_block_hash: [0; 32],
                merkle_root: [0; 32],
                timestamp: 0,
                bits: 0,
                nonce: 0,
            },
            transactions: vec![sample_tx(&[0x51], 1_000)].into(),
        };
        index
            .index_transaction_basic(&block.transactions[0], &hash, 1, 0)
            .unwrap();
        index.remove_disconnected_blocks(&[gone(hash)]).unwrap();
        index.index_block_advanced(&block, &hash, 1).unwrap();
        assert_eq!(rows_left(&index), 0);

        index
            .index_transaction_basic(&block.transactions[0], &hash, 1, 0)
            .unwrap();
        index.index_block_advanced(&block, &hash, 1).unwrap();
        assert_eq!(
            index
                .get_address_transactions(&sha256(&[0x51]))
                .unwrap()
                .len(),
            1
        );
    }

    fn child_of(parent: &Transaction, script: &[u8], value: u64) -> Transaction {
        let mut child = sample_tx(script, value);
        child.inputs[0].prevout.hash = blvm_protocol::block::calculate_tx_id(parent);
        child
    }

    fn block_of(txs: Vec<Transaction>) -> blvm_protocol::Block {
        blvm_protocol::Block {
            header: blvm_protocol::BlockHeader {
                version: 1,
                prev_block_hash: [0; 32],
                merkle_root: [0; 32],
                timestamp: 0,
                bits: 0,
                nonce: 0,
            },
            transactions: txs.into(),
        }
    }

    #[test]
    fn removal_keeps_other_entries_in_shared_secondary_rows() {
        use blvm_protocol::block::calculate_tx_id;
        let (_dir, index) = full_index();
        let (kept_block, block) = ([1u8; 32], [2u8; 32]);
        let parent = sample_tx(&[0x51], 50_000);
        let kept = child_of(&parent, &[0x52], 20_000);
        let mut dropped = child_of(&parent, &[0x52], 30_000);
        dropped.lock_time = 1;
        let (kept_id, dropped_id) = (calculate_tx_id(&kept), calculate_tx_id(&dropped));
        index.index_transaction(&parent, &kept_block, 1, 0).unwrap();
        index.index_transaction(&kept, &kept_block, 1, 1).unwrap();
        index.index_transaction(&dropped, &block, 2, 0).unwrap();
        index.note_spend(&[0x51], 10_000, &kept_id).unwrap();
        index.note_spend(&[0x51], 15_000, &dropped_id).unwrap();

        assert_eq!(index.remove_disconnected_blocks(&[gone(block)]).unwrap(), 1);
        assert_eq!(index.spent_value_for_script(&[0x51]).unwrap(), 10_000);
        assert_eq!(
            index.get_address_transactions(&sha256(&[0x51])).unwrap(),
            [calculate_tx_id(&parent), kept_id]
        );
        assert_eq!(
            index.get_address_transactions(&sha256(&[0x52])).unwrap(),
            [kept_id]
        );
        assert_eq!(
            index.get_address_outputs(&sha256(&[0x52])).unwrap().len(),
            1
        );
        assert_eq!(
            index
                .get_transactions_by_value_range(1, 100_000)
                .unwrap()
                .len(),
            2
        );
    }

    #[test]
    fn removal_drops_a_spend_across_blocks_of_one_group() {
        use blvm_protocol::block::calculate_tx_id;
        let (_dir, index) = full_index();
        let parent = sample_tx(&[0x51], 50_000);
        let child = child_of(&parent, &[0x52], 40_000);
        index.index_transaction(&parent, &[1; 32], 1, 0).unwrap();
        index.index_transaction(&child, &[2; 32], 2, 0).unwrap();
        index
            .note_spend(&[0x51], 50_000, &calculate_tx_id(&child))
            .unwrap();
        // Parent first, so the child's lookup depends on bodies outliving spends.
        let group = [gone([1; 32]), gone([2; 32])];
        assert_eq!(index.remove_disconnected_blocks(&group).unwrap(), 2);
        assert_eq!(rows_left(&index), 0);
    }

    #[test]
    fn removal_finds_the_wtxid_when_stored_witnesses_disagree() {
        let recorded = vec![vec![vec![0x01]]];
        for stored in [vec![vec![vec![vec![0x02]]]], vec![vec![Vec::new()]], vec![]] {
            let (_dir, index) = open_index(IndexingConfig::default());
            let tx = sample_tx(&[0x51], 1_000);
            let other = sample_tx(&[0x52], 1_000);
            index.index_transaction(&tx, &[2; 32], 1, 0).unwrap();
            index.index_wtxid(&tx, Some(&recorded)).unwrap();
            index.index_transaction(&other, &[3; 32], 1, 0).unwrap();
            index.index_wtxid(&other, Some(&recorded)).unwrap();
            let mut removal = gone([2; 32]);
            removal.witnesses = Some(stored);
            assert_eq!(index.remove_disconnected_blocks(&[removal]).unwrap(), 1);
            assert_eq!(rows_left(&index), 4);
            assert_eq!(index.tx_by_wtxid.iter().count(), 1);
        }
    }

    #[test]
    fn removal_leaves_a_wtxid_key_owned_by_another_transaction() {
        let (_dir, index) = open_index(IndexingConfig::default());
        let tx = sample_tx(&[0x51], 1_000);
        let witnesses = vec![vec![vec![0x01]]];
        let wtxid = crate::network::txhash::calculate_wtxid(&tx, Some(&witnesses));
        index.index_transaction(&tx, &[2; 32], 1, 0).unwrap();
        index.tx_by_wtxid.insert(&wtxid, &[9; 32]).unwrap();
        let mut removal = gone([2; 32]);
        removal.witnesses = Some(vec![witnesses]);
        index.remove_disconnected_blocks(&[removal]).unwrap();
        assert!(index.tx_by_wtxid.contains_key(&wtxid).unwrap());
    }

    #[test]
    fn removal_tolerates_unreadable_metadata_parents_and_spend_links() {
        use blvm_protocol::block::calculate_tx_id;
        let (_dir, index) = full_index();
        let block = [2u8; 32];
        let bad = sample_tx(&[0x51], 1_000);
        let orphan = sample_tx(&[0x52], 2_000);
        let mut out_of_range = child_of(&orphan, &[0x53], 3_000);
        out_of_range.inputs[0].prevout.index = 7;
        let mut linked = sample_tx(&[0x54], 4_000);
        linked.inputs[0].prevout.hash = [0x77; 32];
        for (i, tx) in [&bad, &orphan, &out_of_range, &linked]
            .into_iter()
            .enumerate()
        {
            index.index_transaction(tx, &block, 1, i as u32).unwrap();
        }
        index
            .tx_metadata
            .insert(&calculate_tx_id(&bad), &[0xff])
            .unwrap();
        index.insert_undecodable_transaction(&[1; 32]).unwrap();
        index
            .note_spend(&[0x55], 10, &calculate_tx_id(&linked))
            .unwrap();
        index
            .address_tx_index
            .insert(&sha256(&[0x55]), &[0xff])
            .unwrap();
        let mut removal = gone(block);
        removal
            .spent_scripts
            .insert(linked.inputs[0].prevout, vec![0x55]);

        assert_eq!(index.remove_disconnected_blocks(&[removal]).unwrap(), 3);
        assert!(index.has_transaction(&calculate_tx_id(&bad)).unwrap());
        assert_eq!(index.spent_value_for_script(&[0x55]).unwrap(), 0);
        assert!(skip_undecodable(Err(anyhow::anyhow!("disk full"))).is_err());
    }

    #[test]
    fn a_background_job_skips_a_transaction_another_block_owns() {
        let (_dir, index) = open_index(IndexingConfig {
            enable_address_index: true,
            strategy: IndexingStrategy::Lazy,
            background_indexing: false,
            ..Default::default()
        });
        let block = block_of(vec![sample_tx(&[0x51], 1_000)]);
        index
            .index_transaction_basic(&block.transactions[0], &[3; 32], 1, 0)
            .unwrap();
        index.index_block_advanced(&block, &[2; 32], 1).unwrap();
        assert_eq!(rows_left(&index), 3);
    }

    #[test]
    fn removal_racing_the_background_worker_leaves_nothing() {
        let (_dir, index) = open_index(IndexingConfig {
            enable_address_index: true,
            strategy: IndexingStrategy::Lazy,
            background_indexing: true,
            ..Default::default()
        });
        assert!(index.background_tx.is_some());
        for b in 0..10u8 {
            let block = block_of((0..50u8).map(|i| sample_tx(&[b, i], 1_000)).collect());
            index.index_block(&block, &[b; 32], 1).unwrap();
            index.remove_disconnected_blocks(&[gone([b; 32])]).unwrap();
        }
        // The worker is first in, first out, so this job marks the end.
        let last = block_of(vec![sample_tx(&[0xff], 1_000)]);
        index.index_block(&last, &[0xff; 32], 1).unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        while index
            .get_address_outputs(&sha256(&[0xff]))
            .unwrap()
            .is_empty()
        {
            assert!(std::time::Instant::now() < deadline, "worker stalled");
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        index
            .remove_disconnected_blocks(&[gone([0xff; 32])])
            .unwrap();
        assert_eq!(rows_left(&index), 0);
    }

    fn lazy_index() -> (TempDir, TxIndex) {
        open_index(IndexingConfig {
            enable_address_index: true,
            enable_value_index: true,
            strategy: IndexingStrategy::Lazy,
            background_indexing: false,
            ..Default::default()
        })
    }

    #[test]
    fn set_spend_replaces_the_recorded_total() {
        let (_dir, index) = full_index();
        let tx_hash = [0x44u8; 32];
        index.set_spend(&[0x51], 50_000, &tx_hash).unwrap();
        index.set_spend(&[0x51], 50_000, &tx_hash).unwrap();
        assert_eq!(index.spent_value_for_script(&[0x51]).unwrap(), 50_000);
        index.set_spend(&[0x51], 70_000, &tx_hash).unwrap();
        assert_eq!(index.spent_value_for_script(&[0x51]).unwrap(), 70_000);
        assert_eq!(
            index.get_address_transactions(&sha256(&[0x51])).unwrap(),
            [tx_hash]
        );
    }

    #[test]
    fn a_spend_recorded_first_does_not_hide_the_funding_in_lazy_mode() {
        let (_dir, index) = lazy_index();
        let parent = sample_tx(&[0x51], 50_000);
        let child = child_of(&parent, &[0x52], 40_000);
        index.index_transaction(&parent, &[1; 32], 1, 0).unwrap();
        index.index_transaction(&child, &[2; 32], 2, 0).unwrap();
        let child_id = blvm_protocol::block::calculate_tx_id(&child);
        index.set_spend(&[0x51], 50_000, &child_id).unwrap();
        for _ in 0..2 {
            assert_eq!(index.get_transactions_by_address(&[0x51]).unwrap().len(), 2);
        }
    }

    #[test]
    fn a_lazy_lookup_waits_for_removal_and_skips_what_it_removed() {
        for by_value in [false, true] {
            let (_dir, index) = lazy_index();
            let tx = sample_tx(&[0x51], 50_000);
            let txid = blvm_protocol::block::calculate_tx_id(&tx);
            index.index_transaction(&tx, &[1; 32], 1, 0).unwrap();
            std::thread::scope(|scope| {
                let guard = index.removal_lock.lock().unwrap();
                let lookup = scope.spawn(|| {
                    if by_value {
                        index.get_transactions_by_value_range(1, 100_000).unwrap()
                    } else {
                        index.get_transactions_by_address(&[0x51]).unwrap()
                    }
                });
                std::thread::sleep(std::time::Duration::from_millis(100));
                assert!(!lookup.is_finished());
                index.tx_by_hash.remove(&txid).unwrap();
                drop(guard);
                assert!(lookup.join().unwrap().is_empty());
            });
            // Only the metadata and block rows remain.
            assert_eq!(rows_left(&index), 2);
        }
    }

    #[test]
    fn removal_loads_each_block_once_before_deleting_bodies() {
        let (_dir, index) = full_index();
        let hashes = [[1u8; 32], [2; 32], [3; 32]];
        let mut tx = sample_tx(&[0x51], 50_000);
        for (i, hash) in hashes.iter().enumerate() {
            index.index_transaction(&tx, hash, i as u64, 0).unwrap();
            index.index_wtxid(&tx, None).unwrap();
            tx = child_of(&tx, &[0x60 + i as u8], 40_000);
        }
        let mut loaded = Vec::new();
        let removed = index
            .remove_disconnected_blocks_with(&hashes, |hash| {
                assert_eq!(index.transaction_count().unwrap(), 3);
                loaded.push(*hash);
                gone(*hash)
            })
            .unwrap();
        assert_eq!(removed, 3);
        assert_eq!(loaded, hashes);
        assert_eq!(rows_left(&index), 0);
    }
}
