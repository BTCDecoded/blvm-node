//! Per-block chain tree metadata (parent links, tip enumeration).
//!
//! Complements `blockstore` height→hash (one per height) with a hash-keyed index so
//! competing blocks at the same height and orphan branches remain visible to RPC.

use crate::storage::database::Tree;
use anyhow::Result;
use blvm_protocol::Hash;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::sync::Arc;

/// Validation / inclusion status stored in the index.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum BlockIndexStatus {
    Valid,
    Invalid,
}

/// Metadata for one block hash in the tree.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlockIndexEntry {
    pub height: u64,
    pub prev_hash: Hash,
    pub status: BlockIndexStatus,
    /// Monotonic connect order. Fork choice does not read this field.
    #[serde(default)]
    pub sequence_id: u64,
}

/// Reserved tree key for the next sequence counter (not a block hash).
pub(crate) const SEQUENCE_COUNTER_KEY: &[u8] = &[0xff; 32];

/// Index bytes ready to commit with other trees.
pub(crate) struct PreparedIndex {
    pub entry: Vec<u8>,
    pub counter: Option<Vec<u8>>,
}

/// Hash-keyed block tree index (persisted).
pub struct BlockIndex {
    entries: Arc<dyn Tree>,
}

impl BlockIndex {
    pub fn new(db: Arc<dyn crate::storage::database::Database>) -> Result<Self> {
        let entries = Arc::from(db.open_tree("block_index")?);
        Ok(Self { entries })
    }

    pub fn reset(&self) -> Result<()> {
        self.entries.clear()?;
        Ok(())
    }

    pub(crate) fn entries_tree(&self) -> &Arc<dyn Tree> {
        &self.entries
    }

    /// Bytes for an index row whose status is `status`.
    ///
    /// `only_if_different` skips a row that already has that status. A missing row is `None`.
    pub(crate) fn serialized_with_status(
        &self,
        hash: &Hash,
        status: BlockIndexStatus,
        only_if_different: bool,
    ) -> Result<Option<Vec<u8>>> {
        let Some(mut entry) = self.get(hash)? else {
            return Ok(None);
        };
        if only_if_different && entry.status == status {
            return Ok(None);
        }
        entry.status = status;
        Ok(Some(bincode::serialize(&entry)?))
    }

    /// Index row and, for a new hash, the next sequence counter. Does not write.
    pub(crate) fn prepare_insert(
        &self,
        hash: &Hash,
        height: u64,
        prev_hash: &Hash,
        status: BlockIndexStatus,
    ) -> Result<PreparedIndex> {
        let (sequence_id, counter) = if let Some(existing) = self.get(hash)? {
            (existing.sequence_id, None)
        } else {
            let next = self.peek_next_sequence_id()?;
            (next, Some(next.to_be_bytes().to_vec()))
        };
        let entry = BlockIndexEntry {
            height,
            prev_hash: *prev_hash,
            status,
            sequence_id,
        };
        Ok(PreparedIndex {
            entry: bincode::serialize(&entry)?,
            counter,
        })
    }

    /// Record or refresh a block in the index.
    pub fn insert(
        &self,
        hash: &Hash,
        height: u64,
        prev_hash: &Hash,
        status: BlockIndexStatus,
    ) -> Result<()> {
        let prepared = self.prepare_insert(hash, height, prev_hash, status)?;
        let mut ops = vec![(
            self.entries.as_ref(),
            hash.as_slice(),
            Some(prepared.entry.as_slice()),
        )];
        if let Some(counter) = prepared.counter.as_ref() {
            ops.push((
                self.entries.as_ref(),
                SEQUENCE_COUNTER_KEY,
                Some(counter.as_slice()),
            ));
        }
        crate::storage::database::commit_keyed(&ops)
    }

