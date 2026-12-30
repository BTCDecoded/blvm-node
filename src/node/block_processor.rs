//! Block processing and validation integration
//!
//! Handles parsing blocks from wire format, storing witnesses, and validating
//! blocks with proper witness data and median time-past.

use crate::storage::Storage;
use crate::storage::blockstore::BlockStore;
use crate::utils::current_timestamp;
use anyhow::Result;
use blvm_protocol::serialization::deserialize_block_with_witnesses;
use blvm_protocol::validation::ProtocolValidationContext;
use blvm_protocol::{
    BitcoinProtocolEngine, Block, BlockHeader, ProtocolVersion, UtxoSet, ValidationResult,
    segwit::Witness,
};
use std::sync::Arc;

/// Parse a block from Bitcoin wire format and extract witness data
// CRITICAL FIX: witnesses is now Vec<Vec<Witness>> (one Vec per transaction, each containing one Witness per input)
pub fn parse_block_from_wire(data: &[u8]) -> Result<(Block, Vec<Vec<Witness>>)> {
    let (block, witnesses) = deserialize_block_with_witnesses(data)
        .map_err(|e| anyhow::anyhow!("Failed to parse block from wire format: {e}"))?;

    // Do not compare against serialize_block_with_witnesses length: that re-encode is not
    // byte-identical to the P2P block payload for segwit mainnet blocks (lossy round-trip).

    Ok((block, witnesses))
}

/// Verify that a block's transactions hash to `block.header.merkle_root` and contain
/// no CVE-2012-2459 duplicate-tail merkle tree mutation.
///
/// Security boundary: runs on every untrusted WAN block before persistence (`persist_lane` /
/// `blockstore`) or pipeline admission, preventing a single corrupt or malicious peer from
/// poisoning `data.mdb` with a valid header + invalid body and aborting IBD at validation.
pub fn verify_block_merkle_root(block: &Block) -> bool {
    if block.transactions.is_empty() {
        return false;
    }
    // Compute txids serially via compute_block_tx_ids (reuses one thread-local scratch buffer
    // per thread) instead of blvm_protocol::mining::calculate_merkle_root, which allocates a
    // Vec<Vec<u8>> of 100 KiB prealloc_tx_buffer() slabs per tx (~344 MiB/block × N workers =
    // 1.5–2.2 GiB of 114688B live heap at h=350k+ and oversubscribes the global Rayon pool).
    let tx_ids = blvm_protocol::block::compute_block_tx_ids(block);
    matches!(
        blvm_protocol::mining::calculate_merkle_root_from_tx_ids(&tx_ids),
        Ok(root) if root == block.header.merkle_root
    )
}

/// Empty witness stacks (one per input) for pre-SegWit blocks.
fn empty_witnesses_for_block(block: &Block) -> Vec<Vec<Witness>> {
    block
        .transactions
        .iter()
        .map(|tx| tx.inputs.iter().map(|_| Vec::new()).collect())
        .collect()
}

fn load_witnesses_from_store(
    blockstore: &BlockStore,
    block: &Block,
    height: u64,
    segwit_active: bool,
) -> Result<Vec<Vec<Witness>>> {
    let block_hash = blockstore.get_block_hash(block);
    match blockstore.get_witness(&block_hash)? {
        Some(w) => {
            if w.len() != block.transactions.len() {
                anyhow::bail!(
                    "witness count {} != transaction count {} at height {height}",
                    w.len(),
                    block.transactions.len()
                );
            }
            Ok(w)
        }
        None if !segwit_active => Ok(empty_witnesses_for_block(block)),
        None => anyhow::bail!("missing witness data for block at height {height}"),
    }
}

/// Load witnesses for validation using consensus network fork activation (height-based).
pub fn load_witnesses_for_block_network(
    blockstore: &BlockStore,
    block: &Block,
    height: u64,
    network: blvm_protocol::types::Network,
) -> Result<Vec<Vec<Witness>>> {
    use blvm_consensus::activation::IsForkActive;
    use blvm_consensus::block::BlockValidationContext;
    use blvm_consensus::types::ForkId;

    let ctx = BlockValidationContext::for_network(network);
    let segwit_active = ctx.is_fork_active(ForkId::SegWit, height);
    load_witnesses_from_store(blockstore, block, height, segwit_active)
}

