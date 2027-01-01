//! TCP transport implementation
//!
//! Provides TCP-based transport for Bitcoin P2P protocol compatibility.

use crate::network::transport::{
    Transport, TransportAddr, TransportConnection, TransportListener, TransportType,
};
use anyhow::Result;
use std::net::SocketAddr;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener as TokioTcpListener, TcpStream};
use tracing::{debug, error, info};

/// TCP transport implementation
///
/// Implements the Transport trait for traditional TCP connections,
/// providing Bitcoin P2P protocol compatibility.
#[derive(Debug, Clone)]
pub struct TcpTransport {
    max_message_length: usize,
}

impl TcpTransport {
    pub fn new() -> Self {
        Self {
            max_message_length: crate::network::protocol::MAX_PROTOCOL_MESSAGE_LENGTH,
        }
    }

    /// Create with configurable max message length (for constrained networks).
    pub fn with_max_message_length(max_message_length: usize) -> Self {
        Self {
            max_message_length: crate::network::protocol::clamp_protocol_message_length(
                max_message_length,
            ),
        }
    }
}

impl Default for TcpTransport {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait::async_trait]
impl Transport for TcpTransport {
    type Connection = TcpConnection;
    type Listener = TcpListener;

    fn transport_type(&self) -> TransportType {
        TransportType::Tcp
    }

    async fn listen(&self, addr: SocketAddr) -> Result<Self::Listener> {
        let listener = TokioTcpListener::bind(addr).await.map_err(|e| {
            if e.kind() == std::io::ErrorKind::AddrInUse {
                anyhow::anyhow!(
                    "P2P listen address {addr} already in use — is Bitcoin Core (or another node) on port {}? Stop it or change listen_addr in config.",
                    addr.port()
                )
            } else {
                anyhow::anyhow!("Failed to bind P2P listener on {addr}: {e}")
            }
        })?;
        Ok(TcpListener {
            listener,
            max_message_length: self.max_message_length,
        })
    }

    async fn connect(&self, addr: TransportAddr) -> Result<Self::Connection> {
        #[allow(irrefutable_let_patterns)]
        let TransportAddr::Tcp(socket_addr) = addr else {
            return Err(anyhow::anyhow!(
                "TCP transport can only connect to TCP addresses"
            ));
        };

        let stream = TcpStream::connect(socket_addr).await?;
        let peer_addr = stream.peer_addr()?;

        Ok(TcpConnection::new(
            stream,
            TransportAddr::Tcp(peer_addr),
            self.max_message_length,
        ))
    }
}

impl TcpTransport {
    /// Connect and return raw TcpStream (for use with Peer::from_tcp_stream_split)
    ///
    /// Includes connection timeout to prevent blocking on unresponsive peers.
    /// Default 10 seconds when `timeout_secs` is None.
    pub async fn connect_stream(&self, addr: SocketAddr) -> Result<TcpStream> {
        self.connect_stream_with_timeout(addr, 10).await
    }

    /// Connect with configurable timeout.
    pub async fn connect_stream_with_timeout(
        &self,
        addr: SocketAddr,
        timeout_secs: u64,
    ) -> Result<TcpStream> {
        use tokio::time::{Duration, timeout};

        info!("Connecting to peer at {} (timeout {}s)", addr, timeout_secs);

        let stream = timeout(Duration::from_secs(timeout_secs), TcpStream::connect(addr))
            .await
            .map_err(|_| anyhow::anyhow!("Connection timeout ({timeout_secs}s) to {addr}"))?
            .map_err(|e| anyhow::anyhow!("Connection failed to {addr}: {e}"))?;

        Ok(stream)
    }
}

/// TCP listener implementation
pub struct TcpListener {
    listener: TokioTcpListener,
    max_message_length: usize,
}

impl TcpListener {
    /// Accept a raw TCP stream (for use with Peer::from_tcp_stream_split)
    pub async fn accept_stream(&mut self) -> Result<(TcpStream, SocketAddr)> {
        match self.listener.accept().await {
            Ok((stream, addr)) => {
                debug!("Accepted TCP connection from {}", addr);
                Ok((stream, addr))
            }
            Err(e) => {
                error!("Failed to accept TCP connection: {}", e);
                Err(anyhow::anyhow!("Failed to accept connection: {e}"))
            }
        }
    }
}