    /// Batch-insert many blocks during IBD in a single write transaction.
    ///
    /// Unlike [`insert`], this method:
    /// - Allocates sequence IDs monotonically without a per-block DB read
    /// - Writes all entries in ONE batch (one LMDB write transaction) instead of N
    /// - Assumes all blocks are new (no existing entry lookup) — safe during IBD because
    ///   only validated, accepted blocks reach this path
    pub fn insert_ibd_batch(
        &self,
        entries: &[(&Hash, u64, &Hash)], // (hash, height, prev_hash); status always Valid
    ) -> Result<()> {
        if entries.is_empty() {
            return Ok(());
        }
        // Read current counter once (one read txn).
        let base_seq = match self.entries.get(SEQUENCE_COUNTER_KEY)? {
            Some(bytes) if bytes.len() >= 8 => {
                let mut arr = [0u8; 8];
                arr.copy_from_slice(&bytes[..8]);
                u64::from_be_bytes(arr)
            }
            _ => 0,
        };
        let mut batch = self.entries.batch()?;
        for (i, (hash, height, prev_hash)) in entries.iter().enumerate() {
            let entry = BlockIndexEntry {
                height: *height,
                prev_hash: **prev_hash,
                status: BlockIndexStatus::Valid,
                sequence_id: base_seq.saturating_add(i as u64 + 1),
            };
            let data = bincode::serialize(&entry)?;
            batch.put(hash.as_slice(), &data);
        }
        // Update sequence counter in the same batch (same write txn).
        let next_seq = base_seq.saturating_add(entries.len() as u64);
        batch.put(SEQUENCE_COUNTER_KEY, &next_seq.to_be_bytes());
        batch.commit()?;
        Ok(())
    }

    fn peek_next_sequence_id(&self) -> Result<u64> {
        let current = match self.entries.get(SEQUENCE_COUNTER_KEY)? {
            Some(bytes) if bytes.len() >= 8 => {
                let mut arr = [0u8; 8];
                arr.copy_from_slice(&bytes[..8]);
                u64::from_be_bytes(arr)
            }
            _ => 0,
        };
        Ok(current.saturating_add(1))
    }

    pub fn get(&self, hash: &Hash) -> Result<Option<BlockIndexEntry>> {
        match self.entries.get(hash.as_slice())? {
            Some(data) => Ok(Some(bincode::deserialize(&data)?)),
            None => Ok(None),
        }
    }

    #[cfg(test)]
    pub fn insert_undecodable(&self, hash: &Hash) -> Result<()> {
        self.entries.insert(hash.as_slice(), b"not-an-entry")?;
        Ok(())
    }

    pub fn mark_invalid(&self, hash: &Hash) -> Result<()> {
        if let Some(mut entry) = self.get(hash)? {
            entry.status = BlockIndexStatus::Invalid;
            let data = bincode::serialize(&entry)?;
            self.entries.insert(hash.as_slice(), &data)?;
        }
        Ok(())
    }

    /// Clear an invalid index status so the block can be the tip again.
    pub fn clear_invalid_status(&self, hash: &Hash) -> Result<()> {
        if let Some(mut entry) = self.get(hash)?
            && entry.status == BlockIndexStatus::Invalid
        {
            entry.status = BlockIndexStatus::Valid;
            let data = bincode::serialize(&entry)?;
            self.entries.insert(hash.as_slice(), &data)?;
        }
        Ok(())
    }

    /// Every indexed block hash and its tree row.
    pub fn all_entries(&self) -> Result<Vec<(Hash, BlockIndexEntry)>> {
        let mut all = Vec::new();
        for result in self.entries.iter() {
            let (key, data) = result?;
            if key.as_slice() == SEQUENCE_COUNTER_KEY || key.len() != 32 {
                continue;
            }
            let mut hash = [0u8; 32];
            hash.copy_from_slice(&key);
            all.push((hash, bincode::deserialize(&data)?));
        }
        Ok(all)
    }

    /// All indexed blocks that are chain tips (no other indexed block lists them as parent).
    pub fn chain_tips(&self) -> Result<Vec<(Hash, BlockIndexEntry)>> {
        let mut all: Vec<(Hash, BlockIndexEntry)> = Vec::new();
        let mut referenced_as_parent: HashSet<Hash> = HashSet::new();

        for result in self.entries.iter() {
            let (key, data) = result?;
            if key.as_slice() == SEQUENCE_COUNTER_KEY || key.len() != 32 {
                continue;
            }
            let mut hash = [0u8; 32];
            hash.copy_from_slice(&key);
            let entry: BlockIndexEntry = bincode::deserialize(&data)?;
            referenced_as_parent.insert(entry.prev_hash);
            all.push((hash, entry));
        }

        let tips: Vec<_> = all
            .into_iter()
            .filter(|(hash, _)| !referenced_as_parent.contains(hash))
            .collect();
        Ok(tips)
    }

