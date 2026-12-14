//! Tests for Quinn QUIC transport

#[cfg(feature = "quinn")]
mod tests {
    use blvm_node::network::quinn_transport::QuinnTransport;
    use blvm_node::network::transport::{Transport, TransportAddr, TransportListener};
    use std::net::SocketAddr;

    #[tokio::test]
    async fn test_quinn_transport_new() {
        let transport = QuinnTransport::new();
        assert!(transport.is_ok());

        let transport = transport.unwrap();
        assert_eq!(
            transport.transport_type(),
            blvm_node::network::transport::TransportType::Quinn
        );
    }

    #[tokio::test]
    async fn test_quinn_transport_listen() {
        let transport = QuinnTransport::new().unwrap();
        let addr: SocketAddr = "127.0.0.1:0".parse().unwrap();

        let listener = transport.listen(addr).await;
        assert!(listener.is_ok());

        let listener = listener.unwrap();
        let local_addr = listener.local_addr();
        assert!(local_addr.is_ok());
    }

    #[tokio::test]
    async fn test_quinn_transport_connect_invalid_addr() {
        let transport = QuinnTransport::new().unwrap();

        // Try to connect with invalid address type
        let invalid_addr = TransportAddr::Tcp("127.0.0.1:8080".parse().unwrap());
        let result = transport.connect(invalid_addr).await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn test_quinn_transport_listen_and_accept() {
        let transport = QuinnTransport::new().unwrap();
        let addr: SocketAddr = "127.0.0.1:0".parse().unwrap();

        let mut listener = transport.listen(addr).await.unwrap();
        let local_addr = listener.local_addr().unwrap();
        let connect_addr = TransportAddr::Quinn(local_addr);
        let transport_clone = QuinnTransport::new().unwrap();

        // Production builds refuse outbound Quinn TLS until certificate pinning exists.
        #[cfg(feature = "production")]
        {
            let err = transport_clone.connect(connect_addr).await;
            assert!(err.is_err());
            let accepted =
                tokio::time::timeout(std::time::Duration::from_millis(200), listener.accept())
                    .await;
            assert!(accepted.is_err());
        }

        #[cfg(not(feature = "production"))]
        {
            tokio::spawn(async move {
                let _ = transport_clone.connect(connect_addr).await;
            });
            let result =
                tokio::time::timeout(std::time::Duration::from_secs(5), listener.accept()).await;
            let accepted = result.expect("accept within 5s");
            accepted.expect("handshake");
        }
    }
}
