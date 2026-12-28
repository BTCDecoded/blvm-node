//! Incremental MuHash3072 over the `ibd_utxos` tree during parallel IBD.

use crate::storage::Storage;
use crate::storage::chainstate::ChainState;
use crate::storage::disk_utxo::key_to_outpoint;
use anyhow::{Context, Result};
use blvm_muhash::{MuHash3072, serialize_coin_for_muhash};
use blvm_protocol::types::UTXO;

pub(crate) fn load_ibd_muhash_from_chain(chain: &ChainState) -> Result<MuHash3072> {
    Ok(match chain.get_ibd_utxo_muhash_running()? {
        Some(bytes) => MuHash3072::deserialize_running_state(&bytes),
        None => MuHash3072::new(),
    })
}

/// Fold state for a validation session that starts at `start_height`.
///
/// In commit mode the coins resume from the sealed commit, so the fold must come from that
/// same commit: the periodic chain-info save is at another height. `None` when the commit
/// carries no fold at `start_height - 1`, so the fold cannot resume.
pub(crate) fn resume_ibd_muhash(
    chain: &ChainState,
    engine: Option<&crate::storage::ibd_engine::UtxoDatabase>,
    start_height: u64,
) -> Result<Option<MuHash3072>> {
    let Some(db) = engine.filter(|db| db.commit_mode()) else {
        return load_ibd_muhash_from_chain(chain).map(Some);
    };
    if start_height <= 1 {
        return Ok(Some(MuHash3072::new()));
    }
    let sealed_height = i32::try_from(start_height - 1).context("resume height out of range")?;
    let Some(bytes) = db.sealed_muhash_at(sealed_height)? else {
        return Ok(None);
    };
    let state = <[u8; blvm_muhash::MUHASH_RUNNING_STATE_BYTES]>::try_from(bytes.as_slice())
        .context("sealed MuHash has the wrong length")?;
    Ok(Some(MuHash3072::deserialize_running_state(&state)))
}

/// Reset rolling MuHash bytes to the last completed engine checkpoint snapshot before gap replay.
pub(crate) fn reset_engine_resume_muhash_baseline(
    chain: &ChainState,
    export_height: u64,
) -> Result<()> {
    if export_height == 0 {
        return Ok(());
    }
    if let Some(bytes) = chain.get_engine_export_muhash()? {
        chain
            .persist_ibd_utxo_muhash_running_only(&bytes)
            .with_context(|| {
                format!("reset MuHash baseline to export snapshot at height {export_height}")
            })?;
        tracing::info!(
            "IBD engine: MuHash baseline reset to export snapshot at height {export_height}"
        );
        return Ok(());
    }
    if let Some(tip) = chain.get_engine_validation_tip()?
        && tip > export_height
    {
        tracing::warn!(
            "IBD engine: export MuHash snapshot missing at height {export_height}; \
                 validation_tip={tip} is ahead — run backfill or wait for next checkpoint export"
        );
    }
    Ok(())
}

/// One-shot backfill: scan the resume snapshot and persist `ibd_engine_export_muhash`.
///
/// The active ckpt wins when it has rows. Phase 3 full watermark export clears both
/// ckpt trees and leaves the snapshot in the stored canonical tree (`ibd_utxos`).
/// Safe to run offline against the data directory (node stopped). Idempotent when
/// the export snapshot already exists.
pub fn backfill_engine_export_muhash_if_missing(storage: &Storage) -> Result<bool> {
    use crate::storage::ibd_engine::ckpt_tree_for_slot;
    use crate::storage::utxo_value_codec::decode_utxo_with_codec;

    let chain = storage.chain();
    let export_height = match chain.get_engine_export_height()? {
        Some(h) if h > 0 => h,
        _ => return Ok(false),
    };
    if chain.get_engine_export_muhash()?.is_some() {
        return Ok(false);
    }

    let slot_name = ckpt_tree_for_slot(chain.get_engine_ckpt_slot()?);
    let Some((tree_name, tree)) = storage.open_engine_resume_snapshot()? else {
        anyhow::bail!(
            "cannot backfill export MuHash: {slot_name} empty at export_height={export_height}"
        );
    };

    let codec = storage.utxo_value_codec();
    let t0 = std::time::Instant::now();
    let mut mh = MuHash3072::new();
    let mut count = 0usize;
    for kv in tree.iter() {
        let (key_bytes, val_bytes) = kv?;
        if key_bytes.len() != 40 {
            continue;
        }
        let mut op_key = [0u8; 40];
        op_key.copy_from_slice(&key_bytes);
        let op = key_to_outpoint(&op_key);
        let utxo: UTXO = decode_utxo_with_codec(codec, &val_bytes)?;
        mh.insert_mut(&utxo_muhash_preimage(&op, &utxo));
        count += 1;
        if count.is_multiple_of(5_000_000) {
            tracing::info!(
                "IBD engine MuHash backfill: scanned {} UTXOs from {} ({:.1}s)",
                count,
                tree_name,
                t0.elapsed().as_secs_f64()
            );
        }
    }

    let bytes = mh.serialize_running_state();
    chain.persist_engine_export_muhash_snapshot(&bytes)?;
    chain.persist_ibd_utxo_muhash_running_only(&bytes)?;
    storage.flush()?;

    tracing::info!(
        "IBD engine: backfilled export MuHash from {} at h={} ({} UTXOs, {:.1}s)",
        tree_name,
        export_height,
        count,
        t0.elapsed().as_secs_f64()
    );
    Ok(true)
}

