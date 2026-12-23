//! Contract remote-device-v1 §2: web-only agent (no cloud), `/ws/live` Bearer auth, HELLO +
//! 60 Hz `TELEMETRY_SNAPSHOT`, 4-client limit, fail-closed bind rules and the pinned `wss://` path.

use std::net::{SocketAddr, TcpStream};
use std::sync::Arc;
use std::time::Duration;

use nexus_cli::{
    http_get_plain, load_or_create_web_tls, parse_agent_toml_str, parse_cli_args,
    sha256_fingerprint, spawn_agent_runtime, AgentRunArgs, CliCommand, ConfigError,
    EffectiveAgentConfig, MAX_LIVE_CLIENTS,
};
use tokio_rustls::rustls;
use tungstenite::client::IntoClientRequest;
use tungstenite::{HandshakeError, Message};

const TOKEN: &str = "test-web-token-0123456789abcdef0123456789";

fn run_args(argv: &[&str]) -> AgentRunArgs {
    let mut full = vec!["agent", "run"];
    full.extend_from_slice(argv);
    match parse_cli_args(full).expect("parse") {
        CliCommand::AgentRun(a) => a,
        _ => panic!("expected AgentRun"),
    }
}

fn resolve(toml: &str, argv: &[&str]) -> Result<EffectiveAgentConfig, ConfigError> {
    EffectiveAgentConfig::resolve(Some(parse_agent_toml_str(toml).unwrap()), &run_args(argv))
}

#[test]
fn web_bind_rules_and_optional_cloud() {
    // No [cloud] at all: parses, cloud bridge off.
    let eff = resolve(
        "[can]\ninterface = \"mock0\"\n[web]\nenabled = true\nbind = \"127.0.0.1:8080\"\n",
        &[],
    )
    .expect("web-only config");
    assert!(!eff.cloud_enabled());
    assert!(eff.token.is_none());
    assert!(!eff.web_tls, "loopback default is plaintext");

    // Non-loopback bind without token => refuse.
    let err = resolve("[web]\nenabled = true\nbind = \"0.0.0.0:8080\"\n", &[]).unwrap_err();
    assert!(matches!(err, ConfigError::InsecureWebBind(_)), "{err}");

    // Short token => error that never echoes the token.
    let err = resolve(
        "[web]\nenabled = true\nbind = \"0.0.0.0:8080\"\ntoken = \"short-secret\"\n",
        &[],
    )
    .unwrap_err();
    assert!(matches!(err, ConfigError::InvalidWebToken(_)));
    assert!(!err.to_string().contains("short-secret"));

    // Non-loopback + tls=false needs allow_plaintext.
    let toml = format!(
        "[web]\nenabled = true\nbind = \"0.0.0.0:8080\"\ntoken = \"{TOKEN}\"\ntls = false\n"
    );
    assert!(matches!(
        resolve(&toml, &[]).unwrap_err(),
        ConfigError::InsecureWebBind(_)
    ));
    let eff = resolve(&toml, &["--allow-plaintext"]).expect("plaintext allowed");
    assert!(!eff.web_tls);

    // Non-loopback with token: TLS on by default; token never in Debug.
    let eff = resolve("", &["--web", "0.0.0.0:8080", "--web-token", TOKEN]).unwrap();
    assert!(eff.web_tls);
    assert!(!format!("{eff:?}").contains(TOKEN));
    assert!(!format!("{:?}", run_args(&["--web-token", TOKEN])).contains(TOKEN));

    // Neither cloud nor web => nothing to do.
    assert!(matches!(
        resolve("", &["--iface", "mock0"]).unwrap_err(),
        ConfigError::MissingRequiredField { .. }
    ));
}

