//! Stream the chain coin set without materializing every row.

use crate::storage::Storage;
use crate::storage::database::Tree;
use crate::storage::disk_utxo::key_to_outpoint;
use crate::storage::utxo_value_codec::decode_utxo_with_codec;
use anyhow::Result;
use blvm_protocol::{OutPoint, UTXO};

/// Coins between skip keys. Matches the largest honest chunk length.
pub(crate) const COIN_SKIP_STRIDE: u64 = 1024;

/// Tip-bound keys for every [`COIN_SKIP_STRIDE`] coins, in table order.
#[derive(Clone)]
pub(crate) struct CoinSkipIndex {
    pub height: u64,
    pub hash: [u8; 32],
    pub snapshot: bool,
    pub epoch: u64,
    pub count: u64,
    pub keys: Vec<Vec<u8>>,
}

const COIN_SKIP_EPOCH_KEY: &[u8] = b"epoch";

/// Advance the coin-table epoch and drop any skip index built for the previous coins.
pub(crate) fn bump_coin_skip_epoch(
    db: &dyn crate::storage::database::Database,
    epoch: &std::sync::atomic::AtomicU64,
) {
    let next = epoch.fetch_add(1, std::sync::atomic::Ordering::AcqRel) + 1;
    if let Ok(tree) = db.open_tree("coin_skip_index") {
        let _ = tree.insert(COIN_SKIP_EPOCH_KEY, &next.to_le_bytes());
        let _ = tree.remove(b"chain");
        let _ = tree.remove(b"snapshot");
    }
}

