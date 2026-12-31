//! REST body parse, size, and timeout locks.

use crate::rpc::blockchain::BlockchainRpc;
use crate::rpc::mempool::MempoolRpc;
use crate::rpc::mining::MiningRpc;
use crate::rpc::network::NetworkRpc;
use crate::rpc::rawtx::RawTxRpc;
use crate::rpc::rest::RestApiServer;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

async fn start_rest() -> (std::net::SocketAddr, tokio::task::JoinHandle<()>) {
    start_rest_with(MempoolRpc::new()).await
}

async fn start_rest_with(
    mempool: MempoolRpc,
) -> (std::net::SocketAddr, tokio::task::JoinHandle<()>) {
    let hold = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = hold.local_addr().unwrap();
    drop(hold);
    let server = RestApiServer::new(
        addr,
        Arc::new(BlockchainRpc::new()),
        Arc::new(NetworkRpc::new()),
        Arc::new(mempool),
        Arc::new(MiningRpc::new()),
        Arc::new(RawTxRpc::new()),
    );
    let handle = tokio::spawn(async move {
        let _ = server.start().await;
    });
    tokio::time::sleep(Duration::from_millis(150)).await;
    (addr, handle)
}

async fn read_http_response(stream: &mut TcpStream) -> (u16, String) {
    let mut buf = Vec::new();
    let mut tmp = [0u8; 1024];
    loop {
        let n = tokio::time::timeout(Duration::from_secs(12), stream.read(&mut tmp))
            .await
            .expect("REST response timed out")
            .unwrap();
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&tmp[..n]);
        if buf.windows(4).any(|w| w == b"\r\n\r\n") {
            break;
        }
    }
    let text = String::from_utf8_lossy(&buf);
    let status = text
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    (status, text.into_owned())
}

#[tokio::test]
async fn relatives_of_an_unknown_mempool_transaction_return_404() {
    let dir = tempfile::TempDir::new().unwrap();
    let rpc = MempoolRpc::with_dependencies(
        Arc::new(crate::node::mempool::MempoolManager::new()),
        Arc::new(crate::storage::Storage::new(dir.path()).unwrap()),
    );
    let (addr, handle) = start_rest_with(rpc).await;
    for relatives in ["ancestors", "descendants"] {
        let mut stream = TcpStream::connect(addr).await.unwrap();
        let req = format!(
            "GET /api/v1/mempool/transactions/{}/{relatives} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
            "00".repeat(32)
        );
        stream.write_all(req.as_bytes()).await.unwrap();
        let mut response = String::new();
        tokio::time::timeout(
            Duration::from_secs(12),
            stream.read_to_string(&mut response),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(response.starts_with("HTTP/1.1 404"), "{response}");
        assert!(
            response.contains("Transaction not in mempool"),
            "{response}"
        );
    }
    handle.abort();
}

#[tokio::test]
async fn post_transactions_reaches_submit_instead_of_rejecting_the_path() {
    let (addr, handle) = start_rest().await;
    let mut stream = TcpStream::connect(addr).await.unwrap();
    let req = b"POST /api/v1/transactions HTTP/1.1\r\nHost: localhost\r\nContent-Type: text/plain\r\nContent-Length: 3\r\nConnection: close\r\n\r\nbad";
    stream.write_all(req).await.unwrap();
    let (status, body) = read_http_response(&mut stream).await;
    handle.abort();
    assert_ne!(status, 0, "{body}");
    assert!(
        !body.contains("Invalid transaction endpoint path"),
        "POST /api/v1/transactions must reach submit, got {status}: {body}"
    );
    assert_eq!(status, 400, "{body}");
}

#[tokio::test]
async fn truncated_json_body_returns_400() {
    let (addr, handle) = start_rest().await;
    let mut stream = TcpStream::connect(addr).await.unwrap();
    let req = b"POST /api/v1/chain/verify HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: 2\r\n\r\n{\"";
    stream.write_all(req).await.unwrap();
    let (status, body) = read_http_response(&mut stream).await;
    handle.abort();
    assert_eq!(status, 400, "{body}");
    assert!(body.contains("BAD_REQUEST"), "{body}");
}

#[tokio::test]
async fn stalled_json_body_returns_413_and_releases_the_connection() {
    let (addr, handle) = start_rest().await;
    let mut stream = TcpStream::connect(addr).await.unwrap();
    let req = b"POST /api/v1/chain/verify HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: 20\r\n\r\n{";
    stream.write_all(req).await.unwrap();
    let started = std::time::Instant::now();
    let (status, body) = read_http_response(&mut stream).await;
    assert!(
        started.elapsed() >= Duration::from_secs(9),
        "timeout fired too early: {:?}",
        started.elapsed()
    );
    assert_eq!(status, 413, "{body}");
    assert!(body.contains("PAYLOAD_TOO_LARGE"), "{body}");
    let mut tmp = [0u8; 16];
    let n = tokio::time::timeout(Duration::from_secs(2), stream.read(&mut tmp))
        .await
        .expect("stalled REST connection stayed open after the body timeout")
        .unwrap();
    handle.abort();
    assert_eq!(
        n, 0,
        "stalled REST connection should close after the body timeout"
    );
}
