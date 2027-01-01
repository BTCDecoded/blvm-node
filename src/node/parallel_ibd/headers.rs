//! Header download for parallel IBD.
//!
//! Downloads block headers from peers for a given height range.
//! Used by both sequential and checkpoint-parallel header sync.

use std::collections::VecDeque;
use std::net::SocketAddr;
use std::sync::Arc;

use anyhow::{Context, Result};
use blvm_protocol::BlockHeader;
use tokio::task::JoinSet;
use tokio::time::{Duration, timeout};
use tracing::{debug, info, warn};

/// One checkpoint-bounded header download range: `[start, end]` with GetHeaders locator.
pub(crate) type HeaderRange = (u64, u64, [u8; 32]);

/// Build all checkpoint window ranges in `[start_height, end_height]` (N13: no peer cap).
pub(crate) fn checkpoint_header_ranges(
    checkpoints: &[(u64, [u8; 32])],
    start_height: u64,
    end_height: u64,
) -> Vec<HeaderRange> {
    checkpoints
        .windows(2)
        .filter_map(|w| {
            let (range_start, start_hash) = w[0];
            let (range_end, _) = w[1];
            if range_end < start_height {
                return None;
            }
            let actual_start = range_start.max(start_height);
            let actual_end = range_end.min(end_height);
            if actual_start > actual_end {
                return None;
            }
            Some((actual_start, actual_end, start_hash))
        })
        .collect()
}

/// N13 unit helper: simulate ≤1 in-flight range per peer until all ranges are assigned.
/// Returns `(peer_idx, range_idx)` in completion/assignment order (initial fills then reuses).
pub(crate) fn simulate_header_range_schedule(
    peer_count: usize,
    range_count: usize,
) -> Vec<(usize, usize)> {
    if peer_count == 0 || range_count == 0 {
        return Vec::new();
    }
    let mut pending: VecDeque<usize> = (0..range_count).collect();
    let mut free: VecDeque<usize> = (0..peer_count).collect();
    let mut in_flight: VecDeque<(usize, usize)> = VecDeque::new();
    let mut assigned = Vec::with_capacity(range_count);

    while !pending.is_empty() || !in_flight.is_empty() {
        while !free.is_empty() && !pending.is_empty() {
            let peer = free.pop_front().unwrap();
            let range = pending.pop_front().unwrap();
            in_flight.push_back((peer, range));
            assigned.push((peer, range));
        }
        if let Some((peer, _)) = in_flight.pop_front() {
            free.push_back(peer);
        }
    }
    assigned
}

use crate::network::NetworkManager;
use crate::network::peer_scoring::PeerScorer;
use crate::network::protocol::{GetHeadersMessage, ProtocolMessage, ProtocolParser};
use crate::node::event_publisher::EventPublisher;
use crate::storage::blockstore::BlockStore;

/// Result of a header download pass (sequential or parallel merge).
pub(crate) struct HeaderSyncResult {
    pub tip_height: u64,
    /// False while pre-sync still holds the headers. The block assigner stays idle.
    pub may_assign: bool,
}

impl HeaderSyncResult {
    fn at_height(tip_height: u64) -> Self {
        Self {
            tip_height,
            may_assign: true,
        }
    }
}

/// Sequential GetHeaders only rotated on send-fail / empty-not-tip / chain-break.
/// Timeout default is 5s (`BLVM_IBD_HEADERS_TIMEOUT`), so a peer that answers
/// slowly still sticks for the whole 967k walk.
///
/// R-214 COMPLETE **19466 h/s** ⇒ ~103ms per 2000-header batch. Stays.
/// R-215 COMPLETE **1127 h/s** / **857.9s** ⇒ ~1770ms/batch, never rotated.
/// 400ms = 4× the R-214 batch. Replay: 103 → false; 1770 → true.
pub(crate) fn header_batch_rtt_should_rotate(latency_ms: f64) -> bool {
    latency_ms > 400.0
}

/// BIP130 empty HEADERS means *this peer's* tip. dest-bg: a LIMITED/mute
/// peer returned empty at genesis → COMPLETE height 0 against target ~964k,
/// then CATCH_UP 480s backoff. Empty with **no progress** is rotate, not tip.
pub(crate) fn empty_headers_is_ibd_tip(
    fetched_tip: u64,
    end_height: u64,
    empty_replies_this_round: usize,
    peer_count: usize,
) -> bool {
    short_header_batch_completes(
        fetched_tip,
        end_height,
        empty_replies_this_round,
        peer_count,
    )
}

/// Drop `peer` and keep `idx`. The peer that followed it slides into `idx`.
/// Adding 1 after the removal skips that peer.
pub(crate) fn remove_header_peer<T: PartialEq>(peers: &mut Vec<T>, peer: &T, idx: usize) -> usize {
    peers.retain(|a| a != peer);
    idx
}

/// Move `peer` to the end and select the peer that followed it.
///
/// Removing an earlier slot slides that follower into `idx`. The last slot
/// does not slide: the peer is pushed back onto the same index, so the next
/// request starts at the front. Adding 1 on top of either case skips a peer.
pub(crate) fn move_header_peer_to_end<T: PartialEq + Clone>(
    peers: &mut Vec<T>,
    peer: &T,
    idx: usize,
) -> usize {
    let len = peers.len();
    if len == 0 {
        return idx;
    }
    let pos = idx % len;
    let selected_is_last = pos + 1 == len && peers.get(pos) == Some(peer);
    if let Some(found) = peers.iter().position(|a| a == peer) {
        let moved = peers.remove(found);
        peers.push(moved);
        if selected_is_last && found + 1 == len {
            return idx - pos;
        }
    }
    idx
}

/// A short headers message is the peer's tip only when that tip has reached
/// the requested target, or every peer in this round already answered short.
pub(crate) fn short_header_batch_completes(
    fetched_tip: u64,
    end_height: u64,
    short_replies_this_round: usize,
    peer_count: usize,
) -> bool {
    fetched_tip >= end_height || (peer_count > 0 && short_replies_this_round >= peer_count)
}

/// A slow full batch advances the peer index. A short batch does not: the
/// short path moves that peer to the end, and adding 1 here skips the next one.
pub(crate) fn header_index_after_batch(idx: usize, slow: bool, short_batch: bool) -> usize {
    if slow && !short_batch { idx + 1 } else { idx }
}

/// Peer rotation decision after a full `PRESYNC` header batch.
///
/// Matches the `REDOWNLOAD` slow-peer rule (`header_batch_rtt_should_rotate`) so
/// `PRESYNC` does not stay glued to a high-RTT peer for the entire 980k-header walk.
/// Never double-advances when a peer was already evicted (`peer_fault`) or moved to
/// the back (`short_batch`).
pub(crate) fn presync_index_after_batch(
    idx: usize,
    latency_ms: f64,
    short_batch: bool,
    peer_fault: bool,
) -> (usize, bool) {
    if peer_fault || short_batch {
        return (idx, false);
    }
    let slow = header_batch_rtt_should_rotate(latency_ms);
    (header_index_after_batch(idx, slow, false), slow)
}

/// Download target when no peer has advertised a height above the tip.
///
/// A caught-up node stays at `synced_tip`. Headers that extend the tip set
/// the target to that height. A fresh node with neither still uses the
/// million-block bootstrap so the first IBD can start before a handshake.
pub(crate) fn ibd_target_height(
    synced_tip: u64,
    peer_ahead: Option<u64>,
    extending_height: u64,
) -> u64 {
    if let Some(peer) = peer_ahead.filter(|height| *height > synced_tip) {
        return peer;
    }
    if extending_height > synced_tip {
        return extending_height;
    }
    if synced_tip == 0 {
        return 1_000_000;
    }
    synced_tip
}

/// Body-download end once `synced_tip` is already validated.
///
/// `advertised` is the highest version `start_height`. `proven` is the highest
/// stored header that extends `synced_tip`. A version height with no linking
/// header is not a parallel-IBD target: one peer advertising tip+6000 otherwise
/// restarts a no-op header walk on every catch-up poll (live 2026-12-06,
/// synced 978980 vs advertised 985003).
pub(crate) fn catch_up_body_target(synced_tip: u64, advertised: u64, proven: u64) -> Option<u64> {
    if proven <= synced_tip {
        return None;
    }
    Some(if advertised > synced_tip {
        proven.min(advertised)
    } else {
        proven
    })
}

/// Highest stored height whose header links back to `synced_tip`.
///
/// Uses [`contiguous_stored_header_tip`] so a resume with headers near tip does
/// not walk every height with `get_header` (live: synced_tip≈200k → 978k sat in
/// `folio_wait` here before parallel IBD even started).
pub(crate) fn highest_extending_height(blockstore: &BlockStore, synced_tip: u64) -> Result<u64> {
    let end = blockstore
        .highest_stored_height()?
        .unwrap_or(synced_tip)
        .max(synced_tip);
    let start = synced_tip.saturating_add(1);
    if start > end {
        return Ok(synced_tip);
    }
    match contiguous_stored_header_tip(blockstore, start, end)? {
        Some((tip, _)) => Ok(tip),
        None => Ok(synced_tip),
    }
}

/// The hash at `height` extends the active chain only when its header's prev is
/// the active hash at `height - 1`. A side header that shares a height does not.
pub(crate) fn stored_height_extends_active_parent(
    blockstore: &BlockStore,
    height: u64,
    hash: &[u8; 32],
) -> Result<bool> {
    if height == 0 {
        return Ok(true);
    }
    let Some(header) = blockstore.get_header(hash)? else {
        return Ok(false);
    };
    let Some(parent) = blockstore.get_hash_by_height(height - 1)? else {
        return Ok(false);
    };
    Ok(header.prev_block_hash == parent)
}

/// Mainnet block at height 938343. Bitcoin Core's assume-valid block, past
/// `nMinimumChainWork` (`chainparams.cpp`). Internal byte order of
/// `00000000000000000000ccebd6d74d9194d8dcdc1d177c478e094bfad51ba5ac`.
const MAINNET_PRESYNC_RELEASE_HEIGHT: u64 = 938_343;
const MAINNET_PRESYNC_RELEASE_HASH: [u8; 32] = [
    0xac, 0xa5, 0x1b, 0xd5, 0xfa, 0x4b, 0x09, 0x8e, 0x47, 0x7c, 0x17, 0x1d, 0xdc, 0xdc, 0xd8, 0x94,
    0x91, 0x4d, 0xd7, 0xd6, 0xeb, 0xcc, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
];

/// The skipped prefix may leave pre-sync without a chainwork row only when it
/// still contains this checkpoint. Headers are stored before the work floor, so
/// a height-index hit alone is not enough. Testnet and signet are too short
/// for that checkpoint; [`release_skipped_without_chainwork`] sums their proofs.
pub(crate) fn stored_prefix_meets_presync_floor(
    blockstore: &BlockStore,
    network: &str,
    tip: u64,
) -> Result<bool> {
    if network != "mainnet" && network != "bitcoinv1" {
        return Ok(false);
    }
    if tip < MAINNET_PRESYNC_RELEASE_HEIGHT {
        return Ok(false);
    }
    let Some(hash) = blockstore.get_hash_by_height(MAINNET_PRESYNC_RELEASE_HEIGHT)? else {
        return Ok(false);
    };
    Ok(hash == MAINNET_PRESYNC_RELEASE_HASH)
}

