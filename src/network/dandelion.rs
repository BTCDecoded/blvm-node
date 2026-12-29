//! Dandelion++: Privacy-Preserving Transaction Relay
//!
//! Specification: https://github.com/bitcoin/bips/blob/master/bip-0156.mediawiki (Dandelion)
//! Extended version: Dandelion++ with improved anonymity guarantees
//!
//! Orange Paper Section 10.6: Implementation invariants verified via blvm-spec-lock.
//!
//! Dandelion++ operates in two phases:
//! 1. Stem Phase: Transaction relayed along a random path (obscures origin)
//! 2. Fluff Phase: Transaction broadcast to all peers (standard diffusion)
//!
//! This provides formal anonymity guarantees against transaction origin analysis.

#[cfg(feature = "dandelion")]
#[cfg(feature = "spec-lock")]
use blvm_spec_lock::spec_locked;

use blvm_protocol::Hash;
use rand::rngs::StdRng;
use rand::{Rng, SeedableRng};
use std::collections::HashMap;
use std::time::{Duration, Instant};
use tracing::debug;

/// Dandelion relay state
pub struct DandelionRelay<C: Clock = SystemClock> {
    /// Active stem paths per peer (peer_id -> next_stem_peer)
    stem_paths: HashMap<String, StemPath>,
    /// Transactions in stem phase (tx_hash -> stem_state)
    stem_txs: HashMap<Hash, StemState>,
    /// Stem phase timeout (default: 10 seconds)
    stem_timeout: Duration,
    /// Probability of fluffing at each hop (default: 0.1 = 10%)
    fluff_probability: f64,
    /// Maximum stem hops before forced fluff (default: 2)
    max_stem_hops: u8,
    /// RNG for deterministic testing
    rng: StdRng,
    /// Clock for deterministic testing
    clock: C,
}

/// Stem path for a peer
#[derive(Debug, Clone)]
struct StemPath {
    /// Next peer in the stem path
    next_peer: String,
    /// When this path expires
    expiry: Instant,
    /// Current hop count
    hop_count: u8,
}

/// Stem phase state for a transaction
#[derive(Debug, Clone)]
pub struct StemState {
    /// Current peer in stem path
    current_peer: String,
    /// Next peer in stem path (if any)
    next_peer: Option<String>,
    /// When stem phase started
    stem_start: Instant,
    /// Per-transaction timeout deadline (base + jitter).
    /// Drawn from [stem_timeout, stem_timeout * 1.5) at stem start to prevent
    /// timing-based origin inference from a fixed global deadline.
    stem_deadline: Duration,
    /// Number of hops so far
    hops: u8,
    /// Original source (for metrics only, not used in routing)
    source_peer: Option<String>,
}

/// Dandelion phase
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DandelionPhase {
    /// Stem phase: relay to next stem peer
    Stem,
    /// Fluff phase: broadcast to all peers
    Fluff,
}

impl Default for DandelionRelay<SystemClock> {
    fn default() -> Self {
        Self::new()
    }
}

pub trait Clock: Clone + Send + Sync + 'static {
    fn now(&self) -> Instant;
}

#[derive(Clone)]
pub struct SystemClock;
impl Clock for SystemClock {
    fn now(&self) -> Instant {
        Instant::now()
    }
}

impl DandelionRelay<SystemClock> {
    /// Create a new Dandelion++ relay
    pub fn new() -> Self {
        Self {
            stem_paths: HashMap::new(),
            stem_txs: HashMap::new(),
            stem_timeout: Duration::from_secs(10),
            fluff_probability: 0.1, // 10% chance to fluff at each hop
            max_stem_hops: 2,
            rng: StdRng::from_entropy(),
            clock: SystemClock,
        }
    }

    /// Create with custom parameters
    pub fn with_params(stem_timeout: Duration, fluff_probability: f64, max_stem_hops: u8) -> Self {
        Self {
            stem_paths: HashMap::new(),
            stem_txs: HashMap::new(),
            stem_timeout,
            fluff_probability,
            max_stem_hops,
            rng: StdRng::from_entropy(),
            clock: SystemClock,
        }
    }
}

impl<C: Clock> DandelionRelay<C> {
    /// Create with custom rng and clock (for tests)
    pub fn with_rng_and_clock(rng: StdRng, clock: C) -> Self {
        Self {
            stem_paths: HashMap::new(),
            stem_txs: HashMap::new(),
            stem_timeout: Duration::from_secs(10),
            fluff_probability: 0.1,
            max_stem_hops: 2,
            rng,
            clock,
        }
    }

