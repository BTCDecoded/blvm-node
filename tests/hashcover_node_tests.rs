//! Node-level Hashcover (BIP 360 P2MR + `OP_CHECKSHRINCS*`) integration tests.
//!
//! Covers:
//! - Mainnet activation guardrail (`allow_mainnet_experimental`)
//! - `mempool.max_standard_tapscript_stack_item_size` bounds (`80..=6000`) & default (`80`)
//! - `minimal-hardened` profile rejection of experimental activations / non-80 tapscript limit
//! - Bitcoin Core `bitcoin.conf` converter (`testactivationheight=p2mr@<N>`)
//! - `MempoolManager` P2MR spend gating (pre-activation vs active, 80-byte vs 6000-byte witness cap, annex rejection)
//! - RPC P2MR address decoding & `getblockchaininfo` softforks reporting

use blvm_node::config::bitcoin_core_convert::{generate_toml_config, parse_bitcoin_conf};
use blvm_node::config::{ConsensusActivationsConfig, MempoolPolicyConfig, NodeConfig};
use blvm_node::node::mempool::MempoolManager;
use blvm_node::rpc::blockchain::BlockchainRpc;
use blvm_node::rpc::rawtx::address_string_to_script_pubkey;
use blvm_protocol::address::{BitcoinAddress, Network as AddrNetwork};
use blvm_protocol::serialization::transaction::deserialize_transaction;
use blvm_protocol::serialization::varint::decode_varint;
use blvm_protocol::types::{Network, OutPoint, UTXO, UtxoSet};
use blvm_protocol::{BitcoinProtocolEngine, ProtocolVersion};
use serde::Deserialize;
use std::io::Write;
use std::sync::Arc;
use tempfile::NamedTempFile;

#[test]
fn mainnet_guardrail_blocks_hashcover_without_explicit_opt_in() {
    let mut cfg = NodeConfig::default();
    cfg.consensus_activations = Some(ConsensusActivationsConfig {
        hashcover: Some(950_000),
        allow_mainnet_experimental: false,
    });
    let err = cfg
        .validate()
        .expect_err("mainnet hashcover without opt-in must fail");
    assert!(
        err.to_string().contains("allow_mainnet_experimental"),
        "unexpected error: {err}"
    );

    // Explicit opt-in on mainnet passes validation.
    cfg.consensus_activations = Some(ConsensusActivationsConfig {
        hashcover: Some(950_000),
        allow_mainnet_experimental: true,
    });
    cfg.validate()
        .expect("mainnet hashcover with allow_mainnet_experimental=true must validate");

    // Non-mainnet networks do not require allow_mainnet_experimental.
    for pv in ["regtest", "testnet3", "testnet4", "signet"] {
        let mut net_cfg = NodeConfig::default();
        net_cfg.protocol_version = Some(pv.to_string());
        net_cfg.consensus_activations = Some(ConsensusActivationsConfig {
            hashcover: Some(100),
            allow_mainnet_experimental: false,
        });
        net_cfg
            .validate()
            .unwrap_or_else(|e| panic!("hashcover on {pv} should validate without opt-in: {e}"));
    }
}

#[test]
fn max_standard_tapscript_stack_item_size_bounds_and_default() {
    let default_cfg = NodeConfig::default();
    assert_eq!(
        default_cfg.effective_max_standard_tapscript_stack_item_size(),
        80
    );

    for bad in [0usize, 79, 6001, 10_000] {
        let mut cfg = NodeConfig::default();
        cfg.max_standard_tapscript_stack_item_size = Some(bad);
        assert!(
            cfg.validate().is_err(),
            "max_standard_tapscript_stack_item_size={bad} should be rejected"
        );
    }

    for good in [80usize, 548, 4619, 5777, 6000] {
        let mut cfg = NodeConfig::default();
        cfg.max_standard_tapscript_stack_item_size = Some(good);
        cfg.validate()
            .unwrap_or_else(|e| panic!("size {good} should validate: {e}"));
    }
}

