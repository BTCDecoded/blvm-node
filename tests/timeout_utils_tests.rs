//! Tests for timeout utilities

use blvm_node::utils::timeout::{
    DEFAULT_NETWORK_TIMEOUT, DEFAULT_RPC_TIMEOUT, DEFAULT_STORAGE_TIMEOUT, with_custom_timeout,
    with_network_timeout, with_rpc_timeout, with_storage_timeout,
};
use std::time::Duration;

#[test]
fn test_default_timeout_constants() {
    assert_eq!(DEFAULT_NETWORK_TIMEOUT, Duration::from_secs(30));
    assert_eq!(DEFAULT_STORAGE_TIMEOUT, Duration::from_secs(10));
    assert_eq!(DEFAULT_RPC_TIMEOUT, Duration::from_secs(60));
}

#[tokio::test]
async fn test_with_custom_timeout_success() {
    let result = with_custom_timeout(async { 42 }, Duration::from_secs(1)).await;

    assert!(result.is_ok());
    assert_eq!(result.unwrap(), 42);
}

#[tokio::test(start_paused = true)]
async fn test_with_custom_timeout_timeout() {
    let task = tokio::spawn(with_custom_timeout(
        std::future::pending::<i32>(),
        Duration::from_millis(100),
    ));
    tokio::task::yield_now().await;
    tokio::time::advance(Duration::from_millis(100)).await;
    assert!(task.await.unwrap().is_err());
}

#[tokio::test]
async fn test_with_network_timeout_success() {
    let result = with_network_timeout(async { 42 }).await;
    assert!(result.is_ok());
    assert_eq!(result.unwrap(), 42);
}

#[tokio::test]
async fn test_with_storage_timeout_success() {
    let result = with_storage_timeout(async { 42 }).await;
    assert!(result.is_ok());
    assert_eq!(result.unwrap(), 42);
}

#[tokio::test]
async fn test_with_rpc_timeout_success() {
    let result = with_rpc_timeout(async { 42 }).await;
    assert!(result.is_ok());
    assert_eq!(result.unwrap(), 42);
}

#[tokio::test(start_paused = true)]
async fn test_with_network_timeout_timeout() {
    let task = tokio::spawn(with_network_timeout(std::future::pending::<i32>()));
    tokio::task::yield_now().await;
    tokio::time::advance(DEFAULT_NETWORK_TIMEOUT).await;
    assert!(task.await.unwrap().is_err());
}

#[tokio::test(start_paused = true)]
async fn test_with_storage_timeout_timeout() {
    let task = tokio::spawn(with_storage_timeout(std::future::pending::<i32>()));
    tokio::task::yield_now().await;
    tokio::time::advance(DEFAULT_STORAGE_TIMEOUT).await;
    assert!(task.await.unwrap().is_err());
}

#[tokio::test]
async fn test_timeout_config_helpers() {
    use blvm_node::config::RequestTimeoutConfig;
    use blvm_node::utils::timeout::{
        handshake_timeout_from_config, rpc_timeout_from_config, storage_timeout_from_config,
    };

    let cfg = RequestTimeoutConfig {
        storage_timeout_seconds: 11,
        rpc_timeout_seconds: 61,
        handshake_timeout_secs: 12,
        ..Default::default()
    };

    assert_eq!(
        storage_timeout_from_config(Some(&cfg)),
        Duration::from_secs(11)
    );
    assert_eq!(rpc_timeout_from_config(Some(&cfg)), Duration::from_secs(61));
    assert_eq!(
        handshake_timeout_from_config(Some(&cfg)),
        Duration::from_secs(12)
    );
}

#[tokio::test(start_paused = true)]
async fn test_with_rpc_timeout_timeout() {
    let task = tokio::spawn(with_rpc_timeout(std::future::pending::<i32>()));
    tokio::task::yield_now().await;
    tokio::time::advance(DEFAULT_RPC_TIMEOUT).await;
    assert!(task.await.unwrap().is_err());
}