    /// Test helper: set stem timeout
    pub fn set_stem_timeout(&mut self, timeout: Duration) {
        self.stem_timeout = timeout;
    }

    /// Test helper: set fluff probability
    pub fn set_fluff_probability(&mut self, p: f64) {
        self.fluff_probability = p;
    }

    /// Test helper: set max stem hops
    pub fn set_max_stem_hops(&mut self, hops: u8) {
        self.max_stem_hops = hops;
    }

    /// Test helper: update clock
    pub fn set_clock(&mut self, clock: C) {
        self.clock = clock;
    }

    /// Initialize stem path for a peer (called during peer handshake)
    pub fn initialize_stem_path(
        &mut self,
        peer_id: String,
        available_peers: &[String],
    ) -> Option<String> {
        // Select a random peer (not self) for stem path
        let rng = &mut self.rng;
        let candidates: Vec<_> = available_peers.iter().filter(|p| *p != &peer_id).collect();

        if candidates.is_empty() {
            return None;
        }

        let next_peer = candidates[rng.gen_range(0..candidates.len())].clone();

        let path = StemPath {
            next_peer: next_peer.clone(),
            expiry: self.clock.now() + Duration::from_secs(600), // 10 minute path expiry
            hop_count: 0,
        };

        self.stem_paths.insert(peer_id.clone(), path);
        debug!(
            "Initialized Dandelion stem path: {} -> {}",
            peer_id, next_peer
        );

        Some(next_peer)
    }

    /// Update stem path (rotate after each relay)
    pub fn update_stem_path(&mut self, peer_id: &str, available_peers: &[String]) {
        if let Some(path) = self.stem_paths.get_mut(peer_id) {
            // Select new next peer (different from current)
            let rng = &mut self.rng;
            let candidates: Vec<_> = available_peers
                .iter()
                .filter(|p| *p != peer_id && *p != &path.next_peer)
                .collect();

            if !candidates.is_empty() {
                path.next_peer = candidates[rng.gen_range(0..candidates.len())].clone();
                path.hop_count += 1;
                debug!(
                    "Updated Dandelion stem path: {} -> {} (hop {})",
                    peer_id, path.next_peer, path.hop_count
                );
            }
        }
    }

    /// Start stem phase for a transaction.
    /// Orange Paper 10.6: Single stem state per tx (|stem_states(tx)| ≤ 1).
    #[cfg_attr(feature = "spec-lock", spec_locked("10.6"))]
    pub fn start_stem_phase(
        &mut self,
        tx_hash: Hash,
        current_peer: String,
        available_peers: &[String],
    ) -> Option<String> {
        // Get or create stem path for current peer
        let next_peer = if let Some(path) = self.stem_paths.get(&current_peer) {
            if path.expiry > self.clock.now() {
                Some(path.next_peer.clone())
            } else {
                // Path expired, create new one
                self.initialize_stem_path(current_peer.clone(), available_peers)
            }
        } else {
            self.initialize_stem_path(current_peer.clone(), available_peers)
        };

        if let Some(next) = next_peer.as_ref() {
            // Jitter: draw deadline from [stem_timeout, stem_timeout * 1.5).
            // The 50% window spreads the fluff signal across time, defeating
            // timing-based origin inference against a known fixed deadline.
            let window_ms = u64::try_from(self.stem_timeout.as_millis() / 2).unwrap_or(u64::MAX);
            let jitter_ms = if window_ms == 0 {
                0
            } else {
                self.rng.gen_range(0..window_ms)
            };
            let stem_deadline = self
                .stem_timeout
                .saturating_add(Duration::from_millis(jitter_ms));

            let stem_state = StemState {
                current_peer: current_peer.clone(),
                next_peer: Some(next.clone()),
                stem_start: self.clock.now(),
                stem_deadline,
                hops: 0,
                source_peer: Some(current_peer.clone()),
            };

            // Bound stem_txs even between periodic cleanup ticks so burst traffic
            // cannot grow Dandelion state without limit.
            const MAX_STEM_TXS: usize = 10_000;
            if self.stem_txs.len() >= MAX_STEM_TXS && !self.stem_txs.contains_key(&tx_hash) {
                self.cleanup_expired();
                if self.stem_txs.len() >= MAX_STEM_TXS
                    && let Some(oldest) = self
                        .stem_txs
                        .iter()
                        .min_by_key(|(_, s)| s.stem_start)
                        .map(|(k, _)| *k)
                {
                    self.stem_txs.remove(&oldest);
                }
            }
            self.stem_txs.insert(tx_hash, stem_state);
            debug!(
                "Started Dandelion stem phase for tx {}: {} -> {}",
                hex::encode(tx_hash),
                current_peer,
                next
            );
        }

        next_peer
    }