/// Sum header proofs from `start_height` through `tip`. Non-mainnet resumes
/// have no assume-valid checkpoint, and a missing chainwork row used to leave
/// pre-sync closed after the skip (the old walk `note()`d each header).
pub(crate) fn skipped_prefix_work(
    blockstore: &BlockStore,
    start_height: u64,
    tip: u64,
) -> Result<blvm_consensus::pow::U256> {
    let mut work = blvm_consensus::pow::U256::zero();
    let mut height = start_height;
    while height <= tip {
        let Some(hash) = blockstore.get_hash_by_height(height)? else {
            break;
        };
        let Some(header) = blockstore.get_header(&hash)? else {
            break;
        };
        let proof = blvm_consensus::pow::get_block_proof(header.bits)
            .unwrap_or_else(|_| blvm_consensus::pow::U256::zero());
        work = work.saturating_add(proof);
        if height == tip {
            break;
        }
        height = height.saturating_add(1);
    }
    Ok(work)
}

/// No stored chainwork for the skipped tip. Mainnet releases only when the
/// assume-valid checkpoint is inside the linked prefix. Other networks credit
/// the prefix proofs and use the same floor check as a stored chainwork row.
pub(crate) fn release_skipped_without_chainwork(
    presync: &mut super::headers_presync::HeadersPresync,
    blockstore: &BlockStore,
    network: &str,
    start_height: u64,
    tip: u64,
) -> Result<bool> {
    if stored_prefix_meets_presync_floor(blockstore, network, tip)? {
        presync.release_for_stored_contiguous_tip();
        return Ok(presync.releases_assigner());
    }
    if network == "mainnet" || network == "bitcoinv1" {
        return Ok(false);
    }
    let work = skipped_prefix_work(blockstore, start_height, tip)?;
    Ok(presync.release_if_prior_work_meets_floor(work))
}

/// Dense parent-link walk is safe below this many heights. Longer resumes check
/// only the start and tip parent links — a linear walk over ~10^5–10^6 heights
/// is the dirty-resume `folio_wait` hang.
const HEADER_LINK_DENSE_MAX: u64 = 8192;

/// True when a stored header prefix may be trusted for IBD skip or unsolicited persist.
///
/// A parent-linked prefix is not enough. Below `nMinimumChainWork` the prefix must
/// already meet the same floor PRESYNC uses, including the mainnet assume-valid
/// checkpoint when no chainwork row exists. Regtest has a zero floor, so any
/// linked prefix is trusted there.
pub(crate) fn stored_prefix_may_resume(
    blockstore: &BlockStore,
    storage: Option<&crate::storage::Storage>,
    network: &str,
    start_height: u64,
    tip: u64,
) -> Result<bool> {
    let floor = crate::config::minimum_chain_work_for_network(network);
    if floor == 0 {
        return Ok(true);
    }
    if stored_prefix_meets_presync_floor(blockstore, network, tip)? {
        return Ok(true);
    }
    if let Some(hash) = blockstore.get_hash_by_height(tip)?
        && let Some(storage) = storage
        && let Some(work) = storage.chain().get_chainwork(&hash)?
        && work >= blvm_consensus::pow::U256::from_u128(floor)
    {
        return Ok(true);
    }
    if network == "mainnet" || network == "bitcoinv1" {
        return Ok(false);
    }
    let work = skipped_prefix_work(blockstore, start_height, tip)?;
    Ok(work >= blvm_consensus::pow::U256::from_u128(floor))
}

/// Drop header-only height claims above `block_tip` when that prefix is below the
/// PRESYNC floor. Honest REDOWNLOAD writes resume once the floor is met; a
/// below-floor header-only prefix is either poison or an incomplete redownload
/// that can be fetched again.
pub(crate) fn network_key_for_storage(
    storage: &crate::storage::Storage,
    fallback: blvm_protocol::types::Network,
) -> &'static str {
    super::headers_presync::network_key(storage.chain().consensus_network().unwrap_or(fallback))
}

pub(crate) fn clear_untrusted_header_prefix(
    blockstore: &BlockStore,
    storage: Option<&crate::storage::Storage>,
    network: &str,
    block_tip: u64,
) -> Result<u64> {
    let Some(header_tip) = blockstore.highest_stored_height()? else {
        return Ok(0);
    };
    if header_tip <= block_tip {
        return Ok(0);
    }
    if stored_prefix_may_resume(
        blockstore,
        storage,
        network,
        block_tip.saturating_add(1),
        header_tip,
    )? {
        return Ok(0);
    }
    let mut cleared = 0u64;
    for height in (block_tip.saturating_add(1))..=header_tip {
        let Some(hash) = blockstore.get_hash_by_height(height)? else {
            continue;
        };
        if blockstore.has_block_body(&hash)? {
            continue;
        }
        blockstore.clear_height_index(height)?;
        blockstore.clear_hash_to_height(&hash)?;
        cleared = cleared.saturating_add(1);
    }
    Ok(cleared)
}

/// Contiguous linked tip in `[start_height, end_height]`, if any.
///
/// [`BlockStore::highest_stored_height`] doubles over holes.
/// [`BlockStore::stored_height_gap`] is the first missing height after the
/// contiguous-from-genesis prefix, so the tip is `gap - 1` (or `hi` when there
/// is no gap). Point lookups at `start` and `tip` follow.
pub(crate) fn contiguous_stored_header_tip(
    blockstore: &BlockStore,
    start_height: u64,
    end_height: u64,
) -> Result<Option<(u64, [u8; 32])>> {
    if start_height > end_height {
        return Ok(None);
    }
    let Some(hi) = blockstore.highest_stored_height()? else {
        return Ok(None);
    };
    if hi < start_height {
        return Ok(None);
    }
    let contig_end = match blockstore.stored_height_gap()? {
        Some(0) => return Ok(None),
        Some(gap) => gap.saturating_sub(1),
        None => hi,
    };
    if contig_end < start_height {
        return Ok(None);
    }
    let tip = contig_end.min(hi).min(end_height);
    let parent = if start_height == 0 {
        None
    } else {
        blockstore.get_hash_by_height(start_height - 1)?
    };
    if start_height > 0 && parent.is_none() {
        return Ok(None);
    }
    let Some(start_hash) = blockstore.get_hash_by_height(start_height)? else {
        return Ok(None);
    };
    if let Some(prev) = parent.as_ref() {
        let Some(header) = blockstore.get_header(&start_hash)? else {
            return Ok(None);
        };
        if header.prev_block_hash != *prev {
            return Ok(None);
        }
    }
    let Some(tip_hash) = blockstore.get_hash_by_height(tip)? else {
        return Ok(None);
    };
    linked_tip_after_height_prefix(blockstore, start_height, tip, tip_hash, start_hash)
}

fn linked_tip_after_height_prefix(
    blockstore: &BlockStore,
    start_height: u64,
    tip: u64,
    tip_hash: [u8; 32],
    start_hash: [u8; 32],
) -> Result<Option<(u64, [u8; 32])>> {
    if tip < start_height {
        return Ok(None);
    }
    let span = tip.saturating_sub(start_height);
    if span <= HEADER_LINK_DENSE_MAX {
        return dense_linked_tip(blockstore, start_height, tip, start_hash);
    }
    // Long prefix: start and tip parent links only. Do not require
    // MAINNET_CHECKPOINTS hashes — that table is stale at 210000 (live skip
    // truncated there and left pre-sync under the floor).
    if tip > start_height {
        let Some(parent_hash) = blockstore.get_hash_by_height(tip - 1)? else {
            return Ok(Some((start_height, start_hash)));
        };
        let Some(header) = blockstore.get_header(&tip_hash)? else {
            return Ok(Some((start_height, start_hash)));
        };
        if header.prev_block_hash != parent_hash {
            return dense_linked_tip(
                blockstore,
                start_height,
                tip.saturating_sub(1).max(start_height),
                start_hash,
            );
        }
    }
    Ok(Some((tip, tip_hash)))
}

fn dense_linked_tip(
    blockstore: &BlockStore,
    start_height: u64,
    tip: u64,
    start_hash: [u8; 32],
) -> Result<Option<(u64, [u8; 32])>> {
    let mut linked_tip = start_height;
    let mut linked_hash = start_hash;
    let mut expect = start_hash;
    let mut height = start_height.saturating_add(1);
    while height <= tip {
        let Some(hash) = blockstore.get_hash_by_height(height)? else {
            break;
        };
        let Some(header) = blockstore.get_header(&hash)? else {
            break;
        };
        if header.prev_block_hash != expect {
            break;
        }
        linked_tip = height;
        linked_hash = hash;
        expect = hash;
        height = height.saturating_add(1);
    }
    Ok(Some((linked_tip, linked_hash)))
}

/// Drop the block indexed just past `chain_tip` when it does not extend that tip.
///
/// A crash can leave a body and a height-index row for a block the parent header
/// does not link to. Connecting it fails the prev-hash check and ends the session.
/// The header row for that hash stays, so a later header sync can store the block
/// that does extend the tip. Returns true when a row was removed.
pub(crate) fn discard_nonextending_successor(
    blockstore: &crate::storage::blockstore::BlockStore,
    chain_tip: u64,
) -> Result<bool> {
    let height = match chain_tip.checked_add(1) {
        Some(height) => height,
        None => return Ok(false),
    };
    let Some(hash) = blockstore.get_hash_by_height(height)? else {
        return Ok(false);
    };
    if stored_height_extends_active_parent(blockstore, height, &hash)? {
        return Ok(false);
    }
    blockstore.remove_block_by_height(height)?;
    blockstore.clear_height_index(height)?;
    Ok(true)
}

