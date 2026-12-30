//! BIP 331: Package Relay
//!
//! Specification: https://github.com/bitcoin/bips/blob/master/bip-0331.mediawiki
//!
//! Package relay allows nodes to relay and validate groups of transactions together.
//! This is particularly useful for:
//! - Fee-bumping (RBF) transactions (parent + child)
//! - CPFP (Child Pays For Parent) scenarios
//! - Atomic transaction sets
//!
//! Benefits:
//! - Better fee rate calculation for package
//! - Reduces orphan transactions in mempool
//! - More efficient validation (package as unit)

use crate::network::txhash::calculate_wtxid;
use blvm_protocol::block::calculate_tx_id;
use blvm_protocol::{Hash, Transaction};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use tracing::{debug, info, warn};

/// Package relay manager
pub struct PackageRelay {
    /// Pending package requests
    pending_packages: HashMap<PackageId, PackageState>,
    /// Package validator
    validator: PackageValidator,
    /// Last package `register_package` inserted. Accept and reject clear it.
    last_registered: Option<PackageId>,
}

/// Package ID (combined hash of all transactions)
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct PackageId(pub Hash);

/// Transaction package
#[derive(Debug, Clone)]
pub struct TransactionPackage {
    /// Transactions in package (ordered: parents first)
    pub transactions: Vec<Transaction>,
    /// Package ID
    pub package_id: PackageId,
    /// Combined fee (sum of all transaction fees)
    pub combined_fee: u64,
    /// Combined weight (for fee rate calculation)
    pub combined_weight: usize,
    /// `combined_fee` was priced from a UTXO set. A zero fee is then a real rate.
    pub fee_known: bool,
}

/// Package state
#[derive(Debug, Clone)]
struct PackageState {
    /// Package data
    package: TransactionPackage,
    /// When package was received
    received_at: u64,
    /// Package status
    status: PackageStatus,
}

/// Package status
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PackageStatus {
    /// Pending validation
    Pending,
    /// Validated and accepted
    Accepted,
    /// Rejected (validation failed)
    Rejected { reason: PackageRejectReason },
}

/// Package rejection reason
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PackageRejectReason {
    /// Package too large (transaction count)
    TooManyTransactions,
    /// Package weight exceeds limit
    WeightExceedsLimit,
    /// Invalid fee rate (below minimum)
    FeeRateTooLow,
    /// Transactions not properly ordered (parent before child)
    InvalidOrder,
    /// Duplicate transactions
    DuplicateTransactions,
    /// Invalid package structure
    InvalidStructure,
}

/// Package validator
#[derive(Debug, Clone)]
pub struct PackageValidator {
    /// Maximum transactions in package (BIP 331: 25)
    pub max_package_size: usize,
    /// Maximum package weight in WU (BIP 331: 404000)
    pub max_package_weight: usize,
    /// Minimum package fee rate in satoshis per 1,000 virtual bytes.
    pub min_fee_rate: u64,
}

impl Default for PackageValidator {
    fn default() -> Self {
        Self {
            max_package_size: 25,
            max_package_weight: 404_000, // 404k WU = ~101k vB
            min_fee_rate: 100,
        }
    }
}

impl PackageId {
    /// Calculate package ID per BIP331: SHA256 of wtxids concatenated in lexicographical order.
    /// When witnesses is None (typical for packages), wtxid == txid for non-SegWit transactions.
    pub fn from_transactions(
        transactions: &[Transaction],
        witnesses: Option<&[Option<Vec<blvm_consensus::segwit::Witness>>]>,
    ) -> Self {
        let mut wtxids: Vec<Hash> = transactions
            .iter()
            .enumerate()
            .map(|(i, tx)| {
                let stacks = witnesses.and_then(|w| w.get(i)).and_then(|o| o.as_deref());
                calculate_wtxid(tx, stacks)
            })
            .collect();
        wtxids.sort(); // Lexicographical order (Hash is [u8; 32])
        let mut hasher = Sha256::new();
        for w in &wtxids {
            hasher.update(w);
        }
        let hash_bytes = hasher.finalize();
        let mut package_hash = [0u8; 32];
        package_hash.copy_from_slice(&hash_bytes);
        PackageId(package_hash)
    }
}