#[inline]
pub(crate) fn apply_snapshot_coin(
    mh: &mut MuHash3072,
    outpoint: &blvm_protocol::types::OutPoint,
    utxo: &UTXO,
    insert: bool,
) {
    let preimage = utxo_muhash_preimage(outpoint, utxo);
    if insert {
        mh.insert_mut(&preimage);
    } else {
        mh.remove_mut(&preimage);
    }
}

fn utxo_muhash_preimage(op: &blvm_protocol::types::OutPoint, utxo: &UTXO) -> Vec<u8> {
    serialize_coin_for_muhash(
        &op.hash,
        op.index,
        utxo.height as u32,
        utxo.is_coinbase,
        utxo.value,
        utxo.script_pubkey.as_ref(),
    )
}

/// Fold one validated block's UTXO delta into a running MuHash (engine IBD hot path).
pub(crate) fn fold_block_utxo_delta_muhash(
    delta: &blvm_protocol::block::UtxoDelta,
    spent_inputs: &blvm_protocol::UtxoSet,
    acc: &mut MuHash3072,
) {
    for (op, utxo) in delta.additions.iter() {
        acc.insert_mut(&utxo_muhash_preimage(op, utxo.as_ref()));
    }
    for dk in delta.deletions.iter() {
        let op = blvm_protocol::utxo_overlay::utxo_deletion_key_to_outpoint(dk);
        if let Some(utxo) = spent_inputs.get(&op) {
            acc.remove_mut(&utxo_muhash_preimage(&op, utxo.as_ref()));
        }
    }
}

/// Engine IBD: fold MuHash from block outputs + spends without building overlay `UtxoDelta`.
pub(crate) fn fold_block_engine_muhash(
    block: &blvm_protocol::Block,
    tx_ids: &[[u8; 32]],
    height: u64,
    session: &crate::storage::ibd_engine::SpendSession,
    acc: &mut MuHash3072,
) {
    fold_block_engine_muhash_with(block, tx_ids, height, acc, |key| {
        session
            .key_to_idx
            .get(key)
            .map(|&idx| &session.details[idx].utxo)
            .or_else(|| session.local_spends.get(key).map(|d| &d.utxo))
    });
}

/// Engine IBD (`P5`): fold MuHash using a map-free [`SortedSpendSession`].
pub(crate) fn fold_block_engine_muhash_sorted(
    block: &blvm_protocol::Block,
    tx_ids: &[[u8; 32]],
    height: u64,
    session: &crate::storage::ibd_engine::SortedSpendSession,
    acc: &mut MuHash3072,
) {
    fold_block_engine_muhash_with(block, tx_ids, height, acc, |key| {
        session.get_by_key_including_local(key)
    });
}

fn fold_block_engine_muhash_with<'a, F>(
    block: &blvm_protocol::Block,
    tx_ids: &[[u8; 32]],
    height: u64,
    acc: &mut MuHash3072,
    lookup: F,
) where
    F: Fn(&crate::storage::ibd_engine::OutputKey) -> Option<&'a UTXO>,
{
    use crate::storage::ibd_engine::types::outpoint_to_output_key;
    use blvm_protocol::transaction::is_coinbase;

    for (ti, tx) in block.transactions.iter().enumerate() {
        if ti >= tx_ids.len() {
            break;
        }
        let tx_id = tx_ids[ti];
        let is_cb = is_coinbase(tx);
        for (oi, out) in tx.outputs.iter().enumerate() {
            if crate::storage::ibd_engine::types::is_provably_unspendable(
                out.script_pubkey.as_ref(),
            ) {
                continue;
            }
            let op = blvm_protocol::types::OutPoint {
                hash: tx_id,
                index: oi as u32,
            };
            let utxo = UTXO {
                value: out.value,
                script_pubkey: out.script_pubkey.clone().into(),
                height,
                is_coinbase: is_cb,
            };
            acc.insert_mut(&utxo_muhash_preimage(&op, &utxo));
        }
    }

    for tx in block.transactions.iter().skip(1) {
        for input in &tx.inputs {
            let op = input.prevout;
            let key = outpoint_to_output_key(&op);
            if let Some(u) = lookup(&key) {
                acc.remove_mut(&utxo_muhash_preimage(&op, u));
            }
        }
    }
}