pub(crate) fn load_coin_skip_epoch(db: &dyn crate::storage::database::Database) -> u64 {
    db.open_tree("coin_skip_index")
        .ok()
        .and_then(|tree| tree.get(COIN_SKIP_EPOCH_KEY).ok().flatten())
        .and_then(|bytes| bytes.as_slice().try_into().ok())
        .map(u64::from_le_bytes)
        .unwrap_or(0)
}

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
        {
            let guard = self.coin_count.lock().expect("chain coin count");
            let epoch = self
                .coin_skip_epoch
                .load(std::sync::atomic::Ordering::Acquire);
            if let Some(count) = guard.and_then(
                |(cached_height, cached_hash, cached_snapshot, cached_epoch, count)| {
                    if cached_height == height
                        && cached_hash == hash
                        && cached_snapshot == snapshot
                        && cached_epoch == epoch
                    {
                        Some(count)
                    } else {
                        None
                    }
                },
            ) {
                return Ok(Some(count));
            }
        }
        if let Some(index) = self.load_skip_index(b"chain")?
            && index.height == height
            && index.hash == hash
            && index.snapshot == snapshot
            && index.epoch
                == self
                    .coin_skip_epoch
                    .load(std::sync::atomic::Ordering::Acquire)
        {
            self.remember_chain_coin_count(index.count)?;
            return Ok(Some(index.count));
        }
        Ok(None)
    }

    pub(crate) fn remember_chain_coin_count(&self, count: u64) -> Result<()> {
        if let Some((height, hash, snapshot)) = self.coin_count_tip()? {
            *self.coin_count.lock().expect("chain coin count") = Some((
                height,
                hash,
                snapshot,
                self.coin_skip_epoch
                    .load(std::sync::atomic::Ordering::Acquire),
                count,
            ));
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
        let epoch = self
            .coin_skip_epoch
            .load(std::sync::atomic::Ordering::Acquire);
        Ok(
            guard.and_then(|(cached_height, cached_hash, cached_epoch, count)| {
                if cached_height == height && cached_hash == hash && cached_epoch == epoch {
                    Some(count)
                } else {
                    None
                }
            }),
        )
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
            .expect("snapshot coin count") = Some((
            height,
            hash,
            self.coin_skip_epoch
                .load(std::sync::atomic::Ordering::Acquire),
            count,
        ));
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
        if self.coin_count_tip()?.is_some() {
            let (txouts, total, muhash, transactions, _) = self.chain_txout_figures_and_skip()?;
            return Ok((txouts, total, muhash, transactions));
        }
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

    fn chain_txout_figures_and_skip(&self) -> Result<(u64, u128, [u8; 32], u64, CoinSkipIndex)> {
        use blvm_muhash::{MuHash3072, serialize_coin_for_muhash};

        let Some((height, hash, snapshot)) = self.coin_count_tip()? else {
            anyhow::bail!("no chain tip for UTXO stats");
        };
        let epoch = self
            .coin_skip_epoch
            .load(std::sync::atomic::Ordering::Acquire);
        let (tree, snapshot_keys) = self.chain_coin_tree()?;
        let codec = self.utxo_value_codec();
        let max = blvm_protocol::constants::MAX_MONEY;
        let mut muhash = MuHash3072::new();
        let mut txouts = 0u64;
        let mut total = 0u128;
        let mut transactions = 0u64;
        let mut last_txid: Option<[u8; 32]> = None;
        let mut keys = Vec::new();
        for item in tree.iter() {
            let (key, bytes) = item?;
            let Some(outpoint) = coin_from_key(&key, snapshot_keys) else {
                continue;
            };
            if txouts.is_multiple_of(COIN_SKIP_STRIDE) {
                keys.push(key);
            }
            let utxo = decode_utxo_with_codec(codec, &bytes)?;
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
        }
        self.remember_chain_coin_count(txouts)?;
        Ok((
            txouts,
            total,
            muhash.finalize(),
            transactions,
            CoinSkipIndex {
                height,
                hash,
                snapshot,
                epoch,
                count: txouts,
                keys,
            },
        ))
    }

    fn build_skip_index(
        tree: &dyn crate::storage::database::Tree,
        snapshot_keys: bool,
        height: u64,
        hash: [u8; 32],
        snapshot: bool,
        epoch: u64,
    ) -> Result<CoinSkipIndex> {
        let mut keys = Vec::new();
        let mut count = 0u64;
        for item in tree.iter() {
            let (key, _) = item?;
            if coin_from_key(&key, snapshot_keys).is_none() {
                continue;
            }
            if count.is_multiple_of(COIN_SKIP_STRIDE) {
                keys.push(key);
            }
            count = count.saturating_add(1);
        }
        Ok(CoinSkipIndex {
            height,
            hash,
            snapshot,
            epoch,
            count,
            keys,
        })
    }

    fn skip_index_matches(
        index: &CoinSkipIndex,
        height: u64,
        hash: [u8; 32],
        snapshot: bool,
        epoch: u64,
    ) -> bool {
        index.height == height
            && index.hash == hash
            && index.snapshot == snapshot
            && index.epoch == epoch
    }

    fn encode_skip_index(index: &CoinSkipIndex) -> Result<Vec<u8>> {
        let mut out = Vec::new();
        out.push(2);
        out.extend_from_slice(&index.height.to_le_bytes());
        out.extend_from_slice(&index.hash);
        out.push(u8::from(index.snapshot));
        out.extend_from_slice(&index.epoch.to_le_bytes());
        out.extend_from_slice(&index.count.to_le_bytes());
        let nkeys = u32::try_from(index.keys.len())
            .map_err(|_| anyhow::anyhow!("UTXO skip index has too many keys"))?;
        out.extend_from_slice(&nkeys.to_le_bytes());
        for key in &index.keys {
            let len = u16::try_from(key.len())
                .map_err(|_| anyhow::anyhow!("UTXO skip key is too long"))?;
            out.extend_from_slice(&len.to_le_bytes());
            out.extend_from_slice(key);
        }
        Ok(out)
    }

    fn decode_skip_index(bytes: &[u8]) -> Option<CoinSkipIndex> {
        if bytes.len() < 62 || bytes[0] != 2 {
            return None;
        }
        let height = u64::from_le_bytes(bytes[1..9].try_into().ok()?);
        let mut hash = [0u8; 32];
        hash.copy_from_slice(&bytes[9..41]);
        let snapshot = match bytes[41] {
            0 => false,
            1 => true,
            _ => return None,
        };
        let epoch = u64::from_le_bytes(bytes[42..50].try_into().ok()?);
        let count = u64::from_le_bytes(bytes[50..58].try_into().ok()?);
        let nkeys = u32::from_le_bytes(bytes[58..62].try_into().ok()?) as usize;
        let mut offset = 62usize;
        let mut keys = Vec::with_capacity(nkeys);
        for _ in 0..nkeys {
            let len_end = offset.checked_add(2)?;
            let len = u16::from_le_bytes(bytes.get(offset..len_end)?.try_into().ok()?) as usize;
            offset = len_end;
            let key_end = offset.checked_add(len)?;
            let key = bytes.get(offset..key_end)?.to_vec();
            if key.is_empty() || key.len() > 64 {
                return None;
            }
            keys.push(key);
            offset = key_end;
        }
        if offset != bytes.len() {
            return None;
        }
        Some(CoinSkipIndex {
            height,
            hash,
            snapshot,
            epoch,
            count,
            keys,
        })
    }

    fn load_skip_index(&self, name: &[u8]) -> Result<Option<CoinSkipIndex>> {
        let tree = self.open_tree("coin_skip_index")?;
        let Some(bytes) = tree.get(name)? else {
            return Ok(None);
        };
        Ok(Self::decode_skip_index(&bytes))
    }

    fn store_skip_index(&self, name: &[u8], index: &CoinSkipIndex) -> Result<()> {
        let tree = self.open_tree("coin_skip_index")?;
        tree.insert(name, &Self::encode_skip_index(index)?)
    }

    fn chain_skip_index(&self) -> Result<std::sync::Arc<CoinSkipIndex>> {
        let Some((height, hash, snapshot)) = self.coin_count_tip()? else {
            anyhow::bail!("no chain tip for the UTXO skip index");
        };
        {
            let guard = self.coin_skip.lock().expect("chain coin skip");
            if let Some(index) = guard.as_ref()
                && Self::skip_index_matches(
                    index,
                    height,
                    hash,
                    snapshot,
                    self.coin_skip_epoch
                        .load(std::sync::atomic::Ordering::Acquire),
                )
            {
                return Ok(std::sync::Arc::clone(index));
            }
        }
        let _fill = self.coin_skip_fill.lock().expect("chain coin skip fill");
        let Some((height, hash, snapshot)) = self.coin_count_tip()? else {
            anyhow::bail!("no chain tip for the UTXO skip index");
        };
        {
            let guard = self.coin_skip.lock().expect("chain coin skip");
            if let Some(index) = guard.as_ref()
                && Self::skip_index_matches(
                    index,
                    height,
                    hash,
                    snapshot,
                    self.coin_skip_epoch
                        .load(std::sync::atomic::Ordering::Acquire),
                )
            {
                return Ok(std::sync::Arc::clone(index));
            }
        }
        if let Some(index) = self.load_skip_index(b"chain")?
            && Self::skip_index_matches(
                &index,
                height,
                hash,
                snapshot,
                self.coin_skip_epoch
                    .load(std::sync::atomic::Ordering::Acquire),
            )
        {
            let index = std::sync::Arc::new(index);
            self.remember_chain_coin_count(index.count)?;
            *self.coin_skip.lock().expect("chain coin skip") = Some(std::sync::Arc::clone(&index));
            return Ok(index);
        }
        let (tree, snapshot_keys) = self.chain_coin_tree()?;
        let epoch = self
            .coin_skip_epoch
            .load(std::sync::atomic::Ordering::Acquire);
        let built =
            Self::build_skip_index(tree.as_ref(), snapshot_keys, height, hash, snapshot, epoch)?;
        let Some((now_height, now_hash, now_snapshot)) = self.coin_count_tip()? else {
            anyhow::bail!("no chain tip for the UTXO skip index");
        };
        if !Self::skip_index_matches(
            &built,
            now_height,
            now_hash,
            now_snapshot,
            self.coin_skip_epoch
                .load(std::sync::atomic::Ordering::Acquire),
        ) {
            anyhow::bail!("chain tip changed while the UTXO skip index was built");
        }
        self.store_skip_index(b"chain", &built)?;
        let index = std::sync::Arc::new(built);
        self.remember_chain_coin_count(index.count)?;
        *self.coin_skip.lock().expect("chain coin skip") = Some(std::sync::Arc::clone(&index));
        Ok(index)
    }

    /// Rebuild the chain skip index off the request path when the tip has one.
    pub(crate) fn rebuild_chain_skip_index(&self) -> Result<()> {
        if self.coin_count_tip()?.is_none() {
            return Ok(());
        }
        let _ = self.chain_skip_index()?;
        Ok(())
    }

    fn coins_from_skip(
        &self,
        tree: &dyn crate::storage::database::Tree,
        snapshot_keys: bool,
        index: &CoinSkipIndex,
        start: u64,
        take: u64,
    ) -> Result<Vec<blvm_protocol::UtxoCoinWire>> {
        if take == 0 || start >= index.count {
            return Ok(Vec::new());
        }
        let slot = (start / COIN_SKIP_STRIDE) as usize;
        let Some(seek) = index.keys.get(slot) else {
            return Ok(Vec::new());
        };
        let skip = start % COIN_SKIP_STRIDE;
        let codec = self.utxo_value_codec();
        let max_key = [0xffu8; 64];
        let mut cursor = seek.clone();
        let mut seen = 0u64;
        let mut coins = Vec::new();
        let mut first_batch = true;
        while (coins.len() as u64) < take {
            let keys = tree.range_keys_limit(&cursor, &max_key, 256)?;
            if keys.is_empty() {
                break;
            }
            let mut advanced = false;
            for key in &keys {
                if !first_batch && key.as_slice() == cursor.as_slice() {
                    continue;
                }
                advanced = true;
                let Some(outpoint) = coin_from_key(key, snapshot_keys) else {
                    continue;
                };
                if seen < skip {
                    seen = seen.saturating_add(1);
                    continue;
                }
                let Some(bytes) = tree.get(key)? else {
                    anyhow::bail!("coin key disappeared while serving a UTXO chunk");
                };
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
                seen = seen.saturating_add(1);
                if coins.len() as u64 >= take {
                    break;
                }
            }
            let Some(last) = keys.last() else {
                break;
            };
            if !advanced && keys.len() == 1 {
                break;
            }
            cursor = last.clone();
            cursor.push(0);
            first_batch = false;
        }
        Ok(coins)
    }

    /// One ordered chunk of chain coins, plus the coin count used for `chunk_count`.
    pub(crate) fn chain_coin_chunk(
        &self,
        chunk_index: u32,
        chunk_size: u32,
    ) -> Result<(u64, Vec<blvm_protocol::UtxoCoinWire>)> {
        let start = (chunk_index as u64).saturating_mul(chunk_size as u64);
        let take = chunk_size as u64;
        let index = self.chain_skip_index()?;
        if start >= index.count {
            return Ok((index.count, Vec::new()));
        }
        let (tree, snapshot_keys) = self.chain_coin_tree()?;
        let coins = self.coins_from_skip(tree.as_ref(), snapshot_keys, &index, start, take)?;
        Ok((index.count, coins))
    }

    /// One ordered chunk of an accepted snapshot tree.
    pub(crate) fn snapshot_coin_chunk(
        &self,
        height: u64,
        hash: [u8; 32],
        chunk_index: u32,
        chunk_size: u32,
    ) -> Result<(u64, Vec<blvm_protocol::UtxoCoinWire>)> {
        let start = (chunk_index as u64).saturating_mul(chunk_size as u64);
        let take = chunk_size as u64;
        let index = {
            let guard = self.snapshot_coin_skip.lock().expect("snapshot coin skip");
            guard.as_ref().and_then(|index| {
                (index.height == height
                    && index.hash == hash
                    && index.epoch
                        == self
                            .coin_skip_epoch
                            .load(std::sync::atomic::Ordering::Acquire))
                .then(|| std::sync::Arc::clone(index))
            })
        };
        let index = if let Some(index) = index {
            index
        } else {
            let _fill = self.coin_skip_fill.lock().expect("snapshot coin skip fill");
            let cached = {
                let guard = self.snapshot_coin_skip.lock().expect("snapshot coin skip");
                guard.as_ref().and_then(|index| {
                    (index.height == height
                        && index.hash == hash
                        && index.epoch
                            == self
                                .coin_skip_epoch
                                .load(std::sync::atomic::Ordering::Acquire))
                    .then(|| std::sync::Arc::clone(index))
                })
            };
            if let Some(index) = cached {
                index
            } else if let Some(loaded) = self.load_skip_index(b"snapshot")?
                && loaded.height == height
                && loaded.hash == hash
                && loaded.epoch
                    == self
                        .coin_skip_epoch
                        .load(std::sync::atomic::Ordering::Acquire)
            {
                let built = std::sync::Arc::new(loaded);
                self.remember_snapshot_coin_count(height, hash, built.count)?;
                *self.snapshot_coin_skip.lock().expect("snapshot coin skip") =
                    Some(std::sync::Arc::clone(&built));
                built
            } else {
                let tree = self.open_tree(crate::node::sync::COMMITMENT_SNAPSHOT_TREE)?;
                let epoch = self
                    .coin_skip_epoch
                    .load(std::sync::atomic::Ordering::Acquire);
                let built = Self::build_skip_index(tree.as_ref(), true, height, hash, true, epoch)?;
                if self
                    .coin_skip_epoch
                    .load(std::sync::atomic::Ordering::Acquire)
                    != epoch
                {
                    anyhow::bail!("snapshot coins changed while the UTXO skip index was built");
                }
                self.store_skip_index(b"snapshot", &built)?;
                let built = std::sync::Arc::new(built);
                self.remember_snapshot_coin_count(height, hash, built.count)?;
                *self.snapshot_coin_skip.lock().expect("snapshot coin skip") =
                    Some(std::sync::Arc::clone(&built));
                built
            }
        };
        if index.count == 0 {
            anyhow::bail!("snapshot UTXO set is empty");
        }
        if start >= index.count {
            return Ok((index.count, Vec::new()));
        }
        let tree = self.open_tree(crate::node::sync::COMMITMENT_SNAPSHOT_TREE)?;
        let coins = self.coins_from_skip(tree.as_ref(), true, &index, start, take)?;
        Ok((index.count, coins))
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
        let (txouts, total_amount, muhash, transactions, skip) =
            self.chain_txout_figures_and_skip()?;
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
        if skip.height == height
            && skip.hash == hash
            && skip.epoch
                == self
                    .coin_skip_epoch
                    .load(std::sync::atomic::Ordering::Acquire)
        {
            self.store_skip_index(b"chain", &skip)?;
            *self.coin_skip.lock().expect("chain coin skip") = Some(std::sync::Arc::new(skip));
        }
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

/// Load or rebuild the chain skip index off the P2P loop.
pub(crate) fn spawn_coin_skip_rebuild(storage: std::sync::Arc<Storage>) {
    std::thread::Builder::new()
        .name("coin-skip".into())
        .spawn(move || {
            if let Err(e) = storage.rebuild_chain_skip_index() {
                tracing::warn!("UTXO skip index rebuild failed: {e}");
            }
        })
        .ok();
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::Storage;
    use blvm_protocol::OutPoint;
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
    fn chunk_past_the_end_returns_the_count_without_coins() {
        let dir = tempfile::tempdir().unwrap();
        let storage = Storage::new(dir.path()).unwrap();
        store_genesis(&storage);
        insert_legacy_coin(&storage, [1u8; 32], 0, 1);
        insert_legacy_coin(&storage, [2u8; 32], 0, 1);
        insert_legacy_coin(&storage, [3u8; 32], 0, 1);
        let (count, coins) = storage.chain_coin_chunk(2, 1).unwrap();
        assert_eq!(count, 3);
        assert_eq!(coins.len(), 1);
        assert_eq!(coins[0].txid, [3u8; 32]);
        let (count, coins) = storage.chain_coin_chunk(3, 1).unwrap();
        assert_eq!(count, 3);
        assert!(coins.is_empty());
    }

    #[test]
    fn chunk_seek_crosses_skip_stride_and_survives_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let storage = Storage::new(dir.path()).unwrap();
        store_genesis(&storage);
        for i in 0..2500u32 {
            let mut hash = [0u8; 32];
            hash[..4].copy_from_slice(&i.to_be_bytes());
            insert_legacy_coin(&storage, hash, 0, 1);
        }
        let mut ordered = Vec::new();
        storage
            .for_each_chain_coin(|outpoint, _| {
                ordered.push(outpoint.hash);
                Ok(())
            })
            .unwrap();
        assert_eq!(ordered.len(), 2500);
        let (count, coins) = storage.chain_coin_chunk(15, 100).unwrap();
        assert_eq!(count, 2500);
        assert_eq!(coins.len(), 100);
        assert_eq!(coins[0].txid, ordered[1500]);
        assert_eq!(coins[99].txid, ordered[1599]);
        let (count, coins) = storage.chain_coin_chunk(2, 1024).unwrap();
        assert_eq!(count, 2500);
        assert_eq!(coins.len(), 452);
        assert_eq!(coins[0].txid, ordered[2048]);
        drop(storage);

        let reopened = Storage::new(dir.path()).unwrap();
        let (count, coins) = reopened.chain_coin_chunk(15, 100).unwrap();
        assert_eq!(count, 2500);
        assert_eq!(coins.len(), 100);
        assert_eq!(coins[0].txid, ordered[1500]);
        assert!(
            reopened
                .open_tree("coin_skip_index")
                .unwrap()
                .get(b"chain")
                .unwrap()
                .is_some()
        );
    }

    #[test]
    fn chunk_count_follows_a_coin_inserted_before_the_tip_moves() {
        let dir = tempfile::tempdir().unwrap();
        let storage = Storage::new(dir.path()).unwrap();
        store_genesis(&storage);
        insert_legacy_coin(&storage, [2u8; 32], 0, 1);
        insert_legacy_coin(&storage, [3u8; 32], 0, 1);
        insert_legacy_coin(&storage, [4u8; 32], 0, 1);
        let (count, coins) = storage.chain_coin_chunk(0, 1024).unwrap();
        assert_eq!(count, 3);
        assert_eq!(coins.len(), 3);
        assert_eq!(coins[0].txid, [2u8; 32]);

        let earlier = OutPoint {
            hash: [1u8; 32],
            index: 0,
        };
        storage
            .utxos()
            .add_utxo(
                &earlier,
                &UTXO {
                    value: 7,
                    script_pubkey: vec![OP_1].into(),
                    height: 1,
                    is_coinbase: false,
                },
            )
            .unwrap();
        let tip = storage.chain().get_tip_hash().unwrap().unwrap();
        assert_eq!(storage.chain().get_height().unwrap(), Some(0));
        let (count, coins) = storage.chain_coin_chunk(0, 1024).unwrap();
        assert_eq!(count, 4);
        assert_eq!(coins.len(), 4);
        assert_eq!(coins[0].txid, [1u8; 32]);
        assert_eq!(storage.chain().get_tip_hash().unwrap().unwrap(), tip);
    }

    #[test]
    fn default_storage_opens_the_commitment_store() {
        let dir = tempfile::tempdir().unwrap();
        let storage = Storage::new(dir.path()).unwrap();
        assert!(storage.commitments().is_some());
    }
}
