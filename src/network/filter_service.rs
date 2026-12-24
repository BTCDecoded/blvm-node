//! Block Filter Service for BIP157/158
//!
//! Generates, caches, and serves compact block filters for light client support.
//! Maintains filter header chain for efficient verification.

use anyhow::{Result, anyhow};
use blvm_protocol::bip157;
use blvm_protocol::bip158::CompactBlockFilter;
use blvm_protocol::{Block, BlockHeader, Hash};
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, RwLock};

/// Maximum cached full BIP158 filter bodies kept in memory (headers remain retained).
const MAX_CACHED_FILTERS: usize = 4_096;

/// Block filter service for generating and serving BIP158 filters
#[derive(Debug, Clone)]
pub struct BlockFilterService {
    /// Cache of filters by block hash (FIFO-bounded to MAX_CACHED_FILTERS)
    filters: Arc<RwLock<HashMap<Hash, CompactBlockFilter>>>,
    /// Insertion order for bounded FIFO eviction of `filters`
    filter_order: Arc<RwLock<VecDeque<Hash>>>,
    /// Filter header chain (indexed by height; `None` for unpopulated gap heights)
    filter_headers: Arc<RwLock<Vec<Option<bip157::FilterHeader>>>>,
    /// Block hash to height mapping (for lookups)
    block_hash_to_height: Arc<RwLock<HashMap<Hash, u32>>>,
    /// Current chain height
    current_height: Arc<RwLock<u32>>,
}

impl BlockFilterService {
    /// Create a new block filter service
    pub fn new() -> Self {
        BlockFilterService {
            filters: Arc::new(RwLock::new(HashMap::new())),
            filter_order: Arc::new(RwLock::new(VecDeque::new())),
            filter_headers: Arc::new(RwLock::new(Vec::new())),
            block_hash_to_height: Arc::new(RwLock::new(HashMap::new())),
            current_height: Arc::new(RwLock::new(0)),
        }
    }

    /// Get filter for a block hash
    pub fn get_filter(&self, block_hash: &Hash) -> Option<CompactBlockFilter> {
        self.filters
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(block_hash)
            .cloned()
    }

    /// Generate and cache filter for a block
    ///
    /// # Arguments
    /// * `block` - The block to generate a filter for
    /// * `previous_outpoint_scripts` - Scripts from UTXOs being spent by this block
    /// * `height` - Block height
    pub fn generate_and_cache_filter(
        &self,
        block: &Block,
        previous_outpoint_scripts: &[Vec<u8>],
        height: u32,
    ) -> Result<CompactBlockFilter> {
        let refs: Vec<&[u8]> = previous_outpoint_scripts
            .iter()
            .map(Vec::as_slice)
            .collect();
        self.generate_and_cache_filter_slices(block, &refs, height)
    }

    /// Same cache path as [`Self::generate_and_cache_filter`]. The spent scripts are borrowed.
    pub fn generate_and_cache_filter_slices(
        &self,
        block: &Block,
        previous_outpoint_scripts: &[&[u8]],
        height: u32,
    ) -> Result<CompactBlockFilter> {
        let block_hash = self.calculate_block_hash(&block.header);
        self.generate_and_cache_filter_at_hash(block, previous_outpoint_scripts, block_hash, height)
    }

    /// Same cache path as [`Self::generate_and_cache_filter_slices`] for a known block id.
    pub(crate) fn generate_and_cache_filter_at_hash(
        &self,
        block: &Block,
        previous_outpoint_scripts: &[&[u8]],
        block_hash: Hash,
        height: u32,
    ) -> Result<CompactBlockFilter> {
        let mut output_scripts = Vec::new();
        for tx in &block.transactions {
            for output in &tx.outputs {
                output_scripts.push(output.script_pubkey.as_slice());
            }
        }
        self.generate_and_cache_filter_for_scripts(
            output_scripts,
            previous_outpoint_scripts,
            block_hash,
            height,
        )
    }

