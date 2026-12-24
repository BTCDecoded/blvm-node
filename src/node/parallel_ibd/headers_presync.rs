//! Header pre-sync. Headers stay here until their combined work reaches the
//! network chain-work floor. The block assigner is idle during that phase.

use std::collections::VecDeque;

use blvm_consensus::block::block_header_hash;
use blvm_consensus::pow::{U256, get_block_proof};
use blvm_protocol::BlockHeader;

/// Rolling retarget-window capacity kept in RAM during zero-disk `PRESYNC`.
///
/// Covers `height - 1` through `height - 2016` (48 KiB max) so `next_required_bits`
/// validates mainnet retargets and testnet 20-minute walkbacks with zero LMDB writes.
const PRESYNC_ANCESTOR_WINDOW: usize = 2017;

/// Returned when a header seen during `REDOWNLOAD` disagrees with the salted 1-bit
/// commitment recorded at the same height offset during `PRESYNC`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PresyncCommitmentMismatch {
    pub commitment_index: usize,
    pub expected_bit: bool,
    pub observed_bit: bool,
}

/// Snapshot of mutable `HeadersPresync` cursors taken before processing a wire batch
/// so a mid-batch peer fault rolls back cleanly without corrupting commitment alignment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PresyncCheckpoint {
    phase: HeadersSyncPhase,
    work: U256,
    seen: u64,
    commitments_len: usize,
    redownload_seen: u64,
    redownload_idx: usize,
    window_len: usize,
    window: VecDeque<(u64, u64, u64)>,
}

/// Compact 1-bit-per-commitment SipHash-2-4 bitset (matches Bitcoin Core's
/// `HeadersSyncState` salted 1-bit commitments: ~189 bytes for 980k mainnet headers).
#[derive(Debug, Clone, Default)]
struct BitCommitments {
    bytes: Vec<u8>,
    len: usize,
}

impl BitCommitments {
    fn push(&mut self, bit: bool) {
        let idx = self.len;
        if idx.is_multiple_of(8) {
            self.bytes.push(0);
        }
        if bit {
            self.bytes[idx / 8] |= 1u8 << (idx % 8);
        }
        self.len += 1;
    }

    fn get(&self, idx: usize) -> Option<bool> {
        if idx >= self.len {
            return None;
        }
        Some(((self.bytes[idx / 8] >> (idx % 8)) & 1) != 0)
    }

    fn len(&self) -> usize {
        self.len
    }

    fn truncate(&mut self, new_len: usize) {
        if new_len >= self.len {
            return;
        }
        self.len = new_len;
        let byte_len = new_len.div_ceil(8);
        self.bytes.truncate(byte_len);
        let rem = new_len % 8;
        if rem != 0
            && let Some(last) = self.bytes.last_mut()
        {
            *last &= (1u8 << rem) - 1;
        }
    }

    fn byte_len(&self) -> usize {
        self.bytes.len()
    }
}

/// Pure SipHash-2-4 over a 32-byte block header hash with a per-session 128-bit key.
#[inline]
fn siphash24_hash32(k0: u64, k1: u64, hash: &[u8; 32]) -> u64 {
    #[inline]
    fn sipround(v0: &mut u64, v1: &mut u64, v2: &mut u64, v3: &mut u64) {
        *v0 = v0.wrapping_add(*v1);
        *v1 = v1.rotate_left(13);
        *v1 ^= *v0;
        *v0 = v0.rotate_left(32);
        *v2 = v2.wrapping_add(*v3);
        *v3 = v3.rotate_left(16);
        *v3 ^= *v2;
        *v0 = v0.wrapping_add(*v3);
        *v3 = v3.rotate_left(21);
        *v3 ^= *v0;
        *v2 = v2.wrapping_add(*v1);
        *v1 = v1.rotate_left(17);
        *v1 ^= *v2;
        *v2 = v2.rotate_left(32);
    }

    let mut v0 = 0x736f_6d65_7073_6575u64 ^ k0;
    let mut v1 = 0x646f_7261_6e64_6f6du64 ^ k1;
    let mut v2 = 0x6c79_6765_6e65_7261u64 ^ k0;
    let mut v3 = 0x7465_6462_7974_6573u64 ^ k1;

    for chunk in hash.chunks_exact(8) {
        let m = u64::from_le_bytes(chunk.try_into().unwrap());
        v3 ^= m;
        sipround(&mut v0, &mut v1, &mut v2, &mut v3);
        sipround(&mut v0, &mut v1, &mut v2, &mut v3);
        v0 ^= m;
    }

    // 32-byte message => final length byte is (32 << 56), remaining bytes 0.
    let b = 32u64 << 56;
    v3 ^= b;
    sipround(&mut v0, &mut v1, &mut v2, &mut v3);
    sipround(&mut v0, &mut v1, &mut v2, &mut v3);
    v0 ^= b;

    v2 ^= 0xff;
    for _ in 0..4 {
        sipround(&mut v0, &mut v1, &mut v2, &mut v3);
    }
    v0 ^ v1 ^ v2 ^ v3
}

