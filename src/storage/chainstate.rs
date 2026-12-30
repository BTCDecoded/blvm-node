//! Chain state storage implementation
//!
//! Stores chain metadata including tip, height, and chain parameters.

use crate::storage::block_index::{BlockIndex, BlockIndexStatus};
use crate::storage::database::{Database, Tree};
use anyhow::Result;
use blvm_muhash::MUHASH_RUNNING_STATE_BYTES;
use blvm_protocol::types::Network;
use blvm_protocol::{BlockHeader, Hash};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::sync::Arc;

/// Sum of UTXO values. A value outside the money range is an error.
pub(crate) fn utxo_money_total(values: impl IntoIterator<Item = i64>) -> Result<u128> {
    let max = blvm_protocol::constants::MAX_MONEY;
    let mut total = 0u128;
    for value in values {
        if !(0..=max).contains(&value) {
            anyhow::bail!("UTXO value {value} is outside the money range");
        }
        total = total.saturating_add(value as u128);
    }
    Ok(total)
}

/// UTXO set statistics (cached for fast RPC lookups)
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UTXOStats {
    pub height: u64,
    pub txouts: u64,
    pub total_amount: u128, // Total in satoshis
    /// MuHash3072 of UTXO set (Core gettxoutsetinfo muhash)
    pub muhash: [u8; 32],
    pub transactions: u64,
}

/// Chain state information
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChainInfo {
    pub tip_hash: Hash,
    pub tip_header: BlockHeader,
    pub height: u64,
    pub total_work: u64,
    pub chain_params: ChainParams,
}

/// Chain parameters
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChainParams {
    pub network: String,
    pub genesis_hash: Hash,
    pub max_target: u64,
    pub subsidy_halving_interval: u64,
}

impl Default for ChainParams {
    fn default() -> Self {
        Self {
            network: "mainnet".to_string(),
            genesis_hash: Hash::default(),
            max_target: 0x00000000ffff0000u64,
            subsidy_halving_interval: blvm_protocol::constants::HALVING_INTERVAL,
        }
    }
}

/// A stored chain that belongs to another network. `None` means this datadir
/// may be opened. A zero genesis hash falls back to the stored network name.
pub fn datadir_network_conflict(
    info: &ChainInfo,
    running_name: &str,
    running_genesis: &Hash,
) -> Option<String> {
    let stored_genesis = info.chain_params.genesis_hash;
    let stored_name = info.chain_params.network.as_str();
    if stored_genesis != Hash::default() && stored_genesis != *running_genesis {
        return Some(format!(
            "datadir genesis {} ({stored_name}) does not match {running_name} genesis {}",
            crate::storage::hashing::hash_to_rpc_hex(&stored_genesis),
            crate::storage::hashing::hash_to_rpc_hex(running_genesis),
        ));
    }
    if stored_genesis == Hash::default()
        && !stored_name.is_empty()
        && stored_name != running_name
        && !matches!(
            (stored_name, running_name),
            ("BitcoinV1", "mainnet") | ("mainnet", "BitcoinV1")
        )
    {
        return Some(format!(
            "datadir network {stored_name} does not match running network {running_name}"
        ));
    }
    None
}

/// Stored `chain_params.network` string to the consensus network enum.
/// Unknown names are mainnet, matching a missing chain info record.
pub fn consensus_network_from_stored_name(name: &str) -> Network {
    match name {
        "testnet" | "testnet3" => Network::Testnet,
        "testnet4" => Network::Testnet4,
        "regtest" => Network::Regtest,
        "signet" => Network::Signet,
        _ => Network::Mainnet,
    }
}

/// Chain state storage manager
pub struct ChainState {
    #[allow(dead_code)]
    db: Arc<dyn Database>,
    chain_info: Arc<dyn Tree>,
    work_cache: Arc<dyn Tree>, // work per block (individual block work)
    chainwork_cache: Arc<dyn Tree>, // cumulative chainwork per block (for fast RPC lookups)
    utxo_stats_cache: Arc<dyn Tree>, // UTXO set statistics per block (for fast gettxoutsetinfo)
    network_hashrate_cache: Arc<dyn Tree>, // Network hashrate cache (for fast getmininginfo)
    invalid_blocks: Arc<dyn Tree>,
    chain_tips: Arc<dyn Tree>,
    block_index: BlockIndex,
}

impl ChainState {
    /// Create a new chain state store
    pub fn new(db: Arc<dyn Database>) -> Result<Self> {
        let chain_info = Arc::from(db.open_tree("chain_info")?);
        let work_cache = Arc::from(db.open_tree("work_cache")?);
        let chainwork_cache = Arc::from(db.open_tree("chainwork_cache")?);
        let utxo_stats_cache = Arc::from(db.open_tree("utxo_stats_cache")?);
        let network_hashrate_cache = Arc::from(db.open_tree("network_hashrate_cache")?);
        let invalid_blocks = Arc::from(db.open_tree("invalid_blocks")?);
        let chain_tips = Arc::from(db.open_tree("chain_tips")?);
        let block_index = BlockIndex::new(Arc::clone(&db))?;

        Ok(Self {
            db,
            chain_info,
            work_cache,
            chainwork_cache,
            utxo_stats_cache,
            network_hashrate_cache,
            invalid_blocks,
            chain_tips,
            block_index,
        })
    }

    /// Initialize chain state with genesis block (mainnet-default `ChainParams`; prefer
    /// [`Self::initialize_with_params`] for non-mainnet nodes).
    pub fn initialize(&self, genesis_header: &BlockHeader) -> Result<()> {
        self.initialize_with_params(genesis_header, ChainParams::default())
    }

    /// Initialize chain state with genesis header and explicit chain parameters.
    pub fn initialize_with_params(
        &self,
        genesis_header: &BlockHeader,
        chain_params: ChainParams,
    ) -> Result<()> {
        let chain_info = ChainInfo {
            tip_hash: self.calculate_hash(genesis_header),
            tip_header: genesis_header.clone(),
            height: 0,
            total_work: 0,
            chain_params,
        };

        self.store_chain_info(&chain_info)?;

        let genesis_hash = chain_info.tip_hash;
        self.block_index.insert(
            &genesis_hash,
            0,
            &genesis_header.prev_block_hash,
            BlockIndexStatus::Valid,
        )?;
        self.cache_block_chainwork(&genesis_hash, genesis_header, 0)?;
        Ok(())
    }

    /// Initialize a fresh chain from the genesis header using explicit network metadata
    /// (used on first boot so `genesis_hash` matches `tip_hash` at height 0).
    pub fn initialize_from_network_metadata(
        &self,
        genesis_header: &BlockHeader,
        network_name: &str,
        max_target: u64,
        subsidy_halving_interval: u64,
    ) -> Result<()> {
        let tip_hash = self.calculate_hash(genesis_header);
        let chain_params = ChainParams {
            network: network_name.to_string(),
            genesis_hash: tip_hash,
            max_target,
            subsidy_halving_interval,
        };
        self.initialize_with_params(genesis_header, chain_params)
    }

    /// Point the active tip at a loaded UTXO snapshot and store that block's header.
    ///
    /// The header hash has to be `block_hash`. A mismatch returns before the tip row changes.
    pub fn set_snapshot_tip(
        &self,
        block_hash: &Hash,
        height: u64,
        tip_header: &BlockHeader,
    ) -> Result<()> {
        let header_hash = self.calculate_hash(tip_header);
        if &header_hash != block_hash {
            anyhow::bail!("snapshot header does not match the snapshot block hash");
        }
        let mut info = match self.load_chain_info()? {
            Some(info) => info,
            None => ChainInfo {
                tip_hash: *block_hash,
                tip_header: tip_header.clone(),
                height,
                total_work: 0,
                chain_params: ChainParams::default(),
            },
        };
        info.tip_hash = *block_hash;
        info.tip_header = tip_header.clone();
        info.height = height;
        self.store_chain_info(&info)?;
        if let Ok(work) = self.chainwork_for_header(tip_header, height) {
            self.store_chainwork(block_hash, work)?;
        }
        Ok(())
    }