/// Mark `failed_hash` at `height` consensus-invalid and, if `blockstore` already
/// holds a valid alternate header chain extending `height - 1`, switch the active
/// `height_index` onto the heaviest valid alternate chain and clear stale invalid
/// descendants.
///
/// Returns `Ok(Some(alt_tip_height))` when switched to an alternate header chain,
/// or `Ok(None)` when no valid alternate header chain exists (leaving `failed_hash`
/// marked invalid in `height_index[height]` so catch-up / startup will not loop).
pub(crate) fn handle_consensus_invalid_block(
    storage: &crate::storage::Storage,
    blockstore: &crate::storage::blockstore::BlockStore,
    height: u64,
    failed_hash: &blvm_protocol::Hash,
) -> Result<Option<u64>> {
    storage.chain().mark_invalid(failed_hash)?;
    if height == 0 {
        return Ok(None);
    }
    let parent_hash = match blockstore.get_hash_by_height(height - 1)? {
        Some(h) => h,
        None => match storage.chain().get_tip_hash()? {
            Some(h) if storage.chain().get_height()?.unwrap_or(0) == height - 1 => h,
            _ => return Ok(None),
        },
    };

    // Collect valid stored headers at heights >= `height` indexed by prev_block_hash.
    // Filtering by height first avoids deserializing historical headers below the failure.
    let mut children_by_parent: std::collections::HashMap<
        blvm_protocol::Hash,
        Vec<(blvm_protocol::Hash, BlockHeader, u64)>,
    > = std::collections::HashMap::new();
    let hash_to_height = blockstore.hash_to_height_tree()?;
    for item in hash_to_height.iter() {
        let (k, v) = item?;
        if k.len() != 32 || v.len() != 8 {
            continue;
        }
        let h = u64::from_be_bytes([v[0], v[1], v[2], v[3], v[4], v[5], v[6], v[7]]);
        if h < height {
            continue;
        }
        let mut hash = [0u8; 32];
        hash.copy_from_slice(&k);
        if hash == *failed_hash || storage.chain().is_invalid(&hash)? {
            continue;
        }
        let Some(hdr) = blockstore.get_header(&hash)? else {
            continue;
        };
        children_by_parent
            .entry(hdr.prev_block_hash)
            .or_default()
            .push((hash, hdr, h));
    }

    let Some(first_candidates) = children_by_parent.get(&parent_hash) else {
        return Ok(None);
    };

    // Walk valid branches starting at `(parent_hash -> height)` and pick the heaviest one.
    let mut best_work = blvm_consensus::pow::U256::zero();
    let mut best_chain: Vec<(u64, blvm_protocol::Hash)> = Vec::new();
    let mut stack: Vec<(
        blvm_protocol::Hash,
        u64,
        blvm_consensus::pow::U256,
        Vec<(u64, blvm_protocol::Hash)>,
    )> = Vec::new();
    for (hash, hdr, h) in first_candidates {
        if *h != height {
            continue;
        }
        let w = blvm_consensus::pow::get_block_proof(hdr.bits)
            .unwrap_or_else(|_| blvm_consensus::pow::U256::zero());
        stack.push((*hash, *h, w, vec![(*h, *hash)]));
    }

    while let Some((cur_hash, cur_h, cur_work, cur_path)) = stack.pop() {
        let mut extended = false;
        if let Some(children) = children_by_parent.get(&cur_hash) {
            for (ch_hash, ch_hdr, ch_h) in children {
                if *ch_h != cur_h + 1 {
                    continue;
                }
                extended = true;
                let w = blvm_consensus::pow::get_block_proof(ch_hdr.bits)
                    .unwrap_or_else(|_| blvm_consensus::pow::U256::zero());
                let mut next_path = cur_path.clone();
                next_path.push((*ch_h, *ch_hash));
                stack.push((*ch_hash, *ch_h, cur_work.saturating_add(w), next_path));
            }
        }
        if !extended
            && (best_chain.is_empty()
                || cur_work > best_work
                || (cur_work == best_work && cur_path.len() > best_chain.len()))
        {
            best_work = cur_work;
            best_chain = cur_path;
        }
    }

    if best_chain.is_empty() {
        return Ok(None);
    }

    let alt_tip = best_chain.last().map(|(h, _)| *h).unwrap_or(height);
    let old_highest = blockstore.highest_stored_height()?.unwrap_or(alt_tip);
    for (h, hash) in &best_chain {
        blockstore.store_height(*h, hash)?;
    }
    for stale_h in (alt_tip + 1)..=old_highest {
        blockstore.clear_height_index(stale_h)?;
    }
    Ok(Some(alt_tip))
}

/// H08: child links to the parent this walk has already accepted.
///
/// A stored row at `height - 1` is that parent only when its hash is `last_hash`.
/// During a rewind the corrected parent is still in the uncommitted batch, so the
/// row on disk is the old tip. Linking against that row rejects the replacement
/// even though `prev` equals `last_hash` (testnet4 catch-up at height 155499).
fn header_links_to_parent(
    blockstore: &BlockStore,
    header: &BlockHeader,
    height: u64,
    last_hash: &[u8; 32],
) -> Result<bool> {
    let stored = if height > 0 {
        blockstore
            .get_header_at_height(height - 1)?
            .map(|parent| blvm_consensus::block::block_header_hash(&parent))
    } else {
        None
    };
    Ok(header_prev_links(
        stored.as_ref(),
        last_hash,
        &header.prev_block_hash,
    ))
}

/// `stored_parent_hash` is the hash of the header row already at this height's parent.
/// `last_hash` is the parent accepted by this walk, including a header in the current
/// batch that has not been committed. `prev` is the candidate header's prev hash.
pub(crate) fn header_prev_links(
    stored_parent_hash: Option<&[u8; 32]>,
    last_hash: &[u8; 32],
    prev: &[u8; 32],
) -> bool {
    if let Some(parent_hash) = stored_parent_hash
        && parent_hash == last_hash
    {
        return prev == parent_hash;
    }
    prev == last_hash
}

/// Bitcoin Core-style GetHeaders locator heights (tip, tip-1, … then doubling).
///
/// A single-hash locator at a skipped stored tip (leftover dest 961637) makes every
/// public peer answer from genesis (`6fe28c0a…`) when that hash is unknown — leftover
/// peer-rotate then loops forever (`leftover-c1t-recv0` 5976×).
pub(crate) fn ibd_header_locator_heights(last_known_height: u64) -> Vec<u64> {
    let mut out = Vec::with_capacity(32);
    let mut h = last_known_height;
    let mut step = 1u64;
    loop {
        out.push(h);
        if h == 0 || out.len() >= 32 {
            break;
        }
        if out.len() > 10 {
            step = step.saturating_mul(2);
        }
        h = h.saturating_sub(step);
    }
    if out.last() != Some(&0) {
        out.push(0);
    }
    out
}

fn ibd_header_locator_hashes(
    blockstore: &BlockStore,
    last_known_height: u64,
    last_hash: &[u8; 32],
    genesis_hash: &[u8; 32],
) -> Result<Vec<[u8; 32]>> {
    let mut hashes = Vec::with_capacity(32);
    for h in ibd_header_locator_heights(last_known_height) {
        if h == last_known_height {
            hashes.push(*last_hash);
            continue;
        }
        match blockstore.get_hash_by_height(h)? {
            Some(stored) => hashes.push(stored),
            None if h == 0 => hashes.push(*genesis_hash),
            None => {}
        }
    }
    if hashes.is_empty() {
        hashes.push(*last_hash);
    }
    Ok(hashes)
}

pub(crate) fn header_range_timeout(config: &crate::config::RequestTimeoutConfig) -> Duration {
    Duration::from_secs(config.async_request_timeout_seconds)
}

pub(crate) fn header_batch_extends(locator: &[u8; 32], first_prev: &[u8; 32]) -> bool {
    first_prev == locator
}