impl TransactionPackage {
    /// Create a new transaction package
    pub fn new(transactions: Vec<Transaction>) -> Result<Self, PackageError> {
        Self::new_with_utxo_set(transactions, None)
    }

    /// Create a new transaction package with UTXO set for fee calculation
    pub fn new_with_utxo_set(
        transactions: Vec<Transaction>,
        utxo_set: Option<&blvm_protocol::UtxoSet>,
    ) -> Result<Self, PackageError> {
        Self::new_with_utxo_set_and_witnesses(transactions, utxo_set, None)
    }

    /// Create a package with optional per-transaction witnesses for BIP141 weight.
    pub fn new_with_utxo_set_and_witnesses(
        transactions: Vec<Transaction>,
        utxo_set: Option<&blvm_protocol::UtxoSet>,
        witnesses: Option<&[Option<Vec<blvm_consensus::segwit::Witness>>]>,
    ) -> Result<Self, PackageError> {
        if transactions.is_empty() {
            return Err(PackageError::EmptyPackage);
        }

        // Validate ordering (parents before children)
        Self::validate_ordering(&transactions)?;

        // Calculate package ID per BIP331: SHA256 of wtxids in lexicographical order
        let package_id = PackageId::from_transactions(&transactions, witnesses);

        // Confirmed inputs come from the UTXO set. An output created by an
        // earlier transaction in this package is priced from that parent.
        // Values outside the money range are not added.
        let (combined_fee, fee_known) = if let Some(utxo_set) = utxo_set {
            match package_combined_fee(&transactions, utxo_set)? {
                Some(fee) => (fee, true),
                None => (0, false),
            }
        } else {
            (0, false)
        };

        let combined_weight: usize = transactions
            .iter()
            .enumerate()
            .map(|(i, tx)| {
                let stacks = witnesses.and_then(|w| w.get(i)).and_then(|o| o.as_deref());
                package_transaction_weight_wu(tx, stacks)
            })
            .sum();

        Ok(Self {
            transactions,
            package_id,
            combined_fee,
            combined_weight,
            fee_known,
        })
    }

    /// Validate transaction ordering (parents before children)
    fn validate_ordering(transactions: &[Transaction]) -> Result<(), PackageError> {
        // Build index of txids to position
        let mut idx = std::collections::HashMap::new();
        for (i, tx) in transactions.iter().enumerate() {
            idx.insert(calculate_tx_id(tx), i);
        }

        // Check each transaction: inputs that reference in-package parents must be earlier
        for (i, tx) in transactions.iter().enumerate() {
            for input in &tx.inputs {
                if let Some(&parent_pos) = idx.get(&input.prevout.hash)
                    && parent_pos >= i
                {
                    return Err(PackageError::InvalidOrder);
                }
            }
        }

        Ok(())
    }

    /// Calculate package fee rate (sat/vB)
    pub fn fee_rate(&self) -> f64 {
        if self.combined_weight == 0 {
            return 0.0;
        }

        // Convert weight to virtual bytes (weight / 4)
        let vbytes = self.combined_weight as f64 / 4.0;

        if vbytes == 0.0 {
            return 0.0;
        }

        self.combined_fee as f64 / vbytes
    }
}

impl Default for PackageRelay {
    fn default() -> Self {
        Self::new()
    }
}

impl PackageRelay {
    /// Create a new package relay manager
    pub fn new() -> Self {
        Self {
            pending_packages: HashMap::new(),
            validator: PackageValidator::default(),
            last_registered: None,
        }
    }

    /// Create package from transactions
    pub fn create_package(
        &self,
        transactions: Vec<Transaction>,
    ) -> Result<TransactionPackage, PackageError> {
        TransactionPackage::new(transactions)
    }

    pub(crate) fn max_package_transactions(&self) -> usize {
        self.validator.max_package_size
    }