#[async_trait::async_trait]
impl TransportListener for TcpListener {
    type Connection = TcpConnection;

    async fn accept(&mut self) -> Result<(Self::Connection, TransportAddr)> {
        match self.listener.accept().await {
            Ok((stream, addr)) => {
                debug!("Accepted TCP connection from {}", addr);
                let peer_addr = stream.peer_addr()?;
                Ok((
                    TcpConnection::new(
                        stream,
                        TransportAddr::Tcp(peer_addr),
                        self.max_message_length,
                    ),
                    TransportAddr::Tcp(addr),
                ))
            }
            Err(e) => {
                error!("Failed to accept TCP connection: {}", e);
                Err(anyhow::anyhow!("Failed to accept connection: {e}"))
            }
        }
    }

    fn local_addr(&self) -> Result<SocketAddr> {
        self.listener
            .local_addr()
            .map_err(|e| anyhow::anyhow!("Failed to get local addr: {e}"))
    }
}

/// TCP connection implementation with split read/write halves
/// to allow concurrent read and write operations without deadlock.
/// Uses interior mutability (Mutex) for each half so that external
/// code can share the TcpConnection without deadlocks.
pub struct TcpConnection {
    pub(crate) reader: std::sync::Arc<tokio::sync::Mutex<tokio::io::ReadHalf<TcpStream>>>,
    pub(crate) writer: std::sync::Arc<tokio::sync::Mutex<tokio::io::WriteHalf<TcpStream>>>,
    pub(crate) peer_addr: TransportAddr,
    pub(crate) connected: std::sync::Arc<std::sync::atomic::AtomicBool>,
    max_message_length: usize,
}

impl TcpConnection {
    /// Create a new TCP connection from a stream
    pub fn new(stream: TcpStream, peer_addr: TransportAddr, max_message_length: usize) -> Self {
        let max_message_length =
            crate::network::protocol::clamp_protocol_message_length(max_message_length);
        let (reader, writer) = tokio::io::split(stream);
        Self {
            reader: std::sync::Arc::new(tokio::sync::Mutex::new(reader)),
            writer: std::sync::Arc::new(tokio::sync::Mutex::new(writer)),
            peer_addr,
            connected: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true)),
            max_message_length,
        }
    }
}

#[async_trait::async_trait]
impl TransportConnection for TcpConnection {
    async fn send(&mut self, data: &[u8]) -> Result<()> {
        use std::sync::atomic::Ordering;
        use tokio::io::AsyncWriteExt;

        if !self.connected.load(Ordering::Relaxed) {
            return Err(anyhow::anyhow!("Connection closed"));
        }

        // Lock writer half (doesn't block reader)
        let mut writer = self.writer.lock().await;

        // Send data directly - it's already in Bitcoin wire format
        // (magic + command + length + checksum + payload)
        writer.write_all(data).await?;
        writer.flush().await?;

        Ok(())
    }