/// Load witnesses for validation. Pre-SegWit: synthesize empty stacks when not stored.
/// Post-SegWit: absent blockstore entry is an error (fail closed). Stored all-empty stacks
/// are valid (e.g. coinbase-only blocks).
pub fn load_witnesses_for_block(
    blockstore: &BlockStore,
    block: &Block,
    height: u64,
    protocol_version: ProtocolVersion,
) -> Result<Vec<Vec<Witness>>> {
    load_witnesses_for_block_network(
        blockstore,
        block,
        height,
        protocol_version.consensus_network(),
    )
}

/// Store a block with its witnesses and update recent headers
pub fn store_block_with_context(
    blockstore: &BlockStore,
    block: &Block,
    witnesses: &[Vec<Witness>], // CRITICAL FIX: Changed from &[Witness] to &[Vec<Witness>]
    height: u64,
) -> Result<()> {
    blockstore.store_block_with_witness(block, witnesses, height)?;
    let block_hash = blockstore.get_block_hash(block);
    blockstore.store_height(height, &block_hash)?;
    Ok(())
}

/// Store a block with its witnesses, update recent headers, and index transactions
/// This is the preferred method when Storage is available for transaction indexing
pub fn store_block_with_context_and_index(
    blockstore: &BlockStore,
    storage: Option<&Arc<Storage>>,
    block: &Block,
    witnesses: &[Vec<Witness>], // CRITICAL FIX: Changed from &[Witness] to &[Vec<Witness>]
    height: u64,
    record_active_height: bool,
) -> Result<()> {
    if record_active_height {
        store_block_with_context(blockstore, block, witnesses, height)?;
    } else {
        // Body storage also writes the height index. Put the active entry back
        // when this block is a sibling of the block already at `height`.
        let previous = blockstore.get_hash_by_height(height)?;
        let previous_header = if previous.is_some() {
            blockstore.get_header_at_height(height)?
        } else {
            None
        };
        blockstore.store_block_with_witness(block, witnesses, height)?;
        let block_hash = blockstore.get_block_hash(block);
        if let Some(prev) = previous
            && prev != block_hash
        {
            blockstore.store_height(height, &prev)?;
            if let Some(header) = previous_header {
                blockstore.store_recent_header(height, &header)?;
            }
        } else if previous.is_none() {
            blockstore.clear_height_index(height)?;
        }
        blockstore.store_hash_height(height, &block_hash)?;
    }

    // Index transactions if storage is available. Side-chain stores keep the
    // body and hash-to-height row, and leave txindex on the active chain.
    if let Some(storage) = storage {
        let block_hash = blockstore.get_block_hash(block);
        if record_active_height {
            if let Err(e) = storage.index_block(block, &block_hash, height) {
                // Log error but don't fail block storage if indexing fails
                tracing::warn!("Failed to index block transactions: {}", e);
            }
            let txindex = storage.transactions();
            for (tx, wits) in block.transactions.iter().zip(witnesses.iter()) {
                let _ = txindex.index_wtxid(tx, Some(wits.as_slice()));
            }
            #[cfg(feature = "production")]
            if txindex.address_index_enabled()
                && let Ok(Some(undo)) = blockstore.get_undo_log(&block_hash)
            {
                index_block_spends(&txindex, block, &undo);
            }
        }
        storage
            .chain()
            .record_connected_block(&block_hash, height, &block.header.prev_block_hash)
            .map_err(|e| {
                anyhow::anyhow!("Failed to record block at height {height} in chain index: {e}")
            })?;
    }

    Ok(())
}