    /// Cache a filter built from output scripts that were read without a full block value.
    pub(crate) fn generate_and_cache_filter_for_scripts<'a>(
        &self,
        output_scripts: Vec<&'a [u8]>,
        previous_outpoint_scripts: &[&'a [u8]],
        block_hash: Hash,
        height: u32,
    ) -> Result<CompactBlockFilter> {
        let filter = blvm_protocol::bip158::build_block_filter_output_scripts(
            &block_hash,
            output_scripts,
            previous_outpoint_scripts,
        )
        .map_err(|e| anyhow!("Failed to build filter: {e}"))?;

        // Cache filter with bounded FIFO eviction (filter headers stay retained).
        {
            let mut filters = self.filters.write().unwrap_or_else(|e| e.into_inner());
            let mut order = self.filter_order.write().unwrap_or_else(|e| e.into_inner());
            let is_new = !filters.contains_key(&block_hash);
            filters.insert(block_hash, filter.clone());
            if is_new {
                order.push_back(block_hash);
                while filters.len() > MAX_CACHED_FILTERS {
                    if let Some(evict_hash) = order.pop_front() {
                        if evict_hash != block_hash {
                            filters.remove(&evict_hash);
                        }
                    } else {
                        break;
                    }
                }
            }
        }
        self.block_hash_to_height
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .insert(block_hash, height);

        // Update filter header chain without filling gap heights with bogus headers.
        // Only link `height` into the header chain if it is genesis (0) or height - 1 exists.
        let prev_header = if height > 0 {
            self.filter_headers
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .get((height - 1) as usize)
                .and_then(|h| h.clone())
        } else {
            None
        };

        let maybe_header = if height == 0 || prev_header.is_some() {
            Some(bip157::FilterHeader::new(&filter, prev_header.as_ref()))
        } else {
            None
        };

        // Extend filter header chain if needed (gap slots remain None, never copied headers)
        let mut headers = self
            .filter_headers
            .write()
            .unwrap_or_else(|e| e.into_inner());
        let current_len = headers.len() as u32;
        if height >= current_len {
            headers.resize((height + 1) as usize, None);
        }
        if let Some(filter_header) = maybe_header {
            headers[height as usize] = Some(filter_header);
        }

        // Update current height (avoid holding read and write locks simultaneously)
        let current = *self
            .current_height
            .read()
            .unwrap_or_else(|e| e.into_inner());
        *self
            .current_height
            .write()
            .unwrap_or_else(|e| e.into_inner()) = height.max(current);

        Ok(filter)
    }

    /// Get filter header at a specific height
    pub fn get_filter_header(&self, height: u32) -> Option<bip157::FilterHeader> {
        self.filter_headers
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(height as usize)
            .and_then(|h| h.clone())
    }

    /// Get filter headers in a range
    ///
    /// # Arguments
    /// * `start_height` - Start height (inclusive)
    /// * `stop_hash` - Stop block hash
    ///
    /// # Returns
    /// Vector of filter hashes for the requested range.
    /// The span must be strictly less than 2000.
    pub fn get_filter_headers_range(
        &self,
        start_height: u32,
        stop_hash: Hash,
    ) -> Result<Vec<Hash>> {
        let headers = self
            .filter_headers
            .read()
            .unwrap_or_else(|e| e.into_inner());
        let height_to_hash = self
            .block_hash_to_height
            .read()
            .unwrap_or_else(|e| e.into_inner());

        // Find stop height
        let stop_height = height_to_hash
            .get(&stop_hash)
            .copied()
            .ok_or_else(|| anyhow!("Stop hash not found"))?;

        if start_height > stop_height {
            return Err(anyhow!("Start height > stop height"));
        }
        if stop_height - start_height >= 2000 {
            return Err(anyhow!("Filter header range exceeds 2000"));
        }

        let mut header_hashes = Vec::new();
        for height in start_height..=stop_height {
            match headers.get(height as usize).and_then(|h| h.as_ref()) {
                Some(header) => header_hashes.push(header.filter_hash),
                None => {
                    return Err(anyhow!("Filter header chain incomplete at height {height}"));
                }
            }
        }

        Ok(header_hashes)
    }