    /// Store chain information
    pub fn store_chain_info(&self, info: &ChainInfo) -> Result<()> {
        let data = bincode::serialize(info)?;
        self.chain_info.insert(b"current", &data)?;
        Ok(())
    }

    /// Consensus network recorded in chain info.
    ///
    /// A missing row is mainnet. A read or decode error is returned.
    pub fn consensus_network(&self) -> Result<Network> {
        match self.load_chain_info()? {
            Some(info) => Ok(consensus_network_from_stored_name(
                &info.chain_params.network,
            )),
            None => Ok(Network::Mainnet),
        }
    }

    /// Load current chain information
    pub fn load_chain_info(&self) -> Result<Option<ChainInfo>> {
        if let Some(data) = self.chain_info.get(b"current")? {
            let info: ChainInfo = bincode::deserialize(&data)?;
            Ok(Some(info))
        } else {
            Ok(None)
        }
    }

    /// Calculate difficulty from block bits (compact target format).
    /// Uses blvm-consensus difficulty_from_bits (MAX_TARGET / target).
    fn calculate_difficulty(bits: u64) -> f64 {
        blvm_protocol::pow::difficulty_from_bits(bits).unwrap_or(1.0)
    }

    /// Per-block work (same formula as `blvm_consensus::pow::get_block_proof`).
    fn calculate_work_from_bits(bits: u64) -> blvm_consensus::pow::U256 {
        blvm_consensus::pow::get_block_proof(bits)
            .unwrap_or_else(|_| blvm_consensus::pow::U256::zero())
    }

    /// Update chain tip and calculate incremental chainwork
    /// This should be called when a new block is connected to the chain
    pub fn update_tip(&self, tip_hash: &Hash, tip_header: &BlockHeader, height: u64) -> Result<()> {
        if self.is_invalid(tip_hash)? {
            anyhow::bail!("refusing to mark invalid block as the chain tip");
        }
        let mut cursor = tip_header.prev_block_hash;
        let mut seen = HashSet::new();
        while cursor != [0u8; 32] && cursor != *tip_hash {
            if self.is_invalid(&cursor)? {
                anyhow::bail!("refusing to mark a descendant of an invalid block as the chain tip");
            }
            if !seen.insert(cursor) {
                break;
            }
            let Some(entry) = self.block_index.get(&cursor)? else {
                break;
            };
            cursor = entry.prev_hash;
        }
        let prepared = self.block_index.prepare_insert(
            tip_hash,
            height,
            &tip_header.prev_block_hash,
            BlockIndexStatus::Valid,
        )?;
        let chainwork = self.chainwork_for_header(tip_header, height)?;
        let block_work = Self::calculate_work_from_bits(tip_header.bits);
        let mut info = match self.load_chain_info()? {
            Some(i) => i,
            None => {
                // Parallel IBD (and first block after recovery) may commit blocks before
                // `initialize()` ran; create chain metadata so `get_height()` stays consistent.
                ChainInfo {
                    tip_hash: *tip_hash,
                    tip_header: tip_header.clone(),
                    height,
                    total_work: 0,
                    chain_params: ChainParams::default(),
                }
            }
        };
        info.tip_hash = *tip_hash;
        info.tip_header = tip_header.clone();
        info.height = height;
        let info_bytes = bincode::serialize(&info)?;
        let work_bytes = block_work.to_be_bytes();
        let chainwork_bytes = chainwork.to_be_bytes();
        let mut ops = vec![
            (
                self.block_index.entries_tree().as_ref(),
                tip_hash.as_slice(),
                Some(prepared.entry.as_slice()),
            ),
            (
                self.work_cache.as_ref(),
                tip_hash.as_slice(),
                Some(work_bytes.as_slice()),
            ),
            (
                self.chainwork_cache.as_ref(),
                tip_hash.as_slice(),
                Some(chainwork_bytes.as_slice()),
            ),
            (
                self.chain_info.as_ref(),
                b"current".as_slice(),
                Some(info_bytes.as_slice()),
            ),
        ];
        if let Some(counter) = prepared.counter.as_ref() {
            ops.insert(
                1,
                (
                    self.block_index.entries_tree().as_ref(),
                    crate::storage::block_index::SEQUENCE_COUNTER_KEY,
                    Some(counter.as_slice()),
                ),
            );
        }
        crate::storage::database::commit_keyed(&ops)
    }

    /// Cache per-block and cumulative chainwork without changing the active tip.
    pub fn cache_block_chainwork(
        &self,
        block_hash: &Hash,
        header: &BlockHeader,
        height: u64,
    ) -> Result<()> {
        let chainwork = self.chainwork_for_header(header, height)?;
        let block_work = Self::calculate_work_from_bits(header.bits);
        let work_bytes = block_work.to_be_bytes();
        let chainwork_bytes = chainwork.to_be_bytes();
        crate::storage::database::commit_keyed(&[
            (
                self.work_cache.as_ref(),
                block_hash.as_slice(),
                Some(work_bytes.as_slice()),
            ),
            (
                self.chainwork_cache.as_ref(),
                block_hash.as_slice(),
                Some(chainwork_bytes.as_slice()),
            ),
        ])
    }

    fn chainwork_for_header(
        &self,
        header: &BlockHeader,
        height: u64,
    ) -> Result<blvm_consensus::pow::U256> {
        let block_work = Self::calculate_work_from_bits(header.bits);
        let prev_chainwork = if height > 0 {
            match self.get_chainwork(&header.prev_block_hash)? {
                Some(prev) => prev,
                None => {
                    return Err(anyhow::anyhow!(
                        "parent chainwork is absent for height {height}"
                    ));
                }
            }
        } else {
            blvm_consensus::pow::U256::zero()
        };
        Ok(prev_chainwork.saturating_add(block_work))
    }

    /// Get current chain height
    pub fn get_height(&self) -> Result<Option<u64>> {
        if let Some(info) = self.load_chain_info()? {
            Ok(Some(info.height))
        } else {
            Ok(None)
        }
    }

    /// Height at which all IBD UTXOs were last fully flushed to disk.
    /// Returns `None` on a fresh sync (no flush has occurred yet).
    pub fn get_utxo_watermark(&self) -> Result<Option<u64>> {
        if let Some(data) = self.chain_info.get(b"ibd_utxo_watermark")? {
            if data.len() < 8 {
                return Ok(None);
            }
            let mut bytes = [0u8; 8];
            bytes.copy_from_slice(&data[..8]);
            Ok(Some(u64::from_be_bytes(bytes)))
        } else {
            Ok(None)
        }
    }

    /// Advance the IBD UTXO watermark. Monotonically increasing; never moves backward.
    pub fn set_utxo_watermark(&self, height: u64) -> Result<()> {
        let current = self.get_utxo_watermark()?.unwrap_or(0);
        if height > current {
            self.chain_info
                .insert(b"ibd_utxo_watermark", &height.to_be_bytes())?;
        }
        Ok(())
    }

