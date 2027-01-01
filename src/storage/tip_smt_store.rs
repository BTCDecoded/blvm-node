//! Disk-backed sparse Merkle store for the tip UTXO commitment.
//!
//! Leaves and branches live in database trees. A small cache keeps recent nodes
//! in memory without holding the whole mainnet tree.

use crate::storage::database::Tree;
use anyhow::Result;
use blvm_protocol::utxo_commitments::{
    BranchKey, BranchNode, H256, MergeValue, SmtError, StoreReadOps, StoreWriteOps, UtxoValue,
};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

const BRANCH_CACHE_CAP: usize = 65_536;
const LEAF_CACHE_CAP: usize = 65_536;

pub(crate) struct DiskSmtStore {
    branches: Arc<dyn Tree>,
    leaves: Arc<dyn Tree>,
    branch_cache: Mutex<HashMap<Vec<u8>, BranchNode>>,
    leaf_cache: Mutex<HashMap<[u8; 32], UtxoValue>>,
}

impl DiskSmtStore {
    pub(crate) fn open(storage: &crate::storage::Storage) -> Result<Self> {
        Ok(Self {
            branches: storage.open_tree("tip_smt_branches")?,
            leaves: storage.open_tree("tip_smt_leaves")?,
            branch_cache: Mutex::new(HashMap::new()),
            leaf_cache: Mutex::new(HashMap::new()),
        })
    }

    pub(crate) fn clear(&self) -> Result<()> {
        self.branches.clear()?;
        self.leaves.clear()?;
        self.branch_cache
            .lock()
            .expect("tip smt branch cache")
            .clear();
        self.leaf_cache.lock().expect("tip smt leaf cache").clear();
        Ok(())
    }
}

fn h256_from_slice(slice: &[u8]) -> Result<H256, SmtError> {
    let bytes: [u8; 32] = slice
        .try_into()
        .map_err(|_| SmtError::Store("merge hash is not 32 bytes".into()))?;
    Ok(H256::from(bytes))
}

fn branch_key_bytes(key: &BranchKey) -> Vec<u8> {
    let mut out = Vec::with_capacity(33);
    out.push(key.height);
    out.extend_from_slice(key.node_key.as_slice());
    out
}

fn encode_merge(value: &MergeValue, out: &mut Vec<u8>) {
    match value {
        MergeValue::Value(v) => {
            out.push(0);
            out.extend_from_slice(v.as_slice());
        }
        MergeValue::MergeWithZero {
            base_node,
            zero_bits,
            zero_count,
        } => {
            out.push(1);
            out.extend_from_slice(base_node.as_slice());
            out.extend_from_slice(zero_bits.as_slice());
            out.push(*zero_count);
        }
        #[allow(unreachable_patterns)]
        _ => out.push(0xff),
    }
}

fn decode_merge(bytes: &[u8], offset: &mut usize) -> Result<MergeValue, SmtError> {
    let tag = *bytes
        .get(*offset)
        .ok_or_else(|| SmtError::Store("truncated merge value".into()))?;
    *offset += 1;
    match tag {
        0 => {
            let end = offset.saturating_add(32);
            let slice = bytes
                .get(*offset..end)
                .ok_or_else(|| SmtError::Store("truncated merge hash".into()))?;
            *offset = end;
            Ok(MergeValue::Value(h256_from_slice(slice)?))
        }
        1 => {
            let mid = offset.saturating_add(32);
            let end = mid.saturating_add(32);
            let base = bytes
                .get(*offset..mid)
                .ok_or_else(|| SmtError::Store("truncated merge base".into()))?;
            let zeros = bytes
                .get(mid..end)
                .ok_or_else(|| SmtError::Store("truncated merge zero bits".into()))?;
            let count = *bytes
                .get(end)
                .ok_or_else(|| SmtError::Store("truncated merge zero count".into()))?;
            *offset = end + 1;
            Ok(MergeValue::MergeWithZero {
                base_node: h256_from_slice(base)?,
                zero_bits: h256_from_slice(zeros)?,
                zero_count: count,
            })
        }
        _ => Err(SmtError::Store("unknown merge value".into())),
    }
}

