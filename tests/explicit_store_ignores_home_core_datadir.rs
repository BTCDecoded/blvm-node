//! An explicit store path must not attach to `$HOME/.bitcoin/<network>`.

#![cfg(feature = "rocksdb")]

use blvm_node::storage::Storage;
use blvm_node::storage::bitcoin_core_storage::BitcoinCoreStorage;
use blvm_node::storage::bitcoin_detection::CoreDataNetwork;
use blvm_protocol::types::Network;
use std::ffi::OsString;
use std::path::Path;

struct RestoreHome(Option<OsString>);

impl Drop for RestoreHome {
    fn drop(&mut self) {
        match &self.0 {
            Some(home) => unsafe { std::env::set_var("HOME", home) },
            None => unsafe { std::env::remove_var("HOME") },
        }
    }
}

fn write_core_layout(dir: &Path) {
    let chainstate = dir.join("chainstate");
    std::fs::create_dir_all(&chainstate).unwrap();
    std::fs::write(chainstate.join("CURRENT"), "MANIFEST-000001\n").unwrap();
    std::fs::write(chainstate.join("MANIFEST-000001"), b"").unwrap();
    std::fs::create_dir_all(dir.join("blocks")).unwrap();
}

#[test]
fn explicit_store_dir_does_not_open_the_home_core_datadir() {
    let _restore = RestoreHome(std::env::var_os("HOME"));

    let home = tempfile::tempdir().unwrap();
    let core = home.path().join(".bitcoin").join("regtest");
    write_core_layout(&core);
    unsafe { std::env::set_var("HOME", home.path()) };

    let store = tempfile::tempdir().unwrap();
    assert_eq!(
        BitcoinCoreStorage::detect_and_open(store.path(), CoreDataNetwork::Regtest).unwrap(),
        None,
        "an explicit empty store must not attach to $HOME/.bitcoin/regtest"
    );

    let storage = Storage::new_with_network(store.path(), Network::Regtest).unwrap();
    let header = blvm_protocol::BlockHeader {
        version: 1,
        prev_block_hash: [0u8; 32],
        merkle_root: [0u8; 32],
        timestamp: 1,
        bits: 0x207fffff,
        nonce: 0,
    };
    storage
        .chain()
        .initialize_from_network_metadata(&header, "regtest", 0, 150)
        .expect("explicit store must stay writable");
    assert!(
        store.path().join("heed3").exists() || store.path().join("rocksdb").exists(),
        "native database files must land in the requested store"
    );
}