    async fn recv(&mut self) -> Result<Vec<u8>> {
        use std::sync::atomic::Ordering;
        use tokio::io::AsyncReadExt;

        if !self.connected.load(Ordering::Relaxed) {
            return Ok(Vec::new()); // Graceful close
        }

        // Lock reader half (doesn't block writer)
        let mut reader = self.reader.lock().await;

        // Bitcoin wire format:
        // - Magic (4 bytes)
        // - Command (12 bytes)
        // - Payload length (4 bytes, little-endian)
        // - Checksum (4 bytes)
        // - Payload (variable)
        // Header total: 24 bytes

        // Read header (24 bytes). Idle peers may wait here between messages, so
        // the 60s stall timeout applies only after a payload length is known.
        let mut header = [0u8; 24];
        match reader.read_exact(&mut header).await {
            Ok(_) => {}
            Err(e) => {
                if e.kind() == std::io::ErrorKind::UnexpectedEof {
                    self.connected.store(false, Ordering::Relaxed);
                    return Ok(Vec::new()); // Graceful close
                }
                return Err(anyhow::anyhow!("Failed to read header: {e}"));
            }
        }

        if !crate::network::protocol::wire_header_magic_ok(&header) {
            return Err(anyhow::anyhow!("Invalid magic number"));
        }

        // Extract payload length from bytes 16-19 (little-endian)
        let payload_len =
            u32::from_le_bytes([header[16], header[17], header[18], header[19]]) as usize;

        if payload_len == 0 {
            if !crate::network::protocol::wire_checksum_ok(&header, &[]) {
                return Err(anyhow::anyhow!("Invalid checksum"));
            }
            if !crate::network::peer::reserve_transport_frame(header.len(), false).await {
                return Err(anyhow::anyhow!("receive queue is full"));
            }
            let mut budget = crate::network::peer::RxBudgetGuard::new(header.len());
            budget.disarm();
            return Ok(header.to_vec());
        }

        // Validate message size before allocation (DoS protection)
        let max_payload = self.max_message_length.saturating_sub(24);
        if payload_len > max_payload {
            return Err(anyhow::anyhow!(
                "Message payload too large: {payload_len} bytes (max: {max_payload} bytes)"
            ));
        }

        let frame_len = 24 + payload_len;
        let is_block = crate::network::parse_offload::is_block_frame(&header);
        if !crate::network::peer::reserve_transport_frame(frame_len, is_block).await {
            return Err(anyhow::anyhow!("receive queue is full"));
        }
        let mut budget = crate::network::peer::RxBudgetGuard::new(frame_len);

        // Read payload
        let mut payload = vec![0u8; payload_len];
        let read = tokio::time::timeout(
            crate::network::peer::FRAME_READ_TIMEOUT,
            reader.read_exact(&mut payload),
        )
        .await;
        if !matches!(read, Ok(Ok(_))) {
            return Err(anyhow::anyhow!("payload read timed out or failed"));
        }

        if !crate::network::protocol::wire_checksum_ok(&header, &payload) {
            return Err(anyhow::anyhow!("Invalid checksum"));
        }

        let mut message = header.to_vec();
        message.extend_from_slice(&payload);

        budget.disarm();
        Ok(message)
    }

    fn peer_addr(&self) -> TransportAddr {
        self.peer_addr.clone()
    }

    fn is_connected(&self) -> bool {
        use std::sync::atomic::Ordering;
        self.connected.load(Ordering::Relaxed)
    }

    async fn close(&mut self) -> Result<()> {
        use std::sync::atomic::Ordering;
        use tokio::io::AsyncWriteExt;

        if self.connected.load(Ordering::Relaxed) {
            // Shutdown the writer half to signal end of connection
            let mut writer = self.writer.lock().await;
            writer.shutdown().await?;
            self.connected.store(false, Ordering::Relaxed);
        }
        Ok(())
    }

    fn try_clone_connection(&self) -> Option<Box<dyn TransportConnection>> {
        Some(Box::new(Self {
            reader: std::sync::Arc::clone(&self.reader),
            writer: std::sync::Arc::clone(&self.writer),
            peer_addr: self.peer_addr.clone(),
            connected: std::sync::Arc::clone(&self.connected),
            max_message_length: self.max_message_length,
        }))
    }

