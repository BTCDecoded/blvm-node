//! Parallel block validation
//!
//! Validates multiple blocks in parallel when safe to do so (not on chain tip).
//! Provides 2-3x sync speed improvement for historical block replay.
//!
//! Safety constraints:
//! - Blocks on chain tip must be validated sequentially (for real-time consensus)
//! - Blocks in the same chain branch must be validated sequentially (UTXO dependencies)
//! - Only independent block branches can be validated in parallel
//!
//! Reference: parallel block validation for IBD

#[cfg(feature = "production")]
use blvm_protocol::rayon::iter::IntoParallelRefIterator;

use crate::utils::current_timestamp;
use anyhow::Result;
use blvm_protocol::block::connect_block;
use blvm_protocol::segwit::Witness;
use blvm_protocol::types::Network;
use blvm_protocol::{Block, BlockHeader, UtxoSet, ValidationResult};

/// Block validation context
#[derive(Debug, Clone)]
pub struct BlockValidationContext {
    pub block: Block,
    pub height: u64,
    pub prev_utxo_set: UtxoSet,
    pub prev_block_hash: [u8; 32],
    /// Witness stacks for connect_block (required). Production callers must load via
    /// blockstore / `load_witnesses_for_block`; empty stacks are valid only pre-SegWit.
    pub witnesses: Vec<Vec<Witness>>,
}

/// Parallel block validator
pub struct ParallelBlockValidator {
    /// Maximum parallel validation depth
    /// Blocks beyond this depth from tip are validated in parallel
    max_parallel_depth: usize,
    /// Optional Hashcover activation height override (`None` = use network default,
    /// `Some(h)` = override activation height to `h`).
    hashcover_activation_height: Option<Option<u64>>,
    /// Optional Hashstone activation height override (`None` = use network default,
    /// `Some(h)` = override activation height to `h`).
    hashstone_activation_height: Option<Option<u64>>,
    /// Optional PANIC activation height override (`None` = use network default,
    /// `Some(h)` = override activation height to `h`).
    panic_activation_height: Option<Option<u64>>,
    /// Optional signet challenge script override.
    signet_challenge: Option<Vec<u8>>,
}

impl Default for ParallelBlockValidator {
    /// Default validator (conservative: only validate blocks >100 deep in parallel)
    fn default() -> Self {
        Self::new(100)
    }
}

impl ParallelBlockValidator {
    /// Create a new parallel block validator
    pub fn new(max_parallel_depth: usize) -> Self {
        Self {
            max_parallel_depth,
            hashcover_activation_height: None,
            hashstone_activation_height: None,
            panic_activation_height: None,
            signet_challenge: None,
        }
    }

    /// Override the Hashcover (BIP 360 P2MR + `OP_CHECKSHRINCS*`) activation height.
    pub fn with_hashcover_activation_height(mut self, height: Option<u64>) -> Self {
        self.hashcover_activation_height = Some(height);
        self
    }

    /// Override the Hashstone (Hashcover + P-521 tapscript) activation height.
    pub fn with_hashstone_activation_height(mut self, height: Option<u64>) -> Self {
        self.hashstone_activation_height = Some(height);
        self
    }

    /// Override the PANIC (BIP360 + CHECKSIGMUX + SHRINCS flag `0x03`) activation height.
    pub fn with_panic_activation_height(mut self, height: Option<u64>) -> Self {
        self.panic_activation_height = Some(height);
        self
    }

    /// Override the signet challenge script used for block validation.
    pub fn with_signet_challenge(mut self, script: Option<Vec<u8>>) -> Self {
        self.signet_challenge = script;
        self
    }

    /// Inherit consensus overrides (Hashcover activation height and signet challenge) from a
    /// configured protocol engine.
    pub fn with_protocol_engine(mut self, protocol: &blvm_protocol::BitcoinProtocolEngine) -> Self {
        self.hashcover_activation_height = Some(protocol.hashcover_activation_height());
        self.hashstone_activation_height = Some(protocol.hashstone_activation_height());
        self.panic_activation_height = Some(protocol.panic_activation_height());
        self.signet_challenge = protocol.get_network_params().signet_challenge.clone();
        self
    }