    /// Validate package against limits
    pub fn validate_package(
        &self,
        package: &TransactionPackage,
    ) -> Result<(), PackageRejectReason> {
        // Check package size
        if package.transactions.len() > self.validator.max_package_size {
            return Err(PackageRejectReason::TooManyTransactions);
        }

        // Check package weight
        if package.combined_weight > self.validator.max_package_weight {
            return Err(PackageRejectReason::WeightExceedsLimit);
        }

        // A priced package pays the relay floor, satoshis per 1,000 virtual bytes, rounded up.
        if package.fee_known {
            let vsize = (package.combined_weight as u64).div_ceil(4);
            let required = (self.validator.min_fee_rate as u128)
                .saturating_mul(vsize as u128)
                .div_ceil(1000);
            if (package.combined_fee as u128) < required {
                return Err(PackageRejectReason::FeeRateTooLow);
            }
        }

        // Check for duplicates by txid
        let mut seen = std::collections::HashSet::new();
        for tx in &package.transactions {
            let txid = calculate_tx_id(tx);
            if !seen.insert(txid) {
                return Err(PackageRejectReason::DuplicateTransactions);
            }
        }

        // Validate ordering
        TransactionPackage::validate_ordering(&package.transactions)
            .map_err(|_| PackageRejectReason::InvalidOrder)?;

        Ok(())
    }

    /// Register package for relay
    pub fn register_package(
        &mut self,
        package: TransactionPackage,
    ) -> Result<PackageId, PackageError> {
        // Validate package
        self.validate_package(&package)
            .map_err(PackageError::ValidationFailed)?;

        let package_id = package.package_id;
        let tx_count = package.transactions.len();
        let now = crate::utils::current_timestamp();

        let state = PackageState {
            package,
            received_at: now,
            status: PackageStatus::Pending,
        };

        self.pending_packages.insert(package_id, state);
        self.last_registered = Some(package_id);
        debug!(
            "Registered package {} with {} transactions",
            hex::encode(package_id.0),
            tx_count
        );

        Ok(package_id)
    }

    /// Get package by ID
    pub fn get_package(&self, package_id: &PackageId) -> Option<&TransactionPackage> {
        self.pending_packages.get(package_id).map(|s| &s.package)
    }

    /// The package inserted by the last successful `register_package`.
    pub fn last_registered(&self) -> Option<PackageId> {
        self.last_registered
    }

    /// Mark package as accepted and drop it from the pending map.
    pub fn mark_accepted(&mut self, package_id: &PackageId) {
        if self.pending_packages.remove(package_id).is_some() {
            info!("Package {} accepted", hex::encode(package_id.0));
        }
        if self.last_registered.as_ref() == Some(package_id) {
            self.last_registered = None;
        }
    }

    /// Mark package as rejected and drop it from the pending map.
    pub fn mark_rejected(&mut self, package_id: &PackageId, reason: PackageRejectReason) {
        if self.pending_packages.remove(package_id).is_some() {
            warn!(
                "Package {} rejected: {:?}",
                hex::encode(package_id.0),
                reason
            );
        }
        if self.last_registered.as_ref() == Some(package_id) {
            self.last_registered = None;
        }
    }

    /// Clean up old packages
    pub fn cleanup_old_packages(&mut self, max_age: u64) {
        let now = crate::utils::current_timestamp();

        let expired: Vec<PackageId> = self
            .pending_packages
            .iter()
            .filter(|(_, state)| now.saturating_sub(state.received_at) > max_age)
            .map(|(id, _)| *id)
            .collect();

        for id in expired {
            self.pending_packages.remove(&id);
            if self.last_registered == Some(id) {
                self.last_registered = None;
            }
            debug!("Cleaned up expired package {}", hex::encode(id.0));
        }
    }
}

/// Sum of per-transaction fees. A parent output created inside the package
/// counts as an input of the child. An out-of-range value contributes nothing.
/// `None` when an input is not in the UTXO set and not created by an earlier
/// transaction in the package.
fn package_combined_fee(
    transactions: &[Transaction],
    utxo_set: &blvm_protocol::UtxoSet,
) -> Result<Option<u64>, PackageError> {
    use crate::node::mempool::{add_money, money_sats, output_sum_sats};

    let mut created: HashMap<Hash, usize> = HashMap::new();
    let mut spent: std::collections::HashSet<blvm_protocol::OutPoint> =
        std::collections::HashSet::new();
    let mut total_fee = 0u64;
    let mut unknown_input = false;
    for (i, tx) in transactions.iter().enumerate() {
        // An unpriceable output still leaves its inputs to check.
        let output_total = output_sum_sats(tx);
        let mut input_total = 0u64;
        let mut within_money = output_total.is_some();
        for input in &tx.inputs {
            if !spent.insert(input.prevout) {
                return Err(PackageError::Conflict);
            }
            let sats = if let Some(utxo) = utxo_set.get(&input.prevout) {
                money_sats(utxo.value)
            } else if let Some(&parent_i) = created.get(&input.prevout.hash) {
                let output = transactions[parent_i]
                    .outputs
                    .get(input.prevout.index as usize)
                    .ok_or(PackageError::Conflict)?;
                money_sats(output.value)
            } else if output_total.is_none() {
                continue;
            } else {
                // Keep scanning so a later conflict is still caught.
                unknown_input = true;
                continue;
            };
            let Some(sats) = sats else {
                continue;
            };
            match add_money(input_total, sats) {
                Some(sum) => input_total = sum,
                None => within_money = false,
            }
        }
        if let (true, Some(output_total)) = (within_money, output_total) {
            total_fee = total_fee.saturating_add(input_total.saturating_sub(output_total));
        }
        created.insert(calculate_tx_id(tx), i);
    }
    Ok((!unknown_input).then_some(total_fee))
}