#[test]
fn minimal_hardened_rejects_hashcover_and_relaxed_tapscript_cap() {
    let base = NodeConfig::minimal_hardened_document();
    let with_hc = format!("{base}\n[consensus_activations]\nhashcover = 100\n");
    assert!(
        NodeConfig::from_toml_str(&with_hc).is_err(),
        "minimal-hardened must reject experimental consensus_activations.hashcover"
    );

    let relaxed = format!("max_standard_tapscript_stack_item_size = 6000\n{base}");
    assert!(
        NodeConfig::from_toml_str(&relaxed).is_err(),
        "minimal-hardened must reject non-80 max_standard_tapscript_stack_item_size"
    );
}

#[test]
fn bitcoin_core_convert_maps_testactivationheight_p2mr() {
    let mut f = NamedTempFile::new().unwrap();
    writeln!(f, "regtest=1").unwrap();
    writeln!(f, "testactivationheight=p2mr@250").unwrap();
    f.flush().unwrap();

    let parsed = parse_bitcoin_conf(f.path()).unwrap();
    assert_eq!(parsed.hashcover_activation_height(), Some(250));

    let toml_str = generate_toml_config(&parsed, f.path());
    assert!(
        toml_str.contains("[consensus_activations]\nhashcover = 250\n"),
        "converted TOML missing consensus_activations:\n{toml_str}"
    );
    assert!(
        !toml_str.contains("# ignored: testactivationheight=p2mr@250"),
        "mapped testactivationheight=p2mr must not be emitted as ignored:\n{toml_str}"
    );
    let node_cfg = NodeConfig::from_toml_str(&toml_str).unwrap();
    assert_eq!(node_cfg.hashcover_activation_height(), Some(250));
    node_cfg.validate().unwrap();
}

#[test]
fn hashstone_stays_off_until_configured_and_mainnet_requires_opt_in() {
    let default_cfg = NodeConfig::default();
    assert_eq!(default_cfg.hashstone_activation_height(), None);

    let mut cfg = NodeConfig::default();
    cfg.consensus_activations = Some(ConsensusActivationsConfig {
        hashcover: None,
        allow_mainnet_experimental: false,
    });
    cfg.set_hashstone_activation_height(Some(950_000));
    let err = cfg
        .validate()
        .expect_err("mainnet hashstone without opt-in must fail");
    assert!(
        err.to_string().contains("allow_mainnet_experimental"),
        "unexpected error: {err}"
    );

    cfg.consensus_activations = Some(ConsensusActivationsConfig {
        hashcover: None,
        allow_mainnet_experimental: true,
    });
    cfg.validate()
        .expect("mainnet hashstone with allow_mainnet_experimental=true must validate");

    let mut regtest = NodeConfig::default();
    regtest.protocol_version = Some("regtest".to_string());
    regtest.consensus_activations = Some(ConsensusActivationsConfig {
        hashcover: None,
        allow_mainnet_experimental: false,
    });
    regtest.set_hashstone_activation_height(Some(100));
    regtest
        .validate()
        .expect("hashstone on regtest should validate without opt-in");
    assert_eq!(regtest.hashstone_activation_height(), Some(100));
}

#[test]
fn minimal_hardened_rejects_hashstone() {
    let base = NodeConfig::minimal_hardened_document();
    let with_hs = format!("{base}\n[consensus_activations]\nhashstone = 100\n");
    assert!(
        NodeConfig::from_toml_str(&with_hs).is_err(),
        "minimal-hardened must reject experimental consensus_activations.hashstone"
    );
}

#[test]
fn bitcoin_core_convert_maps_testactivationheight_p521() {
    let mut f = NamedTempFile::new().unwrap();
    writeln!(f, "regtest=1").unwrap();
    writeln!(f, "testactivationheight=p521@250").unwrap();
    f.flush().unwrap();

    let parsed = parse_bitcoin_conf(f.path()).unwrap();
    assert_eq!(parsed.hashstone_activation_height(), Some(250));

    let toml_str = generate_toml_config(&parsed, f.path());
    assert!(
        toml_str.contains("hashstone = 250"),
        "converted TOML missing consensus_activations.hashstone:\n{toml_str}"
    );
    let node_cfg = NodeConfig::from_toml_str(&toml_str).unwrap();
    assert_eq!(node_cfg.hashstone_activation_height(), Some(250));
    node_cfg.validate().unwrap();
}