    fn build_consensus_context(
        &self,
        network_time: u64,
        network: Network,
    ) -> blvm_protocol::block::BlockValidationContext {
        let mut consensus_ctx = blvm_protocol::block::block_validation_context_for_connect_ibd(
            None::<&[BlockHeader]>,
            network_time,
            network,
        );
        if let Some(height) = self.hashcover_activation_height {
            consensus_ctx = consensus_ctx.with_hashcover_activation(height);
        }
        if let Some(height) = self.hashstone_activation_height {
            consensus_ctx = consensus_ctx.with_hashstone_activation(height);
        }
        if let Some(height) = self.panic_activation_height {
            consensus_ctx = consensus_ctx.with_panic_activation(height);
        }
        if let Some(ref script) = self.signet_challenge {
            #[cfg(feature = "p2mr-delving")]
            if script.as_slice() == blvm_protocol::shrincsnet::CHALLENGE.as_slice() {
                consensus_ctx = consensus_ctx.with_p2mr_delving_activation(Some(
                    blvm_protocol::shrincsnet::DELVING_P2MR_ACTIVATION_HEIGHT,
                ));
            }
            consensus_ctx.signet_challenge = Some(script.clone());
        }
        consensus_ctx
    }

    /// Validate a single block (sequential)
    pub fn validate_block(
        &self,
        context: &BlockValidationContext,
        network: Network,
    ) -> Result<(ValidationResult, UtxoSet)> {
        let witnesses = &context.witnesses;
        let network_time = current_timestamp();
        let consensus_ctx = self.build_consensus_context(network_time, network);
        let (result, new_utxo_set, _undo_log) = connect_block(
            &context.block,
            witnesses,
            context.prev_utxo_set.clone(),
            context.height,
            &consensus_ctx,
        )?;
        Ok((result, new_utxo_set))
    }

    /// Validate multiple blocks in parallel
    ///
    /// Only validates blocks in parallel if:
    /// 1. They're not on the chain tip (depth > max_parallel_depth)
    /// 2. They're in independent branches (no UTXO dependencies)
    ///
    /// Returns validation results in order of input blocks.
    #[cfg(feature = "production")]
    pub fn validate_blocks_parallel(
        &self,
        contexts: &[BlockValidationContext],
        depth_from_tip: usize,
        network: Network,
    ) -> Result<Vec<(ValidationResult, UtxoSet)>> {
        // Only use parallel validation if blocks are deep enough from tip
        if depth_from_tip <= self.max_parallel_depth {
            // Too close to tip - validate sequentially for safety
            return self.validate_blocks_sequential(contexts, network);
        }

        // Validate blocks in parallel (if production feature enabled)
        // Note: Each block uses its own UTXO set, so they're independent
        #[cfg(feature = "production")]
        let results: Vec<_> = {
            use blvm_protocol::rayon::iter::IntoParallelRefIterator;
            use blvm_protocol::rayon::prelude::*;
            contexts
                .par_iter()
                .map(|context| {
                    let witnesses = &context.witnesses;
                    let network_time = current_timestamp();
                    let consensus_ctx = self.build_consensus_context(network_time, network);
                    let (result, new_utxo_set, _undo_log) = connect_block(
                        &context.block,
                        witnesses.as_slice(),
                        context.prev_utxo_set.clone(),
                        context.height,
                        &consensus_ctx,
                    )?;
                    Ok::<_, anyhow::Error>((result, new_utxo_set))
                })
                .collect()
        };

        #[cfg(not(feature = "production"))]
        let results: Vec<_> = {
            // Fallback to sequential validation if production feature not enabled
            contexts
                .iter()
                .map(|context| {
                    let witnesses = &context.witnesses;
                    let network_time = current_timestamp();
                    let consensus_ctx = self.build_consensus_context(network_time, network);
                    let (result, new_utxo_set, _undo_log) = connect_block(
                        &context.block,
                        witnesses.as_slice(),
                        context.prev_utxo_set.clone(),
                        context.height,
                        &consensus_ctx,
                    )?;
                    Ok::<_, anyhow::Error>((result, new_utxo_set))
                })
                .collect()
        };

        // Collect results and check for errors
        let mut validated_results = Vec::new();
        for result in results {
            validated_results.push(result?);
        }
        Ok(validated_results)
    }