    /// Set IBD UTXO watermark to an arbitrary height (used when clearing `ibd_utxos` for replay).
    pub fn force_set_ibd_utxo_watermark(&self, height: u64) -> Result<()> {
        self.chain_info
            .insert(b"ibd_utxo_watermark", &height.to_be_bytes())?;
        if height == 0 {
            let _ = self.chain_info.remove(b"ibd_utxo_muhash_running");
        }
        Ok(())
    }

    /// Rolling MuHash numerator/denominator persisted alongside [`Self::persist_ibd_utxo_flush_checkpoint`].
    pub fn get_ibd_utxo_muhash_running(&self) -> Result<Option<[u8; MUHASH_RUNNING_STATE_BYTES]>> {
        match self.chain_info.get(b"ibd_utxo_muhash_running")? {
            Some(data) => {
                if data.len() != MUHASH_RUNNING_STATE_BYTES {
                    return Ok(None);
                }
                let mut out = [0u8; MUHASH_RUNNING_STATE_BYTES];
                out.copy_from_slice(&data);
                Ok(Some(out))
            }
            None => Ok(None),
        }
    }

    /// Atomically persist incremental MuHash state and optionally advance `ibd_utxo_watermark`.
    ///
    /// Uses one `chain_info` batch so we never advance the watermark without matching MuHash bytes
    /// (or vice versa) surviving the same WAL sync.
    ///
    /// **Invariant:** refuse to advance watermark past durable `chain_info.height`. Do **not**
    /// clamp the label while keeping a higher-height flush — that poisons resume the same way
    /// as a clamped engine export.
    pub fn persist_ibd_utxo_flush_checkpoint(
        &self,
        flush_height: u64,
        muhash_running: &[u8; MUHASH_RUNNING_STATE_BYTES],
    ) -> Result<()> {
        let current_wm = self.get_utxo_watermark()?.unwrap_or(0);
        let block_tip = self.get_height()?.unwrap_or(0);
        let mut batch = self.chain_info.batch()?;
        if flush_height > block_tip {
            tracing::warn!(
                "refusing ibd_utxo_watermark advance to {flush_height} \
                 (block store tip={block_tip}; async block flush lag) — MuHash only"
            );
            batch.put(b"ibd_utxo_muhash_running", muhash_running.as_slice());
            batch.commit()?;
            return Ok(());
        }
        if flush_height > current_wm {
            batch.put(b"ibd_utxo_watermark", &flush_height.to_be_bytes());
        }
        batch.put(b"ibd_utxo_muhash_running", muhash_running.as_slice());
        batch.commit()?;
        Ok(())
    }

    /// Persist rolling MuHash state without advancing `ibd_utxo_watermark` or engine export height.
    ///
    /// Used during engine IBD between full checkpoint exports so `BLVM_VERIFY_IBD_UTXO_MUHASH`
    /// and crash diagnostics see fresh MuHash bytes while resume still seeds from the last export.
    pub fn persist_ibd_utxo_muhash_running_only(
        &self,
        muhash_running: &[u8; MUHASH_RUNNING_STATE_BYTES],
    ) -> Result<()> {
        self.chain_info
            .insert(b"ibd_utxo_muhash_running", muhash_running.as_slice())?;
        Ok(())
    }

    /// Highest block height validated by the engine path since the last completed export.
    /// Informational for resume logging; durable resume still uses [`Self::get_engine_export_height`].
    pub fn get_engine_validation_tip(&self) -> Result<Option<u64>> {
        if let Some(data) = self.chain_info.get(b"ibd_engine_validation_tip")? {
            if data.len() < 8 {
                return Ok(None);
            }
            let mut bytes = [0u8; 8];
            bytes.copy_from_slice(&data[..8]);
            Ok(Some(u64::from_be_bytes(bytes)))
        } else {
            Ok(None)
        }
    }

    /// Record engine validation progress (monotonic).
    pub fn persist_engine_validation_tip(&self, height: u64) -> Result<()> {
        let current = self.get_engine_validation_tip()?.unwrap_or(0);
        if height > current {
            self.chain_info
                .insert(b"ibd_engine_validation_tip", &height.to_be_bytes())?;
        }
        Ok(())
    }

    /// Set engine validation tip unconditionally (local-replay hybrid restore).
    pub fn force_set_engine_validation_tip(&self, height: u64) -> Result<()> {
        self.chain_info
            .insert(b"ibd_engine_validation_tip", &height.to_be_bytes())?;
        Ok(())
    }

    /// Set engine export height unconditionally (soft autorepair rollback).
    pub fn force_set_engine_export_height(&self, height: u64) -> Result<()> {
        self.chain_info
            .insert(b"ibd_engine_export_height", &height.to_be_bytes())?;
        Ok(())
    }

    /// Height of the last **full** engine checkpoint export (`run_checkpoint_export`).
    /// Unlike `ibd_utxo_watermark`, this is only advanced by the periodic checkpoint thread —
    /// never by incremental legacy retire flushes. Resume seeds the engine from `ibd_utxos` at
    /// this height; if watermark > export_height the gap blocks are re-validated.
    pub fn get_engine_export_height(&self) -> Result<Option<u64>> {
        if let Some(data) = self.chain_info.get(b"ibd_engine_export_height")? {
            if data.len() < 8 {
                return Ok(None);
            }
            let mut bytes = [0u8; 8];
            bytes.copy_from_slice(&data[..8]);
            Ok(Some(u64::from_be_bytes(bytes)))
        } else {
            Ok(None)
        }
    }

    /// Record a completed engine checkpoint export (monotonic).
    ///
    /// F-C3: refuse to advance past durable block tip (same invariant as watermark /
    /// `persist_engine_checkpoint_complete`). Live risk: Phase 3 labeled export_h at
    /// effective_end while chain tip lagged → resume UTXO miss.
    pub fn persist_engine_export_height(&self, height: u64) -> Result<()> {
        let block_tip = self.get_height()?.unwrap_or(0);
        if height > block_tip {
            tracing::warn!(
                "refusing ibd_engine_export_height advance to {height} \
                 (block store tip={block_tip})"
            );
            return Ok(());
        }
        let current = self.get_engine_export_height()?.unwrap_or(0);
        if height > current {
            self.chain_info
                .insert(b"ibd_engine_export_height", &height.to_be_bytes())?;
        }
        Ok(())
    }

    /// Active ping-pong checkpoint tree slot (0 = `ibd_utxos_ckpt_a`, 1 = `ibd_utxos_ckpt_b`).
    pub fn get_engine_ckpt_slot(&self) -> Result<u8> {
        Ok(match self.chain_info.get(b"ibd_engine_ckpt_slot")? {
            Some(data) if !data.is_empty() => data[0] & 1,
            _ => 0,
        })
    }

    /// Canonical post-IBD UTXO tree name (`ibd_utxos` or an active `ibd_utxos_ckpt_*`).
    ///
    /// Phase 3 promote sets this to the tip checkpoint tree so we do not re-copy ~640M
    /// UTXOs into a separate `ibd_utxos` tree (monolithic step eliminated).
    pub fn get_ibd_utxo_canonical_tree(&self) -> Result<String> {
        Ok(match self.chain_info.get(b"ibd_utxo_canonical_tree")? {
            Some(data) if !data.is_empty() => {
                let s = String::from_utf8_lossy(&data).into_owned();
                if crate::storage::ibd_engine::is_ibd_utxo_tree_name(&s) {
                    s
                } else {
                    "ibd_utxos".to_string()
                }
            }
            _ => "ibd_utxos".to_string(),
        })
    }