/// Record what each transaction of a connected block spends in the address index.
///
/// Recording the same block again leaves the totals unchanged.
#[cfg(feature = "production")]
pub(crate) fn index_block_spends(
    txindex: &crate::storage::txindex::TxIndex,
    block: &Block,
    undo: &blvm_consensus::reorganization::BlockUndoLog,
) {
    if !txindex.address_index_enabled() {
        return;
    }
    // An output created and spent in this block has its creation entry first.
    let mut spent = rustc_hash::FxHashMap::default();
    for entry in &undo.entries {
        if let Some(prev) = &entry.previous_utxo {
            spent.entry(entry.outpoint).or_insert(prev);
        }
    }
    let ids: Vec<blvm_protocol::Hash> = block
        .transactions
        .iter()
        .map(blvm_protocol::block::calculate_tx_id)
        .collect();
    let position: rustc_hash::FxHashMap<_, _> =
        ids.iter().enumerate().map(|(i, id)| (*id, i)).collect();
    for (at, (tx, tx_hash)) in block.transactions.iter().zip(&ids).enumerate() {
        let mut totals: rustc_hash::FxHashMap<&[u8], i64> = Default::default();
        for input in tx.inputs.iter() {
            let (script, value): (&[u8], i64) = if let Some(prev) = spent.get(&input.prevout) {
                (prev.script_pubkey.as_ref(), prev.value)
            } else if let Some(prev) = position
                .get(&input.prevout.hash)
                .filter(|parent| **parent < at)
                .and_then(|parent| {
                    block.transactions[*parent]
                        .outputs
                        .get(input.prevout.index as usize)
                })
            {
                (prev.script_pubkey.as_slice(), prev.value)
            } else {
                continue;
            };
            if !(0..=blvm_protocol::constants::MAX_MONEY).contains(&value) {
                continue;
            }
            let total = totals.entry(script).or_default();
            *total = total.saturating_add(value);
        }
        for (script, total) in totals {
            if let Err(e) = txindex.set_spend(script, total, tx_hash) {
                tracing::warn!("Failed to index a spend: {e}");
            }
        }
    }
}

/// Headers whose median is the time bound for a block at `height`.
///
/// The bound is the median of the ancestors, so the window ends at `height - 1`.
/// The tip's `recent_headers` window is a different chain once this block is not
/// the next block after the tip.
pub(crate) fn mtp_headers_before(blockstore: &BlockStore, height: u64) -> Option<Vec<BlockHeader>> {
    if height == 0 {
        return None;
    }
    blockstore
        .headers_back_from(height - 1, 11)
        .ok()
        .filter(|headers| !headers.is_empty())
}

/// Up to 11 ancestor headers ending at `prev_block_hash` (oldest-to-newest).
///
/// Walks `prev_block_hash` links so side-chain blocks compute BIP113 MTP from
/// their own fork ancestry rather than the active main chain at `height - 1`.
pub(crate) fn mtp_headers_before_ancestry(
    blockstore: &BlockStore,
    prev_block_hash: &blvm_protocol::Hash,
    height: u64,
) -> Option<Vec<BlockHeader>> {
    if height == 0 {
        return None;
    }
    let mut rev = Vec::with_capacity(11);
    let mut cursor = *prev_block_hash;
    while rev.len() < 11 {
        let Some(header) = blockstore.get_header(&cursor).ok().flatten() else {
            break;
        };
        let parent = header.prev_block_hash;
        rev.push(header);
        if parent == [0u8; 32] || parent == cursor {
            break;
        }
        cursor = parent;
    }
    if rev.is_empty() {
        return None;
    }
    rev.reverse();
    Some(rev)
}

fn protocol_validation_context_with_time(
    protocol_version: ProtocolVersion,
    height: u64,
    median_time_past: u64,
    network_time: u64,
) -> Result<ProtocolValidationContext> {
    let mut context = ProtocolValidationContext::new(protocol_version, height)?;
    context.median_time_past = median_time_past;
    context.network_time = network_time;
    Ok(context)
}