    /// Check if transaction should fluff (transition to broadcast phase).
    /// Orange Paper 10.6: Timeout enforcement (elapsed > stem_timeout ⟹ Fluff).
    #[cfg_attr(feature = "spec-lock", spec_locked("10.6"))]
    pub fn should_fluff(&mut self, tx_hash: &Hash) -> bool {
        if let Some(state) = self.stem_txs.get(tx_hash) {
            // Check per-transaction jittered deadline (not the global stem_timeout).
            if self.clock.now().duration_since(state.stem_start) >= state.stem_deadline {
                debug!("Dandelion stem timeout for tx {}", hex::encode(tx_hash));
                return true;
            }

            // Check max hops
            if state.hops >= self.max_stem_hops {
                debug!("Dandelion max hops reached for tx {}", hex::encode(tx_hash));
                return true;
            }

            // Random fluff decision (with fluff_probability)
            if self.rng.r#gen::<f64>() < self.fluff_probability {
                debug!("Dandelion random fluff for tx {}", hex::encode(tx_hash));
                return true;
            }
        }

        false
    }

    /// Advance stem phase (move to next peer).
    /// Orange Paper 10.6: Bounded stem length (stem_hops(tx) ≤ max_stem_hops).
    #[cfg_attr(feature = "spec-lock", spec_locked("10.6"))]
    pub fn advance_stem(&mut self, tx_hash: Hash, available_peers: &[String]) -> Option<String> {
        if let Some(state) = self.stem_txs.get_mut(&tx_hash) {
            state.hops += 1;
            let current_peer = state.current_peer.clone();
            // drop mutable borrow of state before borrowing self mutably again
            // Update stem path for current peer
            let _ = state;
            self.update_stem_path(&current_peer, available_peers);
            if let Some(state2) = self.stem_txs.get_mut(&tx_hash)
                && let Some(path) = self.stem_paths.get(&current_peer)
            {
                let next = path.next_peer.clone();
                state2.current_peer = next.clone();
                state2.next_peer = Some(next.clone());
                debug!(
                    "Advanced Dandelion stem for tx {}: hop {} -> {}",
                    hex::encode(tx_hash),
                    state2.hops,
                    next
                );
                return Some(next);
            }
        }

        None
    }

    /// Transition transaction to fluff phase.
    /// Orange Paper 10.6: Eventual fluff (removes from stem, enters broadcast phase).
    #[cfg_attr(feature = "spec-lock", spec_locked("10.6"))]
    pub fn transition_to_fluff(&mut self, tx_hash: Hash) -> DandelionPhase {
        self.stem_txs.remove(&tx_hash);
        debug!(
            "Transitioned tx {} to Dandelion fluff phase",
            hex::encode(tx_hash)
        );
        DandelionPhase::Fluff
    }

    /// Get current phase for a transaction.
    /// Orange Paper 10.6: phase = Stem ⟹ single-peer relay (no broadcast).
    #[cfg_attr(feature = "spec-lock", spec_locked("10.6"))]
    pub fn get_phase(&self, tx_hash: &Hash) -> Option<DandelionPhase> {
        if self.stem_txs.contains_key(tx_hash) {
            Some(DandelionPhase::Stem)
        } else {
            Some(DandelionPhase::Fluff)
        }
    }

    /// Get next stem peer for a transaction (if in stem phase)
    pub fn get_stem_peer(&self, tx_hash: &Hash) -> Option<String> {
        self.stem_txs.get(tx_hash).and_then(|s| s.next_peer.clone())
    }

    /// Clean up expired stem paths and transactions
    pub fn cleanup_expired(&mut self) {
        let now = self.clock.now();

        // Clean expired stem paths
        self.stem_paths.retain(|_, path| path.expiry > now);

        // Clean expired stem transactions (should have fluffed).
        // Use stem_deadline * 2 as the eviction window so jittered deadlines
        // don't cause premature cleanup.
        self.stem_txs.retain(|_, state| {
            self.clock.now().duration_since(state.stem_start)
                < state.stem_deadline.saturating_mul(2)
        });
    }

    /// Get statistics
    pub fn get_stats(&self) -> DandelionStats {
        DandelionStats {
            active_stem_paths: self.stem_paths.len(),
            stem_transactions: self.stem_txs.len(),
            stem_timeout_secs: self.stem_timeout.as_secs(),
            fluff_probability: self.fluff_probability,
            max_stem_hops: self.max_stem_hops,
        }
    }
}