    /// Canonical tree name only when `ibd_utxo_canonical_tree` was stored.
    ///
    /// [`Self::get_ibd_utxo_canonical_tree`] defaults to `ibd_utxos` when the key
    /// is absent. Resume must not treat that default as a Phase 3 snapshot:
    /// stray `ibd_utxos` rows with an empty ckpt are not the export.
    pub fn get_stored_ibd_utxo_canonical_tree(&self) -> Result<Option<String>> {
        Ok(match self.chain_info.get(b"ibd_utxo_canonical_tree")? {
            Some(data) if !data.is_empty() => {
                let s = String::from_utf8_lossy(&data).into_owned();
                if crate::storage::ibd_engine::is_ibd_utxo_tree_name(&s) {
                    Some(s)
                } else {
                    None
                }
            }
            _ => None,
        })
    }

    /// Record which named tree holds the tip UTXO set after Phase 3 promote.
    pub fn set_ibd_utxo_canonical_tree(&self, name: &str) -> Result<()> {
        anyhow::ensure!(
            crate::storage::ibd_engine::is_ibd_utxo_tree_name(name),
            "invalid ibd utxo canonical tree name: {name}"
        );
        self.chain_info
            .insert(b"ibd_utxo_canonical_tree", name.as_bytes())?;
        Ok(())
    }

    /// One `chain_info` batch: canonical tree name and export height.
    /// A height above the block tip writes neither key.
    pub fn persist_canonical_tree_and_export_height(&self, name: &str, height: u64) -> Result<()> {
        anyhow::ensure!(
            crate::storage::ibd_engine::is_ibd_utxo_tree_name(name),
            "invalid ibd utxo canonical tree name: {name}"
        );
        let block_tip = self.get_height()?.unwrap_or(0);
        if !super::reliability_decisions::canonical_export_writes_both(true, height, block_tip) {
            tracing::warn!(
                "refusing canonical tree and export height {height} (block store tip={block_tip})"
            );
            return Ok(());
        }
        let current = self.get_engine_export_height()?.unwrap_or(0);
        let mut batch = self.chain_info.batch()?;
        batch.put(b"ibd_utxo_canonical_tree", name.as_bytes());
        batch.put(
            b"ibd_engine_export_height",
            &height.max(current).to_be_bytes(),
        );
        batch.commit()?;
        Ok(())
    }

    /// Height recorded for a ping-pong slot's last successful export (0 = unknown/empty).
    pub fn get_engine_ckpt_slot_height(&self, slot: u8) -> Result<u64> {
        let key: &[u8] = if slot & 1 == 0 {
            b"ibd_engine_ckpt_height_0"
        } else {
            b"ibd_engine_ckpt_height_1"
        };
        if let Some(data) = self.chain_info.get(key)? {
            if data.len() < 8 {
                return Ok(0);
            }
            let mut bytes = [0u8; 8];
            bytes.copy_from_slice(&data[..8]);
            Ok(u64::from_be_bytes(bytes))
        } else {
            Ok(0)
        }
    }

    pub fn set_engine_ckpt_slot_height(&self, slot: u8, height: u64) -> Result<()> {
        let key: &[u8] = if slot & 1 == 0 {
            b"ibd_engine_ckpt_height_0"
        } else {
            b"ibd_engine_ckpt_height_1"
        };
        self.chain_info.insert(key, &height.to_be_bytes())?;
        Ok(())
    }

    /// Force-select the active ping-pong checkpoint slot (soft repair rollback).
    pub fn force_set_engine_ckpt_slot(&self, slot: u8) -> Result<()> {
        self.chain_info
            .insert(b"ibd_engine_ckpt_slot", &[slot & 1])?;
        Ok(())
    }

    /// Wall-clock seconds of the last completed engine checkpoint export.
    ///
    /// Used by the adaptive export interval so a restart does not forget that recent exports
    /// took minutes at high UTXO counts (avoids firing another export every ~2k blocks).
    pub fn get_engine_export_wall_secs(&self) -> Result<Option<u64>> {
        if let Some(data) = self.chain_info.get(b"ibd_engine_export_wall_secs")? {
            if data.len() < 8 {
                return Ok(None);
            }
            let mut bytes = [0u8; 8];
            bytes.copy_from_slice(&data[..8]);
            Ok(Some(u64::from_be_bytes(bytes)))
        } else {
            Ok(None)
        }
    }

    /// UTXO count in the last completed engine checkpoint export.
    pub fn get_engine_export_utxo_count(&self) -> Result<Option<u64>> {
        if let Some(data) = self.chain_info.get(b"ibd_engine_export_utxo_count")? {
            if data.len() < 8 {
                return Ok(None);
            }
            let mut bytes = [0u8; 8];
            bytes.copy_from_slice(&data[..8]);
            Ok(Some(u64::from_be_bytes(bytes)))
        } else {
            Ok(None)
        }
    }

    /// Prior accepted checkpoint UTXO count (the persist before the current export_utxo_count).
    /// Repair 50% gate uses this so dest-ak 8.2M@516k is poison vs ~10M+ rather than vs itself.
    pub fn get_engine_prev_accepted_utxo_count(&self) -> Result<Option<u64>> {
        if let Some(data) = self
            .chain_info
            .get(b"ibd_engine_prev_accepted_utxo_count")?
        {
            if data.len() < 8 {
                return Ok(None);
            }
            let mut bytes = [0u8; 8];
            bytes.copy_from_slice(&data[..8]);
            Ok(Some(u64::from_be_bytes(bytes)))
        } else {
            Ok(None)
        }
    }

    /// Test/repair helper: set prior accepted count without a full checkpoint persist.
    pub fn force_set_engine_prev_accepted_utxo_count(&self, count: u64) -> Result<()> {
        self.chain_info
            .insert(b"ibd_engine_prev_accepted_utxo_count", &count.to_be_bytes())?;
        Ok(())
    }

    /// Add a snapshot connect's net coin change to the stored export count.
    ///
    /// A tip connect rewrites the checkpoint tree in place. Leaving the count at
    /// the last full export makes the next seed refuse a tree that already
    /// contains those coins. No stored count means there is nothing to adjust.
    /// `through_height` advances only upward, and only in this same batch, so a
    /// crash cannot leave the count covering a block the height label denies.
    pub fn add_engine_export_utxo_count(
        &self,
        delta: i64,
        through_height: Option<u64>,
    ) -> Result<()> {
        let Some(current) = self.get_engine_export_utxo_count()? else {
            return Ok(());
        };
        if current == 0 {
            return Ok(());
        }
        let next = (current as i64).saturating_add(delta).max(0) as u64;
        let mut batch = self.chain_info.batch()?;
        batch.put(b"ibd_engine_export_utxo_count", &next.to_be_bytes());
        if let Some(height) = through_height {
            let covered = self.get_engine_export_count_height()?;
            if height > covered {
                batch.put(b"ibd_engine_export_count_height", &height.to_be_bytes());
            }
        }
        batch.commit()?;
        Ok(())
    }

    /// Height the stored export count is known to include. `0` means an export
    /// written before this field existed; the slot height is the fallback.
    pub fn get_engine_export_count_height(&self) -> Result<u64> {
        Ok(
            match self.chain_info.get(b"ibd_engine_export_count_height")? {
                Some(data) if data.len() >= 8 => {
                    let mut bytes = [0u8; 8];
                    bytes.copy_from_slice(&data[..8]);
                    u64::from_be_bytes(bytes)
                }
                _ => 0,
            },
        )
    }

    /// Count saved before a reorg disconnect. Startup restores it when the
    /// connect batch never committed. A second disconnect in the same reorg
    /// must not overwrite the original count.
    pub fn remember_export_count_before_reorg(&self) -> Result<()> {
        if self
            .chain_info
            .get(b"ibd_engine_export_count_before_reorg")?
            .is_some()
        {
            return Ok(());
        }
        let Some(count) = self.get_engine_export_utxo_count()? else {
            return Ok(());
        };
        self.chain_info.insert(
            b"ibd_engine_export_count_before_reorg",
            &count.to_be_bytes(),
        )?;
        Ok(())
    }

