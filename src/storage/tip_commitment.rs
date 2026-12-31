//! Tip UTXO commitment built off the P2P path.

use crate::storage::Storage;
use anyhow::Result;
use blvm_protocol::utxo_commitments::data_structures::UtxoCommitment;
use blvm_protocol::utxo_commitments::merkle_tree::UtxoMerkleTree;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

struct TipTree {
    height: u64,
    hash: [u8; 32],
    tree: UtxoMerkleTree,
}

pub(crate) struct TipCommitmentCache {
    tree: Mutex<Option<TipTree>>,
    filling: AtomicBool,
}

impl TipCommitmentCache {
    pub(crate) fn new() -> Self {
        Self {
            tree: Mutex::new(None),
            filling: AtomicBool::new(false),
        }
    }
}

impl Storage {
    fn tip_tree_matches(&self, height: u64, hash: [u8; 32]) -> bool {
        self.tip_commitment_cache
            .tree
            .lock()
            .expect("tip commitment tree")
            .as_ref()
            .is_some_and(|state| state.height == height && state.hash == hash)
    }

    /// Stream the chain coins into a Merkle tree and persist the tip commitment.
    ///
    /// Callers on the P2P path must not invoke this. A concurrent fill waits
    /// for the in-flight rebuild instead of starting a second one.
    pub fn refresh_tip_utxo_commitment(&self) -> Result<Option<UtxoCommitment>> {
        let Some(store) = self.commitments() else {
            return Ok(None);
        };
        let Some(height) = self.chain().get_height()? else {
            return Ok(None);
        };
        let Some(hash) = self.chain().get_tip_hash()? else {
            return Ok(None);
        };
        if let Some(existing) = store.get_commitment(&hash)?
            && existing.block_height == height
            && existing.block_hash == hash
            && self.tip_tree_matches(height, hash)
        {
            return Ok(Some(existing));
        }
        loop {
            if self
                .tip_commitment_cache
                .filling
                .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
            if let Some(existing) = store.get_commitment(&hash)?
                && existing.block_height == height
                && existing.block_hash == hash
                && self.tip_tree_matches(height, hash)
            {
                return Ok(Some(existing));
            }
        }
        struct FillGuard<'a>(&'a AtomicBool);
        impl Drop for FillGuard<'_> {
            fn drop(&mut self) {
                self.0.store(false, Ordering::Release);
            }
        }
        let _guard = FillGuard(&self.tip_commitment_cache.filling);
        (|| {
            let mut tree =
                UtxoMerkleTree::new().map_err(|e| anyhow::anyhow!("tip commitment tree: {e:?}"))?;
            let mut count = 0u64;
            self.for_each_chain_coin(|outpoint, utxo| {
                tree.insert(outpoint, utxo)
                    .map_err(|e| anyhow::anyhow!("tip commitment insert: {e:?}"))?;
                count = count.saturating_add(1);
                Ok(())
            })?;
            self.remember_chain_coin_count(count)?;
            let commitment = tree.generate_commitment(hash, height);
            store.store_commitment(&hash, height, &commitment)?;
            *self
                .tip_commitment_cache
                .tree
                .lock()
                .expect("tip commitment tree") = Some(TipTree { height, hash, tree });
            Ok(Some(commitment))
        })()
    }

    /// Apply one connected block to the cached tip tree when it still names the parent.
    pub fn advance_tip_utxo_commitment(
        &self,
        parent_hash: &[u8; 32],
        block_hash: &[u8; 32],
        height: u64,
        undo: &blvm_consensus::reorganization::BlockUndoLog,
    ) -> Result<Option<UtxoCommitment>> {
        let Some(store) = self.commitments() else {
            return Ok(None);
        };
        let mut guard = self
            .tip_commitment_cache
            .tree
            .lock()
            .expect("tip commitment tree");
        let Some(state) = guard.as_mut() else {
            drop(guard);
            return self.refresh_tip_utxo_commitment();
        };
        if state.hash != *parent_hash {
            drop(guard);
            return self.refresh_tip_utxo_commitment();
        }
        let apply = (|| {
            for entry in undo.entries.iter().rev() {
                let prev_spendable = entry.previous_utxo.as_ref().filter(|prev| {
                    !crate::storage::ibd_engine::types::is_provably_unspendable(&prev.script_pubkey)
                });
                let new_spendable = entry.new_utxo.as_ref().filter(|new| {
                    !crate::storage::ibd_engine::types::is_provably_unspendable(&new.script_pubkey)
                });
                if let Some(prev) = prev_spendable {
                    state
                        .tree
                        .remove(&entry.outpoint, prev.as_ref())
                        .map_err(|e| anyhow::anyhow!("tip commitment remove: {e:?}"))?;
                }
                if let Some(new) = new_spendable {
                    state
                        .tree
                        .insert(entry.outpoint, new.as_ref().clone())
                        .map_err(|e| anyhow::anyhow!("tip commitment insert: {e:?}"))?;
                }
            }
            let commitment = state.tree.generate_commitment(*block_hash, height);
            store.store_commitment(block_hash, height, &commitment)?;
            state.height = height;
            state.hash = *block_hash;
            Ok(Some(commitment))
        })();
        if apply.is_err() {
            *guard = None;
            drop(guard);
            let _ = self.refresh_tip_utxo_commitment();
        }
        apply
    }

    /// Merkle proof from the cached tip tree. `None` when the tree is not ready
    /// or does not name the requested height and hash.
    pub fn tip_utxo_proof(
        &self,
        outpoint: &blvm_protocol::OutPoint,
        height: u64,
        block_hash: [u8; 32],
    ) -> Result<Option<(blvm_protocol::UTXO, Vec<u8>)>> {
        let guard = self
            .tip_commitment_cache
            .tree
            .lock()
            .expect("tip commitment tree");
        let Some(state) = guard.as_ref() else {
            return Ok(None);
        };
        if state.height != height || state.hash != block_hash {
            return Ok(None);
        }
        let Some(utxo) = self.read_chain_prevout(outpoint)? else {
            return Ok(None);
        };
        let proof = state
            .tree
            .generate_proof(outpoint)
            .map_err(|e| anyhow::anyhow!("tip commitment proof: {e:?}"))?;
        let bytes = UtxoMerkleTree::serialize_proof_for_wire(proof)
            .map_err(|e| anyhow::anyhow!("tip commitment proof wire: {e:?}"))?;
        Ok(Some((utxo, bytes)))
    }

    #[cfg(test)]
    pub(crate) fn clear_tip_tree_for_test(&self) {
        *self
            .tip_commitment_cache
            .tree
            .lock()
            .expect("tip commitment tree") = None;
    }
}