/// Dandelion statistics
#[derive(Debug, Clone)]
pub struct DandelionStats {
    pub active_stem_paths: usize,
    pub stem_transactions: usize,
    pub stem_timeout_secs: u64,
    pub fluff_probability: f64,
    pub max_stem_hops: u8,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Clone)]
    struct TestClock {
        now: Instant,
    }
    impl TestClock {
        fn new(start: Instant) -> Self {
            Self { now: start }
        }
        fn advance(&mut self, d: Duration) {
            self.now += d;
        }
    }
    impl Clock for TestClock {
        fn now(&self) -> Instant {
            self.now
        }
    }

    fn peers() -> Vec<String> {
        vec!["p1".into(), "p2".into(), "p3".into(), "p4".into()]
    }

    #[test]
    fn stem_initialization_and_advance() {
        let rng = StdRng::seed_from_u64(42);
        let clock = TestClock::new(Instant::now());
        let mut d: DandelionRelay<TestClock> =
            DandelionRelay::with_rng_and_clock(rng, clock.clone());
        let next = d.initialize_stem_path("p1".into(), &peers());
        assert!(next.is_some());

        // Start stem for a tx
        let tx = [1u8; 32];
        let hop = d.start_stem_phase(tx, "p1".into(), &peers());
        assert!(hop.is_some());

        // Advance once
        let _ = d.advance_stem(tx, &peers());
        assert_eq!(d.get_phase(&tx), Some(DandelionPhase::Stem));
    }

    #[test]
    fn timeout_triggers_fluff() {
        let rng = StdRng::seed_from_u64(7);
        let start = Instant::now();
        let mut clock = TestClock::new(start);
        let mut d: DandelionRelay<TestClock> =
            DandelionRelay::with_rng_and_clock(rng, clock.clone());

        // Make timeout very short so the test completes quickly.
        // Advance by 2x the base to exceed even the maximum jittered deadline
        // (base + 50%), ensuring should_fluff returns true regardless of which
        // jitter value was drawn.
        d.stem_timeout = Duration::from_millis(50);

        let tx = [2u8; 32];
        let _ = d.start_stem_phase(tx, "p2".into(), &peers());
        assert_eq!(d.get_phase(&tx), Some(DandelionPhase::Stem));

        // Advance clock past the maximum possible jittered deadline (50ms * 1.5 = 75ms).
        clock.advance(Duration::from_millis(100));
        d.clock = clock.clone();
        assert!(d.should_fluff(&tx));
    }

    #[test]
    fn extreme_stem_timeouts_do_not_panic() {
        for timeout in [Duration::ZERO, Duration::from_millis(1), Duration::MAX] {
            let mut relay = DandelionRelay::with_params(timeout, 0.0, 2);
            assert!(
                relay
                    .start_stem_phase([1; 32], "local".into(), &peers())
                    .is_some()
            );
            relay.cleanup_expired();
        }
    }

    #[test]
    fn stem_path_expiry_follows_the_injected_clock() {
        let mut clock = TestClock::new(Instant::now());
        let mut relay = DandelionRelay::with_rng_and_clock(StdRng::seed_from_u64(1), clock.clone());
        relay.initialize_stem_path("local".into(), &["a".into()]);
        clock.advance(Duration::from_secs(601));
        relay.set_clock(clock);
        let next = relay.start_stem_phase([1; 32], "local".into(), &["b".into()]);
        assert_eq!(next.as_deref(), Some("b"));
    }

    fn clocked(timeout: Duration) -> (DandelionRelay<TestClock>, TestClock) {
        let clock = TestClock::new(Instant::now());
        let mut relay = DandelionRelay::with_rng_and_clock(StdRng::seed_from_u64(3), clock.clone());
        relay.set_stem_timeout(timeout);
        relay.set_fluff_probability(0.0);
        (relay, clock)
    }

    fn stem(relay: &mut DandelionRelay<TestClock>, id: u8) -> Duration {
        assert!(
            relay
                .start_stem_phase([id; 32], "local".into(), &peers())
                .is_some()
        );
        relay.stem_txs[&[id; 32]].stem_deadline
    }

    #[test]
    fn jitter_stays_inside_its_window() {
        for micros in [0, 500, 1_999, 2_000, 3_000, 10_000_000] {
            let timeout = Duration::from_micros(micros);
            let window = Duration::from_millis((timeout.as_millis() / 2) as u64);
            let (mut relay, _) = clocked(timeout);
            let mut spread = std::collections::HashSet::new();
            for id in 0..100 {
                let deadline = stem(&mut relay, id);
                if window.is_zero() {
                    assert_eq!(deadline, timeout);
                } else {
                    assert!(deadline >= timeout && deadline < timeout + window);
                }
                spread.insert(deadline);
            }
            if micros == 10_000_000 {
                assert!(spread.len() > 1, "deadlines lost their jitter");
            }
        }
    }

    #[test]
    fn a_zero_timeout_fluffs_at_once_and_is_cleaned_up() {
        let (mut relay, _) = clocked(Duration::ZERO);
        stem(&mut relay, 1);
        assert!(relay.should_fluff(&[1; 32]));
        relay.cleanup_expired();
        assert!(relay.stem_txs.is_empty());
    }

    #[test]
    fn oversized_timeouts_keep_the_stem_phase() {
        for timeout in [
            Duration::from_secs(u64::MAX),
            Duration::from_secs(u64::MAX - 1),
            Duration::from_secs(u64::MAX / 2 + 1),
            Duration::from_millis(u64::MAX) * 2,
            Duration::MAX,
        ] {
            let (mut relay, mut clock) = clocked(timeout);
            for id in 0..20 {
                assert!(stem(&mut relay, id) >= timeout);
            }
            clock.advance(Duration::from_secs(3600));
            relay.set_clock(clock);
            assert!(!relay.should_fluff(&[1; 32]));
            relay.cleanup_expired();
            assert_eq!(relay.stem_txs.len(), 20);
        }
    }

    #[test]
    fn cleanup_evicts_at_twice_the_deadline() {
        let (mut relay, mut clock) = clocked(Duration::from_secs(10));
        let deadline = stem(&mut relay, 1);
        clock.advance(deadline * 2 - Duration::from_millis(1));
        relay.set_clock(clock.clone());
        relay.cleanup_expired();
        assert_eq!(relay.stem_txs.len(), 1);
        clock.advance(Duration::from_millis(1));
        relay.set_clock(clock);
        relay.cleanup_expired();
        assert!(relay.stem_txs.is_empty());
    }

    #[test]
    fn a_stem_path_lives_until_its_expiry() {
        let (mut relay, mut clock) = clocked(Duration::from_secs(10));
        relay.initialize_stem_path("local".into(), &["a".into()]);
        clock.advance(Duration::from_secs(599));
        relay.set_clock(clock.clone());
        let next = relay.start_stem_phase([1; 32], "local".into(), &["b".into()]);
        assert_eq!(next.as_deref(), Some("a"));
        clock.advance(Duration::from_secs(1));
        relay.set_clock(clock);
        assert_eq!(relay.start_stem_phase([2; 32], "local".into(), &[]), None);
        assert!(!relay.stem_txs.contains_key(&[2; 32]));
        let next = relay.start_stem_phase([3; 32], "local".into(), &["b".into()]);
        assert_eq!(next.as_deref(), Some("b"));
    }

    #[test]
    fn configured_extreme_timeouts_relay_without_panicking() {
        use crate::network::relay::{RelayManager, RelayPolicies};
        for (seconds, stems_again) in [(0, false), (u64::MAX, true)] {
            let policies = RelayPolicies {
                enable_dandelion: true,
                ..RelayPolicies::default()
            };
            let config = crate::config::DandelionConfig {
                stem_timeout_seconds: seconds,
                fluff_probability: 0.0,
                max_stem_hops: 2,
            };
            let mut relay = RelayManager::with_policies_and_dandelion(policies, Some(&config));
            assert!(
                relay
                    .relay_transaction_dandelion([1; 32], "local".into(), &peers())
                    .is_some()
            );
            assert_eq!(
                relay
                    .relay_transaction_dandelion([1; 32], "local".into(), &peers())
                    .is_some(),
                stems_again
            );
            relay.relay_transaction_dandelion([2; 32], "local".into(), &peers());
            relay.cleanup_dandelion();
        }
    }
}