/// BIP141 transaction weight (WU) for package fee-rate checks.
fn package_transaction_weight_wu(
    tx: &Transaction,
    stacks: Option<&[blvm_consensus::segwit::Witness]>,
) -> usize {
    use blvm_consensus::segwit::transaction_weight_from_stacks;
    transaction_weight_from_stacks(tx, stacks).unwrap_or(0) as usize
}

/// Package error
#[derive(Debug, thiserror::Error)]
pub enum PackageError {
    #[error("Empty package (no transactions)")]
    EmptyPackage,

    #[error("Invalid transaction ordering (children before parents)")]
    InvalidOrder,

    #[error("Package spends the same output twice")]
    Conflict,

    #[error("Package validation failed: {0:?}")]
    ValidationFailed(PackageRejectReason),

    #[error("Package not found")]
    PackageNotFound,
}

#[cfg(test)]
mod tests {
    use super::*;
    use blvm_protocol::opcodes::OP_1;
    use blvm_protocol::{OutPoint, TransactionInput, TransactionOutput, UTXO};
    use std::sync::Arc;

    fn spend(prevout: OutPoint, output_value: i64) -> Transaction {
        Transaction {
            version: 1,
            inputs: vec![TransactionInput {
                prevout,
                script_sig: Vec::new(),
                sequence: blvm_protocol::constants::SEQUENCE_FINAL as u64,
            }]
            .into(),
            outputs: vec![TransactionOutput {
                value: output_value,
                script_pubkey: vec![OP_1],
            }]
            .into(),
            lock_time: 0,
        }
    }

    #[test]
    fn package_fee_counts_an_in_package_parent_and_ignores_a_negative_value() {
        let funding = OutPoint {
            hash: [1u8; 32],
            index: 0,
        };
        let negative = OutPoint {
            hash: [9u8; 32],
            index: 0,
        };
        let mut utxo_set = blvm_protocol::UtxoSet::default();
        utxo_set.insert(
            funding,
            Arc::new(UTXO {
                value: 50_000,
                script_pubkey: vec![OP_1].into(),
                height: 0,
                is_coinbase: false,
            }),
        );
        utxo_set.insert(
            negative,
            Arc::new(UTXO {
                value: -1,
                script_pubkey: vec![OP_1].into(),
                height: 0,
                is_coinbase: false,
            }),
        );

        let parent = spend(funding, 40_000);
        let child = spend(
            OutPoint {
                hash: calculate_tx_id(&parent),
                index: 0,
            },
            25_000,
        );
        let package = TransactionPackage::new_with_utxo_set(
            vec![parent, child, spend(negative, 1_000)],
            Some(&utxo_set),
        )
        .unwrap();
        assert_eq!(package.combined_fee, 25_000);
    }

    #[test]
    fn a_conflict_after_an_unknown_input_is_rejected() {
        let utxo_set = blvm_protocol::UtxoSet::default();
        let absent = OutPoint {
            hash: [2u8; 32],
            index: 0,
        };
        let first = spend(absent, 40_000);
        let double_spend = spend(absent, 39_000);
        let missing_output = spend(
            OutPoint {
                hash: calculate_tx_id(&first),
                index: 9,
            },
            100,
        );
        let unpriced = spend(absent, -1);
        for second in [double_spend, missing_output, unpriced] {
            let result =
                TransactionPackage::new_with_utxo_set(vec![first.clone(), second], Some(&utxo_set));
            assert!(matches!(result, Err(PackageError::Conflict)));
        }
    }

