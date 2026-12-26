//! AssumeUTXO implementation for fast initial sync
//!
//! AssumeUTXO allows a node to become usable quickly by:
//! 1. Loading a pre-computed UTXO set snapshot at a known block height
//! 2. Validating transactions using this snapshot immediately
//! 3. Downloading and validating historical blocks in the background
//!
//! ## Security Model
//!
//! The snapshot hash is compared against a hardcoded value compiled into the binary.
//! This provides the same security guarantees as checkpoint hashes - you trust the
//! binary you're running. Background validation eventually validates all historical
//! blocks, achieving full node security.
//!
//! ## Snapshot Format
//!
//! Snapshots are stored as compressed binary files with the following structure:
//! - 4 bytes: version (u32 LE)
//! - 32 bytes: block hash
//! - 8 bytes: block height (u64 LE)
//! - 32 bytes: UTXO set hash (muhash)
//! - 8 bytes: UTXO count (u64 LE)
//! - variable: UTXO entries (outpoint + utxo, each preceded by u32 LE length)
//!
//! The file is compressed for efficient storage and transfer.

use anyhow::{Context, Result};
use blvm_protocol::{Hash, OutPoint, UTXO, UtxoSet};
use std::collections::HashMap;
use std::fs::File;
use std::io::{BufReader, BufWriter, Read, Write};
use std::path::Path;
use tracing::{debug, info, warn};

#[cfg(feature = "utxo-compression")]
use zstd;

/// Snapshot format version
const SNAPSHOT_VERSION: u32 = 1;

/// Known AssumeUTXO snapshot hashes for mainnet
///
/// These are the MuHash3072 (muhash) of the UTXO set at each height.
/// Hashes from Bitcoin Core chainparams.cpp; same format as gettxoutsetinfo muhash.
/// Add new entries as snapshots are created and verified.
pub const MAINNET_ASSUMEUTXO_SNAPSHOTS: &[(u64, &str)] = &[
    // Format: (height, muhash_hex) — from Bitcoin Core src/kernel/chainparams.cpp
    (
        840_000,
        "a2a5521b1b5ab65f67818e5e8eccabb7171a517f9e2382208f77687310768f96",
    ),
    (
        880_000,
        "dbd190983eaf433ef7c15f78a278ae42c00ef52e0fd2a54953782175fbadcea9",
    ),
    (
        910_000,
        "4daf8a17b4902498c5787966a2b51c613acdab5df5db73f196fa59a4da2f1568",
    ),
];

/// Known AssumeUTXO snapshot hashes for testnet
///
/// MuHash3072 hashes from Bitcoin Core chainparams.cpp.
pub const TESTNET_ASSUMEUTXO_SNAPSHOTS: &[(u64, &str)] = &[(
    2_500_000,
    "f841584909f68e47897952345234e37fcd9128cd818f41ee6c3ca68db8071be7",
)];

const CHAINSTATE_SNAPSHOT_DIR: &str = "chainstate_snapshot";
const BASE_BLOCKHASH_FILE: &str = "base_blockhash";
const COMMITMENT_STATUS_FILE: &str = "commitment";

/// Persisted when the historical chainstate's UTXO hash does not match the snapshot commitment.
pub const COMMITMENT_FAILED: &str = "Failed";

/// Path to chainstate_snapshot directory (for restart detection when using assumeutxo).
pub fn chainstate_snapshot_dir(data_dir: &Path) -> std::path::PathBuf {
    data_dir.join(CHAINSTATE_SNAPSHOT_DIR)
}

/// Write base_blockhash marker after loading assumeutxo snapshot. Enables restart detection.
pub fn write_base_blockhash_marker(data_dir: &Path, base_blockhash: &[u8; 32]) -> Result<()> {
    let dir = chainstate_snapshot_dir(data_dir);
    std::fs::create_dir_all(&dir).context("Failed to create chainstate_snapshot dir")?;
    let path = dir.join(BASE_BLOCKHASH_FILE);
    std::fs::write(&path, hex::encode(base_blockhash)).context("Failed to write base_blockhash")?;
    info!(
        "Wrote assumeutxo marker: {}/{}",
        dir.display(),
        BASE_BLOCKHASH_FILE
    );
    Ok(())
}

/// Read base_blockhash marker if present. Returns None if not in assumeutxo mode.
pub fn read_base_blockhash_marker(data_dir: &Path) -> Result<Option<[u8; 32]>> {
    let path = chainstate_snapshot_dir(data_dir).join(BASE_BLOCKHASH_FILE);
    if !path.exists() {
        return Ok(None);
    }
    let hex_str = std::fs::read_to_string(&path).context("Failed to read base_blockhash")?;
    let bytes = hex::decode(hex_str.trim()).context("Invalid base_blockhash hex")?;
    if bytes.len() != 32 {
        return Err(anyhow::anyhow!(
            "base_blockhash must be 32 bytes, got {}",
            bytes.len()
        ));
    }
    let mut arr = [0u8; 32];
    arr.copy_from_slice(&bytes);
    Ok(Some(arr))
}

