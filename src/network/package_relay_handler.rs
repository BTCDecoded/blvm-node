//! BIP331 Package Relay handlers
//!
//! These functions process incoming package relay messages and use the
//! `PackageRelay` validator to check structure before higher-level flow.

use anyhow::Result;
use tracing::{debug, warn};

use crate::network::package_relay::{PackageRejectReason, PackageRelay, TransactionPackage};
use crate::network::protocol::{PkgTxnMessage, PkgTxnRejectMessage, SendPkgTxnMessage};
use blvm_protocol::Transaction;

/// Handle sendpkgtxn request (peer signals intent to send a package)
pub fn handle_sendpkgtxn(_relay: &PackageRelay, msg: &SendPkgTxnMessage) -> Result<()> {
    debug!(
        "Received sendpkgtxn for package {} ({} tx hashes)",
        hex::encode(&msg.package_id),
        msg.tx_hashes.len()
    );
    // In a full implementation, we could decide to request the package or ignore it based on policy
    Ok(())
}

/// A package transaction is a full wire encoding, witness included.
pub(crate) fn decode_package_transaction(
    raw: &[u8],
) -> Result<(Transaction, Option<Vec<blvm_protocol::segwit::Witness>>), ()> {
    if let Ok((tx, witnesses, consumed)) =
        blvm_protocol::serialization::transaction::deserialize_transaction_with_witness(raw)
        && consumed == raw.len()
    {
        return Ok((tx, Some(witnesses)));
    }
    Err(())
}