    fn outpoint(tag: u8) -> OutPoint {
        OutPoint {
            hash: [tag; 32],
            index: 0,
        }
    }

    fn funded(tags: &[u8], value: i64) -> blvm_protocol::UtxoSet {
        let mut set = blvm_protocol::UtxoSet::default();
        for &tag in tags {
            set.insert(
                outpoint(tag),
                Arc::new(UTXO {
                    value,
                    script_pubkey: vec![OP_1].into(),
                    height: 1,
                    is_coinbase: false,
                }),
            );
        }
        set
    }

    fn spend_all(prevouts: &[OutPoint], value: i64) -> Transaction {
        let mut tx = spend(prevouts[0], value);
        let template = tx.inputs[0].clone();
        for &prevout in &prevouts[1..] {
            tx.inputs.push(TransactionInput {
                prevout,
                ..template.clone()
            });
        }
        tx
    }

    #[test]
    fn conflicts_are_found_wherever_the_scan_used_to_stop() {
        let max = blvm_protocol::constants::MAX_MONEY;
        let set = funded(&[1, 2, 3], max);
        let (a, b, c, unknown) = (outpoint(1), outpoint(2), outpoint(3), outpoint(9));
        for tx in [
            // Repeated inside one transaction after an unknown input.
            spend_all(&[unknown, unknown], 100),
            spend_all(&[unknown, a, a], 100),
            // After the inputs overflow the money range.
            spend_all(&[a, b, c, a], 100),
            // Inside a transaction with an unpriceable output.
            spend_all(&[a, a], -1),
        ] {
            assert!(matches!(
                package_combined_fee(&[tx], &set),
                Err(PackageError::Conflict)
            ));
        }
        // The unpriceable transaction comes first.
        assert!(matches!(
            package_combined_fee(&[spend(a, -1), spend(a, 100)], &set),
            Err(PackageError::Conflict)
        ));
    }

    #[test]
    fn valid_packages_keep_their_fee_pricing() {
        let max = blvm_protocol::constants::MAX_MONEY;
        let set = funded(&[1, 2], 50_000);
        let (a, b, unknown) = (outpoint(1), outpoint(2), outpoint(9));
        let fee = |txs: &[Transaction], set: &blvm_protocol::UtxoSet| {
            package_combined_fee(txs, set).unwrap()
        };
        assert_eq!(
            fee(&[spend(a, 40_000), spend(b, 45_000)], &set),
            Some(15_000)
        );
        assert_eq!(fee(&[spend(a, 40_000), spend(unknown, 10)], &set), None);
        assert_eq!(fee(&[spend(unknown, 10), spend(a, 40_000)], &set), None);
        // Unpriceable transactions add nothing and leave the fee known.
        assert_eq!(
            fee(&[spend(unknown, -1), spend(a, 40_000)], &set),
            Some(10_000)
        );
        assert_eq!(fee(&[spend(a, 60_000)], &set), Some(0));
        let rich = funded(&[1, 2], max);
        assert_eq!(fee(&[spend_all(&[a, b], 100)], &rich), Some(0));
    }

    #[test]
    fn missing_input_is_not_priced_as_zero() {
        let present = OutPoint {
            hash: [1u8; 32],
            index: 0,
        };
        let absent = OutPoint {
            hash: [2u8; 32],
            index: 0,
        };
        let mut utxo_set = blvm_protocol::UtxoSet::default();
        utxo_set.insert(
            present,
            Arc::new(UTXO {
                value: 50_000,
                script_pubkey: vec![OP_1].into(),
                height: 1,
                is_coinbase: false,
            }),
        );
        let mut tx = spend(present, 40_000);
        tx.inputs.push(TransactionInput {
            prevout: absent,
            script_sig: Vec::new(),
            sequence: blvm_protocol::constants::SEQUENCE_FINAL as u64,
        });
        let package = TransactionPackage::new_with_utxo_set(vec![tx], Some(&utxo_set)).unwrap();
        assert!(!package.fee_known);
        assert_eq!(package.combined_fee, 0);
    }

