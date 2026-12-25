//! Faz 6 WP-1: `wss://` bridge + `https://` GET against a TLS server whose certificate is signed by
//! a self-signed CA trusted only through `NEXUSCAN_CA_FILE`. Own test binary because the env var is
//! process-global and read once.

use std::sync::Arc;
use std::time::Duration;

use nexus_cli::{
    http_get_plain, parse_cli_args, run_agent_until_signal, CliCommand, EffectiveAgentConfig,
    RunnerError, CA_FILE_ENV,
};
use rcgen::{BasicConstraints, CertificateParams, IsCa, Issuer, KeyPair};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio_rustls::rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use tokio_rustls::rustls::ServerConfig;
use tokio_rustls::TlsAcceptor;

/// Returns `(server TLS config, CA PEM)` for a `localhost` leaf signed by a fresh test CA.
fn self_signed_ca_server() -> (Arc<ServerConfig>, String) {
    let ca_key = KeyPair::generate().unwrap();
    let mut ca_params = CertificateParams::new(Vec::<String>::new()).unwrap();
    ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    let ca_cert = ca_params.self_signed(&ca_key).unwrap();
    let issuer = Issuer::new(ca_params, ca_key);

    let leaf_key = KeyPair::generate().unwrap();
    let leaf = CertificateParams::new(vec!["localhost".to_string()])
        .unwrap()
        .signed_by(&leaf_key, &issuer)
        .unwrap();

    let config = ServerConfig::builder_with_provider(Arc::new(
        tokio_rustls::rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .unwrap()
    .with_no_client_auth()
    .with_single_cert(
        vec![CertificateDer::from(leaf.der().to_vec())],
        PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(leaf_key.serialize_der())),
    )
    .unwrap();
    (Arc::new(config), ca_cert.pem())
}

/// Reads one masked client frame; returns `(opcode, payload)`.
async fn read_client_frame<S: AsyncReadExt + Unpin>(s: &mut S) -> (u8, Vec<u8>) {
    let mut hdr = [0u8; 2];
    s.read_exact(&mut hdr).await.unwrap();
    let len = match hdr[1] & 0x7F {
        126 => usize::from(s.read_u16().await.unwrap()),
        127 => s.read_u64().await.unwrap() as usize,
        n => usize::from(n),
    };
    let mut mask = [0u8; 4];
    s.read_exact(&mut mask).await.unwrap();
    let mut payload = vec![0u8; len];
    s.read_exact(&mut payload).await.unwrap();
    for (i, b) in payload.iter_mut().enumerate() {
        *b ^= mask[i & 3];
    }
    (hdr[0] & 0x0F, payload)
}

#[tokio::test]
async fn wss_and_https_connect_through_self_signed_ca() {
    let (server_cfg, ca_pem) = self_signed_ca_server();
    let ca_path = std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join("nexuscan-test-ca.pem");
    std::fs::write(&ca_path, ca_pem).unwrap();
    // Single-threaded runtime, single test in this binary: no concurrent env readers.
    std::env::set_var(CA_FILE_ENV, &ca_path);

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let acceptor = TlsAcceptor::from(server_cfg);

    let server = tokio::spawn(async move {
        let mut saw_pong = false;
        // 1st connection: https GET, 2nd connection: wss bridge.
        for _ in 0..2 {
            let (tcp, _) = listener.accept().await.unwrap();
            let mut tls = acceptor.accept(tcp).await.unwrap();
            let mut req = Vec::new();
            while !req.windows(4).any(|w| w == b"\r\n\r\n") {
                let mut b = [0u8; 512];
                let n = tls.read(&mut b).await.unwrap();
                assert!(n > 0, "EOF in request headers");
                req.extend_from_slice(&b[..n]);
            }
            let req = String::from_utf8_lossy(&req).into_owned();
            if req.starts_with("GET /health ") {
                tls.write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
                )
                .await
                .unwrap();
                tls.shutdown().await.unwrap();
                continue;
            }
            assert!(req.starts_with("GET /api/bridge/ws"), "{req}");
            assert!(
                req.contains("Authorization: Bearer nxc_tok_tls_probe"),
                "{req}"
            );
            tls.write_all(
                b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\r\n",
            )
            .await
            .unwrap();
            let ping = br#"{"type":"PING","timestampMs":1}"#;
            tls.write_all(&[0x81, ping.len() as u8]).await.unwrap();
            tls.write_all(ping).await.unwrap();
            while !saw_pong {
                let (opcode, payload) = read_client_frame(&mut tls).await;
                saw_pong = opcode == 0x01 && String::from_utf8_lossy(&payload).contains("\"PONG\"");
            }
            let mut close = vec![0x88, 2 + 20];
            close.extend_from_slice(&4003u16.to_be_bytes());
            close.extend_from_slice(b"DEVICE_TOKEN_REVOKED");
            tls.write_all(&close).await.unwrap();
            // Read until the client closes: dropping a socket with unread data resets it, and on
            // Windows the reset discards the close frame the client has not read yet.
            let _ = tokio::time::timeout(Duration::from_secs(3), async {
                let mut sink = [0u8; 4096];
                while matches!(tls.read(&mut sink).await, Ok(n) if n > 0) {}
            })
            .await;
        }
        saw_pong
    });

    let (code, body) = http_get_plain(&format!("https://localhost:{port}/health"))
        .await
        .expect("https GET via self-signed CA");
    assert_eq!((code, body.as_slice()), (200, b"ok".as_slice()));

    let cloud_url = format!("https://localhost:{port}");
    let CliCommand::AgentRun(cli_args) = parse_cli_args([
        "agent",
        "run",
        "--cloud",
        &cloud_url,
        "--token",
        "nxc_tok_tls_probe",
        "--project",
        "proj-tls",
        "--iface",
        "mock0",
        "--no-auto-sync-dbc",
    ])
    .unwrap() else {
        panic!("expected AgentRun");
    };
    let cfg = EffectiveAgentConfig::from_cli_and_optional_file(&cli_args).unwrap();
    let run_res = tokio::time::timeout(Duration::from_secs(5), run_agent_until_signal(cfg))
        .await
        .expect("agent must stop after 4003 over wss");
    assert!(
        matches!(run_res, Err(RunnerError::TokenRevoked4003)),
        "{run_res:?}"
    );
    assert!(server.await.unwrap(), "agent never answered PING over wss");
}