/// Zero-copy `FlatBlock` variant of [`fold_block_engine_muhash`] (`P7` Phase A).
///
/// Hashes output scripts directly from `FlatBlock`'s wire-backed `Arc<[u8]>` without allocating
/// temporary `UTXO` / `SharedByteString` / `Vec<u8>` clones per created output.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn fold_block_engine_muhash_flat(
    flat: &blvm_primitives::FlatBlock,
    tx_ids: &[[u8; 32]],
    height: u64,
    session: &crate::storage::ibd_engine::SpendSession,
    acc: &mut MuHash3072,
) {
    fold_block_engine_muhash_flat_with(flat, tx_ids, height, acc, |key| {
        session
            .key_to_idx
            .get(key)
            .map(|&idx| &session.details[idx].utxo)
            .or_else(|| session.local_spends.get(key).map(|d| &d.utxo))
    });
}

/// Zero-copy `FlatBlock` + map-free [`SortedSpendSession`] MuHash fold (`P5` + `P7` Phase A).
pub(crate) fn fold_block_engine_muhash_flat_sorted(
    flat: &blvm_primitives::FlatBlock,
    tx_ids: &[[u8; 32]],
    height: u64,
    session: &crate::storage::ibd_engine::SortedSpendSession,
    acc: &mut MuHash3072,
) {
    fold_block_engine_muhash_flat_with(flat, tx_ids, height, acc, |key| {
        session.get_by_key_including_local(key)
    });
}

fn fold_block_engine_muhash_flat_with<'a, F>(
    flat: &blvm_primitives::FlatBlock,
    tx_ids: &[[u8; 32]],
    height: u64,
    acc: &mut MuHash3072,
    lookup: F,
) where
    F: Fn(&crate::storage::ibd_engine::OutputKey) -> Option<&'a UTXO>,
{
    use crate::storage::ibd_engine::types::outpoint_to_output_key;

    for (ti, tx) in flat.txs().enumerate() {
        if ti >= tx_ids.len() {
            break;
        }
        let tx_id = tx_ids[ti];
        let is_cb = tx.is_coinbase();
        for (oi, out) in tx.outputs().enumerate() {
            let script = out.script_pubkey();
            if crate::storage::ibd_engine::types::is_provably_unspendable(script) {
                continue;
            }
            let preimage = serialize_coin_for_muhash(
                &tx_id,
                oi as u32,
                height as u32,
                is_cb,
                out.value(),
                script,
            );
            acc.insert_mut(&preimage);
        }
    }

    for tx in flat.txs().skip(1) {
        for input in tx.inputs() {
            let op = input.prevout();
            let key = outpoint_to_output_key(&op);
            if let Some(u) = lookup(&key) {
                acc.remove_mut(&utxo_muhash_preimage(&op, u));
            }
        }
    }
}

