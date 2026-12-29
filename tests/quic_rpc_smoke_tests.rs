#![cfg(feature = "quinn")]

use blvm_node::rpc::RpcManager;
use blvm_node::rpc::auth::RpcAuthManager;
use blvm_node::rpc::quinn_server::QuinnRpcServer;
use blvm_node::rpc::server::RpcServer;
use bytes::Buf;
use futures::future::poll_fn;
use http::Request;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{DigitallySignedStruct, Error, SignatureScheme};
use std::net::SocketAddr;
use std::sync::Arc;

#[derive(Debug)]
struct SkipServerCert;

impl ServerCertVerifier for SkipServerCert {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, Error> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        Ok(HandshakeSignatureValid::assertion())
    }

    fn verify_tls13_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        Ok(HandshakeSignatureValid::assertion())
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        vec![
            SignatureScheme::RSA_PKCS1_SHA256,
            SignatureScheme::ECDSA_NISTP256_SHA256,
            SignatureScheme::RSA_PSS_SHA256,
            SignatureScheme::ED25519,
        ]
    }
}

async fn h3_json_rpc(
    quinn_addr: SocketAddr,
    body: &str,
) -> Result<(http::StatusCode, String), Box<dyn std::error::Error + Send + Sync>> {
    h3_json_rpc_as(quinn_addr, body, None).await
}

async fn h3_json_rpc_as(
    quinn_addr: SocketAddr,
    body: &str,
    bearer: Option<&str>,
) -> Result<(http::StatusCode, String), Box<dyn std::error::Error + Send + Sync>> {
    let mut tls = rustls::ClientConfig::builder()
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(SkipServerCert))
        .with_no_client_auth();
    tls.alpn_protocols = vec![b"h3".to_vec()];

    let client_cfg = quinn::crypto::rustls::QuicClientConfig::try_from(tls)?;
    let mut endpoint = quinn::Endpoint::client("0.0.0.0:0".parse()?)?;
    endpoint.set_default_client_config(quinn::ClientConfig::new(Arc::new(client_cfg)));

    let connecting = endpoint.connect(quinn_addr, "localhost")?;
    let conn = connecting.await?;

    let h3 = h3_quinn::Connection::new(conn);
    let (mut conn_driver, mut send_req) = h3::client::builder().build(h3).await?;

    let driver = tokio::spawn(async move {
        let _ = poll_fn(|cx| conn_driver.poll_close(cx)).await;
    });

    let mut req = Request::post("https://localhost/").header("content-type", "application/json");
    if let Some(token) = bearer {
        req = req.header("authorization", format!("Bearer {token}"));
    }
    let req = req.body(())?;

    let mut stream = send_req.send_request(req).await?;
    // A server that refuses the credentials may answer without reading the body.
    let sent = stream
        .send_data(bytes::Bytes::copy_from_slice(body.as_bytes()))
        .await;
    let finished = stream.finish().await;
    if bearer.is_none() {
        sent?;
        finished?;
    }

    let resp = stream.recv_response().await?;
    let status = resp.status();

    let mut out = Vec::new();
    while let Some(mut chunk) = stream.recv_data().await? {
        while chunk.has_remaining() {
            let n = chunk.remaining();
            out.extend_from_slice(chunk.chunk());
            chunk.advance(n);
        }
    }

    drop(send_req);
    driver.abort();

    Ok((status, String::from_utf8(out)?))
}

