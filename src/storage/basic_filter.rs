//! BIP158 basic-filter spent scripts.
//!
//! The node itself reads filters through `basic_filter_index`, which never walks
//! ancestors. The helpers here keep their earlier behavior for outside callers:
//! spent scripts come from undo, the transaction index, or a walk of ancestor
//! bodies. A missing spent script fails closed.

use crate::storage::Storage;
use anyhow::{Result, anyhow};
use blvm_primitives::FlatBlock;
use blvm_protocol::transaction::is_coinbase;
use blvm_protocol::{Block, Hash, OutPoint};
use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};

static CONNECT_SPENT_SCRIPTS: LazyLock<Mutex<HashMap<Hash, Vec<Vec<u8>>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

static GENESIS_BLOCKS: LazyLock<Vec<(Hash, Block)>> = LazyLock::new(|| {
    use blvm_protocol::types::Network;
    [
        Network::Mainnet,
        Network::Testnet,
        Network::Testnet4,
        Network::Regtest,
        Network::Signet,
    ]
    .into_iter()
    .map(|network| {
        let block = blvm_protocol::block::genesis_block(network);
        (
            crate::storage::hashing::header_double_sha256(&block.header),
            block,
        )
    })
    .collect()
});

/// The genesis block of a known network. Startup stores only its header.
pub(crate) fn known_genesis_block(hash: &Hash) -> Option<Block> {
    GENESIS_BLOCKS
        .iter()
        .find(|(genesis, _)| genesis == hash)
        .map(|(_, block)| block.clone())
}

/// Keep spent scripts captured from the live UTXO during skip-undo connect.
pub fn remember_connect_spent_scripts(hash: Hash, scripts: Vec<Vec<u8>>) {
    CONNECT_SPENT_SCRIPTS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(hash, scripts);
}

/// Drop a remembered skip-undo capture after a failed connect.
pub fn forget_connect_spent_scripts(hash: &Hash) {
    CONNECT_SPENT_SCRIPTS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(hash);
}

/// Take spent scripts captured at skip-undo connect, if present.
pub fn take_connect_spent_scripts(hash: &Hash) -> Option<Vec<Vec<u8>>> {
    CONNECT_SPENT_SCRIPTS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(hash)
}

/// Spent scripts from the live connect view, including intra-block spends.
pub fn spent_scripts_from_connect_view<F>(flat: &FlatBlock, mut lookup: F) -> Result<Vec<Vec<u8>>>
where
    F: FnMut(&OutPoint) -> Option<Vec<u8>>,
{
    let mut scripts = Vec::new();
    let mut created: HashMap<Hash, Vec<Vec<u8>>> = HashMap::new();
    for tx in flat.txs() {
        let txid = tx.tx_id();
        if !tx.is_coinbase() {
            for input in tx.inputs() {
                let prevout = input.prevout();
                let script = if let Some(outputs) = created.get(&prevout.hash) {
                    outputs.get(prevout.index as usize).cloned()
                } else {
                    lookup(&prevout)
                };
                let Some(script) = script else {
                    return Err(anyhow!("spent scripts unavailable for basic filter"));
                };
                scripts.push(script);
            }
        }
        created.insert(
            txid,
            tx.outputs()
                .map(|output| output.script_pubkey().to_vec())
                .collect(),
        );
    }
    Ok(scripts)
}

/// Spent scripts from a stored undo log, when every non-coinbase input has a previous output.
#[cfg(feature = "production")]
pub fn spent_scripts_from_undo(
    undo: &blvm_consensus::reorganization::BlockUndoLog,
    needed: usize,
) -> Option<Vec<Vec<u8>>> {
    let scripts: Vec<Vec<u8>> = undo
        .entries
        .iter()
        .filter_map(|entry| {
            entry
                .previous_utxo
                .as_ref()
                .map(|utxo| utxo.script_pubkey.to_vec())
        })
        .collect();
    (scripts.len() == needed).then_some(scripts)
}

/// Spent previous-output scripts for a basic filter, excluding coinbase inputs.
pub fn spent_scripts_for_basic_filter(storage: &Storage, hash: &Hash) -> Result<Vec<Vec<u8>>> {
    let block = storage
        .blocks()
        .get_block(hash)?
        .ok_or_else(|| anyhow!("block body missing for filter"))?;
    spent_scripts_for_block(storage, hash, &block)
}