/// Check if background validation has completed for the given base_blockhash.
pub fn is_background_validated(data_dir: &Path, base_blockhash: &[u8; 32]) -> bool {
    let path = chainstate_snapshot_dir(data_dir).join("background_validated");
    if !path.exists() {
        return false;
    }
    let Ok(hex_str) = std::fs::read_to_string(&path) else {
        return false;
    };
    let Ok(bytes) = hex::decode(hex_str.trim()) else {
        return false;
    };
    bytes.len() == 32 && bytes.as_slice() == base_blockhash
}

/// Write background_validated marker when background chainstate hashes UTXO and matches chainparams.
/// Used for ValidatedSnapshotCleanup on restart.
pub fn write_background_validated_marker(data_dir: &Path, base_blockhash: &[u8; 32]) -> Result<()> {
    let dir = chainstate_snapshot_dir(data_dir);
    std::fs::create_dir_all(&dir).context("Failed to create chainstate_snapshot dir")?;
    let path = dir.join("background_validated");
    std::fs::write(path, hex::encode(base_blockhash))
        .context("Failed to write background_validated")?;
    info!("Wrote assumeutxo background_validated marker");
    Ok(())
}

/// Record a commitment mismatch. The next start reads this and refuses the active chainstate.
pub fn persist_commitment_failed(data_dir: &Path) -> Result<()> {
    let dir = chainstate_snapshot_dir(data_dir);
    std::fs::create_dir_all(&dir).context("Failed to create chainstate_snapshot dir")?;
    std::fs::write(dir.join(COMMITMENT_STATUS_FILE), COMMITMENT_FAILED)
        .context("Failed to persist assumeutxo commitment status")?;
    Ok(())
}

/// True when a commitment mismatch has been persisted. The active chainstate must not start.
pub fn active_chainstate_refused(data_dir: &Path) -> bool {
    let path = chainstate_snapshot_dir(data_dir).join(COMMITMENT_STATUS_FILE);
    match std::fs::metadata(&path) {
        Ok(_) => true,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => false,
        Err(_) => true,
    }
}

/// True when this network's snapshot table includes `height`.
pub fn has_snapshot_height(network: &str, height: u64) -> bool {
    assumeutxo_data_for_network(network)
        .iter()
        .any(|data| data.height == height)
}

/// Remove assumeutxo marker (call when background validation completes).
pub fn clear_assumeutxo_marker(data_dir: &Path) -> Result<()> {
    let dir = chainstate_snapshot_dir(data_dir);
    let path = dir.join(BASE_BLOCKHASH_FILE);
    if path.exists() {
        std::fs::remove_file(&path)?;
    }
    if dir.exists() && std::fs::read_dir(&dir)?.next().is_none() {
        std::fs::remove_dir(&dir)?;
    }
    Ok(())
}

/// Look up snapshot height for a block hash from chainparams.
/// Returns None if block hash is not a known snapshot point.
pub fn height_for_blockhash(network: &str, block_hash: &[u8; 32]) -> Option<u64> {
    assumeutxo_data_for_network(network)
        .iter()
        .find(|d| d.block_hash == *block_hash)
        .map(|d| d.height)
}

/// Open the startup trust-anchor snapshot for `block_hash`.
///
/// An unknown hash is `Ok(None)`. A compiled entry with no `hash_serialized`
/// is an error, and the snapshot file is not applied. A compiled hash is
/// checked by `load_snapshot`.
pub fn open_trust_anchor_snapshot(
    data_dir: &Path,
    network: &str,
    block_hash: &[u8; 32],
) -> Result<Option<(UtxoSet, SnapshotMetadata)>> {
    let Some(data) = assumeutxo_data_for_blockhash(network, block_hash) else {
        return Ok(None);
    };
    if data.hash_serialized.is_none() {
        anyhow::bail!("assumeutxo height {} has no compiled hash", data.height);
    }
    let mut manager = AssumeUtxoManager::new_for_network(data_dir, network);
    let (utxo_set, metadata) = manager.load_snapshot(data.height)?;
    if metadata.block_hash != data.block_hash || metadata.block_height != data.height {
        anyhow::bail!("snapshot metadata does not match the compiled AssumeUTXO entry");
    }
    let expected = data
        .hash_serialized
        .ok_or_else(|| anyhow::anyhow!("assumeutxo height {} has no compiled hash", data.height))?;
    let computed = AssumeUtxoManager::calculate_utxo_hash(&utxo_set)?;
    if computed != expected {
        anyhow::bail!("snapshot hash does not match the compiled AssumeUTXO entry");
    }
    Ok(Some((utxo_set, metadata)))
}

/// Look up full AssumeutxoData for a block hash. Returns None if not a known snapshot.
pub fn assumeutxo_data_for_blockhash(
    network: &str,
    block_hash: &[u8; 32],
) -> Option<AssumeutxoData> {
    assumeutxo_data_for_network(network)
        .iter()
        .find(|d| d.block_hash == *block_hash)
        .cloned()
}