/// Retrieve witnesses and headers for block validation
// CRITICAL FIX: witnesses is now Vec<Vec<Witness>> (one Vec per transaction, each containing one Witness per input)
pub fn prepare_block_validation_context(
    blockstore: &BlockStore,
    block: &Block,
    current_height: u64,
    protocol_version: ProtocolVersion,
) -> Result<(Vec<Vec<Witness>>, Option<Vec<BlockHeader>>)> {
    let witnesses = load_witnesses_for_block(blockstore, block, current_height, protocol_version)?;

    let recent_headers = mtp_headers_before(blockstore, current_height);

    Ok((witnesses, recent_headers))
}

/// Reject when H08 fails and a parent header is available at `height - 1`.
pub(crate) fn reject_if_bad_prev_hash(
    blockstore: &BlockStore,
    block: &Block,
    height: u64,
) -> Result<Option<ValidationResult>> {
    reject_if_bad_prev_hash_header(blockstore, &block.header, height)
}

pub(crate) fn reject_if_bad_prev_hash_header(
    blockstore: &BlockStore,
    header: &blvm_protocol::BlockHeader,
    height: u64,
) -> Result<Option<ValidationResult>> {
    if height == 0 {
        return Ok(None);
    }
    if let Some(parent) = blockstore.get_header_at_height(height - 1)?
        && !blvm_consensus::block::validate_prev_block_hash(header, &parent)
    {
        return Ok(Some(ValidationResult::Invalid(
            "Block prev_block_hash does not match parent header hash".to_string(),
        )));
    }
    Ok(None)
}

/// Strict connect context for one block, or the earlier hand-filled context at height 0.
///
/// Height 0 has no ancestors, and the node has never applied a time context there.
/// Above it, inputs the strict constructor refuses are missing chain data, so they
/// come back as [`blvm_protocol::ConsensusError::ContextUnavailable`].
pub(crate) fn strict_or_legacy_context(
    inputs: blvm_protocol::block::StrictConnectInputs,
    strict: impl FnOnce(
        blvm_protocol::block::StrictConnectInputs,
    ) -> std::result::Result<
        blvm_protocol::block::BlockValidationContext,
        blvm_protocol::ConsensusError,
    >,
    legacy: impl FnOnce() -> blvm_protocol::block::BlockValidationContext,
) -> std::result::Result<blvm_protocol::block::BlockValidationContext, blvm_protocol::ConsensusError>
{
    use blvm_protocol::ConsensusError;
    if inputs.height > 0 {
        return strict(inputs).map_err(|err| match err {
            ConsensusError::ContextUnavailable(_) => err,
            other => ConsensusError::ContextUnavailable(other.to_string().into()),
        });
    }
    let mut ctx = legacy();
    ctx.sequence_prev_mtp = Some(inputs.sequence_prev_mtp);
    ctx.difficulty_ancestor = Some(inputs.difficulty_ancestor);
    ctx.bip34_hash_matches = inputs.bip34_hash_matches;
    Ok(ctx)
}

/// True when validation stopped because chain data was missing or unreadable.
/// The block was not judged, so it stays unmarked and can be tried again.
pub(crate) fn is_context_unavailable(err: &anyhow::Error) -> bool {
    use blvm_protocol::{ConsensusError, ProtocolError};
    err.chain().any(|cause| {
        matches!(
            cause.downcast_ref::<ConsensusError>(),
            Some(ConsensusError::ContextUnavailable(_))
        ) || matches!(
            cause.downcast_ref::<ProtocolError>(),
            Some(ProtocolError::Consensus(
                ConsensusError::ContextUnavailable(_)
            ))
        )
    })
}