    fn recv_accounts_rx(&self) -> bool {
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_tcp_transport_type() {
        let transport = TcpTransport::new();
        assert_eq!(transport.transport_type(), TransportType::Tcp);
    }

    #[tokio::test]
    async fn test_tcp_transport_listen() {
        let transport = TcpTransport::new();
        let addr: SocketAddr = "127.0.0.1:0".parse().unwrap();

        let listener = transport.listen(addr).await;
        assert!(listener.is_ok());

        if let Ok(listener) = listener {
            let local_addr = listener.local_addr();
            assert!(local_addr.is_ok());
        }
    }

    #[tokio::test]
    async fn test_tcp_transport_connect_invalid_addr() {
        let transport = TcpTransport::new();

        // Try to connect with non-TCP address (if Iroh feature enabled)
        #[cfg(feature = "iroh")]
        {
            let iroh_addr = TransportAddr::Iroh(vec![0u8; 32]);
            let result = transport.connect(iroh_addr).await;
            assert!(result.is_err());
        }
    }

    #[tokio::test]
    #[serial_test::serial(peer_rx)]
    async fn tcp_connection_clone_sends_while_recv_blocks() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let accept = tokio::spawn(async move {
            let (mut server, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 24];
            tokio::io::AsyncReadExt::read_exact(&mut server, &mut buf)
                .await
                .unwrap();
            buf
        });
        let client = tokio::net::TcpStream::connect(addr).await.unwrap();
        let mut read_half = TcpConnection::new(client, TransportAddr::Tcp(addr), 1024 * 1024);
        let mut write_half = read_half.try_clone_connection().expect("tcp clones");

        let recv_task = tokio::spawn(async move { read_half.recv().await });
        tokio::task::yield_now().await;

        let frame = [0xabu8; 24];
        write_half.send(&frame).await.unwrap();
        assert_eq!(accept.await.unwrap(), frame);
        write_half.close().await.unwrap();
        assert!(!write_half.is_connected());
        let _ = recv_task.await;
    }

    async fn wait_for_rx(pred: impl Fn(usize) -> bool, timeout: std::time::Duration) -> usize {
        let start = std::time::Instant::now();
        loop {
            let now = crate::network::parse_offload::peer_rx_bytes();
            if pred(now) {
                return now;
            }
            if start.elapsed() > timeout {
                panic!("peer RX bytes stayed at {now}");
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    }

    #[tokio::test]
    #[serial_test::serial(peer_rx)]
    async fn recv_reserves_rx_budget_before_returning_the_frame() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let frame = crate::network::protocol::ProtocolParser::serialize_command_payload(
            "ping",
            &[1, 2, 3, 4, 5, 6, 7, 8],
        )
        .unwrap();
        let frame_for_server = frame.clone();
        tokio::spawn(async move {
            let (mut server, _) = listener.accept().await.unwrap();
            tokio::io::AsyncWriteExt::write_all(&mut server, &frame_for_server)
                .await
                .unwrap();
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        });
        let client = tokio::net::TcpStream::connect(addr).await.unwrap();
        let mut conn = TcpConnection::new(client, TransportAddr::Tcp(addr), 1024 * 1024);
        assert!(conn.recv_accounts_rx());
        let before = crate::network::parse_offload::peer_rx_bytes();
        let got = conn.recv().await.unwrap();
        assert_eq!(got, frame);
        assert_eq!(
            crate::network::parse_offload::peer_rx_bytes(),
            before + frame.len()
        );
        crate::network::peer::release_frame_budget(frame.len());
    }

    #[tokio::test]
    #[serial_test::serial(peer_rx)]
    async fn aborted_payload_read_releases_rx_budget() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let frame =
            crate::network::protocol::ProtocolParser::serialize_command_payload("ping", &[3u8; 16])
                .unwrap();
        let header = frame[..24].to_vec();
        tokio::spawn(async move {
            let (mut server, _) = listener.accept().await.unwrap();
            tokio::io::AsyncWriteExt::write_all(&mut server, &header)
                .await
                .unwrap();
            tokio::time::sleep(std::time::Duration::from_secs(5)).await;
        });
        let client = tokio::net::TcpStream::connect(addr).await.unwrap();
        let mut conn = TcpConnection::new(client, TransportAddr::Tcp(addr), 1024 * 1024);
        let before = crate::network::parse_offload::peer_rx_bytes();
        let read = tokio::spawn(async move { conn.recv().await });
        wait_for_rx(
            |now| now >= before + frame.len(),
            std::time::Duration::from_secs(2),
        )
        .await;
        read.abort();
        let _ = read.await;
        wait_for_rx(|now| now <= before, std::time::Duration::from_secs(2)).await;
        assert_eq!(crate::network::parse_offload::peer_rx_bytes(), before);
    }
}