    /// Get filter checkpoints (every 1000 blocks per BIP157)
    ///
    /// # Arguments
    /// * `stop_hash` - Stop block hash
    ///
    /// # Returns
    /// Vector of filter header hashes at checkpoint intervals
    /// The first missing checkpoint header stops the walk and returns the prefix.
    pub fn get_filter_checkpoints(&self, stop_hash: Hash) -> Result<Vec<Hash>> {
        let height_to_hash = self
            .block_hash_to_height
            .read()
            .unwrap_or_else(|e| e.into_inner());
        let stop_height = height_to_hash
            .get(&stop_hash)
            .copied()
            .ok_or_else(|| anyhow!("Stop hash not found"))?;

        let headers = self
            .filter_headers
            .read()
            .unwrap_or_else(|e| e.into_inner());
        let mut checkpoints = Vec::new();

        // Checkpoints every 1000 blocks (per BIP157)
        let checkpoint_interval = 1000;

        for height in (checkpoint_interval..=stop_height).step_by(checkpoint_interval as usize) {
            match headers.get(height as usize).and_then(|h| h.as_ref()) {
                Some(header) => checkpoints.push(header.header_hash()),
                None => break,
            }
        }

        Ok(checkpoints)
    }

    /// Get previous filter header (for Cfheaders response)
    pub fn get_prev_filter_header(&self, start_height: u32) -> Option<bip157::FilterHeader> {
        if start_height == 0 {
            return None;
        }
        self.filter_headers
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get((start_height - 1) as usize)
            .and_then(|h| h.clone())
    }

    /// Double-SHA256 of the 80-byte Bitcoin wire header (block id).
    pub(crate) fn calculate_block_hash(&self, header: &BlockHeader) -> Hash {
        crate::storage::hashing::header_double_sha256(header)
    }

    /// Get current chain height
    pub fn current_height(&self) -> u32 {
        *self
            .current_height
            .read()
            .unwrap_or_else(|e| e.into_inner())
    }

    /// Remove filter for a pruned block (keeps filter header for verification)
    ///
    /// When a block is pruned, we can remove the filter data to save memory,
    /// but we must keep the filter header for chain verification.
    pub fn remove_filter_for_pruned_block(&self, block_hash: &Hash) -> Result<()> {
        // Remove filter from cache
        self.filters
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .remove(block_hash);

        // Note: We do NOT remove the filter header - it's required for verification
        // The filter header chain must remain intact even after pruning

        Ok(())
    }

    /// Check if a filter exists for a block
    pub fn has_filter(&self, block_hash: &Hash) -> bool {
        self.filters
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .contains_key(block_hash)
    }

    /// Get all block hashes that have filters cached
    pub fn get_cached_filter_hashes(&self) -> Vec<Hash> {
        self.filters
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .keys()
            .cloned()
            .collect()
    }
}

impl Default for BlockFilterService {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use blvm_protocol::{Transaction, TransactionOutput};

    fn sample_block(merkle_byte: u8, nonce: u64) -> Block {
        Block {
            header: BlockHeader {
                version: 1,
                prev_block_hash: [0u8; 32],
                merkle_root: [merkle_byte; 32],
                timestamp: 1_231_006_505,
                bits: 0x0f00ffff,
                nonce,
            },
            transactions: vec![Transaction {
                version: 1,
                inputs: blvm_protocol::tx_inputs![],
                outputs: blvm_protocol::tx_outputs![TransactionOutput {
                    value: 0,
                    script_pubkey: vec![0x51],
                }],
                lock_time: 0,
            }]
            .into_boxed_slice(),
        }
    }

    #[test]
    fn test_block_hash_matches_wire_header_buffer() {
        use crate::storage::hashing::double_sha256;
        let block = sample_block(0x11, 7);
        let header = &block.header;
        let mut header_data = Vec::with_capacity(80);
        header_data.extend_from_slice(&(header.version as i32).to_le_bytes());
        header_data.extend_from_slice(&header.prev_block_hash);
        header_data.extend_from_slice(&header.merkle_root);
        header_data.extend_from_slice(&(header.timestamp as u32).to_le_bytes());
        header_data.extend_from_slice(&(header.bits as u32).to_le_bytes());
        header_data.extend_from_slice(&(header.nonce as u32).to_le_bytes());
        let service = BlockFilterService::new();
        assert_eq!(
            service.calculate_block_hash(header),
            double_sha256(&header_data)
        );
    }