/// Chainparams-style AssumeUTXO data. Matches Core's AssumeutxoData.
#[derive(Clone, Debug)]
pub struct AssumeutxoData {
    /// Block height of the snapshot
    pub height: u64,
    /// Block hash at snapshot point (base_blockhash)
    pub block_hash: [u8; 32],
    /// Chain transaction count at snapshot (nChainTx). Hardcoded because block index
    /// may not be loaded at snapshot load time.
    pub chain_tx_count: u64,
    /// Expected UTXO set hash for verification (optional until MuHash alignment)
    pub hash_serialized: Option<[u8; 32]>,
}

/// Known AssumeUTXO snapshots (mainnet).
///
/// NOTE (LC-S34-08): Intentionally empty until BLVM publishes signed snapshot distributions.
/// Bitcoin Core's assumeutxo hashes (e.g. height 840_000) cannot be used directly because
/// BLVM's UTXO serialization format differs from Core's. Adding Core's hashes here would
/// cause all snapshot verifications to fail with a misleading "hash mismatch" error.
///
/// Add entries here once BLVM generates and publishes its own snapshot manifests.
fn mainnet_assumeutxo_data() -> Vec<AssumeutxoData> {
    vec![]
}

/// Known AssumeUTXO snapshots (regtest). Entry at height 100 for feature_assumeutxo tests.
fn regtest_assumeutxo_data() -> Vec<AssumeutxoData> {
    vec![AssumeutxoData {
        height: 100,
        block_hash: [0x01; 32],
        chain_tx_count: 101, // Approximate for 100 blocks + coinbase
        hash_serialized: None,
    }]
}

/// Get assumeutxo data for network
fn assumeutxo_data_for_network(network: &str) -> &[AssumeutxoData] {
    static MAINNET: std::sync::OnceLock<Vec<AssumeutxoData>> = std::sync::OnceLock::new();
    static REGTEST: std::sync::OnceLock<Vec<AssumeutxoData>> = std::sync::OnceLock::new();
    static TESTNET: std::sync::OnceLock<Vec<AssumeutxoData>> = std::sync::OnceLock::new();
    fn testnet_assumeutxo_data() -> Vec<AssumeutxoData> {
        vec![]
    }
    match network.to_lowercase().as_str() {
        "mainnet" | "bitcoinv1" => MAINNET.get_or_init(mainnet_assumeutxo_data).as_slice(),
        "regtest" => REGTEST.get_or_init(regtest_assumeutxo_data).as_slice(),
        "testnet" | "testnet3" => TESTNET.get_or_init(testnet_assumeutxo_data).as_slice(),
        _ => &[],
    }
}

/// AssumeUTXO snapshot metadata
#[derive(Debug, Clone)]
pub struct SnapshotMetadata {
    /// Snapshot format version
    pub version: u32,
    /// Block hash at snapshot point
    pub block_hash: Hash,
    /// Block height at snapshot point
    pub block_height: u64,
    /// MuHash of the UTXO set (for verification)
    pub utxo_hash: Hash,
    /// Number of UTXOs in the snapshot
    pub utxo_count: u64,
}

/// AssumeUTXO manager for handling UTXO snapshots
pub struct AssumeUtxoManager {
    /// Data directory for storing snapshots
    data_dir: std::path::PathBuf,
    /// Known snapshot hashes (height -> expected_hash)
    known_snapshots: HashMap<u64, Hash>,
    /// Current loaded snapshot (if any)
    loaded_snapshot: Option<SnapshotMetadata>,
    /// Background validation progress (height validated up to)
    background_validated_height: u64,
}

impl AssumeUtxoManager {
    /// Create a new AssumeUTXO manager
    pub fn new(data_dir: impl Into<std::path::PathBuf>) -> Self {
        Self::new_for_network(data_dir, "mainnet")
    }

    /// Create a manager whose known snapshot hashes come from `network`.
    pub fn new_for_network(data_dir: impl Into<std::path::PathBuf>, network: &str) -> Self {
        let data_dir = data_dir.into();
        let mut known_snapshots = HashMap::new();

        let table = match network.to_lowercase().as_str() {
            "testnet" | "testnet3" => TESTNET_ASSUMEUTXO_SNAPSHOTS,
            _ => MAINNET_ASSUMEUTXO_SNAPSHOTS,
        };
        for &(height, hash_hex) in table {
            if let Ok(hash) = hex::decode(hash_hex)
                && hash.len() == 32
            {
                let mut arr = [0u8; 32];
                arr.copy_from_slice(&hash);
                known_snapshots.insert(height, arr);
            }
        }

        Self {
            data_dir,
            known_snapshots,
            loaded_snapshot: None,
            background_validated_height: 0,
        }
    }

    /// Get the snapshot file path for a given height
    fn snapshot_path(&self, height: u64) -> std::path::PathBuf {
        self.data_dir.join(format!("utxo_snapshot_{height}.dat"))
    }