fn encode_branch(node: &BranchNode) -> Vec<u8> {
    let mut out = Vec::with_capacity(68);
    encode_merge(&node.left, &mut out);
    encode_merge(&node.right, &mut out);
    out
}

fn decode_branch(bytes: &[u8]) -> Result<BranchNode, SmtError> {
    let mut offset = 0;
    let left = decode_merge(bytes, &mut offset)?;
    let right = decode_merge(bytes, &mut offset)?;
    Ok(BranchNode { left, right })
}

fn store_err(err: anyhow::Error) -> SmtError {
    SmtError::Store(err.to_string())
}

impl StoreReadOps<UtxoValue> for DiskSmtStore {
    fn get_branch(&self, branch_key: &BranchKey) -> Result<Option<BranchNode>, SmtError> {
        let key = branch_key_bytes(branch_key);
        if let Some(hit) = self
            .branch_cache
            .lock()
            .expect("tip smt branch cache")
            .get(&key)
            .cloned()
        {
            return Ok(Some(hit));
        }
        let Some(bytes) = self.branches.get(&key).map_err(store_err)? else {
            return Ok(None);
        };
        let node = decode_branch(&bytes)?;
        let mut cache = self.branch_cache.lock().expect("tip smt branch cache");
        if cache.len() >= BRANCH_CACHE_CAP {
            cache.clear();
        }
        cache.insert(key, node.clone());
        Ok(Some(node))
    }

    fn get_leaf(&self, leaf_key: &H256) -> Result<Option<UtxoValue>, SmtError> {
        let key = {
            let mut arr = [0u8; 32];
            arr.copy_from_slice(leaf_key.as_slice());
            arr
        };
        if let Some(hit) = self
            .leaf_cache
            .lock()
            .expect("tip smt leaf cache")
            .get(&key)
            .cloned()
        {
            return Ok(Some(hit));
        }
        let Some(bytes) = self.leaves.get(&key).map_err(store_err)? else {
            return Ok(None);
        };
        let value = UtxoValue { data: bytes };
        let mut cache = self.leaf_cache.lock().expect("tip smt leaf cache");
        if cache.len() >= LEAF_CACHE_CAP {
            cache.clear();
        }
        cache.insert(key, value.clone());
        Ok(Some(value))
    }
}

impl StoreWriteOps<UtxoValue> for DiskSmtStore {
    fn insert_branch(&mut self, node_key: BranchKey, branch: BranchNode) -> Result<(), SmtError> {
        let key = branch_key_bytes(&node_key);
        self.branches
            .insert(&key, &encode_branch(&branch))
            .map_err(store_err)?;
        let mut cache = self.branch_cache.lock().expect("tip smt branch cache");
        if cache.len() >= BRANCH_CACHE_CAP {
            cache.clear();
        }
        cache.insert(key, branch);
        Ok(())
    }

    fn insert_leaf(&mut self, leaf_key: H256, leaf: UtxoValue) -> Result<(), SmtError> {
        let mut key = [0u8; 32];
        key.copy_from_slice(leaf_key.as_slice());
        self.leaves.insert(&key, &leaf.data).map_err(store_err)?;
        let mut cache = self.leaf_cache.lock().expect("tip smt leaf cache");
        if cache.len() >= LEAF_CACHE_CAP {
            cache.clear();
        }
        cache.insert(key, leaf);
        Ok(())
    }

    fn remove_branch(&mut self, node_key: &BranchKey) -> Result<(), SmtError> {
        let key = branch_key_bytes(node_key);
        self.branches.remove(&key).map_err(store_err)?;
        self.branch_cache
            .lock()
            .expect("tip smt branch cache")
            .remove(&key);
        Ok(())
    }

    fn remove_leaf(&mut self, leaf_key: &H256) -> Result<(), SmtError> {
        self.leaves.remove(leaf_key.as_slice()).map_err(store_err)?;
        let mut key = [0u8; 32];
        key.copy_from_slice(leaf_key.as_slice());
        self.leaf_cache
            .lock()
            .expect("tip smt leaf cache")
            .remove(&key);
        Ok(())
    }
}