/// Download headers for a range starting from the given locator hash.
///
/// Standalone async function that can be spawned as a task.
/// Downloads headers until end height or empty response.
pub(crate) async fn download_header_range(
    network: Arc<NetworkManager>,
    peer: SocketAddr,
    locator_hash: [u8; 32],
    start_height: u64,
    end_height: u64,
) -> Result<Vec<blvm_protocol::BlockHeader>> {
    let mut all_headers = Vec::new();
    let mut current_hash = locator_hash;
    let mut current_height = start_height;
    let mut consecutive_failures = 0;
    let mut current_peer = peer;
    const MAX_FAILURES: u32 = 3; // fail fast per peer, then switch
    let timeout_wait = header_range_timeout(network.request_timeout_config());

    while current_height <= end_height {
        let get_headers = GetHeadersMessage {
            version: 70015,
            block_locator_hashes: vec![current_hash],
            hash_stop: [0; 32],
        };

        let wire_msg = ProtocolParser::serialize_message(&ProtocolMessage::GetHeaders(get_headers))
            .map_err(|e| anyhow::anyhow!("Failed to serialize GetHeaders: {e}"))?;

        let headers_rx = network.register_headers_request(current_peer);

        if let Err(e) = network.send_to_peer(current_peer, wire_msg).await {
            consecutive_failures += 1;
            if consecutive_failures >= MAX_FAILURES {
                // Switch to a fresh connected peer instead of giving up.
                let fresh = network.get_connected_peer_addresses().await;
                if let Some(&next) = fresh.iter().find(|&&p| p != current_peer) {
                    debug!(
                        "Range {}-{}: switching from {} to {}",
                        start_height, end_height, current_peer, next
                    );
                    current_peer = next;
                    consecutive_failures = 0;
                } else {
                    return Err(anyhow::anyhow!(
                        "No peers for range {start_height}-{end_height}: {e}"
                    ));
                }
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
            continue;
        }

        match timeout(timeout_wait, headers_rx).await {
            Ok(Ok(headers)) => {
                consecutive_failures = 0;

                if headers.is_empty() {
                    break;
                }

                if !header_batch_extends(&current_hash, &headers[0].prev_block_hash) {
                    consecutive_failures += 1;
                    if consecutive_failures >= MAX_FAILURES {
                        return Err(anyhow::anyhow!(
                            "Headers from {current_peer} do not connect to the locator"
                        ));
                    }
                    continue;
                }

                for header in headers {
                    match blvm_protocol::pow::check_proof_of_work(&header) {
                        Ok(true) => {}
                        Ok(false) => {
                            return Err(anyhow::anyhow!(
                                "Header at height {current_height} failed PoW — refusing to skip (would corrupt height index)"
                            ));
                        }
                        Err(e) => {
                            return Err(anyhow::anyhow!(
                                "Header at height {current_height} PoW check error: {e}"
                            ));
                        }
                    }

                    let header_hash = crate::storage::hashing::header_double_sha256(&header);

                    all_headers.push(header);
                    current_hash = header_hash;
                    current_height += 1;

                    if current_height > end_height {
                        break;
                    }
                }

                let max_headers = network.protocol_limits().max_headers_results;
                if !crate::config::headers_batch_is_full(all_headers.len(), max_headers) {
                    break;
                }
            }
            Ok(Err(_)) => {
                consecutive_failures += 1;
                if consecutive_failures >= MAX_FAILURES {
                    return Err(anyhow::anyhow!("Headers channel closed too many times"));
                }
            }
            Err(_) => {
                consecutive_failures += 1;
                if consecutive_failures >= MAX_FAILURES {
                    return Err(anyhow::anyhow!("Timeout waiting for headers from {peer}"));
                }
            }
        }
    }

    debug!(
        "Downloaded {} headers from {} for range {} - {}",
        all_headers.len(),
        peer,
        start_height,
        end_height
    );

    Ok(all_headers)
}

type HeaderRangeJob = (
    SocketAddr,
    u64,
    u64,
    [u8; 32],
    Result<Vec<blvm_protocol::BlockHeader>>,
);

/// N13: fill free peer slots from the pending range queue (≤1 in-flight range per peer).
fn spawn_header_range_jobs(
    join_set: &mut JoinSet<HeaderRangeJob>,
    pending: &mut VecDeque<HeaderRange>,
    free_peers: &mut VecDeque<SocketAddr>,
    network_mgr: &Arc<NetworkManager>,
) {
    while !free_peers.is_empty() && !pending.is_empty() {
        let peer_addr = free_peers.pop_front().expect("non-empty");
        let (actual_start, actual_end, locator_hash) = pending.pop_front().expect("non-empty");
        let network_clone = Arc::clone(network_mgr);
        join_set.spawn(async move {
            let result = download_header_range(
                network_clone,
                peer_addr,
                locator_hash,
                actual_start,
                actual_end,
            )
            .await;
            (peer_addr, actual_start, actual_end, locator_hash, result)
        });
    }
}

/// Download headers sequentially for the given height range.
pub(crate) async fn download_headers(
    peer_scorer: Arc<PeerScorer>,
    start_height: u64,
    end_height: u64,
    peer_ids: &[String],
    blockstore: &BlockStore,
    network: Option<Arc<NetworkManager>>,
    headers_timeout_secs: u64,
    headers_max_failures: u32,
    event_publisher: Option<Arc<EventPublisher>>,
) -> Result<HeaderSyncResult> {
    let network = match network.as_ref() {
        Some(n) => n,
        None => {
            warn!("NetworkManager not available, skipping header download");
            return Ok(HeaderSyncResult::at_height(start_height));
        }
    };

    let block_tip = network
        .storage()
        .as_ref()
        .and_then(|storage| storage.chain().get_height().ok().flatten())
        .unwrap_or(0);
    let cleared = clear_untrusted_header_prefix(
        blockstore,
        network.storage().as_ref().map(|storage| storage.as_ref()),
        super::headers_presync::network_key(
            network
                .storage()
                .as_ref()
                .and_then(|storage| storage.chain().consensus_network().ok())
                .unwrap_or(blvm_protocol::types::Network::Mainnet),
        ),
        block_tip,
    )?;
    if cleared > 0 {
        warn!(
            "IBD header sync: dropped {cleared} below-floor header-only height claims above block tip {block_tip}"
        );
    }

    // Zero-peer / synthetic WAN: headers already contiguous on disk — skip network.
    if peer_ids.is_empty() {
        if !super::synthetic_wan::allow_zero_real_peers() {
            return Err(anyhow::anyhow!("No peers available for header download"));
        }
        if let Some((tip, _)) = contiguous_stored_header_tip(blockstore, start_height, end_height)?
        {
            let network_name = super::headers_presync::network_key(
                network
                    .storage()
                    .as_ref()
                    .and_then(|storage| storage.chain().consensus_network().ok())
                    .unwrap_or(blvm_protocol::types::Network::Mainnet),
            );
            if stored_prefix_may_resume(
                blockstore,
                network.storage().as_ref().map(|storage| storage.as_ref()),
                network_name,
                start_height,
                tip,
            )? {
                info!(
                    "IBD header sync: zero-peer local-replay — using {} already-stored headers (tip={})",
                    tip.saturating_sub(start_height).saturating_add(1),
                    tip
                );
                return Ok(HeaderSyncResult::at_height(tip));
            }
            warn!(
                "IBD header sync: zero-peer stored prefix through {tip} is below minimum chain work"
            );
        }
        return Err(anyhow::anyhow!(
            "No peers and no stored headers from {start_height} (synthetic WAN / ALLOW_ZERO_PEERS)"
        ));
    }

    let mut peer_addrs: Vec<SocketAddr> = peer_ids
        .iter()
        .filter_map(|id| id.parse::<SocketAddr>().ok())
        .collect();

    if peer_addrs.is_empty() {
        return Err(anyhow::anyhow!("No valid peer addresses found"));
    }

    peer_addrs.sort_by(|a, b| {
        let a_score = peer_scorer.get_score(a);
        let b_score = peer_scorer.get_score(b);
        b_score
            .partial_cmp(&a_score)
            .unwrap_or(std::cmp::Ordering::Equal)
    });

    info!(
        "Using {} peers for sequential header download",
        peer_addrs.len()
    );

    let stored_network = match network.storage().as_ref() {
        Some(storage) => storage.chain().consensus_network()?,
        None => blvm_protocol::types::Network::Mainnet,
    };
    let consensus_network = crate::network::header_work::network_for_header_work(
        network
            .protocol_engine()
            .map(|engine| engine.get_protocol_version()),
        stored_network,
    );
    let genesis = blvm_consensus::block::genesis_block(consensus_network);
    let genesis_hash = blvm_consensus::block::block_header_hash(&genesis.header);
    let presync_network = super::headers_presync::presync_network_key(
        consensus_network,
        network
            .protocol_engine()
            .and_then(|engine| engine.get_network_params().signet_challenge.as_deref()),
    );
    let mut header_presync = super::headers_presync::HeadersPresync::new(presync_network);
    let block_tip = network
        .storage()
        .as_ref()
        .and_then(|storage| storage.chain().get_height().ok().flatten())
        .unwrap_or(0);
    let cleared = clear_untrusted_header_prefix(
        blockstore,
        network.storage().as_ref().map(|storage| storage.as_ref()),
        super::headers_presync::network_key(consensus_network),
        block_tip,
    )?;
    if cleared > 0 {
        warn!(
            "IBD header sync: dropped {cleared} below-floor header-only height claims above block tip {block_tip}"
        );
    }

    // `sync_parallel` passes the next block height to fetch. When resuming (start_height > 0),
    // we must anchor GetHeaders to the stored parent hash — not genesis — or peers return
    // block 1,2,… which get written at the wrong height (BIP90 rejects v1 at high height).
    let mut current_height: u64;
    let mut last_hash: [u8; 32];

    if start_height == 0 {
        blockstore
            .store_header(&genesis_hash, &genesis.header)
            .context("Failed to store genesis header")?;
        blockstore
            .store_height(0, &genesis_hash)
            .context("Failed to store genesis height")?;

        info!(
            "Stored genesis block (height 0, hash: {})",
            hex::encode(genesis_hash)
        );
        current_height = 1;
        last_hash = genesis_hash;
    } else {
        let parent_h = start_height
            .checked_sub(1)
            .ok_or_else(|| anyhow::anyhow!("header sync: invalid start_height"))?;
        last_hash = blockstore.get_hash_by_height(parent_h)?.ok_or_else(|| {
            anyhow::anyhow!(
                "Cannot resume header sync at height {start_height}: missing parent hash at height {parent_h}. \
                     Sync from genesis or repair height_index (data may be inconsistent)."
            )
        })?;
        current_height = start_height;
        info!(
            "Resuming header sync at height {} (GetHeaders locator = parent {})",
            start_height,
            hex::encode(last_hash)
        );
        if !header_presync.releases_assigner() {
            let prior = network
                .storage()
                .as_ref()
                .and_then(|storage| storage.chain().get_chainwork(&last_hash).ok().flatten());
            match prior {
                Some(work) => {
                    if header_presync.release_if_prior_work_meets_floor(work) {
                        info!(
                            "header pre-sync: stored chainwork at height {} meets the floor",
                            start_height - 1
                        );
                    }
                }
                None => warn!(
                    "header pre-sync: no stored chainwork at height {}; this batch must reach the floor on its own",
                    start_height - 1
                ),
            }
        }
    }
    // Genesis stores the local header and asks the peer for height 1. An empty
    // reply at that floor is no progress. A resume asks from `start_height`.
    let request_floor = current_height;
    let mut consecutive_failures = 0;
    let mut current_peer_idx = 0;
    let mut short_replies_this_round = 0usize;
    let mut empty_replies_this_round = 0usize;
    let mut last_progress_log = start_height;
    let mut last_progress_event = start_height;
    let start_time = std::time::Instant::now();

    // Fast-forward through headers already on disk. During local replay after a UTXO
    // repair, `start_height` may be well below `highest_stored_height`. Jump via the
    // contiguous-prefix search — do not walk every height (dirty resume from export_h
    // with a near-tip header index hung 20+ min in folio_wait under swap pressure).
    if let Some((tip, tip_hash)) =
        contiguous_stored_header_tip(blockstore, current_height, end_height)?
        && stored_prefix_may_resume(
            blockstore,
            network.storage().as_ref().map(|storage| storage.as_ref()),
            super::headers_presync::network_key(consensus_network),
            current_height,
            tip,
        )?
    {
        let skip_count = tip.saturating_sub(current_height).saturating_add(1);
        last_hash = tip_hash;
        current_height = tip.saturating_add(1);
        // The prefix is contiguous and parent-linked. Stored chainwork decides
        // when the row exists. A missing row releases on mainnet only through
        // the assume-valid checkpoint. Testnet and signet credit the prefix
        // proofs instead, which is what the old per-header note() did.
        let prior = network
            .storage()
            .as_ref()
            .and_then(|storage| storage.chain().get_chainwork(&tip_hash).ok().flatten());
        match prior {
            Some(work) => {
                if header_presync.release_if_prior_work_meets_floor(work) {
                    info!(
                        "header pre-sync: stored chainwork at linked tip {} meets the floor",
                        tip
                    );
                } else {
                    warn!(
                        "header pre-sync: stored chainwork at linked tip {} is still below the floor",
                        tip
                    );
                }
            }
            None => {
                let network_name = super::headers_presync::network_key(consensus_network);
                if release_skipped_without_chainwork(
                    &mut header_presync,
                    blockstore,
                    network_name,
                    current_height.saturating_sub(skip_count),
                    tip,
                )? {
                    info!(
                        "header pre-sync: released assigner after skipping linked tip {} ({})",
                        tip, network_name
                    );
                } else {
                    warn!(
                        "header pre-sync: linked tip {} has no chainwork row and does not meet the floor ({})",
                        tip, network_name
                    );
                }
            }
        }
        info!(
            "IBD header sync: skipped {} already-stored headers (now at height {});              only fetching new headers from peers",
            skip_count, current_height
        );
        last_progress_log = current_height;
        if current_height > end_height {
            return Ok(HeaderSyncResult {
                tip_height: tip,
                may_assign: header_presync.releases_assigner(),
            });
        }
    }

    let now = crate::utils::current_timestamp();
    let age_cap = super::headers_presync::header_walk_height_cap(now, genesis.header.timestamp);
    let median = blockstore
        .headers_before_height_for_mtp(current_height)
        .unwrap_or_else(|_| Vec::new());
    let median = blvm_protocol::bip113::get_median_time_past(&median);
    if super::headers_presync::header_walk_clock_refused(median, now) {
        warn!("header walk refused: clock is more than two hours behind the stored median time");
        return Ok(HeaderSyncResult {
            tip_height: current_height.saturating_sub(1),
            may_assign: header_presync.releases_assigner(),
        });
    }

    // Anchor where zero-disk PRESYNC began so REDOWNLOAD re-fetches from the exact
    // same parent hash once cumulative work reaches nMinimumChainWork.
    let presync_anchor = (current_height, last_hash);

    // Kept across batches: presync stores nothing for the clock check to read back.
    let mut pending_times: Vec<crate::network::header_time::PendingHeaderTime> = Vec::new();

    while current_height <= end_height {
        if !super::headers_presync::header_walk_accepts_peer_height(current_height, age_cap) {
            warn!(
                "header walk stopped: height {current_height} is past the clock age cap {age_cap}"
            );
            break;
        }
        if peer_addrs.is_empty() {
            peer_addrs = network.get_connected_peer_addresses().await;
            if peer_addrs.is_empty() {
                tokio::time::sleep(Duration::from_secs(5)).await;
                peer_addrs = network.get_connected_peer_addresses().await;
                if peer_addrs.is_empty() {
                    return Err(anyhow::anyhow!("No peers available"));
                }
            }
        }

        let peer_addr = peer_addrs[current_peer_idx % peer_addrs.len()];

        let get_headers = GetHeadersMessage {
            version: 70015,
            block_locator_hashes: ibd_header_locator_hashes(
                blockstore,
                current_height.saturating_sub(1),
                &last_hash,
                &genesis_hash,
            )?,
            hash_stop: [0; 32],
        };

        let wire_msg =
            match ProtocolParser::serialize_message(&ProtocolMessage::GetHeaders(get_headers)) {
                Ok(msg) => msg,
                Err(e) => {
                    warn!("Failed to serialize GetHeaders: {}", e);
                    return Err(anyhow::anyhow!("Serialization failed"));
                }
            };

        let headers_rx = network.register_headers_request(peer_addr);
        let request_start = std::time::Instant::now();

        if let Err(e) = network.send_to_peer(peer_addr, wire_msg).await {
            debug!("Send failed to {}: {}", peer_addr, e);
            current_peer_idx = remove_header_peer(&mut peer_addrs, &peer_addr, current_peer_idx);
            consecutive_failures += 1;
            if consecutive_failures >= headers_max_failures {
                return Err(anyhow::anyhow!("Too many failures"));
            }
            continue;
        }

        debug!(
            "Waiting for headers from {} (timeout: {}s)",
            peer_addr, headers_timeout_secs
        );
        match timeout(Duration::from_secs(headers_timeout_secs), headers_rx).await {
            Ok(Ok(headers)) => {
                let latency_ms = request_start.elapsed().as_secs_f64() * 1000.0;
                peer_scorer.record_latency_sample(peer_addr, latency_ms);
                debug!(
                    "Received {} headers from {} ({}ms)",
                    headers.len(),
                    peer_addr,
                    latency_ms as u64
                );

                if headers.is_empty() {
                    let fetched_tip = current_height.saturating_sub(1);
                    empty_replies_this_round += 1;
                    if !empty_headers_is_ibd_tip(
                        fetched_tip,
                        end_height,
                        empty_replies_this_round,
                        peer_addrs.len(),
                    ) {
                        warn!(
                            "[IBD_HEADER_EMPTY] peer={} fetched_tip={} start={} end={} — not IBD tip; rotate",
                            peer_addr, fetched_tip, request_floor, end_height
                        );
                        consecutive_failures += 1;
                        current_peer_idx =
                            move_header_peer_to_end(&mut peer_addrs, &peer_addr, current_peer_idx);
                        continue;
                    }
                    info!(
                        "Header sync COMPLETE at height {} (chain tip reached)",
                        fetched_tip
                    );
                    break;
                }

                debug!(
                    "Processing {} headers starting at height {}",
                    headers.len(),
                    current_height
                );
                let batch_start_height = current_height;
                let batch_start_hash = last_hash;
                let batch_presync_cp = header_presync.checkpoint();
                let batch_in_presync =
                    header_presync.phase() == super::headers_presync::HeadersSyncPhase::Presync;
                let mut presync_reached_floor = false;
                let mut batch_entries: Vec<(blvm_protocol::Hash, BlockHeader, u64)> =
                    if batch_in_presync {
                        Vec::new()
                    } else {
                        Vec::with_capacity(headers.len())
                    };
                let mut pending_work: Vec<(u64, u64, u64)> = Vec::with_capacity(headers.len());
                crate::network::header_time::keep_median_ancestors(&mut pending_times, &last_hash);
                let mut peer_fault = false;
                let mut stop_for_age = false;
                let now = crate::utils::current_timestamp();

                for header in &headers {
                    if !super::headers_presync::header_walk_accepts_peer_height(
                        current_height,
                        age_cap,
                    ) {
                        warn!(
                            "header walk stopped: height {current_height} is past the clock age cap {age_cap}"
                        );
                        stop_for_age = true;
                        break;
                    }
                    if !header_links_to_parent(blockstore, header, current_height, &last_hash)? {
                        // Live 2026-08-20: skip-to-tip + one-hash locator → genesis-start.
                        // leftover-c1t-recv0: peer rotate never rewound last_hash (5976×).
                        // Cap rewind to shallow tip reorgs (≤ 6 blocks); deeper divergence is
                        // a competing fork peer that would otherwise ping-pong `current_height`.
                        if !batch_in_presync
                            && let Ok(Some(attach_h)) =
                                blockstore.get_height_by_hash(&header.prev_block_hash)
                            && attach_h > 0
                            && attach_h + 1 < current_height
                        {
                            const MAX_IBD_HEADER_REWIND_BLOCKS: u64 = 6;
                            if ibd_header_rewind_allowed(
                                attach_h,
                                current_height,
                                MAX_IBD_HEADER_REWIND_BLOCKS,
                            ) {
                                warn!(
                                    "[IBD_HEADER_REWIND] attach prev height {} → ask {} (was {}) peer={}",
                                    attach_h,
                                    attach_h + 1,
                                    current_height,
                                    peer_addr
                                );
                                last_hash = header.prev_block_hash;
                                current_height = attach_h + 1;
                                consecutive_failures = 0;
                                batch_entries.clear();
                                pending_work.clear();
                                break;
                            }
                            warn!(
                                "[IBD_HEADER_DEEP_FORK] peer={} attaches at height {} ({} blocks behind {}); evicting from header sync",
                                peer_addr,
                                attach_h,
                                current_height.saturating_sub(attach_h + 1),
                                current_height
                            );
                            peer_fault = true;
                            header_presync.rollback(&batch_presync_cp);
                            current_height = batch_start_height;
                            last_hash = batch_start_hash;
                            current_peer_idx =
                                remove_header_peer(&mut peer_addrs, &peer_addr, current_peer_idx);
                            consecutive_failures += 1;
                            batch_entries.clear();
                            pending_work.clear();
                            break;
                        }
                        if header.prev_block_hash == genesis_hash && current_height > 1 {
                            let back = 2048u64.min(current_height.saturating_sub(1));
                            let new_h = current_height - back;
                            if !batch_in_presync
                                && let Ok(Some(hh)) =
                                    blockstore.get_hash_by_height(new_h.saturating_sub(1))
                            {
                                warn!(
                                    "[IBD_HEADER_REWIND] genesis-start at {} — step back to {} peer={}",
                                    current_height, new_h, peer_addr
                                );
                                header_presync.rollback(&batch_presync_cp);
                                current_height = new_h;
                                last_hash = hh;
                                consecutive_failures = 0;
                                batch_entries.clear();
                                pending_work.clear();
                                break;
                            }
                        }
                        warn!(
                            "[IBD_HEADER_PEER] chain break at height {} from {}: expected prev {} got {} — trying next peer",
                            current_height,
                            peer_addr,
                            hex::encode(last_hash),
                            hex::encode(header.prev_block_hash)
                        );
                        header_presync.rollback(&batch_presync_cp);
                        current_height = batch_start_height;
                        last_hash = batch_start_hash;
                        current_peer_idx += 1;
                        consecutive_failures += 1;
                        if consecutive_failures >= headers_max_failures {
                            return Err(anyhow::anyhow!(
                                "Header chain break at height {}: expected prev {} got {} ({} peers failed)",
                                current_height,
                                hex::encode(last_hash),
                                hex::encode(header.prev_block_hash),
                                consecutive_failures
                            ));
                        }
                        batch_entries.clear();
                        pending_work.clear();
                        break;
                    }

                    let stored_at = |h: u64| {
                        if batch_in_presync && let Some(anc) = header_presync.presync_ancestor(h) {
                            return Some(anc);
                        }
                        blockstore
                            .get_header_at_height(h)
                            .ok()
                            .flatten()
                            .map(|found| (found.bits, found.timestamp))
                    };
                    let meets_work = {
                        let ancestor = crate::network::header_work::ancestor_seeing_pending(
                            &pending_work,
                            &stored_at,
                        );
                        crate::network::header_work::header_meets_required_work(
                            header,
                            current_height,
                            consensus_network,
                            &ancestor,
                            crate::network::header_work::spacing_for(
                                consensus_network,
                                network.protocol_engine().and_then(|engine| {
                                    engine.get_network_params().signet_challenge.as_deref()
                                }),
                            ),
                        )
                    };
                    if !meets_work {
                        warn!(
                            "[IBD_HEADER_WORK] height {} bits {:#x} are not the required work from {} — evicting peer and discarding batch",
                            current_height, header.bits, peer_addr
                        );
                        peer_fault = true;
                        header_presync.rollback(&batch_presync_cp);
                        current_height = batch_start_height;
                        last_hash = batch_start_hash;
                        batch_entries.clear();
                        pending_work.clear();
                        current_peer_idx =
                            remove_header_peer(&mut peer_addrs, &peer_addr, current_peer_idx);
                        consecutive_failures += 1;
                        if consecutive_failures >= headers_max_failures {
                            return Err(anyhow::anyhow!(
                                "Header at height {current_height} does not meet required work ({consecutive_failures} peers failed)"
                            ));
                        }
                        break;
                    }

                    let header_hash = crate::storage::hashing::header_double_sha256(header);
                    if !crate::network::header_time::header_clock_allows(
                        header.timestamp,
                        last_hash,
                        &pending_times,
                        &|parent| blockstore.get_header(parent).ok().flatten(),
                        now,
                    ) {
                        warn!(
                            "IBD header at height {current_height} failed the clock check (timestamp {})",
                            header.timestamp
                        );
                        peer_fault = true;
                        header_presync.rollback(&batch_presync_cp);
                        current_height = batch_start_height;
                        last_hash = batch_start_hash;
                        batch_entries.clear();
                        pending_work.clear();
                        current_peer_idx =
                            remove_header_peer(&mut peer_addrs, &peer_addr, current_peer_idx);
                        consecutive_failures += 1;
                        if consecutive_failures >= headers_max_failures {
                            return Err(anyhow::anyhow!(
                                "Header at height {current_height} failed the clock check ({consecutive_failures} peers failed)"
                            ));
                        }
                        break;
                    }
                    pending_times.push(crate::network::header_time::PendingHeaderTime {
                        hash: header_hash,
                        prev: last_hash,
                        timestamp: header.timestamp,
                    });

                    if batch_in_presync {
                        pending_work.push((current_height, header.bits, header.timestamp));
                        if header_presync.presync_record(current_height, header, header_hash) {
                            info!(
                                "[IBD_HEADER_PRESYNC] reached nMinimumChainWork at height {} ({} 1-bit salted commitments, {} bytes); resetting to anchor height {} for commitment-verified REDOWNLOAD",
                                current_height,
                                header_presync.commitment_count(),
                                header_presync.commitment_bytes(),
                                presync_anchor.0
                            );
                            presync_reached_floor = true;
                            break;
                        }
                        last_hash = header_hash;
                        current_height += 1;
                        if current_height > end_height {
                            break;
                        }
                        continue;
                    }

                    if let Err(mismatch) = header_presync.verify_redownload_header(header_hash) {
                        warn!(
                            "[IBD_HEADER_COMMITMENT_MISMATCH] height {} peer={} commitment #{} expected={} observed={} — evicting peer and discarding batch",
                            current_height,
                            peer_addr,
                            mismatch.commitment_index,
                            mismatch.expected_bit,
                            mismatch.observed_bit
                        );
                        peer_fault = true;
                        header_presync.rollback(&batch_presync_cp);
                        current_height = batch_start_height;
                        last_hash = batch_start_hash;
                        batch_entries.clear();
                        pending_work.clear();
                        current_peer_idx =
                            remove_header_peer(&mut peer_addrs, &peer_addr, current_peer_idx);
                        consecutive_failures += 1;
                        if consecutive_failures >= headers_max_failures {
                            return Err(anyhow::anyhow!(
                                "Header redownload commitment mismatch at height {current_height} ({consecutive_failures} peers failed)"
                            ));
                        }
                        break;
                    }

                    batch_entries.push((header_hash, header.clone(), current_height));
                    pending_work.push((current_height, header.bits, header.timestamp));

                    last_hash = header_hash;
                    current_height += 1;

                    if current_height > end_height {
                        break;
                    }
                }

                if presync_reached_floor {
                    let (next_idx, rotated) =
                        presync_index_after_batch(current_peer_idx, latency_ms, false, peer_fault);
                    if rotated {
                        warn!(
                            "[IBD_HEADER_SLOW] peer={} rtt_ms={:.0} n={} (presync-floor) — rotate",
                            peer_addr,
                            latency_ms,
                            pending_work.len()
                        );
                        current_peer_idx = next_idx;
                    }
                    consecutive_failures = 0;
                    short_replies_this_round = 0;
                    empty_replies_this_round = 0;
                    current_height = presync_anchor.0;
                    last_hash = presync_anchor.1;
                    last_progress_log = current_height;
                    continue;
                }

                if batch_in_presync {
                    // Zero LMDB disk writes during PRESYNC; only advance in-memory cursors.
                    if pending_work.is_empty() {
                        if stop_for_age {
                            break;
                        }
                        continue;
                    }
                    consecutive_failures = 0;
                    if stop_for_age {
                        break;
                    }
                    let short_batch = headers.len() < network.protocol_limits().max_headers_results;
                    if !peer_fault && short_batch {
                        let fetched_tip = current_height.saturating_sub(1);
                        short_replies_this_round += 1;
                        if short_header_batch_completes(
                            fetched_tip,
                            end_height,
                            short_replies_this_round,
                            peer_addrs.len(),
                        ) {
                            warn!(
                                "[IBD_HEADER_PRESYNC] peer chain ended at height {} below nMinimumChainWork — zero headers written to disk",
                                fetched_tip
                            );
                            return Ok(HeaderSyncResult {
                                tip_height: presync_anchor.0.saturating_sub(1),
                                may_assign: false,
                            });
                        }
                        current_peer_idx =
                            move_header_peer_to_end(&mut peer_addrs, &peer_addr, current_peer_idx);
                    } else {
                        short_replies_this_round = 0;
                        let (next_idx, rotated) = presync_index_after_batch(
                            current_peer_idx,
                            latency_ms,
                            short_batch,
                            peer_fault,
                        );
                        if rotated {
                            warn!(
                                "[IBD_HEADER_SLOW] peer={} rtt_ms={:.0} n={} (presync) — rotate",
                                peer_addr,
                                latency_ms,
                                pending_work.len()
                            );
                            current_peer_idx = next_idx;
                        }
                    }
                    if current_height > last_progress_log
                        && current_height - last_progress_log >= 100_000
                    {
                        let elapsed = start_time.elapsed().as_secs_f64();
                        let synced = current_height.saturating_sub(start_height);
                        let rate = if elapsed > 0.0 {
                            synced as f64 / elapsed
                        } else {
                            0.0
                        };
                        info!(
                            "Header presync: {} / {} ({:.1}%) - {:.0} h/s",
                            current_height,
                            end_height,
                            (current_height as f64 / end_height.max(1) as f64) * 100.0,
                            rate
                        );
                        last_progress_log = current_height;
                    }
                    continue;
                }

                let batch_count = batch_entries.len();
                if batch_count == 0 {
                    if stop_for_age {
                        break;
                    }
                    continue;
                }
                consecutive_failures = 0;
                debug!("Storing {} headers in batch...", batch_count);
                let store_start = std::time::Instant::now();
                let blockstore_clone = blockstore.clone();
                tokio::task::spawn_blocking(move || {
                    blockstore_clone.store_headers_batch(&batch_entries)
                })
                .await
                .context("Failed to spawn blocking task")?
                .context("Failed to store headers batch")?;
                debug!(
                    "Stored {} headers in {:?}",
                    batch_count,
                    store_start.elapsed()
                );
                if stop_for_age {
                    break;
                }
                let short_batch = headers.len() < network.protocol_limits().max_headers_results;
                if header_batch_rtt_should_rotate(latency_ms) && !short_batch {
                    warn!(
                        "[IBD_HEADER_SLOW] peer={} rtt_ms={:.0} n={} — rotate",
                        peer_addr, latency_ms, batch_count
                    );
                    current_peer_idx = header_index_after_batch(current_peer_idx, true, false);
                }

                if current_height > last_progress_log && current_height - last_progress_log >= 20000
                {
                    let elapsed = start_time.elapsed().as_secs_f64();
                    let synced = current_height - start_height;
                    let rate = if elapsed > 0.0 {
                        synced as f64 / elapsed
                    } else {
                        0.0
                    };
                    let remaining = end_height.saturating_sub(current_height);
                    let eta = if rate > 0.0 {
                        remaining as f64 / rate
                    } else {
                        f64::INFINITY
                    };

                    info!(
                        "Header sync: {} / {} ({:.1}%) - {:.0} h/s - ETA: {:.0}s",
                        current_height,
                        end_height,
                        (current_height as f64 / end_height as f64) * 100.0,
                        rate,
                        eta
                    );
                    last_progress_log = current_height;
                }

                // Publish HeadersSyncProgress every 5000 headers for module event subscribers
                if current_height > last_progress_event
                    && (current_height - last_progress_event) >= 5000
                    && let Some(ref ep) = event_publisher
                {
                    let progress_percent = if end_height > start_height {
                        ((current_height - start_height) as f64
                            / (end_height - start_height + 1) as f64)
                            * 100.0
                    } else {
                        100.0
                    };
                    ep.publish_headers_sync_progress(
                        current_height.saturating_sub(1),
                        end_height,
                        progress_percent,
                    )
                    .await;
                    last_progress_event = current_height;
                }

                let max_headers = network.protocol_limits().max_headers_results;
                if !peer_fault && headers.len() < max_headers {
                    let fetched_tip = current_height.saturating_sub(1);
                    short_replies_this_round += 1;
                    if short_header_batch_completes(
                        fetched_tip,
                        end_height,
                        short_replies_this_round,
                        peer_addrs.len(),
                    ) {
                        let total = current_height - start_height;
                        let elapsed = start_time.elapsed();
                        let rate = if elapsed.as_secs_f64() > 0.0 {
                            total as f64 / elapsed.as_secs_f64()
                        } else {
                            0.0
                        };
                        info!(
                            "Header sync COMPLETE: {} headers in {:.1}s ({:.0} h/s) - chain tip reached",
                            total,
                            elapsed.as_secs_f64(),
                            rate
                        );
                        return Ok(HeaderSyncResult {
                            tip_height: fetched_tip,
                            may_assign: header_presync.releases_assigner(),
                        });
                    }
                    warn!(
                        "[IBD_HEADER_SHORT] peer={} fetched_tip={} end={} — below target; rotate",
                        peer_addr, fetched_tip, end_height
                    );
                    current_peer_idx =
                        move_header_peer_to_end(&mut peer_addrs, &peer_addr, current_peer_idx);
                    continue;
                }
                short_replies_this_round = 0;
            }
            Ok(Err(_)) => {
                debug!("Channel closed for request to {}", peer_addr);
                consecutive_failures += 1;
                current_peer_idx += 1;
            }
            Err(_) => {
                debug!("Timeout waiting for headers from {}", peer_addr);
                consecutive_failures += 1;
                current_peer_idx =
                    move_header_peer_to_end(&mut peer_addrs, &peer_addr, current_peer_idx);
            }
        }

        if crate::node::reliability_decisions::header_timeout_stops(
            consecutive_failures,
            headers_max_failures,
        ) {
            return Err(anyhow::anyhow!(
                "Too many header failures ({consecutive_failures})"
            ));
        }
    }

    let total = current_height - start_height;
    let elapsed = start_time.elapsed();
    let rate = if elapsed.as_secs_f64() > 0.0 {
        total as f64 / elapsed.as_secs_f64()
    } else {
        0.0
    };

    info!(
        "Header sync COMPLETE: {} headers in {:.1}s ({:.0} h/s)",
        total,
        elapsed.as_secs_f64(),
        rate
    );

    let persisted_tip = if header_presync.releases_assigner() {
        current_height.saturating_sub(1)
    } else {
        presync_anchor.0.saturating_sub(1)
    };
    Ok(HeaderSyncResult {
        tip_height: persisted_tip,
        may_assign: header_presync.releases_assigner(),
    })
}

fn ibd_header_rewind_allowed(attach_h: u64, current_height: u64, max_rewind_blocks: u64) -> bool {
    attach_h > 0
        && attach_h + 1 < current_height
        && current_height.saturating_sub(attach_h + 1) <= max_rewind_blocks
}

#[cfg(test)]
mod n13_tests {
    use super::*;

    #[test]
    fn deep_fork_peer_rewind_is_rejected() {
        assert!(ibd_header_rewind_allowed(977_952, 977_954, 6));
        assert!(ibd_header_rewind_allowed(977_947, 977_954, 6));
        assert!(!ibd_header_rewind_allowed(961_561, 977_954, 6));
        assert!(!ibd_header_rewind_allowed(977_946, 977_954, 6));
    }

    fn put_header(store: &BlockStore, height: u64, prev: [u8; 32], nonce: u64) -> [u8; 32] {
        put_header_bits(store, height, prev, nonce, 0x1d00ffff)
    }

    fn put_header_bits(
        store: &BlockStore,
        height: u64,
        prev: [u8; 32],
        nonce: u64,
        bits: u64,
    ) -> [u8; 32] {
        let header = BlockHeader {
            version: 1,
            prev_block_hash: prev,
            merkle_root: [0u8; 32],
            timestamp: 1_600_000_000,
            bits,
            nonce,
        };
        let hash = blvm_consensus::block::block_header_hash(&header);
        store.store_header(&hash, &header).unwrap();
        store.store_height(height, &hash).unwrap();
        hash
    }

    fn temp_store() -> BlockStore {
        use crate::storage::database::{Database, create_database, default_backend};
        use std::sync::Arc;
        use tempfile::TempDir;

        let dir = TempDir::new().unwrap();
        let db: Arc<dyn Database> =
            Arc::from(create_database(dir.path(), default_backend(), None).unwrap());
        // Keep the dir alive for the store. BlockStore owns the db, which owns the path.
        std::mem::forget(dir);
        BlockStore::new(db).unwrap()
    }

    #[test]
    fn contiguous_stored_header_tip_stops_at_a_hole() {
        let store = temp_store();
        let mut prev = [0u8; 32];
        for height in 0u64..=4 {
            prev = put_header(&store, height, prev, height);
        }
        // 8 is the next doubling probe after 4, so highest_stored_height lands on 9
        // and never inspects the hole at 5..=7.
        let mut later = [9u8; 32];
        for height in 8u64..=9 {
            later = put_header(&store, height, later, height);
        }
        assert_eq!(store.highest_stored_height().unwrap(), Some(9));
        let (tip, _) = contiguous_stored_header_tip(&store, 0, 100)
            .unwrap()
            .expect("prefix before the hole");
        assert_eq!(tip, 4, "doubling search returns 9 and skips the hole");
    }

    #[test]
    fn mainnet_below_floor_header_only_claims_are_cleared() {
        let store = temp_store();
        let genesis = put_header(&store, 0, [0u8; 32], 0);
        let fake = put_header(&store, 1, genesis, 1);
        assert!(!stored_prefix_may_resume(&store, None, "mainnet", 1, 1).unwrap());
        let cleared = clear_untrusted_header_prefix(&store, None, "mainnet", 0).unwrap();
        assert_eq!(cleared, 1);
        assert_eq!(store.get_hash_by_height(1).unwrap(), None);
        assert_eq!(store.get_height_by_hash(&fake).unwrap(), None);
        assert_eq!(store.get_hash_by_height(0).unwrap(), Some(genesis));
    }

    #[test]
    fn mainnet_clear_keeps_a_body_backed_height_above_the_block_tip() {
        let store = temp_store();
        let genesis = put_header(&store, 0, [0u8; 32], 0);
        let header = BlockHeader {
            version: 1,
            prev_block_hash: genesis,
            merkle_root: [0u8; 32],
            timestamp: 1_600_000_000,
            bits: 0x1d00ffff,
            nonce: 1,
        };
        let hash = blvm_consensus::block::block_header_hash(&header);
        store.store_header(&hash, &header).unwrap();
        store.store_height(1, &hash).unwrap();
        store
            .store_block(&blvm_protocol::Block {
                header: header.clone(),
                transactions: Vec::new().into(),
            })
            .unwrap();
        assert!(store.has_block_body(&hash).unwrap());
        assert_eq!(
            clear_untrusted_header_prefix(&store, None, "mainnet", 0).unwrap(),
            0
        );
        assert_eq!(store.get_hash_by_height(1).unwrap(), Some(hash));
    }

    #[tokio::test]
    async fn zero_peer_replay_refuses_a_mainnet_prefix_below_the_work_floor() {
        static ENV_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
        let _lock = ENV_LOCK.lock().await;
        let previous = std::env::var_os("BLVM_IBD_ALLOW_ZERO_PEERS");
        // SAFETY: this test holds ENV_LOCK and restores the previous value.
        unsafe { std::env::set_var("BLVM_IBD_ALLOW_ZERO_PEERS", "1") };

        let dir = tempfile::TempDir::new().unwrap();
        let storage = std::sync::Arc::new(crate::storage::Storage::new(dir.path()).unwrap());
        let genesis = BlockHeader {
            version: 1,
            prev_block_hash: [0u8; 32],
            merkle_root: [0u8; 32],
            timestamp: 1_600_000_000,
            bits: 0x1d00ffff,
            nonce: 0,
        };
        storage.chain().initialize(&genesis).unwrap();
        let genesis_hash = blvm_consensus::block::block_header_hash(&genesis);
        storage
            .blocks()
            .store_header(&genesis_hash, &genesis)
            .unwrap();
        storage.blocks().store_height(0, &genesis_hash).unwrap();
        let fake = put_header(storage.blocks().as_ref(), 1, genesis_hash, 1);
        let manager = std::sync::Arc::new(
            crate::network::NetworkManager::new("127.0.0.1:0".parse().unwrap()).with_dependencies(
                std::sync::Arc::new(
                    blvm_protocol::BitcoinProtocolEngine::new(
                        blvm_protocol::ProtocolVersion::BitcoinV1,
                    )
                    .unwrap(),
                ),
                std::sync::Arc::clone(&storage),
                std::sync::Arc::new(crate::node::mempool::MempoolManager::new()),
            ),
        );
        let result = download_headers(
            std::sync::Arc::new(crate::network::peer_scoring::PeerScorer::new()),
            1,
            1,
            &[],
            storage.blocks().as_ref(),
            Some(manager),
            1,
            1,
            None,
        )
        .await;
        match previous {
            Some(value) => unsafe { std::env::set_var("BLVM_IBD_ALLOW_ZERO_PEERS", value) },
            None => unsafe { std::env::remove_var("BLVM_IBD_ALLOW_ZERO_PEERS") },
        }
        assert!(result.is_err(), "below-floor zero-peer replay must fail");
        assert_eq!(storage.blocks().get_hash_by_height(1).unwrap(), None);
        assert_eq!(storage.blocks().get_height_by_hash(&fake).unwrap(), None);
    }

    #[test]
    fn regtest_header_prefix_is_trusted_without_a_work_floor() {
        let store = temp_store();
        let genesis = put_header(&store, 0, [0u8; 32], 0);
        put_header(&store, 1, genesis, 1);
        assert!(stored_prefix_may_resume(&store, None, "regtest", 1, 1).unwrap());
        assert_eq!(
            clear_untrusted_header_prefix(&store, None, "regtest", 0).unwrap(),
            0
        );
        assert!(store.get_hash_by_height(1).unwrap().is_some());
    }

    #[test]
    fn contiguous_stored_header_tip_stops_at_a_side_row() {
        let store = temp_store();
        let mut prev = [0u8; 32];
        for height in 0u64..=2 {
            prev = put_header(&store, height, prev, height);
        }
        put_header(&store, 3, [7u8; 32], 99u64);
        let (tip, _) = contiguous_stored_header_tip(&store, 0, 100)
            .unwrap()
            .expect("prefix before the side row");
        assert_eq!(tip, 2);
    }

    #[test]
    fn presync_floor_needs_the_assume_valid_checkpoint() {
        let store = temp_store();
        assert!(!stored_prefix_meets_presync_floor(&store, "mainnet", 977_983).unwrap());
        store
            .store_height(
                MAINNET_PRESYNC_RELEASE_HEIGHT,
                &MAINNET_PRESYNC_RELEASE_HASH,
            )
            .unwrap();
        assert!(
            !stored_prefix_meets_presync_floor(
                &store,
                "mainnet",
                MAINNET_PRESYNC_RELEASE_HEIGHT - 1
            )
            .unwrap()
        );
        assert!(
            stored_prefix_meets_presync_floor(&store, "mainnet", MAINNET_PRESYNC_RELEASE_HEIGHT)
                .unwrap()
        );
        assert!(
            !stored_prefix_meets_presync_floor(&store, "signet", MAINNET_PRESYNC_RELEASE_HEIGHT)
                .unwrap()
        );
        store
            .store_height(MAINNET_PRESYNC_RELEASE_HEIGHT, &[1u8; 32])
            .unwrap();
        assert!(!stored_prefix_meets_presync_floor(&store, "mainnet", 977_983).unwrap());
    }

    #[test]
    fn signet_resume_without_chainwork_credits_prefix_work() {
        use super::super::headers_presync::HeadersPresync;

        let store = temp_store();
        // 0x1b00ffff is 2^16 times difficulty-1, above the signet floor in two blocks.
        let mut prev = [0u8; 32];
        for height in 0..2u64 {
            prev = put_header_bits(&store, height, prev, height, 0x1b00ffff);
        }
        let mut sync = HeadersPresync::new("signet");
        assert!(!sync.releases_assigner());
        assert!(release_skipped_without_chainwork(&mut sync, &store, "signet", 0, 1).unwrap());
        assert!(sync.releases_assigner());

        let low = temp_store();
        put_header_bits(&low, 0, [0u8; 32], 0, 0x207fffff);
        let mut held = HeadersPresync::new("signet");
        assert!(!release_skipped_without_chainwork(&mut held, &low, "signet", 0, 0).unwrap());
        assert!(!held.releases_assigner());
    }

    #[test]
    fn contiguous_stored_header_tip_none_on_empty_store() {
        use crate::storage::blockstore::BlockStore;
        use crate::storage::database::{Database, create_database, default_backend};
        use std::sync::Arc;
        use tempfile::TempDir;

        let dir = TempDir::new().unwrap();
        let db: Arc<dyn Database> =
            Arc::from(create_database(dir.path(), default_backend(), None).unwrap());
        let store = BlockStore::new(db).unwrap();
        assert!(
            contiguous_stored_header_tip(&store, 1, 100)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn n13_checkpoint_ranges_not_capped_by_peer_count() {
        let cps = [
            (0u64, [0u8; 32]),
            (100, [1u8; 32]),
            (200, [2u8; 32]),
            (300, [3u8; 32]),
            (400, [4u8; 32]),
        ];
        let ranges = checkpoint_header_ranges(&cps, 0, 400);
        assert_eq!(
            ranges.len(),
            4,
            "all windows kept (old bug: take(peers) dropped tail)"
        );
        assert_eq!(ranges[0].0, 0);
        assert_eq!(ranges[3].1, 400);
        // Peers=2 would have dropped ranges 2–3 under the old .take(peers) cap.
        assert!(ranges.len() > 2);
    }

    #[test]
    fn ibd_header_locator_heights_doubles_after_ten_steps() {
        let hs = ibd_header_locator_heights(20);
        assert_eq!(hs[0], 20);
        assert_eq!(&hs[0..10], &[20, 19, 18, 17, 16, 15, 14, 13, 12, 11]);
        assert!(hs.contains(&0), "locator must include genesis");
        let high = ibd_header_locator_heights(961_637);
        assert_eq!(high[0], 961_637);
        assert!(high.len() > 12);
        assert_eq!(*high.last().unwrap(), 0);
        assert!(high.contains(&961_628));
    }

    #[test]
    fn missing_height_zero_uses_the_caller_genesis() {
        use crate::storage::blockstore::BlockStore;
        use crate::storage::database::{Database, create_database, default_backend};
        use std::sync::Arc;
        use tempfile::TempDir;

        let dir = TempDir::new().unwrap();
        let db: Arc<dyn Database> =
            Arc::from(create_database(dir.path(), default_backend(), None).unwrap());
        let store = BlockStore::new(db).unwrap();
        let tip = [9u8; 32];
        let genesis = [0xabu8; 32];
        store.store_height(1, &tip).unwrap();
        let hashes = ibd_header_locator_hashes(&store, 1, &tip, &genesis).unwrap();
        assert_eq!(hashes.first(), Some(&tip));
        assert!(hashes.contains(&genesis));
        assert!(!hashes.contains(&blvm_protocol::GENESIS_BLOCK_HASH_INTERNAL));
    }

    #[test]
    fn n13_schedule_covers_all_ranges_with_one_inflight_per_peer() {
        let peer_count = 3;
        let range_count = 7;
        let assigned = simulate_header_range_schedule(peer_count, range_count);
        assert_eq!(assigned.len(), range_count);
        let mut seen = vec![false; range_count];
        for &(peer, range) in &assigned {
            assert!(peer < peer_count);
            assert!(!seen[range], "range {range} assigned twice");
            seen[range] = true;
        }
        assert!(seen.iter().all(|&s| s));

        // Replay concurrency: never exceed peer_count in-flight.
        let first_wave = peer_count.min(range_count);
        let mut inflight = first_wave;
        let mut free = peer_count - first_wave;
        let mut pending = range_count - first_wave;
        let mut max_inflight = inflight;
        for _ in first_wave..range_count {
            inflight -= 1;
            free += 1;
            inflight += 1;
            free -= 1;
            pending -= 1;
            max_inflight = max_inflight.max(inflight);
        }
        assert_eq!(pending, 0);
        assert!(max_inflight <= peer_count);
        assert_eq!(free + inflight, peer_count);
    }

    #[test]
    fn n13_extra_peers_idle_when_fewer_ranges() {
        let assigned = simulate_header_range_schedule(8, 3);
        assert_eq!(assigned.len(), 3);
        let peers_used: std::collections::HashSet<_> = assigned.iter().map(|(p, _)| *p).collect();
        assert_eq!(peers_used.len(), 3);
    }

    #[test]
    fn r216_header_slow_rtt_rotates_r215_stays_on_r214() {
        // R-214 ~103ms/batch (19466 h/s). R-215 ~1770ms/batch (1127 h/s).
        assert!(!header_batch_rtt_should_rotate(103.0));
        assert!(!header_batch_rtt_should_rotate(400.0));
        assert!(header_batch_rtt_should_rotate(401.0));
        assert!(header_batch_rtt_should_rotate(1770.0));
    }

    #[test]
    fn send_failure_selects_the_peer_that_followed() {
        let mut peers = vec!["A", "B", "C"];
        let idx = remove_header_peer(&mut peers, &"A", 0);
        assert_eq!(peers, vec!["B", "C"]);
        assert_eq!(peers[idx % peers.len()], "B");
        let mut again = vec!["A", "B"];
        let idx = remove_header_peer(&mut again, &"A", 0);
        assert_eq!(again[idx % again.len()], "B");
    }

    #[test]
    fn empty_non_tip_selects_the_peer_that_followed() {
        let mut peers = vec!["A", "B", "C"];
        let idx = move_header_peer_to_end(&mut peers, &"A", 0);
        assert_eq!(peers, vec!["B", "C", "A"]);
        assert_eq!(peers[idx % peers.len()], "B");
        let mut two = vec!["A", "B"];
        let idx = move_header_peer_to_end(&mut two, &"A", 0);
        assert_eq!(two, vec!["B", "A"]);
        assert_eq!(two[idx % two.len()], "B");
    }

    #[test]
    fn short_batch_below_target_does_not_complete_until_every_peer() {
        assert!(!short_header_batch_completes(499, 900_000, 1, 2));
        assert!(short_header_batch_completes(499, 900_000, 2, 2));
        assert!(short_header_batch_completes(900_000, 900_000, 1, 2));
        assert!(!short_header_batch_completes(97_999, 100_000, 1, 3));
        assert!(short_header_batch_completes(100_000, 100_000, 1, 3));
    }

    #[test]
    fn slow_short_batch_keeps_the_index_for_the_move() {
        assert_eq!(header_index_after_batch(0, true, true), 0);
        assert_eq!(header_index_after_batch(0, true, false), 1);
        assert_eq!(header_index_after_batch(0, false, true), 0);
        let mut peers = vec!["A", "B"];
        let idx = header_index_after_batch(0, true, true);
        let idx = move_header_peer_to_end(&mut peers, &"A", idx);
        assert_eq!(peers, vec!["B", "A"]);
        assert_eq!(peers[idx % peers.len()], "B");
        let mut last = vec!["A", "B"];
        let idx = header_index_after_batch(1, true, true);
        let idx = move_header_peer_to_end(&mut last, &"B", idx);
        assert_eq!(last[idx % last.len()], "A");
    }

    #[test]
    fn short_batch_from_the_last_slot_asks_the_other_peer() {
        let mut peers = vec!["A", "B"];
        let idx = move_header_peer_to_end(&mut peers, &"A", 0);
        assert!(!short_header_batch_completes(499, 900_000, 1, peers.len()));
        assert_eq!(peers[idx % peers.len()], "B");
        let mut last = vec!["A", "B"];
        let idx = move_header_peer_to_end(&mut last, &"B", 1);
        assert!(!short_header_batch_completes(499, 900_000, 1, last.len()));
        assert_eq!(last[idx % last.len()], "A");
        assert!(short_header_batch_completes(900_000, 900_000, 1, 2));
        assert!(short_header_batch_completes(499, 900_000, 2, 2));
    }

    #[test]
    fn dest_bg_empty_headers_at_genesis_is_not_ibd_tip() {
        // dest-bg 2026-08-25T07:21Z: empty getheaders at height 1 → COMPLETE 0
        // against target 963969. Rotate, do not declare tip.
        assert!(!empty_headers_is_ibd_tip(0, 963_969, 1, 2));
        assert!(
            !empty_headers_is_ibd_tip(1, 963_969, 1, 2),
            "one empty reply below the target rotates to the other peer"
        );
        assert!(!empty_headers_is_ibd_tip(961_638, 963_969, 1, 2));
        assert!(empty_headers_is_ibd_tip(961_638, 963_969, 2, 2));
        assert!(empty_headers_is_ibd_tip(1, 963_969, 1, 1));
        assert!(empty_headers_is_ibd_tip(963_969, 963_969, 1, 2));
        assert!(!empty_headers_is_ibd_tip(499_999, 963_969, 1, 2));
    }

    /// Testnet4 catch-up: rewind accepts a new 155498 in the batch, then the next
    /// header's prev equals that in-memory hash. The disk row at 155498 is the old
    /// tip and must not be the parent.
    #[test]
    fn stale_disk_parent_links_to_in_batch_hash() {
        let disk_155498 = [0x11u8; 32];
        let accepted_155498 = [0x22u8; 32];
        let unrelated = [0x33u8; 32];

        assert!(
            header_prev_links(Some(&disk_155498), &accepted_155498, &accepted_155498),
            "prev matches the header just accepted in this batch"
        );
        assert!(
            !header_prev_links(Some(&disk_155498), &accepted_155498, &disk_155498),
            "a header that extends the stale disk row is not this walk's child"
        );
        assert!(!header_prev_links(
            Some(&disk_155498),
            &accepted_155498,
            &unrelated
        ));

        // Committed parent: disk hash and walk hash are the same.
        assert!(header_prev_links(
            Some(&accepted_155498),
            &accepted_155498,
            &accepted_155498
        ));
        assert!(!header_prev_links(
            Some(&accepted_155498),
            &accepted_155498,
            &disk_155498
        ));

        // No row yet (header still inside the same uncommitted batch).
        assert!(header_prev_links(None, &accepted_155498, &accepted_155498));
        assert!(!header_prev_links(None, &accepted_155498, &disk_155498));
    }

    /// av3: height 157905's header pointed at the other block stored at 157904.
    /// Skipping that height would treat it as the next block of the active chain.
    #[test]
    fn stored_height_stops_when_prev_is_not_the_active_parent() {
        use crate::storage::database::{Database, create_database, default_backend};
        use std::sync::Arc;

        let dir = tempfile::TempDir::new().unwrap();
        let db: Arc<dyn Database> =
            Arc::from(create_database(dir.path(), default_backend(), None).unwrap());
        let store = BlockStore::new(db).unwrap();
        let grandparent = [0x0fu8; 32];
        let active_parent = [0x32u8; 32];
        let side_parent = [0x02u8; 32];
        let child = [0x06u8; 32];
        let parent_header = blvm_protocol::BlockHeader {
            version: 1,
            prev_block_hash: grandparent,
            merkle_root: [1u8; 32],
            timestamp: 1_700_000_000,
            bits: 0x1d00ffff,
            nonce: 1,
        };
        let child_header = blvm_protocol::BlockHeader {
            version: 1,
            prev_block_hash: side_parent,
            merkle_root: [2u8; 32],
            timestamp: 1_700_000_001,
            bits: 0x1d00ffff,
            nonce: 2,
        };
        store.store_height(157903, &grandparent).unwrap();
        store.store_header(&active_parent, &parent_header).unwrap();
        store.store_height(157904, &active_parent).unwrap();
        store.store_header(&child, &child_header).unwrap();
        store.store_height(157905, &child).unwrap();

        assert!(
            stored_height_extends_active_parent(&store, 157904, &active_parent).unwrap(),
            "157904 extends the active hash at 157903"
        );
        assert!(
            !stored_height_extends_active_parent(&store, 157905, &child).unwrap(),
            "157905 extends the side header at 157904, not the active hash"
        );
    }

    #[test]
    fn ibd_header_path_rejects_future_and_mtp() {
        let store = temp_store();
        let parent = put_header(&store, 0, [0u8; 32], 0);
        let now = crate::utils::current_timestamp();
        let load = |hash: &[u8; 32]| store.get_header(hash).ok().flatten();
        assert!(!crate::network::header_time::header_clock_allows(
            now + 7201,
            parent,
            &[],
            &load,
            now,
        ));
        assert!(!crate::network::header_time::header_clock_allows(
            1_600_000_000,
            parent,
            &[],
            &load,
            now,
        ));
        assert!(crate::network::header_time::header_clock_allows(
            1_600_000_001,
            parent,
            &[],
            &load,
            now,
        ));
    }

    #[test]
    fn ibd_download_headers_checks_the_clock_before_presync() {
        let src = include_str!("headers.rs");
        let body = src
            .split("pub(crate) async fn download_headers")
            .nth(1)
            .expect("download_headers");
        let body = body.split("#[cfg(test)]").next().unwrap();
        let clock = body
            .find("header_clock_allows")
            .expect("IBD download must call the shared clock gate");
        let presync = body
            .find("presync_record")
            .expect("IBD download must still record presync");
        assert!(
            clock < presync,
            "clock check must run before presync_record"
        );
        assert!(
            body.contains("last_hash"),
            "IBD clock walk must use the parent hash"
        );
        let pending_times = body
            .find("let mut pending_times")
            .expect("IBD download must keep unstored header times");
        let batch_loop = body
            .find("while current_height <= end_height")
            .expect("IBD download must loop over batches");
        assert!(
            pending_times < batch_loop,
            "header times must outlive a batch, because presync stores nothing"
        );
    }
}

#[cfg(test)]
mod ibd_target_tests {
    use super::ibd_target_height;

    #[test]
    fn a_caught_up_node_does_not_aim_a_million_blocks_past_the_tip() {
        assert_eq!(ibd_target_height(158_040, None, 158_040), 158_040);
        assert_eq!(ibd_target_height(158_040, Some(158_040), 158_040), 158_040);
    }

    #[test]
    fn linked_headers_above_the_tip_are_the_target_when_no_peer_is_ahead() {
        assert_eq!(ibd_target_height(157_910, None, 158_036), 158_036);
    }

    #[test]
    fn a_peer_ahead_of_the_tip_wins_over_stored_headers() {
        assert_eq!(ibd_target_height(100, Some(250), 180), 250);
    }

    #[test]
    fn a_fresh_node_still_bootstraps_without_peers_or_headers() {
        assert_eq!(ibd_target_height(0, None, 0), 1_000_000);
    }
}

#[cfg(test)]
mod catch_up_body_target_tests {
    use super::catch_up_body_target;

    #[test]
    fn an_advertised_tip_with_no_linking_header_does_not_start_ibd() {
        assert_eq!(catch_up_body_target(978_980, 985_003, 978_980), None);
        assert_eq!(catch_up_body_target(978_980, 978_980, 978_980), None);
    }

    #[test]
    fn linked_headers_clamp_an_inflated_advertisement() {
        assert_eq!(
            catch_up_body_target(978_980, 985_003, 978_981),
            Some(978_981)
        );
        assert_eq!(
            catch_up_body_target(978_980, 979_000, 979_500),
            Some(979_000)
        );
    }

    #[test]
    fn stored_headers_still_download_when_version_height_is_not_ahead() {
        assert_eq!(catch_up_body_target(100, 100, 180), Some(180));
    }
}

#[cfg(test)]
mod header_range_timeout_tests {
    use super::header_range_timeout;
    use crate::config::RequestTimeoutConfig;
    use tokio::time::Duration;

    #[test]
    fn header_range_waits_for_the_configured_async_timeout() {
        let wait = header_range_timeout(&RequestTimeoutConfig::default());
        assert_eq!(wait, Duration::from_secs(300));
        assert!(wait > Duration::from_secs(11));
    }

    #[test]
    fn disconnected_header_is_not_appended() {
        let locator = [1u8; 32];
        assert!(!super::header_batch_extends(&locator, &[2u8; 32]));
        assert!(super::header_batch_extends(&locator, &locator));
    }

    #[test]
    fn presync_rotates_away_from_slow_peers_without_double_advancing() {
        // Fast full batch stays on the current peer.
        assert_eq!(
            super::presync_index_after_batch(2, 103.0, false, false),
            (2, false)
        );
        // Slow full batch (>400ms RTT, matching REDOWNLOAD) advances to the next peer.
        assert_eq!(
            super::presync_index_after_batch(2, 850.0, false, false),
            (3, true)
        );
        // Short batches and peer faults already mutated peer_addrs/idx; never double-advance.
        assert_eq!(
            super::presync_index_after_batch(2, 850.0, true, false),
            (2, false)
        );
        assert_eq!(
            super::presync_index_after_batch(2, 850.0, false, true),
            (2, false)
        );
    }
}