    /// Check if a snapshot exists for the given height
    pub fn has_snapshot(&self, height: u64) -> bool {
        self.snapshot_path(height).exists()
    }

    /// Get the expected hash for a known snapshot height
    pub fn expected_hash(&self, height: u64) -> Option<&Hash> {
        self.known_snapshots.get(&height)
    }

    /// Get the best available snapshot height
    pub fn best_snapshot_height(&self) -> Option<u64> {
        // Find the highest known snapshot that we have on disk
        self.known_snapshots
            .keys()
            .filter(|&&h| self.has_snapshot(h))
            .max()
            .copied()
    }

    /// Calculate MuHash3072 of a UTXO set for snapshot verification.
    ///
    /// Matches Bitcoin Core gettxoutsetinfo muhash / hash_serialized. Enables
    /// cross-compatibility with Core snapshots and AssumeUTXO validation.
    pub fn calculate_utxo_hash(utxo_set: &UtxoSet) -> Result<Hash> {
        use blvm_muhash::{MuHash3072, serialize_coin_for_muhash};

        let mut muhash = MuHash3072::new();
        for (outpoint, utxo) in utxo_set {
            let height_u32 = utxo.height.min(u32::MAX as u64) as u32;
            let serialized = serialize_coin_for_muhash(
                &outpoint.hash,
                outpoint.index,
                height_u32,
                utxo.is_coinbase,
                utxo.value,
                utxo.script_pubkey.as_ref(),
            );
            muhash.insert_mut(&serialized);
        }
        Ok(muhash.finalize())
    }

    /// Create a UTXO snapshot at the current chain tip
    pub fn create_snapshot(
        &self,
        utxo_set: &UtxoSet,
        block_hash: Hash,
        block_height: u64,
    ) -> Result<SnapshotMetadata> {
        info!("Creating UTXO snapshot at height {}", block_height);

        let utxo_hash = Self::calculate_utxo_hash(utxo_set)?;
        let utxo_count = utxo_set.len() as u64;

        let metadata = SnapshotMetadata {
            version: SNAPSHOT_VERSION,
            block_hash,
            block_height,
            utxo_hash,
            utxo_count,
        };

        // Write snapshot to disk
        let path = self.snapshot_path(block_height);
        std::fs::create_dir_all(&self.data_dir)?;

        let file = File::create(&path).context("Failed to create snapshot file")?;
        let mut writer = BufWriter::new(file);

        // Write header
        writer.write_all(&metadata.version.to_le_bytes())?;
        writer.write_all(&metadata.block_hash)?;
        writer.write_all(&metadata.block_height.to_le_bytes())?;
        writer.write_all(&metadata.utxo_hash)?;
        writer.write_all(&metadata.utxo_count.to_le_bytes())?;

        // Write UTXOs
        for (outpoint, utxo) in utxo_set.iter() {
            // Serialize entry
            let entry = Self::serialize_utxo_entry(outpoint, utxo)?;
            writer.write_all(&(entry.len() as u32).to_le_bytes())?;
            writer.write_all(&entry)?;
        }

        writer.flush()?;

        let file_size = std::fs::metadata(&path)?.len();
        info!(
            "Created snapshot: {} UTXOs, {} bytes compressed at height {}",
            utxo_count, file_size, block_height
        );

        Ok(metadata)
    }

    /// Serialize a UTXO entry for snapshot storage
    fn serialize_utxo_entry(outpoint: &OutPoint, utxo: &UTXO) -> Result<Vec<u8>> {
        let mut buf = Vec::new();

        // Outpoint (index is stored as u32 for Bitcoin compatibility)
        buf.extend_from_slice(&outpoint.hash);
        buf.extend_from_slice(&outpoint.index.to_le_bytes());

        // UTXO (value is i64 Integer, height is u64 Natural)
        buf.extend_from_slice(&utxo.value.to_le_bytes());
        buf.extend_from_slice(&(utxo.script_pubkey.len() as u32).to_le_bytes());
        buf.extend_from_slice(&utxo.script_pubkey);
        buf.push(utxo.is_coinbase as u8);
        buf.extend_from_slice(&utxo.height.to_le_bytes());

        Ok(buf)
    }