#[tokio::test]
#[ignore]
async fn quic_rpc_rate_limit_rejection() {
    let quinn_addr: SocketAddr = "127.0.0.1:18333".parse().unwrap();
    let placeholder: SocketAddr = "127.0.0.1:0".parse().unwrap();
    let auth_manager = Arc::new(RpcAuthManager::with_rate_limits(false, 2, 0)); // no refill: 429 is timing-independent
    let rpc = Arc::new(RpcServer::with_auth(placeholder, auth_manager));
    let server = QuinnRpcServer::new(quinn_addr, rpc);

    let _server_handle = tokio::spawn(async move {
        let _ = server.start().await;
    });

    tokio::time::sleep(std::time::Duration::from_millis(500)).await;

    let request = r#"{"jsonrpc":"2.0","method":"ping","params":[],"id":1}"#;

    for i in 0..2 {
        let (status, body) = h3_json_rpc(quinn_addr, request).await.expect("h3");
        assert!(status.is_success(), "status {:?}", status);
        let v: serde_json::Value = serde_json::from_str(&body).expect("json");
        assert!(
            v.get("result").is_some(),
            "Request {} should succeed",
            i + 1
        );
    }

    let (status, body) = h3_json_rpc(quinn_addr, request).await.expect("h3");
    assert_eq!(status.as_u16(), 429, "expected 429 Too Many Requests");
    let v: serde_json::Value = serde_json::from_str(&body).expect("json");
    assert!(v["error"].is_object());
    assert_eq!(v["error"]["code"], 429);
}

#[tokio::test]
#[ignore]
async fn quic_rpc_ping_smoke() {
    let quinn_addr: SocketAddr = "127.0.0.1:18332".parse().unwrap();
    let placeholder: SocketAddr = "127.0.0.1:0".parse().unwrap();
    let rpc = Arc::new(RpcServer::new(placeholder));
    let server = QuinnRpcServer::new(quinn_addr, Arc::clone(&rpc));

    let _server_handle = tokio::spawn(async move {
        let _ = server.start().await;
    });

    tokio::time::sleep(std::time::Duration::from_millis(400)).await;

    let request = r#"{"jsonrpc":"2.0","method":"ping","params":[],"id":1}"#;
    let (status, response_str) = h3_json_rpc(quinn_addr, request).await.expect("h3");

    assert!(status.is_success(), "HTTP status {:?}", status);
    let v: serde_json::Value = serde_json::from_str(&response_str).expect("json");

    assert_eq!(v["jsonrpc"], "2.0");
    assert_eq!(v["id"], 1);
    assert!(v.get("result").is_some());
}

#[tokio::test]
async fn quic_public_bind_without_auth_fails_startup() {
    let mut rpc = RpcManager::new("127.0.0.1:0".parse().unwrap());
    rpc.enable_quinn("0.0.0.0:0".parse().unwrap());
    let err = rpc.start().await.unwrap_err().to_string();
    assert!(err.contains("QUIC"), "{err}");
    assert!(err.contains("without authentication"), "{err}");
}

#[tokio::test]
async fn quic_unauthenticated_request_is_rejected_before_the_body() {
    let quinn_addr: SocketAddr = "127.0.0.1:18335".parse().unwrap();
    let placeholder: SocketAddr = "127.0.0.1:0".parse().unwrap();
    let auth_manager = Arc::new(RpcAuthManager::new(true));
    let rpc = Arc::new(RpcServer::with_auth(placeholder, auth_manager));
    let server = QuinnRpcServer::new(quinn_addr, rpc);

    let _server_handle = tokio::spawn(async move {
        let _ = server.start().await;
    });
    tokio::time::sleep(std::time::Duration::from_millis(400)).await;

    let mut tls = rustls::ClientConfig::builder()
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(SkipServerCert))
        .with_no_client_auth();
    tls.alpn_protocols = vec![b"h3".to_vec()];
    let client_cfg = quinn::crypto::rustls::QuicClientConfig::try_from(tls).unwrap();
    let mut endpoint = quinn::Endpoint::client("0.0.0.0:0".parse().unwrap()).unwrap();
    endpoint.set_default_client_config(quinn::ClientConfig::new(Arc::new(client_cfg)));
    let conn = endpoint
        .connect(quinn_addr, "localhost")
        .unwrap()
        .await
        .unwrap();
    let h3 = h3_quinn::Connection::new(conn);
    let (mut conn_driver, mut send_req) = h3::client::builder().build(h3).await.unwrap();
    let driver = tokio::spawn(async move {
        let _ = poll_fn(|cx| conn_driver.poll_close(cx)).await;
    });
    let req = Request::post("https://localhost/")
        .header("content-type", "application/json")
        .body(())
        .unwrap();
    let mut stream: h3::client::RequestStream<_, bytes::Bytes> =
        send_req.send_request(req).await.unwrap();
    let resp = tokio::time::timeout(std::time::Duration::from_secs(2), stream.recv_response())
        .await
        .expect("401 must arrive before the body is sent")
        .unwrap();
    assert_eq!(resp.status().as_u16(), 401);
    drop(send_req);
    driver.abort();
}