    #[test]
    fn test_cache_filter_at_known_hash_matches_generated_filter() {
        let block = sample_block(0x21, 9);
        let generated = BlockFilterService::new();
        let supplied = BlockFilterService::new();
        let hash = generated.calculate_block_hash(&block.header);
        let left = generated
            .generate_and_cache_filter_slices(&block, &[], 0)
            .unwrap();
        let right = supplied
            .generate_and_cache_filter_at_hash(&block, &[], hash, 0)
            .unwrap();
        assert_eq!(left, right);
        assert_eq!(generated.get_filter(&hash), Some(left));
        assert_eq!(supplied.get_filter(&hash), Some(right));
    }

    #[test]
    fn test_filter_service_creation() {
        let service = BlockFilterService::new();
        assert_eq!(service.current_height(), 0);
    }

    #[test]
    fn test_get_filter_nonexistent() {
        let service = BlockFilterService::new();
        let hash = [0u8; 32];
        assert!(service.get_filter(&hash).is_none());
    }

    #[test]
    fn test_generate_cache_headers_and_checkpoints() {
        let service = BlockFilterService::new();
        let block0 = sample_block(0x01, 1);
        let block1 = sample_block(0x02, 2);

        service.generate_and_cache_filter(&block0, &[], 0).unwrap();
        let hash0 = *service
            .get_cached_filter_hashes()
            .first()
            .expect("first cached hash");
        service.generate_and_cache_filter(&block1, &[], 1).unwrap();
        let hash1 = service
            .get_cached_filter_hashes()
            .into_iter()
            .find(|hash| hash != &hash0)
            .expect("second cached hash");
        assert_eq!(service.current_height(), 1);
        assert_eq!(service.get_cached_filter_hashes().len(), 2);

        let headers = service.get_filter_headers_range(0, hash1).unwrap();
        assert_eq!(headers.len(), 2);
        assert_eq!(
            headers[0],
            service.get_filter_header(0).unwrap().filter_hash
        );
        assert_eq!(
            headers[1],
            service.get_filter_header(1).unwrap().filter_hash
        );
        let prev = [0u8; 32];
        let header0 = service.get_filter_header(0).unwrap();
        assert_eq!(header0.prev_header_hash, prev);
        let header1 = service.get_filter_header(1).unwrap();
        assert_eq!(header1.prev_header_hash, header0.header_hash());

        let checkpoints = service.get_filter_checkpoints(hash1).unwrap();
        assert!(checkpoints.is_empty());

        assert!(service.get_filter_header(0).is_some());
        assert!(service.get_prev_filter_header(1).is_some());
        assert!(service.get_prev_filter_header(0).is_none());

        service.remove_filter_for_pruned_block(&hash1).unwrap();
        assert!(!service.has_filter(&hash1));
        assert!(service.get_filter_header(1).is_some());
    }

    #[test]
    fn test_filter_headers_range_errors() {
        let service = BlockFilterService::new();
        let block = sample_block(0x03, 3);
        service.generate_and_cache_filter(&block, &[], 5).unwrap();
        let hash = service.get_cached_filter_hashes()[0];

        assert!(
            service
                .get_filter_headers_range(10, hash)
                .unwrap_err()
                .to_string()
                .contains("Start height > stop height")
        );
        // Out-of-order height 5 must NOT fabricate fake headers for gap heights 0..=4.
        assert!(service.get_filter_header(0).is_none());
        assert!(service.get_filter_header(4).is_none());
        assert!(service.get_filter_header(5).is_none());
        assert!(
            service
                .get_filter_headers_range(0, hash)
                .unwrap_err()
                .to_string()
                .contains("incomplete")
        );
        assert!(service.get_filter_checkpoints([0xee; 32]).is_err());
    }
}