    #[test]
    fn two_package_txs_spending_one_utxo_are_rejected() {
        let funding = OutPoint {
            hash: [4u8; 32],
            index: 0,
        };
        let mut utxo_set = blvm_protocol::UtxoSet::default();
        utxo_set.insert(
            funding,
            Arc::new(UTXO {
                value: 50_000,
                script_pubkey: vec![OP_1].into(),
                height: 1,
                is_coinbase: false,
            }),
        );
        let first = spend(funding, 40_000);
        let second = spend(funding, 39_000);
        let err = TransactionPackage::new_with_utxo_set(vec![first, second], Some(&utxo_set))
            .expect_err("duplicate spend must reject the package");
        assert!(matches!(err, PackageError::Conflict));
    }

    #[test]
    fn future_received_at_does_not_expire_or_panic() {
        let mut relay = PackageRelay::new();
        let id = relay
            .register_package(
                TransactionPackage::new(vec![spend(
                    OutPoint {
                        hash: [5u8; 32],
                        index: 0,
                    },
                    1_000,
                )])
                .unwrap(),
            )
            .unwrap();
        let now = crate::utils::current_timestamp();
        relay.pending_packages.get_mut(&id).unwrap().received_at = now + 10;
        relay.cleanup_old_packages(1);
        assert!(relay.get_package(&id).is_some());
    }

    #[test]
    fn two_input_package_id_uses_each_inputs_witness_stack() {
        let tx = Transaction {
            version: 2,
            inputs: vec![
                TransactionInput {
                    prevout: OutPoint {
                        hash: [6u8; 32],
                        index: 0,
                    },
                    script_sig: Vec::new(),
                    sequence: blvm_protocol::constants::SEQUENCE_FINAL as u64,
                },
                TransactionInput {
                    prevout: OutPoint {
                        hash: [7u8; 32],
                        index: 1,
                    },
                    script_sig: Vec::new(),
                    sequence: blvm_protocol::constants::SEQUENCE_FINAL as u64,
                },
            ]
            .into(),
            outputs: vec![TransactionOutput {
                value: 1_000,
                script_pubkey: vec![OP_1],
            }]
            .into(),
            lock_time: 0,
        };
        let stacks = vec![vec![vec![0x11u8; 8]], vec![vec![0x22u8; 16]]];
        let nested_id = PackageId::from_transactions(&[tx.clone()], Some(&[Some(stacks.clone())]));
        let empty_id = PackageId::from_transactions(&[tx.clone()], None);
        assert_ne!(nested_id, empty_id);

        let wtxid = calculate_wtxid(&tx, Some(&stacks));
        let expected = {
            use sha2::{Digest, Sha256};
            let digest = Sha256::digest(wtxid);
            let mut hash = [0u8; 32];
            hash.copy_from_slice(&digest);
            PackageId(hash)
        };
        assert_eq!(nested_id, expected);
    }

    #[test]
    fn one_sat_per_vb_package_is_not_rejected_for_fee_rate() {
        let prevout = OutPoint {
            hash: [9u8; 32],
            index: 0,
        };
        let mut tx = spend(prevout, 1);
        let vsize = super::package_transaction_weight_wu(&tx, None)
            .div_ceil(4)
            .max(1) as i64;
        let input_value = 50_000i64;
        tx.outputs[0].value = input_value - vsize;
        let mut utxo_set = blvm_protocol::UtxoSet::default();
        utxo_set.insert(
            prevout,
            Arc::new(UTXO {
                value: input_value,
                script_pubkey: vec![OP_1].into(),
                height: 1,
                is_coinbase: false,
            }),
        );
        let package = TransactionPackage::new_with_utxo_set(vec![tx], Some(&utxo_set)).unwrap();
        assert!(package.fee_known);
        assert!(package.fee_rate() >= 1.0);
        assert!(PackageRelay::new().validate_package(&package).is_ok());

        let mut free = spend(prevout, input_value);
        free.outputs[0].value = input_value;
        let free_package =
            TransactionPackage::new_with_utxo_set(vec![free], Some(&utxo_set)).unwrap();
        assert!(matches!(
            PackageRelay::new().validate_package(&free_package),
            Err(PackageRejectReason::FeeRateTooLow)
        ));
    }