fn spent_scripts_for_block(storage: &Storage, hash: &Hash, block: &Block) -> Result<Vec<Vec<u8>>> {
    let needed = non_coinbase_input_count(block);
    if needed == 0 {
        return Ok(Vec::new());
    }

    #[cfg(feature = "production")]
    if let Some(undo) = storage.blocks().get_undo_log(hash)? {
        let scripts: Vec<Vec<u8>> = undo
            .entries
            .iter()
            .filter_map(|entry| {
                entry
                    .previous_utxo
                    .as_ref()
                    .map(|utxo| utxo.script_pubkey.to_vec())
            })
            .collect();
        if scripts.len() == needed {
            return Ok(scripts);
        }
    }

    if let Some(scripts) = spent_scripts_from_txindex(storage, block)?
        && scripts.len() == needed
    {
        return Ok(scripts);
    }

    spent_scripts_from_ancestors(storage, block)
}

fn non_coinbase_input_count(block: &Block) -> usize {
    block
        .transactions
        .iter()
        .filter(|tx| !is_coinbase(tx))
        .map(|tx| tx.inputs.len())
        .sum()
}

fn spent_scripts_from_txindex(storage: &Storage, block: &Block) -> Result<Option<Vec<Vec<u8>>>> {
    let mut scripts = Vec::new();
    let mut created: HashMap<Hash, Vec<Vec<u8>>> = HashMap::new();
    for tx in block.transactions.iter() {
        let txid = blvm_protocol::block::calculate_tx_id(tx);
        if !is_coinbase(tx) {
            for input in tx.inputs.iter() {
                let script = if let Some(outputs) = created.get(&input.prevout.hash) {
                    outputs.get(input.prevout.index as usize).cloned()
                } else {
                    match storage
                        .transactions()
                        .get_transaction(&input.prevout.hash)?
                    {
                        Some(creating) => creating
                            .outputs
                            .get(input.prevout.index as usize)
                            .map(|output| output.script_pubkey.to_vec()),
                        None => return Ok(None),
                    }
                };
                let Some(script) = script else {
                    return Ok(None);
                };
                scripts.push(script);
            }
        }
        created.insert(
            txid,
            tx.outputs
                .iter()
                .map(|output| output.script_pubkey.to_vec())
                .collect(),
        );
    }
    Ok(Some(scripts))
}

fn spent_scripts_from_ancestors(storage: &Storage, block: &Block) -> Result<Vec<Vec<u8>>> {
    let mut slots: Vec<Option<Vec<u8>>> = Vec::new();
    let mut needed: HashMap<Hash, Vec<(u32, usize)>> = HashMap::new();
    let mut created: HashMap<Hash, Vec<Vec<u8>>> = HashMap::new();

    for tx in block.transactions.iter() {
        let txid = blvm_protocol::block::calculate_tx_id(tx);
        if !is_coinbase(tx) {
            for input in tx.inputs.iter() {
                let slot = slots.len();
                slots.push(None);
                if let Some(outputs) = created.get(&input.prevout.hash)
                    && let Some(script) = outputs.get(input.prevout.index as usize)
                {
                    slots[slot] = Some(script.clone());
                } else {
                    needed
                        .entry(input.prevout.hash)
                        .or_default()
                        .push((input.prevout.index, slot));
                }
            }
        }
        created.insert(
            txid,
            tx.outputs
                .iter()
                .map(|output| output.script_pubkey.to_vec())
                .collect(),
        );
    }

    let mut cursor = block.header.prev_block_hash;
    while !needed.is_empty() {
        if cursor == [0u8; 32] {
            break;
        }
        let Some(ancestor) = storage.blocks().get_block(&cursor)? else {
            break;
        };
        for tx in ancestor.transactions.iter() {
            let txid = blvm_protocol::block::calculate_tx_id(tx);
            if let Some(entries) = needed.remove(&txid) {
                for (vout, slot) in entries {
                    let script = tx
                        .outputs
                        .get(vout as usize)
                        .map(|output| output.script_pubkey.to_vec())
                        .ok_or_else(|| anyhow!("spent output index missing"))?;
                    slots[slot] = Some(script);
                }
            }
        }
        cursor = ancestor.header.prev_block_hash;
    }

    if !needed.is_empty() || slots.iter().any(Option::is_none) {
        return Err(anyhow!("spent scripts unavailable for basic filter"));
    }
    Ok(slots
        .into_iter()
        .map(|script| script.expect("filled"))
        .collect())
}
