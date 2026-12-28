//! Stream the chain coin set without materializing every row.

use crate::storage::Storage;
use crate::storage::database::Tree;
use crate::storage::disk_utxo::key_to_outpoint;
use crate::storage::utxo_value_codec::decode_utxo_with_codec;
use anyhow::Result;
use blvm_protocol::{OutPoint, UTXO};

/// Snapshot trees use 40-byte keys. The chain table also accepts 36-byte legacy keys.
pub(crate) fn coin_from_key(key: &[u8], snapshot_keys: bool) -> Option<OutPoint> {
    if key.len() == 40 {
        let mut arr = [0u8; 40];
        arr.copy_from_slice(key);
        return Some(key_to_outpoint(&arr));
    }
    if !snapshot_keys && key.len() == 36 {
        let mut hash = [0u8; 32];
        hash.copy_from_slice(&key[..32]);
        let index = u32::from_be_bytes(key[32..36].try_into().ok()?);
        return Some(OutPoint { hash, index });
    }
    None
}

impl Storage {
    /// Tree that currently holds the chain coins, and whether keys are snapshot-only.
    pub(crate) fn chain_coin_tree(&self) -> Result<(std::sync::Arc<dyn Tree>, bool)> {
        match self.open_engine_resume_snapshot()? {
            Some((_, tree)) => Ok((tree, true)),
            None => Ok((self.utxos().utxo_tree(), false)),
        }
    }

    fn coin_count_tip(&self) -> Result<Option<(u64, [u8; 32], bool)>> {
        let Some(height) = self.chain().get_height()? else {
            return Ok(None);
        };
        let Some(hash) = self.chain().get_tip_hash()? else {
            return Ok(None);
        };
        let snapshot = self.open_engine_resume_snapshot()?.is_some();
        Ok(Some((height, hash, snapshot)))
    }

    fn cached_coin_count(&self) -> Result<Option<u64>> {
        let Some((height, hash, snapshot)) = self.coin_count_tip()? else {
            return Ok(None);
        };
        let guard = self.coin_count.lock().expect("chain coin count");
        Ok(
            guard.and_then(|(cached_height, cached_hash, cached_snapshot, count)| {
                if cached_height == height && cached_hash == hash && cached_snapshot == snapshot {
                    Some(count)
                } else {
                    None
                }
            }),
        )
    }

    pub(crate) fn remember_chain_coin_count(&self, count: u64) -> Result<()> {
        if let Some((height, hash, snapshot)) = self.coin_count_tip()? {
            *self.coin_count.lock().expect("chain coin count") =
                Some((height, hash, snapshot, count));
        }
        Ok(())
    }

    pub(crate) fn cached_snapshot_coin_count(
        &self,
        height: u64,
        hash: [u8; 32],
    ) -> Result<Option<u64>> {
        let guard = self
            .snapshot_coin_count
            .lock()
            .expect("snapshot coin count");
        Ok(guard.and_then(|(cached_height, cached_hash, count)| {
            if cached_height == height && cached_hash == hash {
                Some(count)
            } else {
                None
            }
        }))
    }

    pub(crate) fn remember_snapshot_coin_count(
        &self,
        height: u64,
        hash: [u8; 32],
        count: u64,
    ) -> Result<()> {
        *self
            .snapshot_coin_count
            .lock()
            .expect("snapshot coin count") = Some((height, hash, count));
        Ok(())
    }

    /// Visit every chain coin in key order.
    pub(crate) fn for_each_chain_coin(
        &self,
        mut visit: impl FnMut(OutPoint, UTXO) -> Result<()>,
    ) -> Result<()> {
        let (tree, snapshot_keys) = self.chain_coin_tree()?;
        let codec = self.utxo_value_codec();
        for item in tree.iter() {
            let (key, bytes) = item?;
            let Some(outpoint) = coin_from_key(&key, snapshot_keys) else {
                continue;
            };
            let utxo = decode_utxo_with_codec(codec, &bytes)?;
            visit(outpoint, utxo)?;
        }
        Ok(())
    }

