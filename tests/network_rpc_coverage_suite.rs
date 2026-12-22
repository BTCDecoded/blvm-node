//! Network RPC methods with real `NetworkManager`.

use blvm_node::network::NetworkManager;
use blvm_node::rpc::network::NetworkRpc;
use serde_json::json;
use std::net::SocketAddr;
use std::sync::Arc;

fn rpc_with_network() -> NetworkRpc {
    let addr: SocketAddr = "127.0.0.1:18410".parse().unwrap();
    NetworkRpc::with_dependencies(Arc::new(NetworkManager::new(addr)))
}

#[tokio::test(flavor = "multi_thread")]
async fn test_get_network_info_and_connection_count() {
    let rpc = rpc_with_network();
    let info = rpc.get_network_info().await.unwrap();
    assert_eq!(info.get("connections").unwrap().as_u64(), Some(0));
    assert!(info.get("version").is_some());

    let count = rpc.get_connection_count(&json!([])).await.unwrap();
    assert_eq!(count.as_u64(), Some(0));
}

#[tokio::test(flavor = "multi_thread")]
async fn test_get_peer_info_and_net_totals() {
    let rpc = rpc_with_network();
    let peers = rpc.get_peer_info().await.unwrap();
    assert!(peers.is_array());
    assert!(peers.as_array().unwrap().is_empty());

    let totals = rpc.get_net_totals(&json!([])).await.unwrap();
    assert!(totals.get("totalbytesrecv").is_some());
}

#[tokio::test(flavor = "multi_thread")]
async fn test_ping_and_dos_protection_smoke() {
    let rpc = rpc_with_network();
    assert!(rpc.ping(&json!([])).await.is_ok());
    let dos = rpc.get_dos_protection_info(&json!([])).await.unwrap();
    assert!(dos.is_object());
}

#[tokio::test(flavor = "multi_thread")]
async fn test_ping_rpc_sets_peer_nonce() {
    use blvm_node::network::peer::Peer;
    use blvm_node::network::transport::TransportAddr;

    let addr: SocketAddr = "127.0.0.1:18411".parse().unwrap();
    let network_manager = Arc::new(NetworkManager::new(addr));
    let rpc = NetworkRpc::with_dependencies(network_manager.clone());

    // Add a test peer to the peer manager
    let peer_addr: SocketAddr = "192.168.1.100:8333".parse().unwrap();
    let test_peer = Peer::new_for_testing(peer_addr);
    let transport_addr = TransportAddr::Tcp(peer_addr);

    {
        let mut pm = network_manager.peer_manager().await;
        pm.add_peer(transport_addr.clone(), test_peer).unwrap();
    }

    // Verify peer has no pending ping nonce initially
    {
        let pm = network_manager.peer_manager().await;
        let peer = pm.get_peer(&transport_addr).unwrap();
        assert!(
            peer.pending_ping_nonce().is_none(),
            "Peer should have no pending ping initially"
        );
    }

    // Call ping RPC - this should call ping_all_peers() internally
    let result = rpc.ping(&json!([])).await;
    assert!(result.is_ok(), "ping RPC should succeed");
    assert!(result.unwrap().is_null(), "ping RPC should return null");

    // Verify peer now has a pending ping nonce
    {
        let pm = network_manager.peer_manager().await;
        let peer = pm.get_peer(&transport_addr).unwrap();
        assert!(
            peer.pending_ping_nonce().is_some(),
            "Peer should have pending ping nonce after ping RPC"
        );
    }
}

#[tokio::test]
async fn test_ping_rpc_without_network_manager_returns_null() {
    // When network_manager is None, ping should gracefully return null (no-op)
    let rpc = NetworkRpc::new();
    let result = rpc.ping(&json!([])).await;
    assert!(
        result.is_ok(),
        "ping RPC should succeed without network manager"
    );
    assert!(
        result.unwrap().is_null(),
        "ping RPC should return null without network manager"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn test_list_banned_and_clear_banned() {
    let rpc = rpc_with_network();
    let banned = rpc.list_banned(&json!([])).await.unwrap();
    assert!(banned.is_array());
    assert!(rpc.clear_banned(&json!([])).await.is_ok());
}

#[tokio::test]
async fn test_network_rpc_without_manager_degrades() {
    let rpc = NetworkRpc::new();
    let info = rpc.get_network_info().await.unwrap();
    assert!(info.get("connections").is_some());
}

#[tokio::test(flavor = "multi_thread")]
async fn test_set_ban_and_getnodeaddresses() {
    let rpc = rpc_with_network();
    rpc.set_ban(&json!(["127.0.0.1:8333", "add", 3600]))
        .await
        .unwrap();
    let banned = rpc.list_banned(&json!([])).await.unwrap();
    assert!(banned.as_array().unwrap().len() >= 1);
    let addrs = rpc.getnodeaddresses(&json!([1])).await.unwrap();
    assert!(addrs.is_array());
}

#[tokio::test(flavor = "multi_thread")]
async fn test_addnode_and_disconnect_smoke() {
    use blvm_node::network::peer::Peer;
    use blvm_node::network::transport::TransportAddr;

    // addnode stores the address even when the dial is refused. Port 8333 is a
    // live mainnet listener on some hosts, so this uses a closed local port.
    let listen: SocketAddr = "127.0.0.1:18412".parse().unwrap();
    let network = Arc::new(NetworkManager::new(listen));
    let rpc = NetworkRpc::with_dependencies(network.clone());
    let added = "127.0.0.1:18413";
    rpc.add_node(&json!([added, "add"])).await.unwrap();
    let err = rpc
        .disconnect_node(&json!([added]))
        .await
        .expect_err("refused dial is not a connected peer");
    assert!(err.message.contains("is not connected"), "{}", err.message);

    let peer_addr: SocketAddr = "192.0.2.1:18333".parse().unwrap();
    {
        let mut peers = network.peer_manager().await;
        peers
            .add_peer(
                TransportAddr::Tcp(peer_addr),
                Peer::new_for_testing(peer_addr),
            )
            .unwrap();
    }
    rpc.disconnect_node(&json!([peer_addr.to_string()]))
        .await
        .unwrap();
    let err = rpc
        .disconnect_node(&json!([peer_addr.to_string()]))
        .await
        .expect_err("removed peer is not connected");
    assert!(err.message.contains("is not connected"), "{}", err.message);
}

#[tokio::test]
async fn test_addnode_invalid_address_errors() {
    let rpc = rpc_with_network();
    assert!(
        rpc.add_node(&json!(["not-an-address", "add"]))
            .await
            .is_err()
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn test_getaddednodeinfo_reports_peer_connection_state() {
    let rpc = rpc_with_network();
    let added = "127.0.0.1:18414";
    rpc.add_node(&json!([added, "add"])).await.unwrap();
    let result = rpc.getaddednodeinfo(&json!([added])).await.unwrap();
    let entry = &result.as_array().unwrap()[0];
    assert_eq!(entry.get("addednode").and_then(|v| v.as_str()), Some(added));
    let connected = entry
        .get("connected")
        .and_then(|v| v.as_bool())
        .expect("connected");
    let addr_entry = &entry.get("addresses").unwrap().as_array().unwrap()[0];
    assert_eq!(
        addr_entry.get("connected").and_then(|v| v.as_bool()),
        Some(connected)
    );
}