/// Handle pkgtxn: validate package and return optional rejection.
///
/// `utxo` prices the package. Without it the fee test is skipped.
pub fn handle_pkgtxn(
    relay: &mut PackageRelay,
    msg: &PkgTxnMessage,
    utxo: Option<&blvm_protocol::UtxoSet>,
) -> Result<Option<PkgTxnRejectMessage>> {
    if msg.transactions.len() > relay.max_package_transactions() {
        return Ok(Some(PkgTxnRejectMessage {
            package_id: msg.package_id.clone(),
            reason: PackageRejectReason::TooManyTransactions as u8,
            reason_text: Some("package exceeds max transaction count".to_string()),
        }));
    }
    let mut txs: Vec<Transaction> = Vec::with_capacity(msg.transactions.len());
    let mut package_witnesses = Vec::with_capacity(msg.transactions.len());
    for raw in &msg.transactions {
        match decode_package_transaction(raw) {
            Ok((tx, witnesses)) => {
                package_witnesses.push(witnesses);
                txs.push(tx);
            }
            Err(()) => {
                return Ok(Some(PkgTxnRejectMessage {
                    package_id: msg.package_id.clone(),
                    reason: PackageRejectReason::InvalidStructure as u8,
                    reason_text: Some("failed to deserialize transaction".to_string()),
                }));
            }
        }
    }

    // Construct package
    let pkg = match TransactionPackage::new_with_utxo_set_and_witnesses(
        txs,
        utxo,
        Some(&package_witnesses),
    ) {
        Ok(p) => p,
        Err(_) => {
            return Ok(Some(PkgTxnRejectMessage {
                package_id: msg.package_id.clone(),
                reason: PackageRejectReason::InvalidStructure as u8,
                reason_text: Some("invalid package structure".to_string()),
            }));
        }
    };

    if msg.package_id.as_slice() != pkg.package_id.0 {
        return Ok(Some(PkgTxnRejectMessage {
            package_id: msg.package_id.clone(),
            reason: PackageRejectReason::InvalidStructure as u8,
            reason_text: Some("package id does not match transactions".to_string()),
        }));
    }

    // Validate against limits
    if let Err(reason) = relay.validate_package(&pkg) {
        return Ok(Some(PkgTxnRejectMessage {
            package_id: msg.package_id.clone(),
            reason: reason as u8,
            reason_text: Some(format!("{reason:?}")),
        }));
    }

    // Register package for further processing
    match relay.register_package(pkg) {
        Ok(_id) => Ok(None),
        Err(e) => {
            warn!("failed to register package: {}", e);
            Ok(Some(PkgTxnRejectMessage {
                package_id: msg.package_id.clone(),
                reason: PackageRejectReason::InvalidStructure as u8,
                reason_text: Some("registration failed".to_string()),
            }))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use blvm_protocol::TransactionOutput;

    fn minimal_tx() -> Transaction {
        Transaction {
            version: 1,
            inputs: blvm_protocol::tx_inputs![],
            outputs: blvm_protocol::tx_outputs![TransactionOutput {
                value: 0,
                script_pubkey: vec![],
            }],
            lock_time: 0,
        }
    }

    #[test]
    fn test_sendpkgtxn_smoke() {
        let relay = PackageRelay::new();
        let msg = SendPkgTxnMessage {
            package_id: vec![0x01; 32],
            tx_hashes: vec![[0x02; 32]],
        };
        handle_sendpkgtxn(&relay, &msg).unwrap();
    }

    #[test]
    fn test_pkgtxn_reject_on_bad_deserialization() {
        let mut relay = PackageRelay::new();
        let msg = PkgTxnMessage {
            package_id: vec![0u8; 32],
            transactions: vec![vec![0xde, 0xad, 0xbe, 0xef]], // not a valid bincode Transaction
        };

        let result = handle_pkgtxn(&mut relay, &msg, None).unwrap();
        assert!(result.is_some());
        let rej = result.unwrap();
        assert_eq!(rej.package_id, msg.package_id);
        assert_eq!(rej.reason, PackageRejectReason::InvalidStructure as u8);
    }

    #[test]
    fn test_pkgtxn_happy_single_minimal_tx() {
        let mut relay = PackageRelay::new();
        let tx = minimal_tx();
        let raw = blvm_protocol::serialization::serialize_transaction(&tx);
        let pkg = TransactionPackage::new(vec![tx]).unwrap();
        let msg = PkgTxnMessage {
            package_id: pkg.package_id.0.to_vec(),
            transactions: vec![raw],
        };

        let result = handle_pkgtxn(&mut relay, &msg, None).unwrap();
        assert!(result.is_none());
    }

    #[test]
    fn bincode_package_blob_is_rejected() {
        let mut relay = PackageRelay::new();
        let tx = minimal_tx();
        let raw = bincode::serialize(&tx).unwrap();
        let msg = PkgTxnMessage {
            package_id: vec![0u8; 32],
            transactions: vec![raw],
        };
        let reject = handle_pkgtxn(&mut relay, &msg, None).unwrap().unwrap();
        assert_eq!(reject.reason, PackageRejectReason::InvalidStructure as u8);
    }

    #[test]
    fn mismatched_package_id_is_rejected() {
        let mut relay = PackageRelay::new();
        let tx = minimal_tx();
        let raw = blvm_protocol::serialization::serialize_transaction(&tx);
        let msg = PkgTxnMessage {
            package_id: vec![1u8; 32],
            transactions: vec![raw],
        };
        let reject = handle_pkgtxn(&mut relay, &msg, None).unwrap().unwrap();
        assert_eq!(reject.reason, PackageRejectReason::InvalidStructure as u8);
    }

    #[test]
    fn two_input_wire_package_id_matches_nested_wtxids() {
        let tx = Transaction {
            version: 2,
            inputs: blvm_protocol::tx_inputs![
                blvm_protocol::TransactionInput {
                    prevout: blvm_protocol::OutPoint {
                        hash: [8u8; 32],
                        index: 0,
                    },
                    script_sig: vec![],
                    sequence: 0xffffffff,
                },
                blvm_protocol::TransactionInput {
                    prevout: blvm_protocol::OutPoint {
                        hash: [9u8; 32],
                        index: 1,
                    },
                    script_sig: vec![],
                    sequence: 0xffffffff,
                }
            ],
            outputs: blvm_protocol::tx_outputs![TransactionOutput {
                value: 1_000,
                script_pubkey: vec![0x51],
            }],
            lock_time: 0,
        };
        let stacks = vec![vec![vec![0xaau8; 4]], vec![vec![0xbbu8; 6]]];
        let raw =
            blvm_protocol::serialization::serialize_transaction_with_witness(&tx, &stacks).unwrap();
        let pkg = TransactionPackage::new_with_utxo_set_and_witnesses(
            vec![tx],
            None,
            Some(&[Some(stacks)]),
        )
        .unwrap();
        let mut relay = PackageRelay::new();
        let msg = PkgTxnMessage {
            package_id: pkg.package_id.0.to_vec(),
            transactions: vec![raw],
        };
        assert!(handle_pkgtxn(&mut relay, &msg, None).unwrap().is_none());
    }
}