#[test]
fn bitcoin_core_convert_maps_testactivationheight_panic() {
    let mut f = NamedTempFile::new().unwrap();
    writeln!(f, "regtest=1").unwrap();
    writeln!(f, "testactivationheight=panic@250").unwrap();
    f.flush().unwrap();

    let parsed = parse_bitcoin_conf(f.path()).unwrap();
    assert_eq!(parsed.panic_activation_height(), Some(250));

    let toml_str = generate_toml_config(&parsed, f.path());
    assert!(
        toml_str.contains("panic = 250"),
        "converted TOML missing consensus_activations.panic:\n{toml_str}"
    );
    let node_cfg = NodeConfig::from_toml_str(&toml_str).unwrap();
    assert_eq!(node_cfg.panic_activation_height(), Some(250));
    node_cfg.validate().unwrap();
}

#[test]
fn panic_stays_off_until_configured_and_mainnet_requires_opt_in() {
    let default_cfg = NodeConfig::default();
    assert_eq!(default_cfg.panic_activation_height(), None);

    let mut cfg = NodeConfig::default();
    cfg.consensus_activations = Some(ConsensusActivationsConfig {
        hashcover: None,
        allow_mainnet_experimental: false,
    });
    cfg.set_panic_activation_height(Some(950_000));
    let err = cfg
        .validate()
        .expect_err("mainnet panic without opt-in must fail");
    assert!(
        err.to_string().contains("allow_mainnet_experimental"),
        "unexpected error: {err}"
    );

    cfg.consensus_activations = Some(ConsensusActivationsConfig {
        hashcover: None,
        allow_mainnet_experimental: true,
    });
    cfg.validate()
        .expect("mainnet panic with allow_mainnet_experimental=true must validate");

    let mut regtest = NodeConfig::default();
    regtest.protocol_version = Some("regtest".to_string());
    regtest.consensus_activations = Some(ConsensusActivationsConfig {
        hashcover: None,
        allow_mainnet_experimental: false,
    });
    regtest.set_panic_activation_height(Some(100));
    regtest
        .validate()
        .expect("panic on regtest should validate without opt-in");
    assert_eq!(regtest.panic_activation_height(), Some(100));
}

#[test]
fn minimal_hardened_rejects_panic() {
    let base = NodeConfig::minimal_hardened_document();
    let with_panic = format!("{base}\n[consensus_activations]\npanic = 100\n");
    assert!(
        NodeConfig::from_toml_str(&with_panic).is_err(),
        "minimal-hardened must reject experimental consensus_activations.panic"
    );
}

#[derive(Deserialize)]
struct WitnessInput {
    #[serde(rename = "scriptSig")]
    script_sig: String,
    witness: Vec<String>,
}

#[derive(Deserialize)]
struct PqAsset {
    tx: String,
    prevouts: Vec<String>,
    index: usize,
    comment: String,
    success: Option<WitnessInput>,
}

fn load_pq_asset(
    index: usize,
) -> (
    blvm_protocol::Transaction,
    Vec<blvm_protocol::Witness>,
    UtxoSet,
) {
    let raw = include_str!("test_data/hashcover_mempool_vectors.json");
    let assets: Vec<PqAsset> = serde_json::from_str(raw).unwrap();
    let asset = &assets[index];
    let input = asset
        .success
        .as_ref()
        .unwrap_or_else(|| panic!("vector #{index} ({}) has no success case", asset.comment));

    let mut tx = deserialize_transaction(&hex::decode(&asset.tx).unwrap()).unwrap();
    tx.inputs[asset.index].script_sig = hex::decode(&input.script_sig).unwrap();
    let witness: blvm_protocol::Witness = input
        .witness
        .iter()
        .map(|w| hex::decode(w).unwrap())
        .collect();

    let mut utxos = UtxoSet::default();
    for (i, prev_hex) in asset.prevouts.iter().enumerate() {
        let bytes = hex::decode(prev_hex).unwrap();
        let value = i64::from_le_bytes(bytes[0..8].try_into().unwrap());
        let (spk_len, vlen) = decode_varint(&bytes[8..]).unwrap();
        let spk = bytes[8 + vlen..8 + vlen + spk_len as usize].to_vec();
        let outpoint: OutPoint = tx.inputs[i].prevout;
        utxos.insert(
            outpoint,
            Arc::new(UTXO {
                value,
                script_pubkey: spk.into(),
                height: 1,
                is_coinbase: false,
            }),
        );
    }

    (tx, vec![witness], utxos)
}