    /// Blocks on the branch from `tip` down to (but not including) the active chain.
    pub fn branch_length(&self, tip: &Hash, active_tip: &Hash) -> Result<u64> {
        if tip == active_tip {
            return Ok(0);
        }
        let active_chain = self.ancestors_of(active_tip)?;
        let mut len = 0u64;
        let mut current = *tip;
        let mut visited = HashSet::new();
        while !active_chain.contains(&current) {
            if !visited.insert(current) {
                break;
            }
            let Some(entry) = self.get(&current)? else {
                break;
            };
            len += 1;
            current = entry.prev_hash;
        }
        Ok(len)
    }

    fn ancestors_of(&self, tip: &Hash) -> Result<HashSet<Hash>> {
        let mut set = HashSet::new();
        let mut current = *tip;
        let mut visited = HashSet::new();
        loop {
            if !visited.insert(current) {
                break;
            }
            set.insert(current);
            let Some(entry) = self.get(&current)? else {
                break;
            };
            current = entry.prev_hash;
        }
        Ok(set)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::database::{create_database, default_backend};
    use std::sync::Arc;
    use tempfile::TempDir;

    fn open_index() -> (TempDir, BlockIndex) {
        let dir = TempDir::new().unwrap();
        let db = Arc::from(create_database(dir.path(), default_backend(), None).unwrap());
        let index = BlockIndex::new(db).unwrap();
        (dir, index)
    }

    #[test]
    fn two_branches_yield_two_tips() {
        let (_dir, index) = open_index();
        let genesis = [0u8; 32];
        let main_a = [1u8; 32];
        let fork_b = [2u8; 32];

        index
            .insert(&genesis, 0, &[0u8; 32], BlockIndexStatus::Valid)
            .unwrap();
        index
            .insert(&main_a, 1, &genesis, BlockIndexStatus::Valid)
            .unwrap();
        index
            .insert(&fork_b, 1, &genesis, BlockIndexStatus::Valid)
            .unwrap();

        let mut tips = index.chain_tips().unwrap();
        tips.sort_by_key(|(_, e)| e.height);
        assert_eq!(tips.len(), 2);
        assert!(tips.iter().any(|(h, _)| *h == main_a));
        assert!(tips.iter().any(|(h, _)| *h == fork_b));
        assert_eq!(index.branch_length(&main_a, &main_a).unwrap(), 0);
        assert_eq!(index.branch_length(&fork_b, &main_a).unwrap(), 1);
    }

    #[test]
    fn branch_length_walks_past_ten_thousand_blocks() {
        let (_dir, index) = open_index();
        let mut prev = [0u8; 32];
        index
            .insert(&prev, 0, &[0u8; 32], BlockIndexStatus::Valid)
            .unwrap();
        for height in 1..=10_002u64 {
            let mut hash = [0u8; 32];
            hash[..8].copy_from_slice(&height.to_le_bytes());
            index
                .insert(&hash, height, &prev, BlockIndexStatus::Valid)
                .unwrap();
            prev = hash;
        }
        let mut fork = [0u8; 32];
        fork[31] = 0xff;
        index
            .insert(&fork, 1, &[0u8; 32], BlockIndexStatus::Valid)
            .unwrap();
        assert_eq!(index.branch_length(&fork, &prev).unwrap(), 1);
    }

    #[test]
    fn sequence_id_monotonic_and_stable_on_refresh() {
        let (_dir, index) = open_index();
        let genesis = [0u8; 32];
        let main_a = [1u8; 32];
        let fork_b = [2u8; 32];

        index
            .insert(&genesis, 0, &[0u8; 32], BlockIndexStatus::Valid)
            .unwrap();
        index
            .insert(&main_a, 1, &genesis, BlockIndexStatus::Valid)
            .unwrap();
        index
            .insert(&fork_b, 1, &genesis, BlockIndexStatus::Valid)
            .unwrap();

        let seq_a = index.get(&main_a).unwrap().unwrap().sequence_id;
        let seq_b = index.get(&fork_b).unwrap().unwrap().sequence_id;
        assert!(seq_a < seq_b, "later connect gets higher sequence_id");

        index
            .insert(&main_a, 1, &genesis, BlockIndexStatus::Valid)
            .unwrap();
        assert_eq!(
            index.get(&main_a).unwrap().unwrap().sequence_id,
            seq_a,
            "refresh must not bump sequence_id"
        );
    }
}