    /// Deserialize a UTXO entry from snapshot
    fn deserialize_utxo_entry(data: &[u8]) -> Result<(OutPoint, UTXO)> {
        if data.len() < 56 {
            // 32 (hash) + 4 (index) + 8 (value) + 4 (script_len) + 0 (min script) + 1 (coinbase) + 8 (height) = 57 min
            return Err(anyhow::anyhow!(
                "UTXO entry too short: {} bytes",
                data.len()
            ));
        }

        let mut pos = 0;

        // Outpoint
        let mut hash = [0u8; 32];
        hash.copy_from_slice(&data[pos..pos + 32]);
        pos += 32;

        let index = u32::from_le_bytes(data[pos..pos + 4].try_into()?);
        pos += 4;

        let outpoint = OutPoint { hash, index };

        // UTXO (value is i64, height is u64)
        let value = i64::from_le_bytes(data[pos..pos + 8].try_into()?);
        pos += 8;

        let script_len = u32::from_le_bytes(data[pos..pos + 4].try_into()?) as usize;
        pos += 4;

        if pos + script_len + 1 + 8 > data.len() {
            return Err(anyhow::anyhow!("UTXO entry truncated at script"));
        }

        let script_pubkey =
            blvm_protocol::types::SharedByteString::from(&data[pos..pos + script_len]);
        pos += script_len;

        let is_coinbase = data[pos] != 0;
        pos += 1;

        let height = u64::from_le_bytes(data[pos..pos + 8].try_into()?);
        pos += 8;
        if pos != data.len() {
            return Err(anyhow::anyhow!(
                "UTXO entry has {} trailing bytes",
                data.len() - pos
            ));
        }

        let utxo = UTXO {
            value,
            script_pubkey,
            is_coinbase,
            height,
        };

        Ok((outpoint, utxo))
    }

    /// Load a UTXO snapshot from an arbitrary file path.
    ///
    /// Returns the UTXO set and metadata. Does not verify against known_snapshots.
    pub fn load_snapshot_from_path(&self, path: &Path) -> Result<(UtxoSet, SnapshotMetadata)> {
        if !path.exists() {
            return Err(anyhow::anyhow!(
                "Snapshot file not found: {}",
                path.display()
            ));
        }
        let file = File::open(path).context("Failed to open snapshot file")?;
        let mut reader = BufReader::new(file);
        Self::read_snapshot_from_reader(&mut reader)
    }

    /// Read snapshot from a reader (shared logic for load_snapshot and load_snapshot_from_path).
    fn read_snapshot_from_reader<R: Read>(reader: &mut R) -> Result<(UtxoSet, SnapshotMetadata)> {
        let mut buf4 = [0u8; 4];
        let mut buf8 = [0u8; 8];
        let mut buf32 = [0u8; 32];

        reader.read_exact(&mut buf4)?;
        let version = u32::from_le_bytes(buf4);
        if version != SNAPSHOT_VERSION {
            return Err(anyhow::anyhow!(
                "Unsupported snapshot version: {version} (expected {SNAPSHOT_VERSION})"
            ));
        }

        reader.read_exact(&mut buf32)?;
        let block_hash = buf32;
        reader.read_exact(&mut buf8)?;
        let block_height = u64::from_le_bytes(buf8);
        reader.read_exact(&mut buf32)?;
        let utxo_hash = buf32;
        reader.read_exact(&mut buf8)?;
        let utxo_count = u64::from_le_bytes(buf8);

        let metadata = SnapshotMetadata {
            version,
            block_hash,
            block_height,
            utxo_hash,
            utxo_count,
        };

        const MAX_SNAPSHOT_UTXOS: u64 = 500_000_000;
        const MAX_SNAPSHOT_ENTRY_LEN: usize = 4_000_000;
        if utxo_count > MAX_SNAPSHOT_UTXOS {
            return Err(anyhow::anyhow!(
                "snapshot UTXO count {utxo_count} exceeds {MAX_SNAPSHOT_UTXOS}"
            ));
        }
        let mut utxo_set = UtxoSet::default();
        for i in 0..utxo_count {
            reader.read_exact(&mut buf4)?;
            let entry_len = u32::from_le_bytes(buf4) as usize;
            if entry_len > MAX_SNAPSHOT_ENTRY_LEN {
                return Err(anyhow::anyhow!(
                    "UTXO entry length {entry_len} exceeds {MAX_SNAPSHOT_ENTRY_LEN}"
                ));
            }
            let mut entry = vec![0u8; entry_len];
            reader.read_exact(&mut entry)?;
            let (outpoint, utxo) = Self::deserialize_utxo_entry(&entry)?;
            utxo_set.insert(outpoint, std::sync::Arc::new(utxo));
            if i > 0 && i % 1_000_000 == 0 {
                debug!(
                    "Loaded {} / {} UTXOs ({:.1}%)",
                    i,
                    utxo_count,
                    (i as f64 / utxo_count as f64) * 100.0
                );
            }
        }
        if utxo_set.len() as u64 != utxo_count {
            anyhow::bail!(
                "snapshot count {utxo_count} does not match {} outpoints",
                utxo_set.len()
            );
        }
        let computed = Self::calculate_utxo_hash(&utxo_set)?;
        if computed != utxo_hash {
            anyhow::bail!("snapshot header hash does not match the loaded set");
        }
        Ok((utxo_set, metadata))
    }