    #[test]
    fn relay_floor_package_is_not_rejected_for_fee_rate() {
        let prevout = OutPoint {
            hash: [9u8; 32],
            index: 0,
        };
        let sample = spend(prevout, 1);
        let vsize = super::package_transaction_weight_wu(&sample, None).div_ceil(4) as i64;
        let floor = vsize * 100 / 1000 + i64::from(vsize * 100 % 1000 != 0);
        let input_value = 50_000i64;
        let mut utxo_set = blvm_protocol::UtxoSet::default();
        utxo_set.insert(
            prevout,
            Arc::new(UTXO {
                value: input_value,
                script_pubkey: vec![OP_1].into(),
                height: 1,
                is_coinbase: false,
            }),
        );
        let priced = |fee: i64| {
            let tx = spend(prevout, input_value - fee);
            let package = TransactionPackage::new_with_utxo_set(vec![tx], Some(&utxo_set)).unwrap();
            PackageRelay::new().validate_package(&package).is_ok()
        };
        let at_one = priced(vsize);
        let at_floor = priced(floor);
        let under = priced(floor - 1);
        eprintln!(
            "vsize={vsize}; fee {vsize} accepted={at_one}; fee {floor} accepted={at_floor}; fee {} accepted={under}",
            floor - 1
        );
        assert_eq!(vsize, 61);
        assert_eq!(floor, 7);
        assert!(at_one);
        assert!(at_floor);
        assert!(!under);
    }

    #[test]
    fn a_finished_package_leaves_the_map() {
        let prevout = OutPoint {
            hash: [9u8; 32],
            index: 0,
        };
        let mut tx = spend(prevout, 1);
        let vsize = super::package_transaction_weight_wu(&tx, None)
            .div_ceil(4)
            .max(1) as i64;
        let input_value = 50_000i64;
        tx.outputs[0].value = input_value - vsize;
        let mut utxo_set = blvm_protocol::UtxoSet::default();
        utxo_set.insert(
            prevout,
            Arc::new(UTXO {
                value: input_value,
                script_pubkey: vec![OP_1].into(),
                height: 1,
                is_coinbase: false,
            }),
        );
        let package = TransactionPackage::new_with_utxo_set(vec![tx], Some(&utxo_set)).unwrap();
        let mut relay = PackageRelay::new();
        let id = relay.register_package(package).unwrap();
        assert!(relay.get_package(&id).is_some());
        relay.mark_accepted(&id);
        assert!(relay.get_package(&id).is_none());

        let tx = spend(prevout, input_value - vsize);
        let package = TransactionPackage::new_with_utxo_set(vec![tx], Some(&utxo_set)).unwrap();
        let id = relay.register_package(package).unwrap();
        relay.mark_rejected(&id, PackageRejectReason::FeeRateTooLow);
        assert!(relay.get_package(&id).is_none());

        let young_prev = OutPoint {
            hash: [8u8; 32],
            index: 0,
        };
        let old_prev = OutPoint {
            hash: [7u8; 32],
            index: 0,
        };
        for prev in [young_prev, old_prev] {
            utxo_set.insert(
                prev,
                Arc::new(UTXO {
                    value: input_value,
                    script_pubkey: vec![OP_1].into(),
                    height: 1,
                    is_coinbase: false,
                }),
            );
        }
        let young_tx = spend(young_prev, input_value - vsize);
        let old_tx = spend(old_prev, input_value - vsize);
        let young = relay
            .register_package(
                TransactionPackage::new_with_utxo_set(vec![young_tx], Some(&utxo_set)).unwrap(),
            )
            .unwrap();
        let old = relay
            .register_package(
                TransactionPackage::new_with_utxo_set(vec![old_tx], Some(&utxo_set)).unwrap(),
            )
            .unwrap();
        relay.pending_packages.get_mut(&old).unwrap().received_at = 0;
        relay.cleanup_old_packages(1);
        assert!(relay.get_package(&old).is_none());
        assert!(relay.get_package(&young).is_some());
        let handler = include_str!("handlers/package_relay.rs");
        let cleanup = include_str!("background_tasks.rs");
        assert!(handler.contains("relay.mark_accepted(&id)"));
        assert!(handler.contains(".package_relay()"));
        assert!(cleanup.contains("packages.cleanup_old_packages(max_age)"));
    }
}