#[tokio::test]
async fn quic_bad_token_counts_as_one_failure_when_auth_is_optional() {
    let quinn_addr: SocketAddr = "127.0.0.1:18336".parse().unwrap();
    let placeholder: SocketAddr = "127.0.0.1:0".parse().unwrap();
    let token = "goodtoken1234567890";

    let mut headers = http::HeaderMap::new();
    headers.insert("authorization", "Bearer bad".parse().unwrap());
    let reference = RpcAuthManager::new(false);
    reference.add_token(token.into()).await.unwrap();
    let mut allowed = 0;
    while reference
        .authenticate_request(&headers, quinn_addr)
        .await
        .error
        .as_deref()
        == Some("Invalid authentication token")
    {
        allowed += 1;
        assert!(allowed < 100, "failures never lock out");
    }
    assert!(allowed > 0);

    let auth_manager = Arc::new(RpcAuthManager::new(false));
    auth_manager.add_token(token.into()).await.unwrap();
    let rpc = Arc::new(RpcServer::with_auth(placeholder, auth_manager));
    let server = QuinnRpcServer::new(quinn_addr, rpc);
    let server_handle = tokio::spawn(async move {
        let _ = server.start().await;
    });
    tokio::time::sleep(std::time::Duration::from_millis(400)).await;

    let request = r#"{"jsonrpc":"2.0","method":"uptime","params":[],"id":1}"#;
    let (status, body) = h3_json_rpc_as(quinn_addr, request, Some(token))
        .await
        .expect("h3");
    assert!(status.is_success(), "{status}: {body}");
    for attempt in 0..allowed {
        let (status, body) = h3_json_rpc_as(quinn_addr, request, Some("bad"))
            .await
            .expect("h3");
        assert_eq!(status.as_u16(), 401);
        assert!(
            body.contains("Invalid authentication token"),
            "attempt {attempt}: {body}"
        );
    }
    let (_, body) = h3_json_rpc_as(quinn_addr, request, Some("bad"))
        .await
        .expect("h3");
    assert!(body.contains("Too many authentication failures"), "{body}");
    server_handle.abort();
}

#[tokio::test]
async fn quic_dispatch_keeps_the_callers_privileges() {
    let placeholder: SocketAddr = "127.0.0.1:0".parse().unwrap();
    let read = r#"{"jsonrpc":"2.0","method":"uptime","params":[],"id":1}"#;
    let admin = r#"{"jsonrpc":"2.0","method":"getblocktemplate","params":[],"id":1}"#;
    let batch = format!("[{read},{admin}]");

    for (required, port) in [(true, 18337), (false, 18338)] {
        let quinn_addr: SocketAddr = format!("127.0.0.1:{port}").parse().unwrap();
        let auth = Arc::new(RpcAuthManager::new(required));
        auth.add_token("reader".into()).await.unwrap();
        auth.add_admin_token("owner".into()).await.unwrap();
        let rpc = Arc::new(RpcServer::with_auth(placeholder, auth));
        let server = QuinnRpcServer::new(quinn_addr, rpc);
        let server_handle = tokio::spawn(async move {
            let _ = server.start().await;
        });
        tokio::time::sleep(std::time::Duration::from_millis(400)).await;

        let mut cases = vec![(Some("owner"), 200, 200), (Some("reader"), 200, 403)];
        if !required {
            cases.push((None, 200, 403));
        }
        for (bearer, read_status, admin_status) in cases {
            for (body, expected) in [
                (read, read_status),
                (admin, admin_status),
                (batch.as_str(), admin_status),
            ] {
                let (status, reply) = h3_json_rpc_as(quinn_addr, body, bearer).await.expect("h3");
                assert_eq!(
                    status.as_u16(),
                    expected,
                    "{bearer:?} required={required} {body}: {reply}"
                );
            }
        }
        server_handle.abort();
    }
}