/// Full-tree scan vs persisted rolling MuHash (optional integrity check).
pub(crate) fn verify_ibd_utxo_muhash_startup(storage: &Storage) -> Result<()> {
    let chain = storage.chain();
    let Some(bytes) = chain.get_ibd_utxo_muhash_running()? else {
        tracing::warn!(
            "BLVM_VERIFY_IBD_UTXO_MUHASH: no ibd_utxo_muhash_running in chain_info — skipping verify \
             (legacy DB or before first MuHash checkpoint)"
        );
        return Ok(());
    };

    // Open the IBD UTXO tree from the standalone LMDB when it exists, otherwise fall back to
    // the main storage canonical tree (may be a ckpt after Phase 3 promote).
    let _standalone_db: Option<Box<dyn crate::storage::database::Database>>;
    let tree: std::sync::Arc<dyn crate::storage::database::Tree> = if let Some(root) =
        storage.data_dir()
    {
        let utxo_store_dir = root.join(crate::storage::database::IBD_UTXO_STORE_SUBDIR);
        if utxo_store_dir.exists() {
            match crate::storage::database::create_ibd_utxo_standalone_db(&utxo_store_dir) {
                Ok(db) => match db.open_tree("ibd_utxos") {
                    Ok(t) => {
                        _standalone_db = Some(db);
                        std::sync::Arc::from(t)
                    }
                    Err(e) => {
                        tracing::warn!(
                            "MuHash verify: standalone ibd_utxo open_tree failed ({e}); \
                                 using main storage canonical"
                        );
                        _standalone_db = None;
                        storage.open_ibd_utxo_tree()?
                    }
                },
                Err(e) => {
                    tracing::warn!(
                        "MuHash verify: standalone LMDB open failed ({e}); using main storage canonical"
                    );
                    _standalone_db = None;
                    storage.open_ibd_utxo_tree()?
                }
            }
        } else {
            _standalone_db = None;
            storage.open_ibd_utxo_tree()?
        }
    } else {
        _standalone_db = None;
        storage.open_ibd_utxo_tree()?
    };
    let mut scan = MuHash3072::new();

    // heed3 fast path: scan_heed3 streams (k, v) slices from mmap'd LMDB pages —
    // no Vec<u8> allocation per entry for either key or value bytes.
    // Falls through to the iter path if the tree is not a heed3 instance.
    #[cfg(feature = "heed3")]
    if let Some(heed3_tree) = tree.as_heed3_tree() {
        heed3_tree.scan_heed3(|k, v| {
            if k.len() != 40 {
                return Ok(());
            }
            let mut key = [0u8; 40];
            key.copy_from_slice(&k[..40]);
            let op = key_to_outpoint(&key);
            let pre = if let Ok(archived) = crate::storage::rkyv_codec::access_utxo(v) {
                serialize_coin_for_muhash(
                    &op.hash,
                    op.index,
                    u64::from(archived.height) as u32,
                    archived.is_coinbase,
                    archived.value.into(),
                    archived.script_pubkey.as_slice(),
                )
            } else {
                // Bincode fallback for rows written before rkyv migration.
                let utxo: UTXO = bincode::deserialize(v)
                    .with_context(|| format!("decode ibd_utxos row {:?}", &k[..8]))?;
                utxo_muhash_preimage(&op, &utxo)
            };
            scan.insert_mut(&pre);
            Ok(())
        })?;
    } else {
        // heed3 enabled but this tree is not a Heed3Tree (should not normally happen).
        for row in tree.iter() {
            let (k, v) = row?;
            if k.len() != 40 {
                continue;
            }
            let mut key = [0u8; 40];
            key.copy_from_slice(&k[..40]);
            let op = key_to_outpoint(&key);
            let pre = if let Ok(archived) = crate::storage::rkyv_codec::access_utxo(&v) {
                serialize_coin_for_muhash(
                    &op.hash,
                    op.index,
                    u64::from(archived.height) as u32,
                    archived.is_coinbase,
                    archived.value.into(),
                    archived.script_pubkey.as_slice(),
                )
            } else {
                let utxo: UTXO = bincode::deserialize(&v)
                    .with_context(|| format!("decode ibd_utxos row {:?}", &k[..8]))?;
                utxo_muhash_preimage(&op, &utxo)
            };
            scan.insert_mut(&pre);
        }
    }

    // Non-heed3 build: all rows are bincode; use the owned-bytes iter path directly.
    #[cfg(not(feature = "heed3"))]
    for row in tree.iter() {
        let (k, v) = row?;
        if k.len() != 40 {
            continue;
        }
        let mut key = [0u8; 40];
        key.copy_from_slice(&k[..40]);
        let op = key_to_outpoint(&key);
        let utxo: UTXO = bincode::deserialize(&v)
            .with_context(|| format!("decode ibd_utxos row {:?}", &k[..8]))?;
        let pre = utxo_muhash_preimage(&op, &utxo);
        scan.insert_mut(&pre);
    }

    let expected = scan.finalize();
    let got = MuHash3072::deserialize_running_state(&bytes).finalize();
    if expected != got {
        anyhow::bail!(
            "IBD UTXO MuHash verify failed: full-tree scan finalized {:02x?} != persisted running state finalized {:02x?}",
            &expected[..],
            &got[..]
        );
    }
    tracing::info!("BLVM_VERIFY_IBD_UTXO_MUHASH: ibd_utxos MuHash OK");
    Ok(())
}

#[cfg(test)]
mod snapshot_muhash_tests {
    use super::apply_snapshot_coin;
    use blvm_muhash::MuHash3072;
    use blvm_protocol::types::{OutPoint, UTXO};