    /// Count chain coins. Non-outpoint rows are skipped.
    pub(crate) fn chain_coin_count(&self) -> Result<u64> {
        if let Some(count) = self.cached_coin_count()? {
            return Ok(count);
        }
        let (tree, snapshot_keys) = self.chain_coin_tree()?;
        let mut count = 0u64;
        for item in tree.iter() {
            let (key, _) = item?;
            if coin_from_key(&key, snapshot_keys).is_some() {
                count = count.saturating_add(1);
            }
        }
        self.remember_chain_coin_count(count)?;
        Ok(count)
    }

    /// Count, money total, MuHash, and unique unspent-tx count of the chain coins.
    pub(crate) fn chain_txout_figures(&self) -> Result<(u64, u128, [u8; 32], u64)> {
        use blvm_muhash::{MuHash3072, serialize_coin_for_muhash};

        let max = blvm_protocol::constants::MAX_MONEY;
        let mut muhash = MuHash3072::new();
        let mut txouts = 0u64;
        let mut total = 0u128;
        let mut transactions = 0u64;
        let mut last_txid: Option<[u8; 32]> = None;
        self.for_each_chain_coin(|outpoint, utxo| {
            if !(0..=max).contains(&utxo.value) {
                anyhow::bail!("UTXO value {} is outside the money range", utxo.value);
            }
            txouts = txouts.saturating_add(1);
            total = total.saturating_add(utxo.value as u128);
            if last_txid != Some(outpoint.hash) {
                transactions = transactions.saturating_add(1);
                last_txid = Some(outpoint.hash);
            }
            let serialized = serialize_coin_for_muhash(
                &outpoint.hash,
                outpoint.index,
                utxo.height.min(u32::MAX as u64) as u32,
                utxo.is_coinbase,
                utxo.value,
                utxo.script_pubkey.as_ref(),
            );
            muhash.insert_mut(&serialized);
            Ok(())
        })?;
        self.remember_chain_coin_count(txouts)?;
        Ok((txouts, total, muhash.finalize(), transactions))
    }

    /// One ordered chunk of chain coins, plus the coin count used for `chunk_count`.
    pub(crate) fn chain_coin_chunk(
        &self,
        chunk_index: u32,
        chunk_size: u32,
    ) -> Result<(u64, Vec<blvm_protocol::UtxoCoinWire>)> {
        let start = (chunk_index as u64).saturating_mul(chunk_size as u64);
        let take = chunk_size as u64;
        let cached = self.cached_coin_count()?;
        let (tree, snapshot_keys) = self.chain_coin_tree()?;
        let codec = self.utxo_value_codec();
        let mut count = 0u64;
        let mut coins = Vec::new();
        for item in tree.iter() {
            let (key, bytes) = item?;
            let Some(outpoint) = coin_from_key(&key, snapshot_keys) else {
                continue;
            };
            if count >= start && (count - start) < take {
                let utxo = decode_utxo_with_codec(codec, &bytes)?;
                let coin_height = u32::try_from(utxo.height)
                    .map_err(|_| anyhow::anyhow!("coin height does not fit a Core coin"))?;
                coins.push(blvm_protocol::UtxoCoinWire {
                    txid: outpoint.hash,
                    vout: outpoint.index,
                    height: coin_height,
                    coinbase: utxo.is_coinbase,
                    amount: utxo.value,
                    script: utxo.script_pubkey.as_ref().to_vec(),
                });
            }
            count = count.saturating_add(1);
            if cached.is_some() && count >= start.saturating_add(take) {
                break;
            }
        }
        let count = if let Some(cached) = cached {
            cached
        } else {
            self.remember_chain_coin_count(count)?;
            count
        };
        Ok((count, coins))
    }

    /// Persist gettxoutsetinfo figures for the current tip from a streamed scan.
    pub(crate) fn persist_chain_utxo_stats(&self) -> Result<()> {
        let Some(height) = self.chain().get_height()? else {
            return Ok(());
        };
        let Some(hash) = self.chain().get_tip_hash()? else {
            return Ok(());
        };
        let snapshot_is_chain = self.open_engine_resume_snapshot()?.is_some();
        let (txouts, total_amount, muhash, transactions) = self.chain_txout_figures()?;
        let stats = crate::storage::chainstate::UTXOStats {
            height,
            txouts,
            total_amount,
            muhash,
            transactions,
        };
        self.chain().store_utxo_stats(&hash, &stats)?;
        self.chain()
            .set_utxo_stats_from_snapshot(&hash, snapshot_is_chain)?;
        Ok(())
    }