#[test]
fn ws_bind_resolution_and_security() {
    let web = "[web]\nenabled = true\nbind = \"127.0.0.1:8081\"\n";
    // Absent or equal to bind => one listener.
    assert_eq!(resolve(web, &[]).unwrap().ws_bind, None);
    let same = format!("{web}ws_bind = \"127.0.0.1:8081\"\n");
    assert_eq!(resolve(&same, &[]).unwrap().ws_bind, None);
    // Different => split; CLI overrides TOML.
    let split = format!("{web}ws_bind = \"127.0.0.1:8080\"\n");
    let eff = resolve(&split, &[]).unwrap();
    assert_eq!(eff.ws_bind.as_deref(), Some("127.0.0.1:8080"));
    assert!(!eff.web_tls, "both loopback => plaintext default");
    let eff = resolve(&split, &["--ws-bind", "127.0.0.1:9000"]).unwrap();
    assert_eq!(eff.ws_bind.as_deref(), Some("127.0.0.1:9000"));
    // Non-loopback ws_bind without token => refuse, even with a loopback HMI bind.
    let err = resolve(&format!("{web}ws_bind = \"0.0.0.0:8080\"\n"), &[]).unwrap_err();
    assert!(
        matches!(err, ConfigError::InsecureWebBind(ref m) if m.contains("0.0.0.0:8080")),
        "{err}"
    );
    // ... with token: TLS defaults on; tls=false needs allow_plaintext.
    let eff = resolve(web, &["--ws-bind", "0.0.0.0:8080", "--web-token", TOKEN]).unwrap();
    assert!(eff.web_tls);
    assert!(matches!(
        resolve(
            web,
            &[
                "--ws-bind",
                "0.0.0.0:8080",
                "--web-token",
                TOKEN,
                "--tls=false"
            ]
        )
        .unwrap_err(),
        ConfigError::InsecureWebBind(_)
    ));
}

/// Split listeners: `/ws/live` only on `ws_bind`, browser routes only on `bind`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn split_ws_bind_routes_per_listener() {
    // shortcut: probe-then-release port can race with another process; fine for a local test.
    let ws_port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let ws_bind = format!("127.0.0.1:{ws_port}");
    let handle = spawn_agent_runtime(web_only_mock_cfg("", &["--ws-bind", &ws_bind]))
        .await
        .expect("agent starts");
    let hmi = handle.web_local_addr().unwrap();
    let live: SocketAddr = ws_bind.parse().unwrap();
    assert_ne!(hmi, live);
    let get = |url: String| async move { http_get_plain(&url).await.unwrap().0 };
    assert_eq!(get(format!("http://{hmi}/")).await, 200);
    assert_eq!(get(format!("http://{hmi}/api/health")).await, 200);
    assert_eq!(get(format!("http://{hmi}/api/status")).await, 401);
    assert_eq!(get(format!("http://{live}/")).await, 404);
    assert_eq!(get(format!("http://{live}/api/status")).await, 404);
    assert_eq!(get(format!("http://{live}/api/health")).await, 200);
    tokio::task::spawn_blocking(move || {
        assert_eq!(
            ws_connect(&format!("ws://{hmi}/ws/live"), tcp(hmi), Some(TOKEN)).err(),
            Some(404)
        );
        let mut ws = ws_connect(&format!("ws://{live}/ws/live"), tcp(live), Some(TOKEN))
            .expect("live listener serves /ws/live");
        assert_live_stream(&mut ws);
    })
    .await
    .unwrap();
    handle.shutdown().await;
}

/// Blocking `/ws/live` connect over `stream`; `Err(status)` on HTTP rejection.
fn ws_connect<S: std::io::Read + std::io::Write>(
    url: &str,
    stream: S,
    token: Option<&str>,
) -> Result<tungstenite::WebSocket<S>, u16> {
    let mut req = url.into_client_request().unwrap();
    if let Some(t) = token {
        req.headers_mut()
            .insert("Authorization", format!("Bearer {t}").parse().unwrap());
    }
    match tungstenite::client::client(req, stream) {
        Ok((ws, _)) => Ok(ws),
        Err(HandshakeError::Failure(tungstenite::Error::Http(resp))) => Err(resp.status().as_u16()),
        Err(e) => panic!("ws handshake: {e}"),
    }
}

fn tcp(addr: SocketAddr) -> TcpStream {
    let s = TcpStream::connect(addr).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    s
}

fn read_json<S: std::io::Read + std::io::Write>(
    ws: &mut tungstenite::WebSocket<S>,
) -> serde_json::Value {
    loop {
        match ws.read().expect("ws read") {
            Message::Text(t) => return serde_json::from_str(t.as_str()).unwrap(),
            Message::Ping(_) | Message::Pong(_) => {}
            other => panic!("unexpected frame {other:?}"),
        }
    }
}