    /// Load a UTXO snapshot from disk
    ///
    /// Returns the UTXO set and metadata if the snapshot exists and is valid.
    /// Verifies the hash if we have an expected hash for this height.
    pub fn load_snapshot(&mut self, height: u64) -> Result<(UtxoSet, SnapshotMetadata)> {
        let path = self.snapshot_path(height);
        if !path.exists() {
            return Err(anyhow::anyhow!("No snapshot found for height {height}"));
        }

        info!("Loading UTXO snapshot from height {}", height);

        let file = File::open(&path).context("Failed to open snapshot file")?;
        let mut reader = BufReader::new(file);
        let (utxo_set, metadata) = Self::read_snapshot_from_reader(&mut reader)?;

        // Verify hash if we have an expected value
        if let Some(expected) = self.known_snapshots.get(&height) {
            info!("Verifying snapshot hash...");
            let computed = Self::calculate_utxo_hash(&utxo_set)?;
            if &computed != expected {
                return Err(anyhow::anyhow!(
                    "Snapshot hash mismatch at height {}: expected {}, got {}",
                    height,
                    hex::encode(expected),
                    hex::encode(computed)
                ));
            }
            info!("Snapshot hash verified!");
        } else {
            return Err(anyhow::anyhow!(
                "No expected hash for snapshot at height {height}"
            ));
        }
        if metadata.block_height != height {
            return Err(anyhow::anyhow!(
                "snapshot height {} does not match requested height {height}",
                metadata.block_height
            ));
        }

        self.loaded_snapshot = Some(metadata.clone());

        info!(
            "Loaded {} UTXOs from snapshot at height {} (block: {})",
            utxo_set.len(),
            metadata.block_height,
            hex::encode(metadata.block_hash)
        );

        Ok((utxo_set, metadata))
    }

    /// Get the currently loaded snapshot metadata
    pub fn loaded_snapshot(&self) -> Option<&SnapshotMetadata> {
        self.loaded_snapshot.as_ref()
    }

    /// Check if we're using an assumeutxo snapshot (background validation not complete)
    pub fn is_using_snapshot(&self) -> bool {
        self.loaded_snapshot.is_some()
            && self
                .loaded_snapshot
                .as_ref()
                .map(|s| s.block_height)
                .unwrap_or(0)
                > self.background_validated_height
    }

    /// Update background validation progress
    pub fn set_background_validated_height(&mut self, height: u64) {
        self.background_validated_height = height;

        // Check if we've caught up to the snapshot
        if let Some(snapshot) = &self.loaded_snapshot
            && height >= snapshot.block_height
        {
            info!(
                "Background validation complete! Validated up to snapshot height {}",
                snapshot.block_height
            );
        }
    }

    /// Get background validation progress
    pub fn background_validated_height(&self) -> u64 {
        self.background_validated_height
    }

    /// Get snapshot directory
    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn create_test_utxo_set() -> UtxoSet {
        let mut utxo_set = UtxoSet::default();

        // Add some test UTXOs
        for i in 0..100u32 {
            let mut hash = [0u8; 32];
            hash[0..4].copy_from_slice(&i.to_le_bytes());

            let outpoint = OutPoint { hash, index: 0 };
            let utxo = UTXO {
                value: 50_000_000 * (i as i64 + 1), // 0.5 BTC * (i+1)
                script_pubkey: vec![
                    blvm_protocol::opcodes::OP_DUP,
                    blvm_protocol::opcodes::OP_HASH160,
                    blvm_protocol::opcodes::PUSH_20_BYTES,
                    0x00, // placeholder hash byte (abbreviated P2PKH)
                    blvm_protocol::opcodes::OP_EQUALVERIFY,
                    blvm_protocol::opcodes::OP_CHECKSIG,
                ]
                .into(), // P2PKH placeholder
                is_coinbase: i == 0,
                height: 100 + i as u64,
            };

            utxo_set.insert(outpoint, std::sync::Arc::new(utxo));
        }

        utxo_set
    }