    pub fn take_export_count_before_reorg(&self) -> Result<Option<u64>> {
        let Some(data) = self
            .chain_info
            .get(b"ibd_engine_export_count_before_reorg")?
        else {
            return Ok(None);
        };
        self.chain_info
            .remove(b"ibd_engine_export_count_before_reorg")?;
        if data.len() < 8 {
            return Ok(None);
        }
        let mut bytes = [0u8; 8];
        bytes.copy_from_slice(&data[..8]);
        Ok(Some(u64::from_be_bytes(bytes)))
    }

    pub fn clear_export_count_before_reorg(&self) -> Result<()> {
        if self
            .chain_info
            .get(b"ibd_engine_export_count_before_reorg")?
            .is_some()
        {
            self.chain_info
                .remove(b"ibd_engine_export_count_before_reorg")?;
        }
        Ok(())
    }

    /// Test/repair helper: set export UTXO count without a full checkpoint persist.
    pub fn force_set_engine_export_utxo_count(&self, count: u64) -> Result<()> {
        self.chain_info
            .insert(b"ibd_engine_export_utxo_count", &count.to_be_bytes())?;
        Ok(())
    }

    /// Set the count and the height it covers in one batch.
    pub fn force_set_engine_export_utxo_count_through(
        &self,
        count: u64,
        height: u64,
    ) -> Result<()> {
        let mut batch = self.chain_info.batch()?;
        batch.put(b"ibd_engine_export_utxo_count", &count.to_be_bytes());
        batch.put(b"ibd_engine_export_count_height", &height.to_be_bytes());
        batch.commit()?;
        Ok(())
    }

    /// MuHash running state at the last completed engine checkpoint export height.
    /// Used on resume to reset incremental running bytes before gap replay (avoids double-fold
    /// when `engine_validation_tip` is ahead of `engine_export_height`).
    pub fn get_engine_export_muhash(&self) -> Result<Option<[u8; MUHASH_RUNNING_STATE_BYTES]>> {
        if let Some(data) = self.chain_info.get(b"ibd_engine_export_muhash")? {
            if data.len() != MUHASH_RUNNING_STATE_BYTES {
                return Ok(None);
            }
            let mut out = [0u8; MUHASH_RUNNING_STATE_BYTES];
            out.copy_from_slice(&data);
            Ok(Some(out))
        } else {
            Ok(None)
        }
    }

    /// Persist export-height MuHash snapshot without advancing export height or flipping ckpt slot.
    pub fn persist_engine_export_muhash_snapshot(
        &self,
        muhash_running: &[u8; MUHASH_RUNNING_STATE_BYTES],
    ) -> Result<()> {
        self.chain_info
            .insert(b"ibd_engine_export_muhash", muhash_running.as_slice())?;
        Ok(())
    }

    /// Atomically record a completed engine checkpoint: height, active slot, UTXO count, MuHash.
    ///
    /// Refuses to advance export/watermark when `height > durable block tip`. Clamping the
    /// *label* while keeping a scan taken at a higher height poisons resume (UTXO set from
    /// h≈450k labeled as tip 236160 → immediate `UTXO not found` at tip+1).
    pub fn persist_engine_checkpoint_complete(
        &self,
        height: u64,
        slot: u8,
        utxo_count: u64,
        export_wall_secs: u64,
        muhash_running: &[u8; MUHASH_RUNNING_STATE_BYTES],
    ) -> Result<bool> {
        let current = self.get_engine_export_height()?.unwrap_or(0);
        let block_tip = self.get_height()?.unwrap_or(0);
        if super::reliability_decisions::checkpoint_complete_decision(height, block_tip, current)
            == super::reliability_decisions::CheckpointComplete::Refuse
        {
            if height > block_tip {
                tracing::warn!(
                    "refusing engine checkpoint at height {height} (block store tip={block_tip}) — \
                     snapshot must not be labeled below the scan height"
                );
            } else {
                tracing::warn!(
                    "engine checkpoint complete ignored at height {height} (durable export is {current})"
                );
            }
            // Refresh MuHash only; do not advance export/watermark or flip ckpt slot.
            self.persist_ibd_utxo_muhash_running_only(muhash_running)?;
            return Ok(false);
        }
        let prev_count = self.get_engine_export_utxo_count()?.unwrap_or(0);
        let current_wm = self.get_utxo_watermark()?.unwrap_or(0);
        let slot_key: &[u8] = if slot & 1 == 0 {
            b"ibd_engine_ckpt_height_0"
        } else {
            b"ibd_engine_ckpt_height_1"
        };
        let mut batch = self.chain_info.batch()?;
        if prev_count > 0 {
            batch.put(
                b"ibd_engine_prev_accepted_utxo_count",
                &prev_count.to_be_bytes(),
            );
        }
        if height > current_wm {
            batch.put(b"ibd_utxo_watermark", &height.to_be_bytes());
        }
        batch.put(b"ibd_utxo_muhash_running", muhash_running.as_slice());
        batch.put(b"ibd_engine_export_height", &height.to_be_bytes());
        batch.put(b"ibd_engine_ckpt_slot", &[slot & 1]);
        batch.put(slot_key, &height.to_be_bytes());
        batch.put(b"ibd_engine_export_utxo_count", &utxo_count.to_be_bytes());
        batch.put(b"ibd_engine_export_count_height", &height.to_be_bytes());
        batch.put(
            b"ibd_engine_export_wall_secs",
            &export_wall_secs.to_be_bytes(),
        );
        batch.put(b"ibd_engine_export_muhash", muhash_running.as_slice());
        batch.commit()?;
        Ok(true)
    }

    /// Reset all engine checkpoint metadata to "no checkpoint" state.
    ///
    /// Used by aggressive autorepair in engine mode after the checkpoint trees themselves
    /// have been cleared. Resets `ibd_engine_export_height`, `ibd_engine_ckpt_slot`, and
    /// `ibd_engine_export_utxo_count` so the next startup treats the engine as if it has
    /// never exported a checkpoint.
    pub fn force_reset_engine_checkpoint_metadata(&self) -> Result<()> {
        let mut batch = self.chain_info.batch()?;
        batch.put(b"ibd_engine_export_height", &0u64.to_be_bytes());
        batch.put(b"ibd_engine_ckpt_slot", &[0u8]);
        batch.put(b"ibd_engine_export_utxo_count", &0u64.to_be_bytes());
        batch.put(b"ibd_engine_prev_accepted_utxo_count", &0u64.to_be_bytes());
        batch.delete(b"ibd_engine_export_count_height");
        batch.delete(b"ibd_engine_export_count_before_reorg");
        batch.delete(b"ibd_engine_export_muhash");
        batch.delete(b"ibd_engine_validation_tip");
        batch.commit()?;
        Ok(())
    }

    /// Get current chain tip hash
    pub fn get_tip_hash(&self) -> Result<Option<Hash>> {
        if let Some(info) = self.load_chain_info()? {
            Ok(Some(info.tip_hash))
        } else {
            Ok(None)
        }
    }

    /// Get tip hash and height, or (zero hash, 0) when chain is not initialized.
    /// Use when callers would otherwise do get_tip_hash()?.unwrap_or([0u8;32]) and get_height()?.unwrap_or(0).
    pub fn get_tip_hash_and_height(&self) -> Result<(Hash, u64)> {
        if let Some(info) = self.load_chain_info()? {
            Ok((info.tip_hash, info.height))
        } else {
            Ok((Hash::default(), 0))
        }
    }