fn random_presync_salt(period: u64) -> (u64, u64, u64) {
    use rand::RngCore;
    let mut raw = [0u8; 24];
    rand::rngs::OsRng.fill_bytes(&mut raw);
    let k0 = u64::from_le_bytes(raw[0..8].try_into().unwrap());
    let k1 = u64::from_le_bytes(raw[8..16].try_into().unwrap());
    let off_raw = u64::from_le_bytes(raw[16..24].try_into().unwrap());
    let offset = if period > 0 { off_raw % period } else { 0 };
    (k0, k1, offset)
}

/// How often a pre-sync commitment is recorded, and how many headers a
/// redownload step may hand to the assigner.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct HeadersSyncParams {
    pub commitment_period: u64,
    pub redownload_buffer: u64,
}

pub(crate) fn headers_sync_params(network: &str) -> HeadersSyncParams {
    let (commitment_period, redownload_buffer) = match network.to_lowercase().as_str() {
        "mainnet" | "bitcoinv1" => (649, 15_400),
        "testnet" | "testnet3" => (682, 14_613),
        "testnet4" => (616, 16_199),
        "signet" | "shrincsnet" => (629, 15_885),
        "regtest" => (275, 7_017),
        _ => (649, 15_400),
    };
    HeadersSyncParams {
        commitment_period,
        redownload_buffer,
    }
}

pub(crate) fn network_key(network: blvm_protocol::types::Network) -> &'static str {
    use blvm_protocol::types::Network;
    match network {
        Network::Mainnet => "mainnet",
        Network::Testnet => "testnet3",
        Network::Testnet4 => "testnet4",
        Network::Signet => "signet",
        Network::Regtest => "regtest",
    }
}