#[test]
fn mempool_gates_p2mr_activation_and_tapscript_item_size_cap() {
    // Fixture #0 (upstream #0): P2MR with secp256k1 64-byte signature (fits inside default 80-byte policy cap)
    let (tx_secp, wit_secp, utxos_secp) = load_pq_asset(0);
    // Fixture #2 (upstream #14): P2MR with SHRINCS stateful signature (548+ bytes: exceeds 80, fits 6000)
    let (tx_shrincs, wit_shrincs, utxos_shrincs) = load_pq_asset(2);
    // Fixture #1 (upstream #9): P2MR with annex (always non-standard under require_standard = true)
    let (tx_annex, wit_annex, utxos_annex) = load_pq_asset(1);

    let mempool = MempoolManager::new();
    mempool.set_policy_config(Some(MempoolPolicyConfig::default())); // require_standard=true, cap=80

    // 1. Hashcover disabled: P2MR spend is rejected under standardness (DISCOURAGE_UPGRADABLE_WITNESS_PROGRAM).
    assert!(
        mempool.script_rejects(&tx_secp, Some(&wit_secp), &utxos_secp),
        "P2MR spend must be rejected when Hashcover is disabled"
    );

    // 2. Hashcover configured at height 200, next block is 199: still rejected.
    mempool.set_hashcover_activation_height(Some(200));
    mempool.set_chain_tip(199, 0);
    assert!(
        mempool.script_rejects(&tx_secp, Some(&wit_secp), &utxos_secp),
        "P2MR spend must be rejected before Hashcover activation height"
    );

    // 3. At height 200:
    //    - secp256k1 P2MR spend (64-byte sig <= 80) is ACCEPTED.
    //    - SHRINCS P2MR spend (548-byte sig in an OP_CHECKSHRINCS* tapscript) is ACCEPTED
    //      automatically under default 80-byte cap (reference policy allows up to 5,778 bytes
    //      for SHRINCS tapscripts when Hashcover is active).
    //    - P2MR annex spend is REJECTED by standardness.
    mempool.set_chain_tip(200, 0);
    assert!(
        !mempool.script_rejects(&tx_secp, Some(&wit_secp), &utxos_secp),
        "secp256k1 P2MR spend must pass standard mempool script checks once Hashcover is active"
    );
    assert!(
        !mempool.script_rejects(&tx_shrincs, Some(&wit_shrincs), &utxos_shrincs),
        "SHRINCS P2MR spend must pass under default config once Hashcover is active"
    );
    assert!(
        mempool.script_rejects(&tx_annex, Some(&wit_annex), &utxos_annex),
        "P2MR spend with annex must be rejected as non-standard"
    );
}