/// Validate a block using protocol validation with proper witness data and headers
///
/// Protocol checks run first, then consensus `connect_block`. The connect
/// context carries the stored BIP34 hash match so the duplicate-txid lookup
/// can skip in the window after that block.
pub fn validate_block_with_context(
    blockstore: &BlockStore,
    protocol: &BitcoinProtocolEngine,
    block: &Block,
    witnesses: &[Vec<Witness>], // CRITICAL FIX: Changed from &[Witness] to &[Vec<Witness>]
    utxo_set: &mut UtxoSet,
    height: u64,
) -> Result<ValidationResult> {
    if let Some(invalid) = reject_if_bad_prev_hash(blockstore, block, height)? {
        return Ok(invalid);
    }

    let recent_headers = mtp_headers_before(blockstore, height);

    // Compute median time-past (BIP113) from recent headers, if available
    let median_time_past = recent_headers
        .as_ref()
        .map(|headers| blvm_protocol::bip113::get_median_time_past(headers))
        .unwrap_or(0);

    // Use the node's time utility as the single source of network time.
    // This can later be upgraded to adjusted network time without touching consensus.
    let network_time = current_timestamp();

    // Create protocol validation context and populate time fields
    let context = protocol_validation_context_with_time(
        protocol.get_protocol_version(),
        height,
        median_time_past,
        network_time,
    )?;

    // Protocol checks first, then consensus connect. The connect context has to
    // carry the stored BIP34 hash match: `connect_block` skips the duplicate-txid
    // lookup only when that flag is set.
    let protocol_result = protocol
        .validate_block_with_protocol_and_witnesses(block, witnesses, utxo_set, height, &context)?;
    if !matches!(protocol_result, ValidationResult::Valid) {
        return Ok(protocol_result);
    }

    let network = protocol.get_protocol_version().consensus_network();
    let consensus_ctx = strict_or_legacy_context(
        blvm_protocol::block::StrictConnectInputs {
            height,
            network,
            network_time,
            median_time_past,
            difficulty_ancestor: blockstore.difficulty_ancestor_lookup(),
            sequence_prev_mtp: blockstore.sequence_prev_mtp_lookup(),
            bip34_hash_matches: crate::node::sync::bip34_activation_hash_matches_blockstore(
                blockstore, network,
            ),
            signet_challenge: None,
            bip54_activation_override: None,
            bip54_boundary: None,
        },
        |inputs| {
            protocol
                .strict_connect_block_validation_context(inputs)
                .map_err(|err| match err {
                    blvm_protocol::ProtocolError::Consensus(err) => err,
                    other => {
                        blvm_protocol::ConsensusError::ContextUnavailable(other.to_string().into())
                    }
                })
        },
        || protocol.connect_block_validation_context(recent_headers.as_deref(), network_time),
    )?;
    let owned_utxo = std::mem::take(utxo_set);
    let (result, new_utxo_set, _undo_log) =
        blvm_consensus::block::connect_block(block, witnesses, owned_utxo, height, &consensus_ctx)?;
    *utxo_set = new_utxo_set;
    Ok(result)
}

/// Protocol-only validation (no UTXO connect). Use for side-chain blocks stored
/// without becoming the active tip; full connect runs during reorg.
#[cfg(feature = "production")]
pub fn validate_block_protocol_only(
    blockstore: &BlockStore,
    protocol: &BitcoinProtocolEngine,
    block: &Block,
    witnesses: &[Vec<Witness>],
    height: u64,
    utxo_set: &UtxoSet,
) -> Result<ValidationResult> {
    let recent_headers =
        mtp_headers_before_ancestry(blockstore, &block.header.prev_block_hash, height);

    let median_time_past = recent_headers
        .as_ref()
        .map(|headers| blvm_protocol::bip113::get_median_time_past(headers))
        .unwrap_or(0);
    let network_time = current_timestamp();

    let context = protocol_validation_context_with_time(
        protocol.get_protocol_version(),
        height,
        median_time_past,
        network_time,
    )?;

    if !verify_block_merkle_root(block) {
        return Ok(ValidationResult::Invalid(
            "Invalid block merkle root".to_string(),
        ));
    }

    protocol
        .validate_block_with_protocol_and_witnesses(block, witnesses, utxo_set, height, &context)
        .map_err(Into::into)
}