    /// Get current chain tip header
    pub fn get_tip_header(&self) -> Result<Option<BlockHeader>> {
        if let Some(info) = self.load_chain_info()? {
            Ok(Some(info.tip_header))
        } else {
            Ok(None)
        }
    }

    fn decode_cached_work(data: &[u8]) -> Option<blvm_consensus::pow::U256> {
        use blvm_consensus::pow::U256;
        match data.len() {
            32 => {
                let mut bytes = [0u8; 32];
                bytes.copy_from_slice(&data[..32]);
                Some(U256::from_be_bytes(&bytes))
            }
            16 => {
                let mut bytes = [0u8; 16];
                bytes.copy_from_slice(&data[..16]);
                Some(U256::from_u128(u128::from_be_bytes(bytes)))
            }
            8 => {
                let mut bytes = [0u8; 8];
                bytes.copy_from_slice(data);
                Some(U256::from_u128(u64::from_be_bytes(bytes) as u128))
            }
            _ => None,
        }
    }

    /// Store per-block work for a block hash.
    pub fn store_work(&self, hash: &Hash, work: blvm_consensus::pow::U256) -> Result<()> {
        let key = hash.as_slice();
        let value = work.to_be_bytes();
        self.work_cache.insert(key, &value)?;
        Ok(())
    }

    /// Get per-block work for a block hash.
    pub fn get_work(&self, hash: &Hash) -> Result<Option<blvm_consensus::pow::U256>> {
        let key = hash.as_slice();
        if let Some(data) = self.work_cache.get(key)? {
            Ok(Self::decode_cached_work(&data))
        } else {
            Ok(None)
        }
    }

    /// Store cumulative chainwork for a block
    /// Chainwork is the sum of work from genesis to this block
    pub fn store_chainwork(&self, hash: &Hash, chainwork: blvm_consensus::pow::U256) -> Result<()> {
        let key = hash.as_slice();
        let value = chainwork.to_be_bytes();
        self.chainwork_cache.insert(key, &value)?;
        Ok(())
    }

    /// Get cumulative chainwork for a block
    /// Returns the sum of work from genesis to this block (O(1) lookup)
    pub fn get_chainwork(&self, hash: &Hash) -> Result<Option<blvm_consensus::pow::U256>> {
        let key = hash.as_slice();
        if let Some(data) = self.chainwork_cache.get(key)? {
            Ok(Self::decode_cached_work(&data))
        } else {
            Ok(None)
        }
    }

    /// Calculate total chain work (low 64 bits of per-block work entries; test helper only).
    pub fn calculate_total_work(&self) -> Result<u64> {
        let mut total = 0u64;

        for result in self.work_cache.iter() {
            let (_, data) = result?;
            if let Some(work) = Self::decode_cached_work(&data) {
                total = total.saturating_add(work.low_u128() as u64);
            }
        }

        Ok(total)
    }

    /// Check if chain is initialized
    pub fn is_initialized(&self) -> Result<bool> {
        self.chain_info.contains_key(b"current")
    }

    /// Store UTXO set statistics for a block
    /// This caches expensive-to-calculate values for fast RPC lookups
    pub fn store_utxo_stats(&self, block_hash: &Hash, stats: &UTXOStats) -> Result<()> {
        let key = block_hash.as_slice();
        let value = bincode::serialize(stats)?;
        self.utxo_stats_cache.insert(key, &value)?;
        Ok(())
    }

    /// Get UTXO set statistics for a block
    /// Returns cached statistics for fast gettxoutsetinfo RPC calls
    pub fn get_utxo_stats(&self, block_hash: &Hash) -> Result<Option<UTXOStats>> {
        let key = block_hash.as_slice();
        if let Some(data) = self.utxo_stats_cache.get(key)? {
            bincode::deserialize(&data).map(Some).or(Ok(None))
        } else {
            Ok(None)
        }
    }

    /// Get latest UTXO stats (from tip)
    pub fn get_latest_utxo_stats(&self) -> Result<Option<UTXOStats>> {
        if let Some(tip_hash) = self.get_tip_hash()? {
            self.get_utxo_stats(&tip_hash)
        } else {
            Ok(None)
        }
    }

    /// `true` when the stats stored for `block_hash` were counted from a checkpoint.
    ///
    /// An absent marker is a table-era entry. `gettxoutsetinfo` must not treat
    /// that entry as the checkpoint.
    pub fn utxo_stats_from_snapshot(&self, block_hash: &Hash) -> Result<bool> {
        let key = Self::utxo_stats_source_key(block_hash);
        Ok(self.utxo_stats_cache.get(&key)?.as_deref() == Some(&[1u8][..]))
    }

    /// Record whether the stats for `block_hash` came from a checkpoint.
    pub fn set_utxo_stats_from_snapshot(
        &self,
        block_hash: &Hash,
        from_snapshot: bool,
    ) -> Result<()> {
        let key = Self::utxo_stats_source_key(block_hash);
        if from_snapshot {
            self.utxo_stats_cache.insert(&key, &[1u8])?;
        } else if self.utxo_stats_cache.get(&key)?.is_some() {
            self.utxo_stats_cache.remove(&key)?;
        }
        Ok(())
    }

    fn utxo_stats_source_key(block_hash: &Hash) -> [u8; 33] {
        let mut key = [0u8; 33];
        key[0] = 1;
        key[1..].copy_from_slice(block_hash.as_slice());
        key
    }

    /// Store network hashrate for a block height
    /// Caches expensive hashrate calculation for fast getmininginfo RPC calls
    pub fn store_network_hashrate(&self, height: u64, hashrate: f64) -> Result<()> {
        let key = height.to_be_bytes();
        let value = hashrate.to_be_bytes();
        self.network_hashrate_cache.insert(&key, &value)?;
        Ok(())
    }

    /// Get cached network hashrate
    /// Returns most recent cached hashrate (from tip or recent block)
    pub fn get_network_hashrate(&self) -> Result<Option<f64>> {
        // Try to get from tip height first
        if let Some(height) = self.get_height()? {
            let key = height.to_be_bytes();
            if let Some(data) = self.network_hashrate_cache.get(&key)?
                && data.len() >= 8
            {
                let bytes = [
                    data[0], data[1], data[2], data[3], data[4], data[5], data[6], data[7],
                ];
                return Ok(Some(f64::from_be_bytes(bytes)));
            }
            // Fallback: try previous heights (up to 10 blocks back)
            for h in (height.saturating_sub(10)..height).rev() {
                let key = h.to_be_bytes();
                if let Some(data) = self.network_hashrate_cache.get(&key)?
                    && data.len() >= 8
                {
                    let bytes = [
                        data[0], data[1], data[2], data[3], data[4], data[5], data[6], data[7],
                    ];
                    return Ok(Some(f64::from_be_bytes(bytes)));
                }
            }
        }
        Ok(None)
    }

    /// Update UTXO stats cache after a block is connected
    /// This should be called after a block is validated and the UTXO set is updated
    pub fn update_utxo_stats_cache(
        &self,
        block_hash: &Hash,
        height: u64,
        utxo_set: &blvm_protocol::UtxoSet,
        _transaction_count: u64,
    ) -> Result<()> {
        use crate::storage::assumeutxo::AssumeUtxoManager;

        let txouts = utxo_set.len() as u64;
        let total_amount = utxo_money_total(utxo_set.values().map(|utxo| utxo.value))?;
        let muhash = AssumeUtxoManager::calculate_utxo_hash(utxo_set).unwrap_or([0u8; 32]);
        let transactions = utxo_set
            .keys()
            .map(|outpoint| outpoint.hash)
            .collect::<std::collections::HashSet<_>>()
            .len() as u64;

        let stats = UTXOStats {
            height,
            txouts,
            total_amount,
            muhash,
            transactions,
        };

        self.store_utxo_stats(block_hash, &stats)?;
        Ok(())
    }