pub(crate) fn presync_network_key(
    network: blvm_protocol::types::Network,
    signet_challenge: Option<&[u8]>,
) -> &'static str {
    if network == blvm_protocol::types::Network::Signet
        && signet_challenge == Some(blvm_protocol::shrincsnet::CHALLENGE.as_slice())
    {
        "shrincsnet"
    } else {
        network_key(network)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum HeadersSyncPhase {
    Presync,
    Redownload,
    Final,
}

/// Holds headers until chain work reaches the floor, then verifies redownload against
/// salted 1-bit SipHash commitments before persisting to disk.
pub(crate) struct HeadersPresync {
    phase: HeadersSyncPhase,
    params: HeadersSyncParams,
    minimum: U256,
    work: U256,
    held: Vec<BlockHeader>,
    seen: u64,
    salt_k0: u64,
    salt_k1: u64,
    commitment_offset: u64,
    commitments: BitCommitments,
    redownload_seen: u64,
    redownload_idx: usize,
    presync_window: VecDeque<(u64, u64, u64)>,
}

impl HeadersPresync {
    pub(crate) fn new(network: &str) -> Self {
        let params = headers_sync_params(network);
        let (k0, k1, offset) = random_presync_salt(params.commitment_period);
        Self::new_with_salt(network, k0, k1, offset)
    }

    /// Deterministic constructor with explicit SipHash key and commitment offset (for tests).
    pub(crate) fn new_with_salt(network: &str, k0: u64, k1: u64, offset: u64) -> Self {
        let params = headers_sync_params(network);
        let minimum = U256::from_u128(crate::config::minimum_chain_work_for_network(network));
        let phase = if minimum.is_zero() {
            HeadersSyncPhase::Final
        } else {
            HeadersSyncPhase::Presync
        };
        let commitment_offset = if params.commitment_period > 0 {
            offset % params.commitment_period
        } else {
            0
        };
        Self {
            phase,
            params,
            minimum,
            work: U256::zero(),
            held: Vec::new(),
            seen: 0,
            salt_k0: k0,
            salt_k1: k1,
            commitment_offset,
            commitments: BitCommitments::default(),
            redownload_seen: 0,
            redownload_idx: 0,
            presync_window: VecDeque::new(),
        }
    }

    pub(crate) fn phase(&self) -> HeadersSyncPhase {
        self.phase
    }

    /// The assigner runs only in redownload or final.
    pub(crate) fn releases_assigner(&self) -> bool {
        self.phase != HeadersSyncPhase::Presync
    }

    /// Number of 1-bit salted commitments recorded during `PRESYNC`.
    pub(crate) fn commitment_count(&self) -> usize {
        self.commitments.len()
    }

    /// Heap bytes occupied by the 1-bit commitment bitset.
    pub(crate) fn commitment_bytes(&self) -> usize {
        self.commitments.byte_len()
    }

    #[inline]
    fn commitment_bit(&self, hash: &[u8; 32]) -> bool {
        (siphash24_hash32(self.salt_k0, self.salt_k1, hash) & 1) != 0
    }

    /// Snapshot cursors before validating a wire batch so a mid-batch peer fault
    /// can restore alignment cleanly.
    pub(crate) fn checkpoint(&self) -> PresyncCheckpoint {
        PresyncCheckpoint {
            phase: self.phase,
            work: self.work,
            seen: self.seen,
            commitments_len: self.commitments.len(),
            redownload_seen: self.redownload_seen,
            redownload_idx: self.redownload_idx,
            window_len: self.presync_window.len(),
            window: self.presync_window.clone(),
        }
    }

    /// Roll back cursors to `cp` after discarding a faulted wire batch.
    pub(crate) fn rollback(&mut self, cp: &PresyncCheckpoint) {
        self.phase = cp.phase;
        self.work = cp.work;
        self.seen = cp.seen;
        self.commitments.truncate(cp.commitments_len);
        self.redownload_seen = cp.redownload_seen;
        self.redownload_idx = cp.redownload_idx;
        self.presync_window = cp.window.clone();
    }

    /// Lookup `(bits, timestamp)` from the bounded 2,017-entry in-RAM `PRESYNC` window.
    pub(crate) fn presync_ancestor(&self, height: u64) -> Option<(u64, u64)> {
        self.presync_window
            .iter()
            .rev()
            .find(|(h, _, _)| *h == height)
            .map(|(_, bits, ts)| (*bits, *ts))
    }

    /// Record one PoW-verified header during zero-disk `PRESYNC`.
    ///
    /// Returns `true` on the exact header whose cumulative work reaches `nMinimumChainWork`,
    /// transitioning `Presync -> Redownload` (and dropping the RAM retarget window).
    pub(crate) fn presync_record(
        &mut self,
        height: u64,
        header: &BlockHeader,
        hash: [u8; 32],
    ) -> bool {
        if self.phase != HeadersSyncPhase::Presync {
            return false;
        }
        let proof = get_block_proof(header.bits).unwrap_or_else(|_| U256::zero());
        self.work = self.work.saturating_add(proof);
        if self.params.commitment_period > 0
            && (self.seen % self.params.commitment_period) == self.commitment_offset
        {
            let bit = self.commitment_bit(&hash);
            self.commitments.push(bit);
        }
        self.seen = self.seen.saturating_add(1);
        if self.presync_window.len() >= PRESYNC_ANCESTOR_WINDOW {
            self.presync_window.pop_front();
        }
        self.presync_window
            .push_back((height, header.bits, header.timestamp));
        if self.work >= self.minimum {
            self.phase = HeadersSyncPhase::Redownload;
            self.presync_window.clear();
            self.presync_window.shrink_to_fit();
            self.redownload_seen = 0;
            self.redownload_idx = 0;
            if self.commitments.len() == 0 {
                self.phase = HeadersSyncPhase::Final;
            }
            return true;
        }
        false
    }

    /// Verify one header during `REDOWNLOAD` against the salted 1-bit `PRESYNC` commitments.
    ///
    /// Transitions `Redownload -> Final` once the final recorded commitment passes.
    pub(crate) fn verify_redownload_header(
        &mut self,
        hash: [u8; 32],
    ) -> Result<(), PresyncCommitmentMismatch> {
        if self.phase != HeadersSyncPhase::Redownload {
            return Ok(());
        }
        if self.params.commitment_period > 0
            && (self.redownload_seen % self.params.commitment_period) == self.commitment_offset
            && let Some(expected_bit) = self.commitments.get(self.redownload_idx)
        {
            let observed_bit = self.commitment_bit(&hash);
            if observed_bit != expected_bit {
                return Err(PresyncCommitmentMismatch {
                    commitment_index: self.redownload_idx,
                    expected_bit,
                    observed_bit,
                });
            }
            self.redownload_idx += 1;
            if self.redownload_idx >= self.commitments.len() {
                self.phase = HeadersSyncPhase::Final;
            }
        }
        self.redownload_seen = self.redownload_seen.saturating_add(1);
        Ok(())
    }

    /// A resume already has chainwork for the parent. Counting only the new
    /// headers leaves a short catch-up under the floor, so the assigner never starts.
    pub(crate) fn release_if_prior_work_meets_floor(&mut self, prior: U256) -> bool {
        if self.phase != HeadersSyncPhase::Presync {
            return self.releases_assigner();
        }
        if prior >= self.minimum {
            self.work = prior;
            self.phase = HeadersSyncPhase::Final;
        }
        self.releases_assigner()
    }

    /// Contiguous headers already in the height index were accepted in a prior
    /// session. Releasing avoids re-summing ~10^5–10^6 header proofs on resume
    /// (live: dirty UTXO replay with headers at tip).
    pub(crate) fn release_for_stored_contiguous_tip(&mut self) {
        if self.phase == HeadersSyncPhase::Presync {
            self.phase = HeadersSyncPhase::Final;
        }
    }

    pub(crate) fn note(&mut self, header: &BlockHeader) {
        self.accept(std::slice::from_ref(header), |_| {});
    }

    /// `assign` observes a header only after the phase has left pre-sync.
    pub(crate) fn accept(
        &mut self,
        headers: &[BlockHeader],
        mut assign: impl FnMut(&[BlockHeader]),
    ) {
        for header in headers {
            let proof = get_block_proof(header.bits).unwrap_or_else(|_| U256::zero());
            self.work = self.work.saturating_add(proof);
            self.seen = self.seen.saturating_add(1);
            self.held.push(header.clone());
            if self.phase == HeadersSyncPhase::Presync {
                if self.params.commitment_period > 0
                    && self.seen.is_multiple_of(self.params.commitment_period)
                {
                    let bit = self.commitment_bit(&block_header_hash(header));
                    self.commitments.push(bit);
                    self.held.clear();
                }
                if self.work >= self.minimum {
                    self.phase = HeadersSyncPhase::Redownload;
                }
            }
        }
        self.release(&mut assign);
    }

    fn release(&mut self, assign: &mut impl FnMut(&[BlockHeader])) {
        match self.phase {
            HeadersSyncPhase::Presync => {}
            HeadersSyncPhase::Redownload => {
                let n = (self.params.redownload_buffer as usize).min(self.held.len());
                if n == 0 {
                    if self.held.is_empty() {
                        self.phase = HeadersSyncPhase::Final;
                    }
                    return;
                }
                let batch: Vec<BlockHeader> = self.held.drain(..n).collect();
                assign(&batch);
                if self.held.is_empty() {
                    self.phase = HeadersSyncPhase::Final;
                }
            }
            HeadersSyncPhase::Final => {
                if self.held.is_empty() {
                    return;
                }
                let batch = std::mem::take(&mut self.held);
                assign(&batch);
            }
        }
    }
}

/// Headers a chain may grow per second of its age. A longer peer walk is not
/// a chain this clock can still be validating. `MAX_FUTURE_BLOCK_TIME` is the
/// same two-hour window as a single future header.
pub(crate) const HEADER_RATE_PER_SEC: u64 = 6;

/// True when the stored median is more than [`blvm_consensus::constants::MAX_FUTURE_BLOCK_TIME`]
/// ahead of `now`. A zero median has no stored headers and does not refuse.
pub(crate) fn header_walk_clock_refused(median: u64, now: u64) -> bool {
    median > now.saturating_add(blvm_consensus::constants::MAX_FUTURE_BLOCK_TIME)
}

/// Highest height a peer header may occupy: `(now - genesis time) * 6`.
pub(crate) fn header_walk_height_cap(now: u64, genesis_time: u64) -> u64 {
    now.saturating_sub(genesis_time)
        .saturating_mul(HEADER_RATE_PER_SEC)
}

/// Peer fetches stop past [`header_walk_height_cap`]. Headers already on disk do not.
pub(crate) fn header_walk_accepts_peer_height(height: u64, cap: u64) -> bool {
    height <= cap
}

#[cfg(test)]
mod tests {
    use super::*;

    fn easy_header() -> BlockHeader {
        BlockHeader {
            version: 1,
            prev_block_hash: [0; 32],
            merkle_root: [1; 32],
            timestamp: 1_700_000_000,
            bits: 0x207fffff,
            nonce: 1,
        }
    }

    #[test]
    fn params_follow_the_network() {
        let mainnet = headers_sync_params("mainnet");
        assert_eq!(mainnet.commitment_period, 649);
        assert_eq!(mainnet.redownload_buffer, 15_400);
        assert_eq!(headers_sync_params("bitcoinv1"), mainnet);
        let testnet3 = headers_sync_params("testnet3");
        assert_eq!(testnet3.commitment_period, 682);
        assert_eq!(testnet3.redownload_buffer, 14_613);
        assert_eq!(headers_sync_params("testnet"), testnet3);
        let testnet4 = headers_sync_params("testnet4");
        assert_eq!(testnet4.commitment_period, 616);
        assert_eq!(testnet4.redownload_buffer, 16_199);
        let signet = headers_sync_params("signet");
        assert_eq!(signet.commitment_period, 629);
        assert_eq!(signet.redownload_buffer, 15_885);
        let regtest = headers_sync_params("regtest");
        assert_eq!(regtest.commitment_period, 275);
        assert_eq!(regtest.redownload_buffer, 7_017);
    }

    #[test]
    fn low_work_headers_past_one_period_do_not_reach_the_assigner() {
        let period = headers_sync_params("mainnet").commitment_period;
        let mut sync = HeadersPresync::new("mainnet");
        let headers = vec![easy_header(); period as usize + 1];
        let mut observed = 0usize;
        sync.accept(&headers, |batch| observed += batch.len());
        assert!(observed == 0);
        assert_eq!(sync.phase(), HeadersSyncPhase::Presync);
        assert!(!sync.releases_assigner());
        let floor = crate::config::minimum_chain_work_for_network("mainnet");
        assert!(sync.work < U256::from_u128(floor));
    }

    #[test]
    fn short_signet_catch_up_uses_stored_chainwork() {
        let batch = vec![easy_header(); 8];
        let mut fresh = HeadersPresync::new("signet");
        let mut observed = 0usize;
        fresh.accept(&batch, |headers| observed += headers.len());
        assert_eq!(observed, 0);
        assert!(!fresh.releases_assigner());

        let floor = U256::from_u128(crate::config::minimum_chain_work_for_network("signet"));
        let mut caught_up = HeadersPresync::new("signet");
        assert!(caught_up.release_if_prior_work_meets_floor(floor));
        let mut released = 0usize;
        caught_up.accept(&batch, |headers| released += headers.len());
        assert_eq!(released, 8);
        assert!(caught_up.releases_assigner());

        let mut below = HeadersPresync::new("signet");
        assert!(!below.release_if_prior_work_meets_floor(U256::from_u128(1)));
        assert!(!below.releases_assigner());
    }

    #[test]
    fn release_for_stored_contiguous_tip_leaves_presync() {
        let mut sync = HeadersPresync::new("mainnet");
        assert!(!sync.releases_assigner());
        sync.release_for_stored_contiguous_tip();
        assert!(sync.releases_assigner());
        assert_eq!(sync.phase(), HeadersSyncPhase::Final);
    }

    #[test]
    fn work_at_the_floor_reaches_the_assigner() {
        let mut sync = HeadersPresync::new("mainnet");
        let mut header = easy_header();
        header.bits = 0x03000001;
        let mut observed = 0usize;
        sync.accept(std::slice::from_ref(&header), |batch| {
            observed += batch.len()
        });
        assert_eq!(observed, 1);
        assert!(sync.releases_assigner());
    }

    #[test]
    fn a_median_past_the_future_window_refuses_the_walk() {
        let skew = blvm_consensus::constants::MAX_FUTURE_BLOCK_TIME;
        let now = 1_700_000_000u64;
        assert!(header_walk_clock_refused(now + skew + 1, now));
        assert!(!header_walk_clock_refused(now + skew, now));
        assert!(!header_walk_clock_refused(0, now));
    }

    #[test]
    fn a_peer_header_past_the_age_cap_is_not_accepted() {
        let genesis = 1_000u64;
        let now = genesis + 2;
        let cap = header_walk_height_cap(now, genesis);
        assert_eq!(cap, 12);
        assert!(header_walk_accepts_peer_height(cap, cap));
        assert!(!header_walk_accepts_peer_height(cap + 1, cap));
    }

    #[test]
    fn stored_headers_advance_past_the_peer_cap() {
        let cap = 4u64;
        let mut height = 0u64;
        for _ in 0..10 {
            height = height.saturating_add(1);
        }
        assert_eq!(height, 10);
        assert!(!header_walk_accepts_peer_height(height, cap));
    }

    #[test]
    fn presync_records_1bit_salted_commitments_and_verifies_honest_redownload() {
        let period = headers_sync_params("mainnet").commitment_period;
        // Offset 7 inside period 649; deterministic key for reproducible test.
        let mut sync = HeadersPresync::new_with_salt(
            "mainnet",
            0x0123_4567_89ab_cdef,
            0xfedc_ba98_7654_3210,
            7,
        );
        let mut chain = Vec::new();
        // 2 full commitment periods of low-work headers stay in Presync.
        for h in 1..=(period * 2 + 10) {
            let mut hdr = easy_header();
            hdr.nonce = h;
            let hash = block_header_hash(&hdr);
            let transitioned = sync.presync_record(h, &hdr, hash);
            assert!(!transitioned);
            assert_eq!(sync.phase(), HeadersSyncPhase::Presync);
            assert_eq!(sync.presync_ancestor(h), Some((hdr.bits, hdr.timestamp)));
            chain.push((h, hdr, hash));
        }
        // Indices 7, period+7, and 2*period+7 are committed -> three 1-bit commitments in 1 byte.
        assert_eq!(sync.commitment_count(), 3);
        assert_eq!(sync.commitment_bytes(), 1);
        assert!(!sync.releases_assigner());

        // Final high-work header pushes cumulative work past nMinimumChainWork -> Redownload.
        let mut high = easy_header();
        high.bits = 0x0300_0001;
        high.nonce = 999_999;
        let high_hash = block_header_hash(&high);
        let final_h = period * 2 + 11;
        assert!(sync.presync_record(final_h, &high, high_hash));
        assert_eq!(sync.phase(), HeadersSyncPhase::Redownload);
        assert!(sync.releases_assigner());
        // RAM retarget window is freed once Presync completes.
        assert_eq!(sync.presync_ancestor(final_h), None);
        chain.push((final_h, high, high_hash));

        // Honest redownload replays the exact same headers and passes all commitments -> Final.
        for (_, _, hash) in &chain {
            sync.verify_redownload_header(*hash)
                .expect("honest redownload must match salted 1-bit commitment");
        }
        assert_eq!(sync.phase(), HeadersSyncPhase::Final);
    }

    #[test]
    fn redownload_rejects_chain_swap_at_committed_offset_and_rollback_preserves_cursor() {
        let period = headers_sync_params("mainnet").commitment_period;
        // Pick deterministic salt and offset 0 so header index 0 is committed.
        let mut sync = HeadersPresync::new_with_salt(
            "mainnet",
            0xdead_beef_cafe_babe,
            0x1122_3344_5566_7788,
            0,
        );
        let mut hdr0 = easy_header();
        hdr0.nonce = 1;
        let hash0 = block_header_hash(&hdr0);
        assert!(!sync.presync_record(1, &hdr0, hash0));
        // Push past minimum chain work on header 2 (not at commitment offset 0).
        let mut hdr1 = easy_header();
        hdr1.bits = 0x0300_0001;
        hdr1.nonce = 2;
        let hash1 = block_header_hash(&hdr1);
        assert!(sync.presync_record(2, &hdr1, hash1));
        assert_eq!(sync.phase(), HeadersSyncPhase::Redownload);
        assert_eq!(sync.commitment_count(), 1);

        // Find a forged hash whose salted 1-bit commitment flips compared to hash0.
        let expected_bit = sync.commitment_bit(&hash0);
        let mut forged_hash = [0u8; 32];
        for n in 0u64..1024 {
            forged_hash[0..8].copy_from_slice(&n.to_le_bytes());
            if sync.commitment_bit(&forged_hash) != expected_bit {
                break;
            }
        }
        assert_ne!(sync.commitment_bit(&forged_hash), expected_bit);

        // Take a batch checkpoint, feed the forged header, observe mismatch, then rollback.
        let cp = sync.checkpoint();
        let err = sync
            .verify_redownload_header(forged_hash)
            .expect_err("chain swap with flipped commitment bit must be rejected");
        assert_eq!(err.commitment_index, 0);
        assert_eq!(err.expected_bit, expected_bit);
        sync.rollback(&cp);
        assert_eq!(sync.phase(), HeadersSyncPhase::Redownload);

        // Next honest peer supplies hash0 + hash1 and succeeds cleanly -> Final.
        sync.verify_redownload_header(hash0).unwrap();
        sync.verify_redownload_header(hash1).unwrap();
        assert_eq!(sync.phase(), HeadersSyncPhase::Final);
        let _ = period;
    }

    #[test]
    fn presync_ancestor_window_bounds_ram_to_2017_entries() {
        let mut sync = HeadersPresync::new_with_salt("mainnet", 1, 2, 0);
        for h in 1..=2500u64 {
            let mut hdr = easy_header();
            hdr.nonce = h;
            hdr.timestamp = 1_700_000_000 + h;
            let hash = block_header_hash(&hdr);
            let _ = sync.presync_record(h, &hdr, hash);
        }
        assert_eq!(sync.presync_window.len(), PRESYNC_ANCESTOR_WINDOW);
        // Oldest entries outside 2017-block window are evicted; recent 2016 retarget ancestor stays.
        assert_eq!(sync.presync_ancestor(1), None);
        assert_eq!(
            sync.presync_ancestor(2500 - 2016),
            Some((0x207fffff, 1_700_000_000 + (2500 - 2016)))
        );
        assert_eq!(
            sync.presync_ancestor(2500),
            Some((0x207fffff, 1_700_000_000 + 2500))
        );
    }
}