/// Validate and connect a block, returning the consensus undo log for persistence.
#[cfg(feature = "production")]
pub fn validate_block_with_context_and_undo(
    blockstore: &BlockStore,
    protocol: &BitcoinProtocolEngine,
    block: &Block,
    witnesses: &[Vec<Witness>],
    utxo_set: &mut UtxoSet,
    height: u64,
) -> Result<(
    ValidationResult,
    UtxoSet,
    blvm_consensus::reorganization::BlockUndoLog,
)> {
    if let Some(invalid) = reject_if_bad_prev_hash(blockstore, block, height)? {
        return Ok((
            invalid,
            utxo_set.clone(),
            blvm_consensus::reorganization::BlockUndoLog::new(),
        ));
    }

    let recent_headers = mtp_headers_before(blockstore, height);

    let median_time_past = recent_headers
        .as_ref()
        .map(|headers| blvm_protocol::bip113::get_median_time_past(headers))
        .unwrap_or(0);
    let network_time = current_timestamp();

    let context = protocol_validation_context_with_time(
        protocol.get_protocol_version(),
        height,
        median_time_past,
        network_time,
    )?;

    let protocol_result = protocol
        .validate_block_with_protocol_and_witnesses(block, witnesses, utxo_set, height, &context)?;
    if !matches!(protocol_result, ValidationResult::Valid) {
        return Ok((
            protocol_result,
            utxo_set.clone(),
            blvm_consensus::reorganization::BlockUndoLog::new(),
        ));
    }

    let network = protocol.get_protocol_version().consensus_network();
    let consensus_ctx = strict_or_legacy_context(
        blvm_protocol::block::StrictConnectInputs {
            height,
            network,
            network_time,
            median_time_past,
            difficulty_ancestor: blockstore.difficulty_ancestor_lookup(),
            sequence_prev_mtp: blockstore.sequence_prev_mtp_lookup(),
            bip34_hash_matches: crate::node::sync::bip34_activation_hash_matches_blockstore(
                blockstore, network,
            ),
            signet_challenge: None,
            bip54_activation_override: None,
            bip54_boundary: None,
        },
        |inputs| {
            protocol
                .strict_connect_block_validation_context(inputs)
                .map_err(|err| match err {
                    blvm_protocol::ProtocolError::Consensus(err) => err,
                    other => {
                        blvm_protocol::ConsensusError::ContextUnavailable(other.to_string().into())
                    }
                })
        },
        || protocol.connect_block_validation_context(recent_headers.as_deref(), network_time),
    )?;
    let owned_utxo = std::mem::take(utxo_set);
    let (result, new_utxo_set, undo_log) =
        blvm_consensus::block::connect_block(block, witnesses, owned_utxo, height, &consensus_ctx)?;
    *utxo_set = new_utxo_set;
    Ok((result, std::mem::take(utxo_set), undo_log))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::database::{create_database, default_backend};
    use blvm_protocol::{OutPoint, Transaction, TransactionInput, TransactionOutput, UTXO};

    fn tx(prevout: OutPoint, script_sig: Vec<u8>, sequence: u64, value: i64) -> Transaction {
        Transaction {
            version: 2,
            inputs: vec![TransactionInput {
                prevout,
                script_sig,
                sequence,
            }]
            .into(),
            outputs: vec![TransactionOutput {
                value,
                script_pubkey: vec![0x51],
            }]
            .into(),
            lock_time: 0,
        }
    }

    fn coinbase(height: u64) -> Transaction {
        let null = OutPoint {
            hash: [0; 32],
            index: 0xffff_ffff,
        };
        tx(
            null,
            blvm_protocol::bip_validation::encode_bip34_coinbase_script(height),
            0xffff_ffff,
            5_000_000_000,
        )
    }

    fn mine(prev: [u8; 32], timestamp: u64, txs: Vec<Transaction>) -> Block {
        let mut header = BlockHeader {
            version: 4,
            prev_block_hash: prev,
            merkle_root: blvm_protocol::mining::calculate_merkle_root(&txs).unwrap(),
            timestamp,
            bits: 0x207f_ffff,
            nonce: 0,
        };
        while !blvm_protocol::pow::check_proof_of_work(&header).unwrap() {
            header.nonce += 1;
        }
        Block {
            header,
            transactions: txs.into_boxed_slice(),
        }
    }

    /// Validate a block at height 20 whose spend locks for `units` * 512 seconds.
    fn validate_time_locked(units: u64) -> ValidationResult {
        let dir = tempfile::TempDir::new().unwrap();
        let db = Arc::from(create_database(dir.path(), default_backend(), None).unwrap());
        let store = BlockStore::new(db).unwrap();
        let mut prev = [0u8; 32];
        for height in 0..20 {
            let block = mine(prev, 1_700_000_000 + height * 100, vec![coinbase(height)]);
            store_block_with_context(&store, &block, &empty_witnesses_for_block(&block), height)
                .unwrap();
            prev = store.get_block_hash(&block);
        }
        let prevout = OutPoint {
            hash: [0x42; 32],
            index: 0,
        };
        let mut utxos = UtxoSet::default();
        utxos.insert(
            prevout,
            Arc::new(UTXO {
                value: 10_000,
                script_pubkey: vec![0x51].into(),
                height: 1,
                is_coinbase: false,
            }),
        );
        let spend = tx(prevout, Vec::new(), 0x0040_0000 | units, 9_000);
        let block = mine(prev, 1_700_002_000, vec![coinbase(20), spend]);
        let engine = BitcoinProtocolEngine::new(ProtocolVersion::Regtest).unwrap();
        validate_block_with_context(
            &store,
            &engine,
            &block,
            &empty_witnesses_for_block(&block),
            &mut utxos,
            20,
        )
        .unwrap()
    }

    #[test]
    fn strict_context_is_used_when_inputs_are_present() {
        use blvm_protocol::block::{BlockValidationContext, StrictConnectInputs};
        use blvm_protocol::types::Network;
        let build = |height: u64, have_parent: bool| {
            let mut fell_back = false;
            let ctx = strict_or_legacy_context(
                StrictConnectInputs {
                    height,
                    network: Network::Mainnet,
                    network_time: 1_700_000_600,
                    median_time_past: 1_700_000_000,
                    difficulty_ancestor: Arc::new(move |_| {
                        have_parent.then_some((0x1d00_ffff, 1_700_000_000))
                    }),
                    sequence_prev_mtp: Arc::new(|_| Some(1_700_000_000)),
                    bip34_hash_matches: true,
                    signet_challenge: None,
                    bip54_activation_override: None,
                    bip54_boundary: None,
                },
                |inputs| BlockValidationContext::strict(inputs),
                || {
                    fell_back = true;
                    BlockValidationContext::for_network(Network::Mainnet)
                },
            );
            let Ok(ctx) = ctx else {
                assert!(!fell_back);
                return true;
            };
            assert!(ctx.difficulty_ancestor.is_some() && ctx.sequence_prev_mtp.is_some());
            assert!(ctx.bip34_hash_matches);
            fell_back
        };
        assert!(!build(20, true));
        assert!(build(20, false));
        assert!(build(0, true));
    }

    #[test]
    fn validate_accepts_elapsed_time_relative_lock() {
        assert_eq!(validate_time_locked(1), ValidationResult::Valid);
    }

    #[test]
    fn validate_rejects_unelapsed_time_relative_lock() {
        let result = validate_time_locked(10);
        assert!(
            matches!(&result, ValidationResult::Invalid(r) if r.contains("not satisfied")),
            "{result:?}"
        );
    }

    /// 150 stored regtest blocks, and a child whose spend has a time-based relative lock.
    fn chain_with_time_locked_child() -> (tempfile::TempDir, BlockStore, Block, UtxoSet) {
        let dir = tempfile::TempDir::new().unwrap();
        let db = Arc::from(create_database(dir.path(), default_backend(), None).unwrap());
        let store = BlockStore::new(db).unwrap();
        let mut prev = [0u8; 32];
        for height in 0..150 {
            let block = mine(prev, 1_700_000_000 + height * 100, vec![coinbase(height)]);
            store_block_with_context(&store, &block, &empty_witnesses_for_block(&block), height)
                .unwrap();
            prev = store.get_block_hash(&block);
        }
        let prevout = OutPoint {
            hash: [0x42; 32],
            index: 0,
        };
        let mut utxos = UtxoSet::default();
        utxos.insert(
            prevout,
            Arc::new(UTXO {
                value: 10_000,
                script_pubkey: vec![0x51].into(),
                height: 20,
                is_coinbase: false,
            }),
        );
        let spend = tx(prevout, Vec::new(), 0x0040_0000 | 1, 9_000);
        let reward = tx(
            OutPoint {
                hash: [0; 32],
                index: 0xffff_ffff,
            },
            blvm_protocol::bip_validation::encode_bip34_coinbase_script(150),
            0xffff_ffff,
            2_500_000_000,
        );
        let block = mine(prev, 1_700_020_000, vec![reward, spend]);
        (dir, store, block, utxos)
    }

    #[cfg(feature = "production")]
    #[test]
    fn ibd_does_not_mark_a_block_invalid_when_lock_time_is_unreadable() {
        use crate::node::parallel_ibd::{
            ParallelIBD, ParallelIBDConfig, should_mark_block_invalid,
        };
        let (_dir, store, block, utxos) = chain_with_time_locked_child();
        let engine = BitcoinProtocolEngine::new(ProtocolVersion::Regtest).unwrap();
        let ibd = ParallelIBD::new(ParallelIBDConfig {
            network: blvm_protocol::types::Network::Regtest,
            ..ParallelIBDConfig::default()
        });
        let wire = blvm_protocol::serialization::serialize_block_with_witnesses(
            &block,
            &empty_witnesses_for_block(&block),
            true,
        );
        let flat = Arc::new(blvm_primitives::FlatBlock::parse(Arc::from(wire)).unwrap());
        let parents: Vec<Arc<BlockHeader>> = store
            .headers_back_from(149, 11)
            .unwrap()
            .into_iter()
            .map(Arc::new)
            .collect();
        let run = || {
            ibd.validate_block_flat_only(
                &store,
                &engine,
                &mut utxos.clone(),
                None,
                &flat,
                150,
                Some(parents.as_slice()),
                1_700_021_000,
                None,
                None,
                None,
                false,
            )
            .map(|_| ())
        };
        run().unwrap();
        store.clear_height_index(19).unwrap();
        let err = run().unwrap_err();
        assert!(
            err.to_string().contains("relative lock time unavailable"),
            "{err:#}"
        );
        assert!(!should_mark_block_invalid(&err), "{err:#}");
    }

    #[test]
    fn failed_lookup_is_an_error_and_can_be_retried() {
        let (_dir, store, block, mut utxos) = chain_with_time_locked_child();
        let engine = BitcoinProtocolEngine::new(ProtocolVersion::Regtest).unwrap();
        let witnesses = empty_witnesses_for_block(&block);
        let before = utxos.clone();
        for missing in [19, 149] {
            let hash = store.get_hash_by_height(missing).unwrap().unwrap();
            store.clear_height_index(missing).unwrap();
            let err =
                validate_block_with_context(&store, &engine, &block, &witnesses, &mut utxos, 150)
                    .expect_err("a failed lookup is not a verdict");
            assert!(
                matches!(
                    err.downcast_ref::<blvm_consensus::ConsensusError>(),
                    Some(blvm_consensus::ConsensusError::ContextUnavailable(_))
                ),
                "{err:#}"
            );
            utxos = before.clone();
            #[cfg(feature = "production")]
            {
                let err = validate_block_with_context_and_undo(
                    &store, &engine, &block, &witnesses, &mut utxos, 150,
                )
                .expect_err("a failed lookup is not a verdict");
                assert!(
                    matches!(
                        err.downcast_ref::<blvm_consensus::ConsensusError>(),
                        Some(blvm_consensus::ConsensusError::ContextUnavailable(_))
                    ),
                    "{err:#}"
                );
                utxos = before.clone();
            }
            store.store_height(missing, &hash).unwrap();
        }
        let result =
            validate_block_with_context(&store, &engine, &block, &witnesses, &mut utxos, 150)
                .unwrap();
        assert_eq!(result, ValidationResult::Valid);
    }
}