/// HELLO first, then a TELEMETRY_SNAPSHOT with `chronoSeqStart`, then PING -> PONG.
fn assert_live_stream<S: std::io::Read + std::io::Write>(ws: &mut tungstenite::WebSocket<S>) {
    let hello = read_json(ws);
    assert_eq!(hello["type"], "HELLO");
    assert_eq!(hello["listenOnly"], false, "agent default is ACK mode");
    assert_eq!(hello["interface"], "mock0");
    let snap = read_json(ws);
    assert_eq!(snap["type"], "TELEMETRY_SNAPSHOT");
    assert!(snap["snapshot"]["chronoSeqStart"].is_u64(), "{snap}");
    let _: nexus_cloud::BridgeTelemetryFrame =
        serde_json::from_value(snap["snapshot"].clone()).expect("BridgeTelemetryFrame");
    ws.send(Message::text(r#"{"type":"PING","timestampMs":42}"#))
        .unwrap();
    loop {
        let m = read_json(ws);
        if m["type"] == "PONG" {
            assert_eq!(m["timestampMs"], 42);
            break;
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn web_only_agent_ws_live_auth_stream_and_client_limit() {
    let cfg = resolve(
        "",
        &[
            "--iface",
            "mock0",
            "--no-fd",
            "--web",
            "127.0.0.1:0",
            "--web-token",
            TOKEN,
        ],
    )
    .unwrap();
    let handle = spawn_agent_runtime(cfg)
        .await
        .expect("web-only agent starts");
    let addr = handle.web_local_addr().unwrap();

    let (code, _) = http_get_plain(&format!("http://{addr}/api/status"))
        .await
        .unwrap();
    assert_eq!(code, 401);
    let (code, _) = http_get_plain(&format!("http://{addr}/api/health"))
        .await
        .unwrap();
    assert_eq!(code, 200);

    tokio::task::spawn_blocking(move || {
        let url = format!("ws://{addr}/ws/live");
        assert_eq!(ws_connect(&url, tcp(addr), None).err(), Some(401));
        assert_eq!(
            ws_connect(&url, tcp(addr), Some("x".repeat(40).as_str())).err(),
            Some(401)
        );

        let mut clients: Vec<_> = (0..MAX_LIVE_CLIENTS)
            .map(|_| ws_connect(&url, tcp(addr), Some(TOKEN)).expect("client within limit"))
            .collect();
        assert_eq!(ws_connect(&url, tcp(addr), Some(TOKEN)).err(), Some(503));
        assert_live_stream(&mut clients[0]);

        // Closing one frees a slot.
        let mut first = clients.remove(0);
        first.close(None).unwrap();
        while first.read().is_ok() {}
        std::thread::sleep(Duration::from_millis(200));
        ws_connect(&url, tcp(addr), Some(TOKEN)).expect("slot released");
    })
    .await
    .unwrap();

    let _ = handle.shutdown().await;
}

/// `listen_only = false` (ACK mode): HELLO, bus health and `/api/status` report the real value,
/// `tx_armed` stays false.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn ack_mode_agent_reports_listen_only_false_and_never_arms_tx() {
    let cfg = resolve(
        "[can]\nlisten_only = false\n",
        &[
            "--iface",
            "mock0",
            "--no-fd",
            "--web",
            "127.0.0.1:0",
            "--web-token",
            TOKEN,
        ],
    )
    .unwrap();
    assert!(!cfg.listen_only);
    let handle = spawn_agent_runtime(cfg)
        .await
        .expect("ACK-mode agent starts");
    let addr = handle.web_local_addr().unwrap();

    tokio::task::spawn_blocking(move || {
        let mut ws = ws_connect(&format!("ws://{addr}/ws/live"), tcp(addr), Some(TOKEN)).unwrap();
        let hello = read_json(&mut ws);
        assert_eq!(hello["type"], "HELLO");
        assert_eq!(hello["listenOnly"], false);
        let snap = read_json(&mut ws);
        let bus = &snap["snapshot"]["buses"][0];
        assert_eq!(bus["listenOnly"], false, "{snap}");
        assert_eq!(bus["txArmed"], false, "{snap}");
    })
    .await
    .unwrap();

    let status = handle.shutdown().await;
    assert!(!status.listen_only);
    assert!(!status.tx_armed);
}

fn web_only_mock_cfg(toml: &str, extra: &[&str]) -> EffectiveAgentConfig {
    let mut argv = vec![
        "--iface",
        "mock0",
        "--no-fd",
        "--web",
        "127.0.0.1:0",
        "--web-token",
        TOKEN,
    ];
    argv.extend_from_slice(extra);
    resolve(toml, &argv).unwrap()
}

/// Sends `SET_BUS_MODE` and returns the `BUS_MODE` reply (skipping interleaved snapshots).
fn set_bus_mode<S: std::io::Read + std::io::Write>(
    ws: &mut tungstenite::WebSocket<S>,
    listen_only: bool,
) -> serde_json::Value {
    ws.send(Message::text(format!(
        r#"{{"type":"SET_BUS_MODE","listenOnly":{listen_only}}}"#
    )))
    .unwrap();
    loop {
        let m = read_json(ws);
        if m["type"] == "BUS_MODE" {
            return m;
        }
    }
}

/// Next snapshot's `buses[0]` and `totalFramesRx`.
fn next_bus<S: std::io::Read + std::io::Write>(
    ws: &mut tungstenite::WebSocket<S>,
) -> (serde_json::Value, u64) {
    loop {
        let m = read_json(ws);
        if m["type"] == "TELEMETRY_SNAPSHOT" {
            let rx = m["snapshot"]["totalFramesRx"]
                .as_u64()
                .expect("totalFramesRx");
            return (m["snapshot"]["buses"][0].clone(), rx);
        }
    }
}

/// Blocking `GET /api/status` with the Bearer token.
fn status_json(addr: SocketAddr) -> serde_json::Value {
    use std::io::{Read, Write};
    let mut s = tcp(addr);
    write!(
        s,
        "GET /api/status HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {TOKEN}\r\nConnection: close\r\n\r\n"
    )
    .unwrap();
    let mut resp = String::new();
    s.read_to_string(&mut resp).unwrap();
    assert!(resp.starts_with("HTTP/1.1 200"), "{resp}");
    let body = &resp[resp.find("\r\n\r\n").unwrap() + 4..];
    serde_json::from_str(body).unwrap()
}

/// remote-agent-hw-mode-v1: the hardware mode belongs to the agent. A `SET_BUS_MODE` asking for
/// another mode is refused without a reopen (RX keeps counting, mode unchanged); the same mode is ok.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn runtime_set_bus_mode_cannot_change_hw_mode() {
    for (toml, listen_only) in [
        ("", false),
        ("[can]\nrequire_hw_listen_only = true\n", true),
        ("[can]\nhw_allow_tx = false\n", true),
    ] {
        let handle = spawn_agent_runtime(web_only_mock_cfg(toml, &[]))
            .await
            .expect("agent starts");
        let addr = handle.web_local_addr().unwrap();
        tokio::task::spawn_blocking(move || {
            let mut ws =
                ws_connect(&format!("ws://{addr}/ws/live"), tcp(addr), Some(TOKEN)).unwrap();
            let hello = read_json(&mut ws);
            assert_eq!(hello["listenOnly"], listen_only, "{hello}");
            assert_eq!(hello["swAllowTx"], false, "{hello}");
            let (_, rx_before) = next_bus(&mut ws);

            let r = set_bus_mode(&mut ws, !listen_only);
            assert_eq!(r["ok"], false, "{r}");
            assert_eq!(r["listenOnly"], listen_only, "{r}");
            assert_eq!(r["error"], "bus hardware mode is owned by the agent", "{r}");
            let r = set_bus_mode(&mut ws, listen_only);
            assert_eq!(r["ok"], true, "{r}");
            assert_eq!(r["txArmed"], false, "{r}");

            let mut last = rx_before;
            for _ in 0..30 {
                let (bus, rx) = next_bus(&mut ws);
                assert_eq!(bus["listenOnly"], listen_only, "{bus}");
                assert_eq!(bus["txArmed"], false, "{bus}");
                assert!(rx >= last, "counters never reset");
                last = rx;
            }
            assert!(last > rx_before, "RX keeps counting");
            assert_eq!(status_json(addr)["listenOnly"], listen_only);
        })
        .await
        .unwrap();
        let status = handle.shutdown().await;
        assert_eq!(status.listen_only, listen_only);
        assert!(!status.tx_armed);
    }
}

/// Accepts exactly the server certificate whose SHA-256 matches the pin.
#[derive(Debug)]
struct PinVerifier {
    pin: String,
    provider: Arc<rustls::crypto::CryptoProvider>,
}

impl rustls::client::danger::ServerCertVerifier for PinVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &rustls::pki_types::CertificateDer<'_>,
        _: &[rustls::pki_types::CertificateDer<'_>],
        _: &rustls::pki_types::ServerName<'_>,
        _: &[u8],
        _: rustls::pki_types::UnixTime,
    ) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        if sha256_fingerprint(end_entity) == self.pin {
            Ok(rustls::client::danger::ServerCertVerified::assertion())
        } else {
            Err(rustls::Error::General("fingerprint mismatch".into()))
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &rustls::pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &rustls::pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}

fn pinned_tls(
    addr: SocketAddr,
    pin: &str,
) -> rustls::StreamOwned<rustls::ClientConnection, TcpStream> {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let config = rustls::ClientConfig::builder_with_provider(Arc::clone(&provider))
        .with_safe_default_protocol_versions()
        .unwrap()
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(PinVerifier {
            pin: pin.to_string(),
            provider,
        }))
        .with_no_client_auth();
    let conn = rustls::ClientConnection::new(
        Arc::new(config),
        rustls::pki_types::ServerName::try_from("localhost").unwrap(),
    )
    .unwrap();
    rustls::StreamOwned::new(conn, tcp(addr))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn wss_live_with_pinned_self_signed_cert() {
    let tls_dir =
        std::env::temp_dir().join(format!("nexuscan-web-tls-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tls_dir);
    let toml = format!(
        "[can]\ninterface = \"mock0\"\nenable_fd = false\n[web]\nenabled = true\nbind = \"127.0.0.1:0\"\ntls = true\ntls_dir = \"{}\"\ntoken = \"{TOKEN}\"\n",
        tls_dir.display()
    );
    let cfg = resolve(&toml, &[]).unwrap();
    assert!(cfg.web_tls);
    let handle = spawn_agent_runtime(cfg).await.expect("tls agent starts");
    let addr = handle.web_local_addr().unwrap();
    let pin = handle
        .status_snapshot()
        .tls_fingerprint
        .expect("tlsFingerprint");
    assert_eq!(pin.len(), 32 * 3 - 1);
    assert_eq!(pin, pin.to_ascii_uppercase());

    // Cert persisted with a private key file and reused on the next start.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(tls_dir.join("key.pem"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
    }
    assert_eq!(
        load_or_create_web_tls(&tls_dir, "x").unwrap().fingerprint,
        pin
    );

    let pin2 = pin.clone();
    tokio::task::spawn_blocking(move || {
        let url = "wss://localhost/ws/live";
        let mut ws = ws_connect(url, pinned_tls(addr, &pin2), Some(TOKEN)).expect("wss connect");
        assert_live_stream(&mut ws);

        // Wrong pin => TLS failure.
        let wrong = "00:".repeat(31) + "00";
        let mut req = url.into_client_request().unwrap();
        req.headers_mut()
            .insert("Authorization", format!("Bearer {TOKEN}").parse().unwrap());
        assert!(tungstenite::client::client(req, pinned_tls(addr, &wrong)).is_err());
    })
    .await
    .unwrap();

    let _ = handle.shutdown().await;
    let _ = std::fs::remove_dir_all(&tls_dir);
}

// ---- remote-tx-v1: agent-side remote TX over `/ws/live` -------------------------------------

/// Sends `text` and returns the first reply of type `ty` (skipping snapshots).
fn send_until<S: std::io::Read + std::io::Write>(
    ws: &mut tungstenite::WebSocket<S>,
    text: &str,
    ty: &str,
) -> serde_json::Value {
    ws.send(Message::text(text.to_string())).unwrap();
    loop {
        let m = read_json(ws);
        if m["type"] == ty {
            return m;
        }
    }
}

fn arm<S: std::io::Read + std::io::Write>(
    ws: &mut tungstenite::WebSocket<S>,
    arm_tx: bool,
) -> serde_json::Value {
    send_until(
        ws,
        &format!(r#"{{"type":"SET_BUS_MODE","armTx":{arm_tx}}}"#),
        "BUS_MODE",
    )
}

fn tx_frame_json(seq: u32, arb_id: u32, ext: bool, fd: bool, brs: bool, data: &str) -> String {
    format!(
        r#"{{"type":"TX_FRAME","seq":{seq},"arbId":{arb_id},"isExtended":{ext},"isFd":{fd},"isBrs":{brs},"data":{data}}}"#
    )
}

#[test]
fn allow_remote_tx_config_precedence_and_contradiction() {
    let sw = |toml: &str, argv: &[&str]| {
        let mut full = vec!["--web", "127.0.0.1:0"];
        full.extend_from_slice(argv);
        resolve(toml, &full).map(|e| (!e.listen_only, e.allow_remote_tx))
    };
    let contradictory =
        |r: Result<(bool, bool), ConfigError>| matches!(r, Err(ConfigError::Contradictory(_)));
    // Default: ACK mode (hw), remote TX locked (sw).
    assert_eq!(sw("", &[]).unwrap(), (true, false));
    // require_hw_listen_only alone switches the default to Listen-Only (no contradiction).
    assert_eq!(
        sw("[can]\nrequire_hw_listen_only = true\n", &[]).unwrap(),
        (false, false)
    );
    assert_eq!(
        sw("", &["--require-hw-listen-only"]).unwrap(),
        (false, false)
    );
    // sw alone is valid now that hw defaults to true.
    assert_eq!(sw("", &["--sw-allow-tx"]).unwrap(), (true, true));
    assert_eq!(
        sw("[agent]\nsw_allow_tx = true\n", &[]).unwrap(),
        (true, true)
    );
    assert_eq!(
        sw("", &["--hw-allow-tx", "--allow-remote-tx"]).unwrap(),
        (true, true)
    );
    assert_eq!(
        sw("", &["--listen-only=false", "--sw-allow-tx"]).unwrap(),
        (true, true)
    );
    assert_eq!(
        sw("[agent]\nhw_allow_tx = true\nallow_remote_tx = true\n", &[]).unwrap(),
        (true, true)
    );
    assert_eq!(
        sw(
            "[agent]\nhw_allow_tx = true\nsw_allow_tx = true\n[can]\nallow_remote_tx = false\n",
            &[]
        )
        .unwrap(),
        (true, false)
    );
    assert_eq!(
        sw(
            "[can]\nlisten_only = false\nsw_allow_tx = true\n",
            &["--allow-remote-tx=false", "--hw-allow-tx=false"]
        )
        .unwrap(),
        (false, false)
    );
    // Hardware aliases still have to agree at the same layer.
    assert!(contradictory(sw(
        "",
        &["--listen-only=true", "--hw-allow-tx=true"]
    )));
    assert!(contradictory(sw(
        "",
        &["--listen-only=false", "--hw-allow-tx=false"]
    )));
    assert!(contradictory(sw(
        "[can]\nlisten_only = true\nhw_allow_tx = true\n",
        &[]
    )));
    // An explicit remote permission takes precedence over the fallback in the same layer.
    let mixed = "[agent]\nhw_allow_tx = true\nallow_remote_tx = true\nsw_allow_tx = false\n";
    assert_eq!(sw(mixed, &[]).unwrap(), (true, true));
    assert_eq!(
        sw(mixed, &["--allow-remote-tx=false"]).unwrap(),
        (true, false)
    );
    assert_eq!(
        sw(
            "[agent]\nallow_remote_tx = false\nsw_allow_tx = true\n",
            &[]
        )
        .unwrap(),
        (true, false)
    );
    assert_eq!(
        sw("", &["--allow-remote-tx", "--sw-allow-tx=false"]).unwrap(),
        (true, true)
    );
    // Remote TX consent still requires hardware ACK mode.
    assert!(contradictory(sw(
        "",
        &["--hw-allow-tx=false", "--sw-allow-tx"]
    )));
    assert!(contradictory(sw(
        "",
        &["--listen-only", "--allow-remote-tx"]
    )));
    assert!(contradictory(sw(
        "[agent]\nhw_allow_tx = false\nsw_allow_tx = true\n",
        &[]
    )));
    // Explicit ACK mode + require_hw_listen_only still refuses.
    assert!(contradictory(sw(
        "[can]\nrequire_hw_listen_only = true\nlisten_only = false\n",
        &[]
    )));
    assert!(contradictory(sw(
        "[agent]\nrequire_hw_listen_only = true\n",
        &["--hw-allow-tx"]
    )));
    assert!(contradictory(sw(
        "[can]\nhw_allow_tx = true\nsw_allow_tx = true\n",
        &["--listen-only"]
    )));
    assert!(contradictory(sw(
        "[can]\nrequire_hw_listen_only = true\n",
        &["--allow-remote-tx"]
    )));
}

/// `allow_remote_tx = false`: HELLO `txAllowed:false`, arm refused even in ACK mode; TX_FRAME refused.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn remote_tx_arm_refused_when_not_allowed() {
    let handle = spawn_agent_runtime(web_only_mock_cfg("", &["--hw-allow-tx"]))
        .await
        .expect("agent starts");
    let addr = handle.web_local_addr().unwrap();
    tokio::task::spawn_blocking(move || {
        let mut ws = ws_connect(&format!("ws://{addr}/ws/live"), tcp(addr), Some(TOKEN)).unwrap();
        let hello = read_json(&mut ws);
        assert_eq!(hello["txAllowed"], false, "{hello}");
        assert_eq!(hello["swAllowTx"], false, "{hello}");
        assert_eq!(hello["listenOnly"], false, "{hello}");
        let r = arm(&mut ws, true);
        assert_eq!(r["ok"], false, "{r}");
        assert_eq!(r["txArmed"], false, "{r}");
        assert_eq!(
            r["error"],
            "remote TX is disabled on this agent (start it with --allow-remote-tx)"
        );
        let e = send_until(
            &mut ws,
            &tx_frame_json(7, 0x123, false, false, false, "[1]"),
            "TX_ERROR",
        );
        assert_eq!(e["seq"], 7, "{e}");
        assert_eq!(status_json(addr)["txArmed"], false);
    })
    .await
    .unwrap();
    let status = handle.shutdown().await;
    assert!(!status.tx_armed);
}

/// Full remote TX flow with explicit consent and the software fallback left off.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn remote_tx_arm_transmit_single_controller_dead_man_and_panic() {
    let handle = spawn_agent_runtime(web_only_mock_cfg(
        "[agent]\nhw_allow_tx = true\nallow_remote_tx = true\nsw_allow_tx = false\n",
        &[],
    ))
    .await
    .expect("agent starts");
    let addr = handle.web_local_addr().unwrap();
    let url = format!("ws://{addr}/ws/live");
    tokio::task::spawn_blocking(move || {
        let mut ws1 = ws_connect(&url, tcp(addr), Some(TOKEN)).unwrap();
        let hello = read_json(&mut ws1);
        assert_eq!(hello["txAllowed"], true, "{hello}");
        assert_eq!(hello["swAllowTx"], true, "{hello}");
        assert_eq!(hello["listenOnly"], false, "{hello}");

        // Asking for Listen-Only is refused (agent owns the mode); nothing changes.
        let r = send_until(
            &mut ws1,
            r#"{"type":"SET_BUS_MODE","listenOnly":true,"armTx":true}"#,
            "BUS_MODE",
        );
        assert_eq!(
            (
                r["ok"].clone(),
                r["txArmed"].clone(),
                r["listenOnly"].clone()
            ),
            (false.into(), false.into(), false.into()),
            "{r}"
        );
        assert_eq!(r["error"], "bus hardware mode is owned by the agent", "{r}");

        // Not armed yet.
        let e = send_until(
            &mut ws1,
            &tx_frame_json(1, 0x123, false, false, false, "[1]"),
            "TX_ERROR",
        );
        assert_eq!(e["error"], "TX is not armed", "{e}");

        // Arm without `listenOnly` (agent is in ACK mode).
        let r = arm(&mut ws1, true);
        assert_eq!(r["ok"], true, "{r}");
        assert_eq!(r["txArmed"], true, "{r}");
        assert_eq!(status_json(addr)["txArmed"], true);

        // Validation matrix: every bad frame answers TX_ERROR with its seq.
        for (seq, bad) in [
            (10, tx_frame_json(10, 0x800, false, false, false, "[1]")),
            (
                11,
                tx_frame_json(11, 0x2000_0000, true, false, false, "[1]"),
            ),
            (
                12,
                tx_frame_json(12, 0x123, false, false, false, "[1,2,3,4,5,6,7,8,9]"),
            ),
            (13, tx_frame_json(13, 0x123, false, true, false, "[1]")),
            (14, tx_frame_json(14, 0x123, false, false, true, "[1]")),
            (15, tx_frame_json(15, 0x123, false, false, false, "[300]")),
        ] {
            let e = send_until(&mut ws1, &bad, "TX_ERROR");
            assert_eq!(e["seq"], seq, "{e}");
        }

        // Valid frame: no reply, echoed in the snapshot with isTx=true.
        ws1.send(Message::text(tx_frame_json(
            20,
            0x5A5,
            false,
            false,
            false,
            "[222,173,190,239]",
        )))
        .unwrap();
        let mut seen = false;
        for _ in 0..120 {
            let m = read_json(&mut ws1);
            assert_ne!(m["type"], "TX_ERROR", "{m}");
            if m["type"] != "TELEMETRY_SNAPSHOT" {
                continue;
            }
            let snap = &m["snapshot"];
            assert_eq!(snap["buses"][0]["txArmed"], true, "{snap}");
            let frames = snap["frames"].as_array().unwrap();
            if frames
                .iter()
                .any(|f| f["arbId"] == 0x5A5 && f["isTx"] == true)
            {
                seen = true;
                break;
            }
        }
        assert!(seen, "TX frame must appear in the snapshot with isTx=true");

        // Second client: not the controller.
        let mut ws2 = ws_connect(&url, tcp(addr), Some(TOKEN)).unwrap();
        read_json(&mut ws2);
        let e = send_until(
            &mut ws2,
            &tx_frame_json(30, 0x123, false, false, false, "[1]"),
            "TX_ERROR",
        );
        assert_eq!(e["error"], "another client controls TX", "{e}");
        let r = arm(&mut ws2, true);
        assert_eq!(r["ok"], false, "{r}");
        assert_eq!(r["error"], "another client controls TX", "{r}");
        assert_eq!(r["txArmed"], true, "{r}");

        // PANIC_STOP from the non-controller disarms; ACK is kept.
        let r = send_until(&mut ws2, r#"{"type":"PANIC_STOP"}"#, "BUS_MODE");
        assert_eq!(r["ok"], true, "{r}");
        assert_eq!(r["txArmed"], false, "{r}");
        assert_eq!(r["listenOnly"], false, "{r}");
        let e = send_until(
            &mut ws1,
            &tx_frame_json(31, 0x123, false, false, false, "[1]"),
            "TX_ERROR",
        );
        assert_eq!(e["error"], "TX is not armed", "{e}");

        // Re-arm, then the controller disconnects: dead-man disarm, ACK kept.
        assert_eq!(arm(&mut ws1, true)["txArmed"], true);
        ws1.close(None).unwrap();
        while ws1.read().is_ok() {}
        let mut disarmed = false;
        for _ in 0..40 {
            let st = status_json(addr);
            if st["txArmed"] == false {
                assert_eq!(st["listenOnly"], false, "{st}");
                disarmed = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(disarmed, "controller disconnect must disarm the agent");

        // Slot free again: ws2 may arm; a request without `armTx:true` disarms.
        assert_eq!(arm(&mut ws2, true)["txArmed"], true);
        let r = send_until(&mut ws2, r#"{"type":"SET_BUS_MODE"}"#, "BUS_MODE");
        assert_eq!(
            (
                r["ok"].clone(),
                r["txArmed"].clone(),
                r["listenOnly"].clone()
            ),
            (true.into(), false.into(), false.into()),
            "{r}"
        );
    })
    .await
    .unwrap();
    let status = handle.shutdown().await;
    assert!(!status.listen_only && !status.tx_armed);
}

/// Agent shutdown disarms an armed controller.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn remote_tx_agent_shutdown_disarms() {
    let handle = spawn_agent_runtime(web_only_mock_cfg(
        "[can]\nlisten_only = false\n",
        &["--allow-remote-tx"],
    ))
    .await
    .expect("agent starts");
    let addr = handle.web_local_addr().unwrap();
    let ws = tokio::task::spawn_blocking(move || {
        let mut ws = ws_connect(&format!("ws://{addr}/ws/live"), tcp(addr), Some(TOKEN)).unwrap();
        read_json(&mut ws);
        assert_eq!(arm(&mut ws, true)["txArmed"], true);
        ws
    })
    .await
    .unwrap();
    let status = handle.shutdown().await;
    assert!(!status.listen_only && !status.tx_armed, "{status:?}");
    drop(ws);
}