    #[test]
    fn snapshot_entry_longer_than_four_million_bytes_is_rejected() {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&SNAPSHOT_VERSION.to_le_bytes());
        bytes.extend_from_slice(&[0u8; 32]);
        bytes.extend_from_slice(&0u64.to_le_bytes());
        bytes.extend_from_slice(&[0u8; 32]);
        bytes.extend_from_slice(&1u64.to_le_bytes());
        bytes.extend_from_slice(&4_000_001u32.to_le_bytes());
        let err = AssumeUtxoManager::read_snapshot_from_reader(&mut std::io::Cursor::new(bytes))
            .expect_err("an oversized entry must fail before it is read");
        assert!(err.to_string().contains("exceeds 4000000"), "{err}");
    }

    #[test]
    fn snapshot_header_with_huge_count_fails_on_the_first_missing_entry() {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&SNAPSHOT_VERSION.to_le_bytes());
        bytes.extend_from_slice(&[0u8; 32]);
        bytes.extend_from_slice(&0u64.to_le_bytes());
        bytes.extend_from_slice(&[0u8; 32]);
        bytes.extend_from_slice(&500_000_000u64.to_le_bytes());
        assert_eq!(bytes.len(), 84);
        let err = AssumeUtxoManager::read_snapshot_from_reader(&mut std::io::Cursor::new(bytes))
            .expect_err("a short snapshot must fail on the first missing entry");
        let msg = err.to_string();
        assert!(
            msg.contains("failed to fill whole buffer")
                || msg.contains("UnexpectedEof")
                || msg.contains("failed to fill"),
            "{msg}"
        );
    }

    #[test]
    fn test_snapshot_roundtrip() {
        let dir = tempdir().unwrap();
        let manager = AssumeUtxoManager::new(dir.path());

        let utxo_set = create_test_utxo_set();
        let block_hash = [1u8; 32];
        let height = 800_000u64;

        // Create snapshot
        let metadata = manager
            .create_snapshot(&utxo_set, block_hash, height)
            .unwrap();
        assert_eq!(metadata.utxo_count, 100);
        assert_eq!(metadata.block_height, height);

        // Load snapshot
        let mut manager2 = AssumeUtxoManager::new(dir.path());
        let path = dir.path().join(format!("utxo_snapshot_{height}.dat"));
        let (loaded_set, loaded_metadata) = manager2.load_snapshot_from_path(&path).unwrap();
        assert!(manager2.load_snapshot(height).is_err());

        assert_eq!(loaded_set.len(), utxo_set.len());
        assert_eq!(loaded_metadata.block_height, metadata.block_height);
        assert_eq!(loaded_metadata.utxo_hash, metadata.utxo_hash);

        // Verify contents match
        for (outpoint, utxo) in utxo_set.iter() {
            let loaded_utxo = loaded_set.get(outpoint).expect("UTXO not found");
            assert_eq!(loaded_utxo.value, utxo.value);
            assert_eq!(loaded_utxo.script_pubkey, utxo.script_pubkey);
            assert_eq!(loaded_utxo.is_coinbase, utxo.is_coinbase);
            assert_eq!(loaded_utxo.height, utxo.height);
        }
    }

    #[test]
    fn test_utxo_hash_deterministic() {
        let utxo_set = create_test_utxo_set();

        let hash1 = AssumeUtxoManager::calculate_utxo_hash(&utxo_set).unwrap();
        let hash2 = AssumeUtxoManager::calculate_utxo_hash(&utxo_set).unwrap();

        assert_eq!(hash1, hash2, "Hash should be deterministic");
    }

    #[test]
    fn utxo_hash_ignores_insertion_order() {
        use blvm_protocol::{OutPoint, UTXO};
        use std::sync::Arc;

        let coin = |byte: u8| {
            (
                OutPoint {
                    hash: [byte; 32],
                    index: 0,
                },
                Arc::new(UTXO {
                    value: 50_000,
                    script_pubkey: vec![0x51].into(),
                    height: 1,
                    is_coinbase: false,
                }),
            )
        };
        let (left_out, left_coin) = coin(1);
        let (right_out, right_coin) = coin(2);
        let mut forward = blvm_protocol::UtxoSet::default();
        forward.insert(left_out, Arc::clone(&left_coin));
        forward.insert(right_out, Arc::clone(&right_coin));
        let mut reverse = blvm_protocol::UtxoSet::default();
        reverse.insert(right_out, right_coin);
        reverse.insert(left_out, left_coin);
        assert_eq!(
            AssumeUtxoManager::calculate_utxo_hash(&forward).unwrap(),
            AssumeUtxoManager::calculate_utxo_hash(&reverse).unwrap()
        );
    }

    #[test]
    fn commitment_mismatch_persists_failed_and_the_next_start_refuses() {
        let dir = tempdir().unwrap();
        assert!(!active_chainstate_refused(dir.path()));
        persist_commitment_failed(dir.path()).unwrap();
        let status =
            std::fs::read_to_string(chainstate_snapshot_dir(dir.path()).join("commitment"))
                .unwrap();
        assert_eq!(status, COMMITMENT_FAILED);
        assert!(active_chainstate_refused(dir.path()));
    }

    #[test]
    fn snapshot_seeds_do_not_include_height_965000() {
        for network in [
            "mainnet",
            "bitcoinv1",
            "testnet",
            "testnet3",
            "signet",
            "regtest",
        ] {
            assert!(
                !has_snapshot_height(network, 965_000),
                "{network} lists height 965000"
            );
        }
    }

    #[test]
    fn test_has_snapshot() {
        let dir = tempdir().unwrap();
        let manager = AssumeUtxoManager::new(dir.path());

        assert!(!manager.has_snapshot(800_000));

        // Create a snapshot
        let utxo_set = create_test_utxo_set();
        manager
            .create_snapshot(&utxo_set, [0u8; 32], 800_000)
            .unwrap();

        assert!(manager.has_snapshot(800_000));
    }

    #[test]
    fn assumeutxo_trust_anchor_without_a_hash_is_refused() {
        let dir = tempdir().unwrap();
        let block_hash = [0x01u8; 32];
        let utxo_set = create_test_utxo_set();
        let manager = AssumeUtxoManager::new(dir.path());
        manager.create_snapshot(&utxo_set, block_hash, 100).unwrap();
        assert!(dir.path().join("utxo_snapshot_100.dat").exists());

        let anchor = open_trust_anchor_snapshot(dir.path(), "regtest", &block_hash);
        assert!(
            anchor.is_err(),
            "startup must not apply utxo_snapshot_100.dat, got {anchor:?}"
        );

        let mut round_trip = AssumeUtxoManager::new(dir.path());
        assert!(round_trip.load_snapshot(100).is_err());
        assert!(
            round_trip
                .load_snapshot_from_path(&dir.path().join("utxo_snapshot_100.dat"))
                .is_ok()
        );

        let manager = AssumeUtxoManager::new(dir.path());
        manager
            .create_snapshot(&utxo_set, [2u8; 32], 840_000)
            .unwrap();
        let mut checked = AssumeUtxoManager::new(dir.path());
        let mismatch = checked.load_snapshot(840_000);
        assert!(
            mismatch.is_err(),
            "a compiled hash must still reject a different file, got {mismatch:?}"
        );

        let manager = AssumeUtxoManager::new(dir.path());
        manager
            .create_snapshot(&utxo_set, [3u8; 32], 800_000)
            .unwrap();
        let mut written = AssumeUtxoManager::new(dir.path());
        assert!(written.load_snapshot(800_000).is_err());
        assert!(
            written
                .load_snapshot_from_path(&dir.path().join("utxo_snapshot_800000.dat"))
                .is_ok()
        );
    }

    #[test]
    fn a_present_commitment_file_refuses_startup() {
        let dir = tempdir().unwrap();
        assert!(!active_chainstate_refused(dir.path()));
        persist_commitment_failed(dir.path()).unwrap();
        assert!(active_chainstate_refused(dir.path()));
        let path = dir.path().join("chainstate_snapshot").join("commitment");
        std::fs::write(&path, b"Fail").unwrap();
        assert!(active_chainstate_refused(dir.path()));
        std::fs::write(&path, b"").unwrap();
        assert!(active_chainstate_refused(dir.path()));
        std::fs::write(&path, b"failed").unwrap();
        assert!(active_chainstate_refused(dir.path()));
        std::fs::write(&path, b"Failed extra").unwrap();
        assert!(active_chainstate_refused(dir.path()));
        std::fs::remove_file(&path).unwrap();
        assert!(!active_chainstate_refused(dir.path()));
    }

    #[test]
    fn snapshot_entry_rejects_bytes_after_the_height() {
        let outpoint = OutPoint {
            hash: [1u8; 32],
            index: 1,
        };
        let utxo = UTXO {
            value: 1,
            script_pubkey: vec![0x51].into(),
            height: 1,
            is_coinbase: true,
        };
        let bytes = AssumeUtxoManager::serialize_utxo_entry(&outpoint, &utxo).unwrap();
        assert!(AssumeUtxoManager::deserialize_utxo_entry(&bytes).is_ok());
        let mut extra = bytes.clone();
        extra.push(0xff);
        assert!(AssumeUtxoManager::deserialize_utxo_entry(&extra).is_err());
    }

    #[test]
    fn snapshot_count_and_header_hash_must_match_the_set() {
        let mut set = UtxoSet::default();
        let outpoint = OutPoint {
            hash: [1u8; 32],
            index: 0,
        };
        let utxo = UTXO {
            value: 1,
            script_pubkey: vec![0x51].into(),
            height: 1,
            is_coinbase: false,
        };
        set.insert(outpoint, std::sync::Arc::new(utxo.clone()));
        let entry = AssumeUtxoManager::serialize_utxo_entry(&outpoint, &utxo).unwrap();
        let hash = AssumeUtxoManager::calculate_utxo_hash(&set).unwrap();
        let mut matched = snapshot_bytes(&entry, 1, hash);
        let loaded = AssumeUtxoManager::read_snapshot_from_reader(&mut matched.as_slice());
        assert!(loaded.is_ok(), "{loaded:?}");

        let duplicated = snapshot_bytes(&entry, 2, hash);
        assert!(AssumeUtxoManager::read_snapshot_from_reader(&mut duplicated.as_slice()).is_err());

        let mut wrong = hash;
        wrong[0] ^= 0xff;
        let mismatched = snapshot_bytes(&entry, 1, wrong);
        assert!(AssumeUtxoManager::read_snapshot_from_reader(&mut mismatched.as_slice()).is_err());
    }

    fn snapshot_bytes(entry: &[u8], count: u64, utxo_hash: [u8; 32]) -> Vec<u8> {
        let mut buf = Vec::new();
        buf.extend_from_slice(&SNAPSHOT_VERSION.to_le_bytes());
        buf.extend_from_slice(&[9u8; 32]);
        buf.extend_from_slice(&1u64.to_le_bytes());
        buf.extend_from_slice(&utxo_hash);
        buf.extend_from_slice(&count.to_le_bytes());
        for _ in 0..count {
            buf.extend_from_slice(&(entry.len() as u32).to_le_bytes());
            buf.extend_from_slice(entry);
        }
        buf
    }
}