    /// Calculate and cache network hashrate for a block height
    /// This should be called after a block is connected
    /// Requires access to block storage to get recent block timestamps
    pub fn calculate_and_cache_network_hashrate(
        &self,
        height: u64,
        blocks: &crate::storage::blockstore::BlockStore,
    ) -> Result<()> {
        // Need at least 2 blocks to calculate hashrate
        if height < 1 {
            return Ok(());
        }

        // Get last 144 blocks (approximately 1 day at 10 min/block)
        let num_blocks = (height + 1).min(144);
        let start_height = height.saturating_sub(num_blocks - 1);

        // Get timestamps from blocks
        let mut timestamps = Vec::new();
        for h in start_height..=height {
            if let Ok(Some(hash)) = blocks.get_hash_by_height(h)
                && let Ok(Some(block)) = blocks.get_block(&hash)
            {
                timestamps.push((h, block.header.timestamp));
            }
        }

        if timestamps.len() < 2 {
            return Ok(());
        }

        // Calculate average time between blocks
        let first_timestamp = timestamps[0].1;
        let last_timestamp = timestamps[timestamps.len() - 1].1;
        let time_span = last_timestamp.saturating_sub(first_timestamp);
        let num_intervals = timestamps.len() - 1;

        if time_span == 0 || num_intervals == 0 {
            return Ok(());
        }

        let avg_time_per_block = time_span as f64 / num_intervals as f64;

        // Get difficulty from tip block
        if let Ok(Some(tip_hash)) = blocks.get_hash_by_height(height)
            && let Ok(Some(tip_block)) = blocks.get_block(&tip_hash)
        {
            let difficulty = Self::calculate_difficulty(tip_block.header.bits);

            // Calculate hashrate: difficulty * 2^32 / avg_time_per_block
            const HASHES_PER_DIFFICULTY: f64 = 4294967296.0; // 2^32
            let hashrate = (difficulty * HASHES_PER_DIFFICULTY) / avg_time_per_block;

            // Store in cache
            self.store_network_hashrate(height, hashrate)?;
        }

        Ok(())
    }

    /// Reset chain state
    pub fn reset(&self) -> Result<()> {
        self.chain_info.clear()?;
        self.work_cache.clear()?;
        self.chainwork_cache.clear()?;
        self.utxo_stats_cache.clear()?;
        self.network_hashrate_cache.clear()?;
        self.invalid_blocks.clear()?;
        self.chain_tips.clear()?;
        self.block_index.reset()?;
        Ok(())
    }

    /// Per-hash block tree index (parent links, tip enumeration).
    pub fn block_index(&self) -> &BlockIndex {
        &self.block_index
    }

    /// Record a connected block in the tree index (side chains included).
    pub fn record_connected_block(&self, hash: &Hash, height: u64, prev_hash: &Hash) -> Result<()> {
        let status = if self.is_invalid(hash)? {
            BlockIndexStatus::Invalid
        } else {
            BlockIndexStatus::Valid
        };
        self.block_index.insert(hash, height, prev_hash, status)
    }

    /// Index block tree metadata and cumulative chainwork without changing the active tip.
    pub fn index_connected_block(
        &self,
        hash: &Hash,
        header: &BlockHeader,
        height: u64,
    ) -> Result<()> {
        self.record_connected_block(hash, height, &header.prev_block_hash)?;
        self.cache_block_chainwork(hash, header, height)?;
        Ok(())
    }

    /// Batch version of [`index_connected_block`] optimised for IBD flush paths.
    ///
    /// For N blocks this replaces N×3 individual LMDB write transactions with 3 bulk
    /// write transactions (one per tree).  Chainwork is computed incrementally in memory
    /// after a single read for the predecessor of `entries[0]`, so the read count also
    /// drops from N to 1.
    ///
    /// `entries` must be in ascending height order (the same order they were validated).
    pub fn index_connected_blocks_batch(
        &self,
        entries: &[(&Hash, &BlockHeader, u64)],
    ) -> Result<()> {
        if entries.is_empty() {
            return Ok(());
        }

        // ── Compute all chainworks in memory ──────────────────────────────────────────
        let (_, first_header, first_height) = entries[0];
        let mut prev_chainwork = if first_height > 0 {
            match self.get_chainwork(&first_header.prev_block_hash)? {
                Some(prev) => prev,
                None => {
                    return Err(anyhow::anyhow!(
                        "parent chainwork is absent for height {first_height}"
                    ));
                }
            }
        } else {
            blvm_consensus::pow::U256::zero()
        };

        // Pre-allocate: each entry produces a work value and a cumulative chainwork.
        let mut work_values: Vec<blvm_consensus::pow::U256> = Vec::with_capacity(entries.len());
        let mut chainworks: Vec<blvm_consensus::pow::U256> = Vec::with_capacity(entries.len());
        for (_, header, _) in entries {
            let block_work = Self::calculate_work_from_bits(header.bits);
            let cw = prev_chainwork.saturating_add(block_work);
            work_values.push(block_work);
            chainworks.push(cw);
            prev_chainwork = cw;
        }

        // ── Batch-write work_cache (1 write transaction) ──────────────────────────────
        {
            let mut batch = self.work_cache.batch()?;
            for (i, (hash, _, _)) in entries.iter().enumerate() {
                batch.put(hash.as_slice(), &work_values[i].to_be_bytes());
            }
            batch.commit()?;
        }

        // ── Batch-write chainwork_cache (1 write transaction) ─────────────────────────
        {
            let mut batch = self.chainwork_cache.batch()?;
            for (i, (hash, _, _)) in entries.iter().enumerate() {
                batch.put(hash.as_slice(), &chainworks[i].to_be_bytes());
            }
            batch.commit()?;
        }

        // ── Batch-write block_index (1 write transaction) ─────────────────────────────
        let idx_entries: Vec<(&Hash, u64, &Hash)> = entries
            .iter()
            .map(|(hash, header, height)| (*hash, *height, &header.prev_block_hash as &Hash))
            .collect();
        self.block_index.insert_ibd_batch(&idx_entries)?;

        Ok(())
    }

    /// Mark a block as invalid
    pub fn mark_invalid(&self, hash: &Hash) -> Result<()> {
        // Store invalid block with timestamp
        use std::time::{SystemTime, UNIX_EPOCH};
        let timestamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_else(|_| {
                // Fallback to 0 if system time is before epoch (should never happen)
                tracing::warn!("System time is before UNIX epoch, using 0 as timestamp");
                std::time::Duration::from_secs(0)
            })
            .as_secs();
        let value = timestamp.to_be_bytes();
        let index_bytes =
            self.block_index
                .serialized_with_status(hash, BlockIndexStatus::Invalid, false)?;
        let mut ops = vec![(
            self.invalid_blocks.as_ref(),
            hash.as_slice(),
            Some(value.as_slice()),
        )];
        if let Some(bytes) = index_bytes.as_ref() {
            ops.push((
                self.block_index.entries_tree().as_ref(),
                hash.as_slice(),
                Some(bytes.as_slice()),
            ));
        }
        crate::storage::database::commit_keyed(&ops)
    }