/// Spawn a background rebuild when the tip commitment is missing.
pub fn spawn_tip_commitment_refresh(storage: Arc<Storage>) {
    tokio::task::spawn_blocking(move || {
        if let Err(e) = storage.refresh_tip_utxo_commitment() {
            tracing::warn!("tip UTXO commitment refresh failed: {e}");
        }
    });
}

/// Apply the connected block to the cached tree, or rebuild when the parent is missing.
pub fn spawn_tip_commitment_advance(
    storage: Arc<Storage>,
    parent_hash: [u8; 32],
    block_hash: [u8; 32],
    height: u64,
) {
    tokio::task::spawn_blocking(move || {
        let result = match storage.blocks().get_undo_log(&block_hash) {
            Ok(Some(undo)) => {
                storage.advance_tip_utxo_commitment(&parent_hash, &block_hash, height, &undo)
            }
            _ => storage.refresh_tip_utxo_commitment(),
        };
        if let Err(e) = result {
            tracing::warn!("tip UTXO commitment advance failed: {e}");
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use blvm_protocol::opcodes::OP_1;
    use blvm_protocol::{OutPoint, UTXO};
    use std::sync::Arc;

    fn coin(value: i64, height: u64) -> UTXO {
        UTXO {
            value,
            script_pubkey: vec![OP_1].into(),
            height,
            is_coinbase: false,
        }
    }

    #[test]
    fn advance_applies_the_undo_log_to_the_cached_tree() {
        let dir = tempfile::tempdir().unwrap();
        let storage = Storage::new(dir.path()).unwrap();
        let genesis = blvm_protocol::BlockHeader {
            version: 1,
            prev_block_hash: [0u8; 32],
            merkle_root: [1u8; 32],
            timestamp: 1_700_000_000,
            bits: 0x207fffff,
            nonce: 1,
        };
        storage.chain().initialize(&genesis).unwrap();
        let parent = storage.chain().get_tip_hash().unwrap().unwrap();
        let first = OutPoint {
            hash: [1u8; 32],
            index: 0,
        };
        storage.utxos().add_utxo(&first, &coin(1, 0)).unwrap();
        storage.refresh_tip_utxo_commitment().unwrap();

        let second = OutPoint {
            hash: [2u8; 32],
            index: 0,
        };
        let created = coin(2, 1);
        storage.utxos().add_utxo(&second, &created).unwrap();
        let next = [9u8; 32];
        let undo = blvm_consensus::reorganization::BlockUndoLog {
            entries: vec![blvm_consensus::reorganization::UndoEntry {
                outpoint: second,
                previous_utxo: None,
                new_utxo: Some(Arc::new(created)),
            }],
        };
        storage
            .advance_tip_utxo_commitment(&parent, &next, 1, &undo)
            .unwrap();
        let stored = storage
            .commitments()
            .unwrap()
            .get_commitment(&next)
            .unwrap()
            .expect("advanced commitment");
        assert_eq!(stored.block_height, 1);
        assert_eq!(stored.utxo_count, 2);
        assert!(storage.tip_utxo_proof(&second, 1, next).unwrap().is_some());
        assert!(
            storage
                .tip_utxo_proof(&second, 0, parent)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn advance_skips_provably_unspendable_outputs() {
        let dir = tempfile::tempdir().unwrap();
        let storage = Storage::new(dir.path()).unwrap();
        let genesis = blvm_protocol::BlockHeader {
            version: 1,
            prev_block_hash: [0u8; 32],
            merkle_root: [1u8; 32],
            timestamp: 1_700_000_000,
            bits: 0x207fffff,
            nonce: 1,
        };
        storage.chain().initialize(&genesis).unwrap();
        let parent = storage.chain().get_tip_hash().unwrap().unwrap();
        let first = OutPoint {
            hash: [1u8; 32],
            index: 0,
        };
        storage.utxos().add_utxo(&first, &coin(1, 0)).unwrap();
        let refreshed = storage.refresh_tip_utxo_commitment().unwrap().unwrap();

        let op_return = OutPoint {
            hash: [3u8; 32],
            index: 0,
        };
        let burned = UTXO {
            value: 0,
            script_pubkey: vec![0x6a].into(),
            height: 1,
            is_coinbase: false,
        };
        let next = [9u8; 32];
        let undo = blvm_consensus::reorganization::BlockUndoLog {
            entries: vec![blvm_consensus::reorganization::UndoEntry {
                outpoint: op_return,
                previous_utxo: None,
                new_utxo: Some(Arc::new(burned)),
            }],
        };
        let advanced = storage
            .advance_tip_utxo_commitment(&parent, &next, 1, &undo)
            .unwrap()
            .expect("advanced commitment");
        assert_eq!(advanced.utxo_count, refreshed.utxo_count);
        assert!(
            storage
                .tip_utxo_proof(&op_return, 1, next)
                .unwrap()
                .is_none()
        );
        assert!(storage.tip_utxo_proof(&first, 1, next).unwrap().is_some());
    }
}