    /// Height of one unspent output of `txid`, if any remain.
    pub(crate) fn unspent_height_for_txid(&self, txid: &[u8; 32]) -> Result<Option<u64>> {
        let (tree, snapshot_keys) = self.chain_coin_tree()?;
        let codec = self.utxo_value_codec();
        let mut end = [0xffu8; 40];
        end[..32].copy_from_slice(txid);
        for item in tree.range(txid, &end) {
            let (key, bytes) = item?;
            let Some(outpoint) = coin_from_key(&key, snapshot_keys) else {
                continue;
            };
            if outpoint.hash != *txid {
                continue;
            }
            let utxo = decode_utxo_with_codec(codec, &bytes)?;
            return Ok(Some(utxo.height));
        }
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::Storage;
    use blvm_protocol::opcodes::OP_1;

    fn store_genesis(storage: &Storage) -> [u8; 32] {
        let header = blvm_protocol::BlockHeader {
            version: 1,
            prev_block_hash: [0u8; 32],
            merkle_root: [1u8; 32],
            timestamp: 1_700_000_000,
            bits: 0x207fffff,
            nonce: 1,
        };
        storage.chain().initialize(&header).unwrap();
        storage.chain().get_tip_hash().unwrap().unwrap()
    }

    fn insert_legacy_coin(storage: &Storage, hash: [u8; 32], index: u32, height: u64) {
        let utxo = UTXO {
            value: 7,
            script_pubkey: vec![OP_1].into(),
            height,
            is_coinbase: false,
        };
        let bytes = crate::storage::utxo_value_codec::encode_utxo_with_codec(
            storage.utxo_value_codec(),
            &utxo,
        )
        .unwrap();
        let mut key = [0u8; 36];
        key[..32].copy_from_slice(&hash);
        key[32..].copy_from_slice(&index.to_be_bytes());
        storage
            .open_tree("utxos")
            .unwrap()
            .insert(&key, &bytes)
            .unwrap();
    }

    #[test]
    fn legacy_36_byte_keys_decode_on_the_chain_table() {
        let key = {
            let mut key = [0u8; 36];
            key[..32].copy_from_slice(&[9u8; 32]);
            key[32..].copy_from_slice(&7u32.to_be_bytes());
            key
        };
        let outpoint = coin_from_key(&key, false).expect("legacy key");
        assert_eq!(outpoint.hash, [9u8; 32]);
        assert_eq!(outpoint.index, 7);
        assert!(coin_from_key(&key, true).is_none());
    }

    #[test]
    fn chain_chunk_and_unspent_height_read_a_legacy_36_byte_coin() {
        let dir = tempfile::tempdir().unwrap();
        let storage = Storage::new(dir.path()).unwrap();
        store_genesis(&storage);
        insert_legacy_coin(&storage, [4u8; 32], 1, 3);
        crate::storage::utxostore::reset_get_all_utxos_calls();
        let (count, coins) = storage.chain_coin_chunk(0, 1024).unwrap();
        assert_eq!(count, 1);
        assert_eq!(coins.len(), 1);
        assert_eq!(coins[0].txid, [4u8; 32]);
        assert_eq!(coins[0].vout, 1);
        assert_eq!(coins[0].height, 3);
        assert_eq!(
            storage.unspent_height_for_txid(&[4u8; 32]).unwrap(),
            Some(3)
        );
        assert_eq!(crate::storage::utxostore::get_all_utxos_calls(), 0);
    }

    #[test]
    fn default_storage_opens_the_commitment_store() {
        let dir = tempfile::tempdir().unwrap();
        let storage = Storage::new(dir.path()).unwrap();
        assert!(storage.commitments().is_some());
    }
}