    /// Remove a block from invalid blocks (reconsider)
    pub fn unmark_invalid(&self, hash: &Hash) -> Result<()> {
        self.invalid_blocks.remove(hash.as_slice())?;
        Ok(())
    }

    /// Clear the invalid-block row and the index status in one write transaction.
    pub fn reconsider(&self, hash: &Hash) -> Result<()> {
        self.reconsider_many(std::slice::from_ref(hash))
    }

    /// `reconsider` for several blocks in one write transaction.
    pub(crate) fn reconsider_many(&self, hashes: &[Hash]) -> Result<()> {
        let mut rows = Vec::with_capacity(hashes.len());
        for hash in hashes {
            rows.push(self.block_index.serialized_with_status(
                hash,
                BlockIndexStatus::Valid,
                true,
            )?);
        }
        let mut ops = Vec::with_capacity(hashes.len() * 2);
        for (hash, row) in hashes.iter().zip(&rows) {
            ops.push((self.invalid_blocks.as_ref(), hash.as_slice(), None));
            if let Some(bytes) = row.as_ref() {
                ops.push((
                    self.block_index.entries_tree().as_ref(),
                    hash.as_slice(),
                    Some(bytes.as_slice()),
                ));
            }
        }
        crate::storage::database::commit_keyed(&ops)
    }

    /// Check if a block is marked as invalid
    pub fn is_invalid(&self, hash: &Hash) -> Result<bool> {
        self.invalid_blocks.contains_key(hash.as_slice())
    }

    /// Get all invalid block hashes
    pub fn get_invalid_blocks(&self) -> Result<Vec<Hash>> {
        let mut invalid = Vec::new();
        for result in self.invalid_blocks.iter() {
            let (key, _) = result?;
            if key.len() == 32 {
                let mut hash = [0u8; 32];
                hash.copy_from_slice(&key);
                invalid.push(hash);
            }
        }
        Ok(invalid)
    }

    /// Add a chain tip (for fork tracking)
    pub fn add_chain_tip(
        &self,
        hash: &Hash,
        height: u64,
        branchlen: u64,
        status: &str,
    ) -> Result<()> {
        #[derive(Serialize, Deserialize)]
        struct TipInfo {
            height: u64,
            branchlen: u64,
            status: String,
        }

        let tip_info = TipInfo {
            height,
            branchlen,
            status: status.to_string(),
        };
        let data = bincode::serialize(&tip_info)?;
        self.chain_tips.insert(hash.as_slice(), &data)?;
        Ok(())
    }

    /// Remove a chain tip
    pub fn remove_chain_tip(&self, hash: &Hash) -> Result<()> {
        self.chain_tips.remove(hash.as_slice())?;
        Ok(())
    }

    /// Get all chain tips
    pub fn get_chain_tips(&self) -> Result<Vec<(Hash, u64, u64, String)>> {
        #[derive(Deserialize)]
        struct TipInfo {
            height: u64,
            branchlen: u64,
            status: String,
        }

        let mut tips = Vec::new();
        for result in self.chain_tips.iter() {
            let (key, data) = result?;
            if key.len() == 32
                && let Ok(tip_info) = bincode::deserialize::<TipInfo>(&data)
            {
                let mut hash = [0u8; 32];
                hash.copy_from_slice(&key);
                tips.push((hash, tip_info.height, tip_info.branchlen, tip_info.status));
            }
        }
        Ok(tips)
    }

    /// Calculate block hash using proper Bitcoin double SHA256
    pub(crate) fn calculate_hash(&self, header: &BlockHeader) -> Hash {
        crate::storage::hashing::header_double_sha256(header)
    }
}

#[cfg(test)]
mod tests {
    use super::consensus_network_from_stored_name;
    use blvm_protocol::types::Network;

    #[test]
    fn stored_network_name_maps_once() {
        assert_eq!(
            consensus_network_from_stored_name("mainnet"),
            Network::Mainnet
        );
        assert_eq!(
            consensus_network_from_stored_name("testnet"),
            Network::Testnet
        );
        assert_eq!(
            consensus_network_from_stored_name("testnet3"),
            Network::Testnet
        );
        assert_eq!(
            consensus_network_from_stored_name("testnet4"),
            Network::Testnet4
        );
        assert_eq!(
            consensus_network_from_stored_name("regtest"),
            Network::Regtest
        );
        assert_eq!(
            consensus_network_from_stored_name("signet"),
            Network::Signet
        );
        assert_eq!(
            consensus_network_from_stored_name("unknown"),
            Network::Mainnet
        );
    }

    #[test]
    fn damaged_chain_info_is_not_mainnet() {
        use super::ChainState;

        let temp = tempfile::TempDir::new().unwrap();
        let storage = crate::storage::Storage::new(temp.path()).unwrap();
        let chain: &ChainState = storage.chain();
        assert_eq!(chain.consensus_network().unwrap(), Network::Mainnet);
        chain
            .chain_info
            .insert(b"current", b"not a chain info row")
            .unwrap();
        assert!(
            chain.consensus_network().is_err(),
            "a damaged chain-info row must not be read as mainnet"
        );
    }

    #[test]
    fn utxo_stats_reject_a_value_outside_the_money_range() {
        use super::ChainState;
        use blvm_protocol::opcodes::OP_1;
        use blvm_protocol::{OutPoint, UTXO};
        use std::sync::Arc;

        let temp = tempfile::TempDir::new().unwrap();
        let storage = crate::storage::Storage::new(temp.path()).unwrap();
        let chain: &ChainState = storage.chain();
        let funding = OutPoint {
            hash: [1u8; 32],
            index: 0,
        };
        let negative = OutPoint {
            hash: [9u8; 32],
            index: 0,
        };
        let mut set = blvm_protocol::UtxoSet::default();
        set.insert(
            funding,
            Arc::new(UTXO {
                value: 50_000,
                script_pubkey: vec![OP_1].into(),
                height: 0,
                is_coinbase: false,
            }),
        );
        set.insert(
            negative,
            Arc::new(UTXO {
                value: -1,
                script_pubkey: vec![OP_1].into(),
                height: 0,
                is_coinbase: false,
            }),
        );
        let block_hash = [2u8; 32];
        let err = chain
            .update_utxo_stats_cache(&block_hash, 1, &set, 1)
            .unwrap_err();
        assert!(err.to_string().contains("outside the money range"), "{err}");
        assert!(chain.get_utxo_stats(&block_hash).unwrap().is_none());
    }

    #[test]
    fn a_different_genesis_refuses_the_datadir() {
        use super::{ChainInfo, ChainParams, datadir_network_conflict};
        use blvm_protocol::BlockHeader;
        let info = ChainInfo {
            tip_hash: [0u8; 32],
            tip_header: BlockHeader {
                version: 1,
                prev_block_hash: [0u8; 32],
                merkle_root: [0u8; 32],
                timestamp: 0,
                bits: 0,
                nonce: 0,
            },
            height: 0,
            total_work: 0,
            chain_params: ChainParams {
                network: "mainnet".into(),
                genesis_hash: [9u8; 32],
                max_target: 0,
                subsidy_halving_interval: 210_000,
            },
        };
        assert!(datadir_network_conflict(&info, "testnet4", &[1u8; 32]).is_some());
        let mut same = info.clone();
        same.chain_params.genesis_hash = [1u8; 32];
        assert!(datadir_network_conflict(&same, "mainnet", &[1u8; 32]).is_none());
        let mut unnamed = info.clone();
        unnamed.chain_params.genesis_hash = [0u8; 32];
        unnamed.chain_params.network = "signet".into();
        assert!(datadir_network_conflict(&unnamed, "mainnet", &[0u8; 32]).is_some());
    }
}