#[tokio::test]
async fn rpc_p2mr_address_and_getblockchaininfo_softfork() {
    // Bech32m v2 P2MR address -> [OP_2, PUSH_32, <32-byte root>]
    let root = vec![0x33u8; 32];
    let addr = BitcoinAddress::new(AddrNetwork::Regtest, 2, root.clone()).unwrap();
    let encoded = addr.encode().unwrap();
    assert!(encoded.starts_with("bcrt1z"));
    let spk = address_string_to_script_pubkey(&encoded, Network::Regtest).unwrap();
    assert_eq!(spk.len(), 34);
    assert_eq!(spk[0], 0x52);
    assert_eq!(spk[1], 0x20);
    assert_eq!(&spk[2..], root.as_slice());

    // Default Mainnet engine omits "p2mr" from getblockchaininfo softforks.
    let engine_off = Arc::new(BitcoinProtocolEngine::new(ProtocolVersion::BitcoinV1).unwrap());
    let rpc_off = BlockchainRpc::with_dependencies_and_protocol(
        Arc::new(blvm_node::storage::Storage::new(tempfile::tempdir().unwrap().path()).unwrap()),
        engine_off,
    );
    let info_off = rpc_off.get_blockchain_info().await.unwrap();
    assert!(
        info_off["softforks"].get("p2mr").is_none(),
        "softforks.p2mr must be omitted when Hashcover is disabled"
    );
    assert!(info_off["softforks"].get("hashstone").is_none());
    assert!(info_off["softforks"].get("p521").is_none());
    assert!(info_off["softforks"].get("panic").is_none());
    assert!(info_off["softforks"].get("csmux").is_none());

    // Default Regtest engine activates Hashcover at height 1.
    let engine_regtest = Arc::new(BitcoinProtocolEngine::new(ProtocolVersion::Regtest).unwrap());
    let rpc_regtest = BlockchainRpc::with_dependencies_and_protocol(
        Arc::new(blvm_node::storage::Storage::new(tempfile::tempdir().unwrap().path()).unwrap()),
        engine_regtest,
    );
    let info_regtest = rpc_regtest.get_blockchain_info().await.unwrap();
    assert_eq!(info_regtest["softforks"]["p2mr"]["type"], "buried");
    assert_eq!(info_regtest["softforks"]["p2mr"]["height"], 1);
    assert_eq!(info_regtest["softforks"]["p2mr"]["active"], false);
    assert!(info_regtest["softforks"].get("hashstone").is_none());
    assert!(info_regtest["softforks"].get("panic").is_none());

    // Configured engine exposes "p2mr" with buried height & active status.
    let engine_on = Arc::new(
        BitcoinProtocolEngine::new(ProtocolVersion::Regtest)
            .unwrap()
            .with_hashcover_activation_height(Some(100)),
    );
    let rpc_on = BlockchainRpc::with_dependencies_and_protocol(
        Arc::new(blvm_node::storage::Storage::new(tempfile::tempdir().unwrap().path()).unwrap()),
        engine_on,
    );
    let info_on = rpc_on.get_blockchain_info().await.unwrap();
    assert_eq!(info_on["softforks"]["p2mr"]["type"], "buried");
    assert_eq!(info_on["softforks"]["p2mr"]["height"], 100);
    assert_eq!(info_on["softforks"]["p2mr"]["active"], false);

    // getblockchainstate reports the same softforks object (including p2mr).
    let state_on = rpc_on.get_blockchain_state().await.unwrap();
    assert_eq!(state_on["softforks"]["p2mr"]["type"], "buried");
    assert_eq!(state_on["softforks"]["p2mr"]["height"], 100);
    assert_eq!(state_on["softforks"]["p2mr"]["active"], false);

    // Hashstone alone implies P2MR and reports hashstone/p521.
    let engine_hashstone = Arc::new(
        BitcoinProtocolEngine::new(ProtocolVersion::BitcoinV1)
            .unwrap()
            .with_hashstone_activation_height(Some(500)),
    );
    let rpc_hashstone = BlockchainRpc::with_dependencies_and_protocol(
        Arc::new(blvm_node::storage::Storage::new(tempfile::tempdir().unwrap().path()).unwrap()),
        engine_hashstone,
    );
    let info_hashstone = rpc_hashstone.get_blockchain_info().await.unwrap();
    assert_eq!(info_hashstone["softforks"]["p2mr"]["height"], 500);
    assert_eq!(info_hashstone["softforks"]["hashstone"]["height"], 500);
    assert_eq!(info_hashstone["softforks"]["p521"]["height"], 500);
    assert!(info_hashstone["softforks"].get("panic").is_none());

    // PANIC alone implies P2MR and reports panic/csmux.
    let engine_panic = Arc::new(
        BitcoinProtocolEngine::new(ProtocolVersion::BitcoinV1)
            .unwrap()
            .with_panic_activation_height(Some(600)),
    );
    let rpc_panic = BlockchainRpc::with_dependencies_and_protocol(
        Arc::new(blvm_node::storage::Storage::new(tempfile::tempdir().unwrap().path()).unwrap()),
        engine_panic,
    );
    let info_panic = rpc_panic.get_blockchain_info().await.unwrap();
    assert_eq!(info_panic["softforks"]["p2mr"]["height"], 600);
    assert_eq!(info_panic["softforks"]["panic"]["height"], 600);
    assert_eq!(info_panic["softforks"]["csmux"]["height"], 600);
    assert!(info_panic["softforks"].get("hashstone").is_none());

    let deployment = rpc_hashstone.get_deployment_info().await.unwrap();
    assert_eq!(deployment["deployments"]["p521"]["height"], 500);
    assert_eq!(deployment["deployments"]["hashstone"]["height"], 500);
}