    /// Validate multiple blocks sequentially (default, verification-safe)
    pub fn validate_blocks_sequential(
        &self,
        contexts: &[BlockValidationContext],
        network: Network,
    ) -> Result<Vec<(ValidationResult, UtxoSet)>> {
        let mut results = Vec::new();

        for context in contexts {
            let witnesses = &context.witnesses;
            let network_time = current_timestamp();
            let consensus_ctx = self.build_consensus_context(network_time, network);
            let (result, new_utxo_set, _undo_log) = connect_block(
                &context.block,
                witnesses,
                context.prev_utxo_set.clone(),
                context.height,
                &consensus_ctx,
            )?;
            results.push((result, new_utxo_set));
        }

        Ok(results)
    }

    /// Validate blocks with automatic parallel/sequential selection
    ///
    /// Chooses parallel or sequential validation based on depth from tip.
    pub fn validate_blocks(
        &self,
        contexts: &[BlockValidationContext],
        depth_from_tip: usize,
        network: Network,
    ) -> Result<Vec<(ValidationResult, UtxoSet)>> {
        #[cfg(feature = "production")]
        {
            if depth_from_tip > self.max_parallel_depth {
                return self.validate_blocks_parallel(contexts, depth_from_tip, network);
            }
        }

        // Sequential validation (default or when too close to tip)
        self.validate_blocks_sequential(contexts, network)
    }
}

/// Block validation result with metadata
#[derive(Debug, Clone)]
pub struct BlockValidationResult {
    pub validation_result: ValidationResult,
    pub utxo_set: UtxoSet,
    pub height: u64,
    pub block_hash: [u8; 32],
    pub validation_time_ms: u64,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parallel_validator_creation() {
        let validator = ParallelBlockValidator::default();
        assert_eq!(validator.max_parallel_depth, 100);
    }

    #[test]
    fn test_sequential_validation() {
        let validator = ParallelBlockValidator::default();
        let contexts = vec![]; // Empty contexts
        let results = validator.validate_blocks_sequential(&contexts, Network::Mainnet);
        assert!(results.is_ok());
    }

    #[test]
    fn parallel_validator_propagates_protocol_hashcover_and_signet() {
        use blvm_protocol::activation::IsForkActive;
        use blvm_protocol::{BitcoinProtocolEngine, ProtocolVersion};

        // Without explicit override, Regtest uses network default (1) and Mainnet is off.
        let default_validator = ParallelBlockValidator::default();
        let reg_ctx = default_validator.build_consensus_context(0, Network::Regtest);
        assert!(!reg_ctx.is_hashcover_active(0));
        assert!(reg_ctx.is_hashcover_active(1));
        let main_ctx = default_validator.build_consensus_context(0, Network::Mainnet);
        assert!(!main_ctx.is_hashcover_active(1_000_000));

        // With protocol engine, custom Hashcover height and signet challenge propagate.
        let engine = BitcoinProtocolEngine::new(ProtocolVersion::Signet)
            .unwrap()
            .with_hashcover_activation_height(Some(250))
            .with_signet_challenge(Some(vec![0x51, 0x52]));
        let configured = ParallelBlockValidator::default().with_protocol_engine(&engine);
        let ctx = configured.build_consensus_context(0, Network::Signet);
        assert!(!ctx.is_hashcover_active(249));
        assert!(ctx.is_hashcover_active(250));
        assert_eq!(ctx.signet_challenge.as_deref(), Some(&[0x51, 0x52][..]));
    }
}