    #[test]
    fn removing_a_coin_returns_the_muhash_to_the_empty_set() {
        let outpoint = OutPoint {
            hash: [9u8; 32],
            index: 1,
        };
        let utxo = UTXO {
            value: 50,
            script_pubkey: vec![0x51].into(),
            height: 3,
            is_coinbase: false,
        };
        let empty = MuHash3072::new().finalize();
        let mut mh = MuHash3072::new();
        apply_snapshot_coin(&mut mh, &outpoint, &utxo, true);
        assert_ne!(mh.clone().finalize(), empty);
        apply_snapshot_coin(&mut mh, &outpoint, &utxo, false);
        assert_eq!(mh.finalize(), empty);
    }
}

#[cfg(all(test, feature = "heed3"))]
mod verify_tests {
    use super::*;
    use crate::storage::Storage;
    use crate::storage::database::DatabaseBackend;
    use crate::storage::disk_utxo::outpoint_to_key;
    use crate::storage::utxo_value_codec::{ValueCodec, encode_utxo_with_codec};
    use blvm_muhash::{MUHASH_RUNNING_STATE_BYTES, MuHash3072};
    use blvm_protocol::types::{OutPoint, UTXO};
    use tempfile::TempDir;

    #[test]
    fn verify_ibd_utxo_muhash_startup_heed3_scan() {
        let temp_dir = TempDir::new().unwrap();
        let storage = Storage::with_backend(temp_dir.path(), DatabaseBackend::Heed3).unwrap();
        let tree = storage.open_tree("ibd_utxos").unwrap();

        let mut rolling = MuHash3072::new();
        for i in 0..32u64 {
            let op = OutPoint {
                hash: [i as u8; 32],
                index: 0,
            };
            let utxo = UTXO {
                value: 10_000 + i as i64,
                script_pubkey: vec![0x51].into(),
                height: i,
                is_coinbase: i == 0,
            };
            let key = outpoint_to_key(&op);
            tree.insert(
                &key,
                &encode_utxo_with_codec(ValueCodec::Rkyv, &utxo).unwrap(),
            )
            .unwrap();
            rolling.insert_mut(&utxo_muhash_preimage(&op, &utxo));
        }

        let running: [u8; MUHASH_RUNNING_STATE_BYTES] = rolling.serialize_running_state();
        storage
            .chain()
            .persist_ibd_utxo_flush_checkpoint(31, &running)
            .unwrap();

        verify_ibd_utxo_muhash_startup(&storage).expect("heed3 scan_heed3 MuHash verify");
    }
}

#[cfg(test)]
mod backfill_tests {
    use super::*;
    use crate::storage::disk_utxo::outpoint_to_key;
    use crate::storage::utxo_value_codec::encode_utxo_with_codec;
    use blvm_protocol::types::{OutPoint, UTXO};
    use tempfile::TempDir;

    fn one_utxo_row(storage: &Storage) {
        let utxo = UTXO {
            value: 50_000,
            script_pubkey: vec![0x51].into(),
            height: 1,
            is_coinbase: true,
        };
        let op = OutPoint {
            hash: [7u8; 32],
            index: 0,
        };
        let codec = storage.utxo_value_codec();
        storage
            .open_tree("ibd_utxos")
            .unwrap()
            .insert(
                &outpoint_to_key(&op),
                &encode_utxo_with_codec(codec, &utxo).unwrap(),
            )
            .unwrap();
    }

    #[test]
    fn backfill_errors_when_ckpt_empty_and_canonical_key_unset() {
        let dir = TempDir::new().unwrap();
        let storage = Storage::new(dir.path()).unwrap();
        storage
            .chain()
            .force_set_engine_export_height(155_522)
            .unwrap();
        one_utxo_row(&storage);
        let err = backfill_engine_export_muhash_if_missing(&storage).unwrap_err();
        assert!(err.to_string().contains("ibd_utxos_ckpt_a empty"), "{err}");
        assert!(
            storage
                .chain()
                .get_engine_export_muhash()
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn backfill_scans_canonical_ibd_utxos_when_ckpt_empty() {
        let dir = TempDir::new().unwrap();
        let storage = Storage::new(dir.path()).unwrap();
        storage
            .chain()
            .force_set_engine_export_height(155_522)
            .unwrap();
        storage
            .chain()
            .set_ibd_utxo_canonical_tree("ibd_utxos")
            .unwrap();
        one_utxo_row(&storage);
        assert!(
            storage
                .open_tree("ibd_utxos_ckpt_a")
                .unwrap()
                .is_empty()
                .unwrap()
        );

        assert!(backfill_engine_export_muhash_if_missing(&storage).unwrap());
        assert!(
            storage
                .chain()
                .get_engine_export_muhash()
                .unwrap()
                .is_some()
        );
        assert!(!backfill_engine_export_muhash_if_missing(&storage).unwrap());
    }
}
