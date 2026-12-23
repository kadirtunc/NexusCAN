//! Read-Only Local Edge Web HMI (`GET /`, `GET /index.html`) and JSON telemetry/status
//! endpoints (`GET /api/live`, `GET /api/status`, `GET /api/health`) built on `axum`
//! with zero CAN TX or mutation routes.

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use axum::extract::connect_info::Connected;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{ConnectInfo, Request, State};
use axum::http::{header, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::get;
use axum::serve::IncomingStream;
use axum::{Json, Router};
use nexus_cloud::{BridgeTargetHz, BridgeTelemetryFrame, BusHealthWireDto, FrameTelemetryWireDto};
use nexus_hal::TelemetrySnapshotDto;
use nexus_netdb::DatabaseSchemaDto;
use parking_lot::RwLock;
use serde::{Deserialize, Serialize};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{broadcast, mpsc, watch};
use tokio::task::JoinHandle;
use tokio_rustls::rustls::pki_types::pem::PemObject;
use tokio_rustls::rustls::pki_types::{CertificateDer, PrivateKeyDer};
use tokio_rustls::rustls::ServerConfig;
use tokio_rustls::TlsAcceptor;

use crate::cli::CLI_VERSION;
use crate::config::{EffectiveAgentConfig, WebToken};
use crate::runner::{BusModeControl, BusModeReply, RemoteTxFrame};
use crate::ws_bridge::{
    coalesce_and_convert_snapshot, unix_now_ms, ChronoAccumulator,
    OutboundTelemetrySnapshotEnvelope,
};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SignalMetaBriefDto {
    pub name: String,
    pub unit: String,
}

#[derive(Clone, Debug, Default)]
pub struct MutableRuntimeMetrics {
    pub active_db_name: Option<String>,
    pub fps_rx: f64,
    pub estimated_bus_load_pct: f64,
    pub total_frames_rx: u64,
    pub dropped_frames: u64,
    pub decoded_signals_count: u32,
    pub cloud_connected: bool,
    pub target_hz: u8,
    pub latency_ms: u64,
    pub capturing: bool,
    pub active_session_id: Option<String>,
    pub captured_frames_count: u64,
    pub snapshots_forwarded: u64,
    pub security_violations_rejected: u64,
    pub reconnect_attempts: u64,
    pub last_schema_ack_status: Option<String>,
    pub revoked_stopped: bool,
    pub buses: Vec<BusHealthWireDto>,
    pub frames: Vec<FrameTelemetryWireDto>,
}

/// Thread-safe read-only status & live telemetry store shared between `runner`, `ws_bridge`, and `web_status`.
pub struct SharedAgentState {
    started_at: Instant,
    agent_name: String,
    hostname: String,
    interface: String,
    resolved_device_id: String,
    bitrate: u32,
    enable_fd: bool,
    data_bitrate: u32,
    /// Fixed by the agent configuration (remote-agent-hw-mode-v1: no runtime change).
    listen_only: bool,
    /// Set only by `BusModeControl` (remote-tx-v1).
    tx_armed: AtomicBool,
    allow_remote_tx: bool,
    live_client_slots: AtomicUsize,
    message_names: BTreeMap<String, String>,
    signal_catalog: BTreeMap<u32, SignalMetaBriefDto>,
    metrics: RwLock<MutableRuntimeMetrics>,
    tls_fingerprint: OnceLock<String>,
}

impl SharedAgentState {
    pub fn new(
        config: &EffectiveAgentConfig,
        active_db_name: Option<String>,
        schema_opt: Option<&DatabaseSchemaDto>,
    ) -> Self {
        Self::with_hardware_mode(config, None, active_db_name, schema_opt)
    }

    pub(crate) fn with_hardware_mode(
        config: &EffectiveAgentConfig,
        hardware_listen_only: Option<bool>,
        active_db_name: Option<String>,
        schema_opt: Option<&DatabaseSchemaDto>,
    ) -> Self {
        let init_metrics = MutableRuntimeMetrics {
            active_db_name,
            target_hz: BridgeTargetHz::Hz20.as_u8(),
            ..MutableRuntimeMetrics::default()
        };

        let mut message_names = BTreeMap::new();
        let mut signal_catalog = BTreeMap::new();
        if let Some(schema) = schema_opt {
            for msg in &schema.messages {
                message_names.insert(msg.message_key.clone(), msg.name.clone());
            }
            for sig in &schema.signals {
                signal_catalog.insert(
                    sig.signal_id,
                    SignalMetaBriefDto {
                        name: sig.name.clone(),
                        unit: sig.unit.clone(),
                    },
                );
            }
        }

        Self {
            started_at: Instant::now(),
            agent_name: config.agent_name.clone(),
            hostname: config.hostname.clone(),
            interface: config.interface.clone(),
            resolved_device_id: config.resolved_device_id.clone(),
            bitrate: config.bitrate,
            enable_fd: config.enable_fd,
            data_bitrate: config.data_bitrate,
            listen_only: hardware_listen_only.unwrap_or(config.listen_only),
            tx_armed: AtomicBool::new(false),
            allow_remote_tx: config.allow_remote_tx,
            live_client_slots: AtomicUsize::new(0),
            message_names,
            signal_catalog,
            metrics: RwLock::new(init_metrics),
            tls_fingerprint: OnceLock::new(),
        }
    }

    /// Published in `/api/status` as `tlsFingerprint` (set once when TLS is enabled).
    pub fn set_tls_fingerprint(&self, fingerprint: String) {
        let _ = self.tls_fingerprint.set(fingerprint);
    }

    /// Hardware bus mode as observed from the link, or configured for other drivers.
    pub fn listen_only(&self) -> bool {
        self.listen_only
    }

    /// Remote TX arm state currently in effect on Bus 0.
    pub fn tx_armed(&self) -> bool {
        self.tx_armed.load(Ordering::Acquire)
    }

    pub fn set_tx_armed(&self, armed: bool) {
        self.tx_armed.store(armed, Ordering::Release);
    }

    pub fn enable_fd(&self) -> bool {
        self.enable_fd
    }

    pub(crate) fn live_client_count(&self) -> usize {
        self.live_client_slots.load(Ordering::Relaxed)
    }

    fn live_hello_json(&self) -> String {
        let hello = LiveHelloDto {
            msg_type: "HELLO",
            agent_name: &self.agent_name,
            hostname: &self.hostname,
            version: CLI_VERSION,
            interface: &self.interface,
            bitrate: self.bitrate,
            enable_fd: self.enable_fd,
            listen_only: self.listen_only(),
            tx_allowed: self.allow_remote_tx,
            sw_allow_tx: self.allow_remote_tx,
        };
        serde_json::to_string(&hello).unwrap_or_default()
    }

    pub fn write_metrics<F>(&self, f: F)
    where
        F: FnOnce(&mut MutableRuntimeMetrics),
    {
        let mut guard = self.metrics.write();
        f(&mut guard);
    }

    /// Atomically updates local CAN bus telemetry & coalesced overwrite frames so `/api/status`
    /// and `/api/live` remain live at 60Hz even when Cloud WS is offline or reconnecting.
    pub fn update_live_telemetry(&self, frame: BridgeTelemetryFrame) {
        let mut guard = self.metrics.write();
        guard.fps_rx = frame.fps_rx;
        guard.estimated_bus_load_pct = frame.estimated_bus_load_pct;
        guard.total_frames_rx = frame.total_frames_rx;
        guard.dropped_frames = frame.dropped_frames;
        guard.decoded_signals_count = frame.decoded_signals_count;
        guard.buses = frame.buses;
        guard.frames = frame.frames;
    }

    pub fn snapshot(&self) -> AgentStatusDto {
        let m = self.metrics.read();
        self.build_status_dto(&m)
    }

    pub fn live_snapshot(&self) -> AgentLiveSnapshotDto {
        let m = self.metrics.read();
        let status = self.build_status_dto(&m);
        AgentLiveSnapshotDto {
            status,
            buses: m.buses.clone(),
            frames: m.frames.clone(),
            message_names: self.message_names.clone(),
            signal_catalog: self.signal_catalog.clone(),
        }
    }

    fn build_status_dto(&self, m: &MutableRuntimeMetrics) -> AgentStatusDto {
        AgentStatusDto {
            status: "ok".to_string(),
            version: CLI_VERSION.to_string(),
            agent_name: self.agent_name.clone(),
            hostname: self.hostname.clone(),
            listen_only: self.listen_only(),
            tx_armed: self.tx_armed(),
            interface: self.interface.clone(),
            resolved_device_id: self.resolved_device_id.clone(),
            bitrate: self.bitrate,
            enable_fd: self.enable_fd,
            data_bitrate: self.data_bitrate,
            active_db_name: m.active_db_name.clone(),
            fps_rx: m.fps_rx,
            estimated_bus_load_pct: m.estimated_bus_load_pct,
            total_frames_rx: m.total_frames_rx,
            dropped_frames: m.dropped_frames,
            decoded_signals_count: m.decoded_signals_count,
            cloud_connected: m.cloud_connected,
            token_revoked: m.revoked_stopped,
            target_hz: m.target_hz,
            latency_ms: m.latency_ms,
            capturing: m.capturing,
            active_session_id: m.active_session_id.clone(),
            captured_frames_count: m.captured_frames_count,
            snapshots_forwarded: m.snapshots_forwarded,
            security_violations_rejected: m.security_violations_rejected,
            reconnect_attempts: m.reconnect_attempts,
            uptime_secs: self.started_at.elapsed().as_secs(),
            tls_fingerprint: self.tls_fingerprint.get().cloned(),
        }
    }
}

/// Strictly Read-Only JSON payload served by `GET /api/status` and `GET /api/health`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentStatusDto {
    pub status: String,
    pub version: String,
    pub agent_name: String,
    pub hostname: String,
    pub listen_only: bool,
    pub tx_armed: bool,
    pub interface: String,
    pub resolved_device_id: String,
    pub bitrate: u32,
    pub enable_fd: bool,
    pub data_bitrate: u32,
    pub active_db_name: Option<String>,
    pub fps_rx: f64,
    pub estimated_bus_load_pct: f64,
    pub total_frames_rx: u64,
    pub dropped_frames: u64,
    pub decoded_signals_count: u32,
    pub cloud_connected: bool,
    #[serde(default)]
    pub token_revoked: bool,
    pub target_hz: u8,
    pub latency_ms: u64,
    pub capturing: bool,
    pub active_session_id: Option<String>,
    pub captured_frames_count: u64,
    pub snapshots_forwarded: u64,
    pub security_violations_rejected: u64,
    pub reconnect_attempts: u64,
    pub uptime_secs: u64,
    /// SHA-256 of the agent web TLS certificate (`AB:CD:…`) to pin; `None` when serving plaintext.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tls_fingerprint: Option<String>,
}

/// `/ws/live` greeting, sent once per connection (contract remote-device-v1 §2.3).
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct LiveHelloDto<'a> {
    #[serde(rename = "type")]
    msg_type: &'static str,
    agent_name: &'a str,
    hostname: &'a str,
    version: &'static str,
    interface: &'a str,
    bitrate: u32,
    enable_fd: bool,
    listen_only: bool,
    tx_allowed: bool,
    /// Compatibility alias of `txAllowed`. Live software TX state is reported as `txArmed`.
    sw_allow_tx: bool,
}

/// Read-Only Live Edge Telemetry JSON payload served by `GET /api/live`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentLiveSnapshotDto {
    pub status: AgentStatusDto,
    pub buses: Vec<BusHealthWireDto>,
    pub frames: Vec<FrameTelemetryWireDto>,
    #[serde(default)]
    pub message_names: BTreeMap<String, String>,
    #[serde(default)]
    pub signal_catalog: BTreeMap<u32, SignalMetaBriefDto>,
}

async fn handle_get_index() -> Html<&'static str> {
    Html(EDGE_HMI_INDEX_HTML)
}

async fn handle_get_live(State(state): State<Arc<SharedAgentState>>) -> Json<AgentLiveSnapshotDto> {
    Json(state.live_snapshot())
}

async fn handle_get_status(State(state): State<Arc<SharedAgentState>>) -> Json<AgentStatusDto> {
    Json(state.snapshot())
}

async fn handle_get_health(State(state): State<Arc<SharedAgentState>>) -> Json<AgentStatusDto> {
    Json(state.snapshot())
}

/// Lower-cased host name of a `Host` header (`name[:port]` / `[v6][:port]`); `None` if malformed.
fn host_name_without_port(host: &str) -> Option<String> {
    let h = host.trim().to_ascii_lowercase();
    if h.is_empty() {
        return None;
    }
    let port_ok = |p: &str| !p.is_empty() && p.len() <= 5 && p.bytes().all(|b| b.is_ascii_digit());
    if h.starts_with('[') {
        let end = h.find(']')?;
        let (name, rest) = h.split_at(end + 1);
        return match rest.strip_prefix(':') {
            None if rest.is_empty() => Some(name.to_string()),
            Some(p) if port_ok(p) => Some(name.to_string()),
            _ => None,
        };
    }
    match h.split_once(':') {
        None => Some(h),
        Some((name, p)) if !name.is_empty() && port_ok(p) => Some(name.to_string()),
        _ => None,
    }
}

/// WP-1: `Host` allowlist (DNS-rebinding protection): `localhost`, `127.0.0.1`, `[::1]` (any
/// port) or the configured non-wildcard bind host.
fn web_host_allowed(host: &str, bind_host: Option<&str>) -> bool {
    match host_name_without_port(host) {
        Some(name) => {
            matches!(name.as_str(), "localhost" | "127.0.0.1" | "[::1]")
                || bind_host.is_some_and(|b| b == name)
        }
        None => false,
    }
}

/// Accepted extra `Host` name for a bind address (`None` for loopback / wildcard binds).
fn bind_host_name(addr: &SocketAddr) -> Option<String> {
    let ip = addr.ip();
    (!ip.is_loopback() && !ip.is_unspecified()).then(|| match ip {
        std::net::IpAddr::V4(v4) => v4.to_string(),
        std::net::IpAddr::V6(v6) => format!("[{v6}]"),
    })
}

/// `Host` header policy: loopback names, the non-wildcard bind host, or (Bearer auth on a
/// `0.0.0.0` / `::` bind, contract remote-device-v1 §2.2) any host.
#[derive(Clone)]
struct HostPolicy {
    bind_host: Option<Arc<str>>,
    any_host: bool,
}

async fn host_guard(State(policy): State<HostPolicy>, req: Request, next: Next) -> Response {
    if policy.any_host {
        return next.run(req).await;
    }
    let host = req
        .headers()
        .get(header::HOST)
        .and_then(|h| h.to_str().ok())
        .map(str::to_string)
        .or_else(|| req.uri().authority().map(|a| a.as_str().to_string()));
    match host {
        Some(h) if web_host_allowed(&h, policy.bind_host.as_deref()) => next.run(req).await,
        _ => (
            StatusCode::FORBIDDEN,
            Json(serde_json::json!({ "error": "forbidden host" })),
        )
            .into_response(),
    }
}

/// Constant-time byte comparison (length is not secret).
fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

fn bearer_matches(req: &Request, token: &WebToken) -> bool {
    req.headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .is_some_and(|got| {
            constant_time_eq(got.trim().as_bytes(), token.expose_secret().as_bytes())
        })
}

async fn bearer_guard(
    State(token): State<Option<Arc<WebToken>>>,
    req: Request,
    next: Next,
) -> Response {
    match token {
        Some(tok) if !bearer_matches(&req, &tok) => (
            StatusCode::UNAUTHORIZED,
            [(header::WWW_AUTHENTICATE, "Bearer")],
            Json(serde_json::json!({ "error": "unauthorized" })),
        )
            .into_response(),
        _ => next.run(req).await,
    }
}

/// Max concurrent `/ws/live` clients; the next one gets `503`.
pub const MAX_LIVE_CLIENTS: usize = 4;
/// No client message (e.g. `PING` every 3 s) for this long => close.
const LIVE_IDLE_TIMEOUT: Duration = Duration::from_secs(30);
/// A client whose socket accepts nothing for this long is dropped (never stalls the agent).
const LIVE_SEND_TIMEOUT: Duration = Duration::from_secs(5);
const TLS_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

struct LiveHub {
    state: Arc<SharedAgentState>,
    /// Template receiver; each client calls `resubscribe()`.
    snapshots: broadcast::Receiver<TelemetrySnapshotDto>,
    shutdown: watch::Receiver<bool>,
    bus_mode: Option<Arc<BusModeControl>>,
}

/// Peer address provided by the TCP or TLS listener.
#[derive(Clone, Copy)]
struct LivePeer(SocketAddr);

impl Connected<IncomingStream<'_, TcpListener>> for LivePeer {
    fn connect_info(stream: IncomingStream<'_, TcpListener>) -> Self {
        Self(*stream.remote_addr())
    }
}

impl Connected<IncomingStream<'_, TlsListener>> for LivePeer {
    fn connect_info(stream: IncomingStream<'_, TlsListener>) -> Self {
        Self(*stream.remote_addr())
    }
}

/// Releases a `/ws/live` client slot on drop.
struct LiveSlot {
    state: Arc<SharedAgentState>,
    peer: SocketAddr,
    session: Option<(u64, Instant)>,
}

impl Drop for LiveSlot {
    fn drop(&mut self) {
        self.state.live_client_slots.fetch_sub(1, Ordering::AcqRel);
        if let Some((conn, started)) = self.session {
            eprintln!(
                "[INFO] Direct client disconnected: conn={conn} peer={} duration_s={}",
                self.peer,
                started.elapsed().as_secs()
            );
        }
    }
}

async fn handle_ws_live(
    State(hub): State<Arc<LiveHub>>,
    ConnectInfo(LivePeer(peer)): ConnectInfo<LivePeer>,
    ws: WebSocketUpgrade,
) -> Response {
    if hub.state.live_client_slots.fetch_add(1, Ordering::AcqRel) >= MAX_LIVE_CLIENTS {
        hub.state.live_client_slots.fetch_sub(1, Ordering::AcqRel);
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(serde_json::json!({ "error": "too many live clients" })),
        )
            .into_response();
    }
    let slot = LiveSlot {
        state: Arc::clone(&hub.state),
        peer,
        session: None,
    };
    let rx = hub.snapshots.resubscribe();
    let hello = hub.state.live_hello_json();
    let shutdown = hub.shutdown.clone();
    let ctl = (Arc::clone(&hub.state), hub.bus_mode.clone());
    ws.on_upgrade(move |socket| run_live_client(socket, rx, hello, shutdown, ctl, slot))
}

/// Client -> agent `/ws/live` text frame: `PING`, `SET_BUS_MODE`, `PANIC_STOP` or `TX_FRAME`
/// (direct channel only; remote-device-v1 §2.3, remote-tx-v1 §1).
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ClientMsg {
    #[serde(rename = "type")]
    msg_type: String,
    timestamp_ms: Option<u64>,
    listen_only: Option<bool>,
    arm_tx: Option<bool>,
    seq: Option<u32>,
    arb_id: Option<u32>,
    is_extended: Option<bool>,
    is_fd: Option<bool>,
    is_brs: Option<bool>,
    data: Option<Vec<u8>>,
}

/// Max `TX_FRAME`s accepted per connection per second (remote-tx-v1 §1.3).
const TX_RATE_LIMIT_PER_SEC: u32 = 10_000;

static NEXT_LIVE_CONN_ID: AtomicU64 = AtomicU64::new(1);

fn bus_mode_json(reply: BusModeReply) -> serde_json::Value {
    serde_json::json!({
        "type": "BUS_MODE",
        "listenOnly": reply.listen_only,
        "txArmed": reply.tx_armed,
        "ok": reply.ok,
        "error": reply.error,
    })
}

fn unavailable_reply(state: &SharedAgentState, error: &str) -> BusModeReply {
    BusModeReply {
        listen_only: state.listen_only(),
        tx_armed: state.tx_armed(),
        ok: false,
        error: Some(error.into()),
    }
}

async fn handle_set_bus_mode(
    state: &SharedAgentState,
    bus_mode: Option<&BusModeControl>,
    conn: u64,
    msg: &ClientMsg,
) -> serde_json::Value {
    bus_mode_json(match (bus_mode, msg.listen_only) {
        (Some(ctl), listen_only) => {
            ctl.set_mode(conn, listen_only, msg.arm_tx.unwrap_or(false))
                .await
        }
        (None, _) => unavailable_reply(state, "bus mode control unavailable"),
    })
}

/// Per-connection `TX_FRAME` rate limiter (fixed 1 s window).
struct TxRateLimiter {
    window_start: Instant,
    count: u32,
    dropped: u64,
}

impl TxRateLimiter {
    fn new() -> Self {
        Self {
            window_start: Instant::now(),
            count: 0,
            dropped: 0,
        }
    }

    fn allow(&mut self, now: Instant) -> bool {
        if now.duration_since(self.window_start) >= Duration::from_secs(1) {
            self.window_start = now;
            self.count = 0;
        }
        if self.count >= TX_RATE_LIMIT_PER_SEC {
            self.dropped += 1;
            return false;
        }
        self.count += 1;
        true
    }
}

impl Drop for TxRateLimiter {
    fn drop(&mut self) {
        if self.dropped > 0 {
            eprintln!(
                "[WARN] /ws/live client dropped {} rate-limited TX_FRAME(s)",
                self.dropped
            );
        }
    }
}

/// Validates and sends one `TX_FRAME`; `Some(TX_ERROR)` on failure, `None` on success.
async fn handle_tx_frame(
    state: &SharedAgentState,
    bus_mode: Option<&Arc<BusModeControl>>,
    conn: u64,
    limiter: &mut TxRateLimiter,
    msg: ClientMsg,
) -> Option<serde_json::Value> {
    let seq = msg.seq.unwrap_or(0);
    let res = (async {
        let ctl = bus_mode.ok_or("remote TX unavailable")?;
        if !limiter.allow(Instant::now()) {
            return Err("rate limited".to_string());
        }
        if !ctl.is_controller(conn) {
            return Err(if state.tx_armed() {
                "another client controls TX".to_string()
            } else {
                "TX is not armed".to_string()
            });
        }
        let (Some(arb_id), Some(data)) = (msg.arb_id, msg.data) else {
            return Err("arbId and data are required".to_string());
        };
        let frame = RemoteTxFrame {
            arb_id,
            is_extended: msg.is_extended.unwrap_or(false),
            is_fd: msg.is_fd.unwrap_or(false),
            is_brs: msg.is_brs.unwrap_or(false),
            data,
        };
        frame.validate(state.enable_fd())?;
        // The engine waits up to 50 ms for the bus I/O thread: keep it off the async workers.
        let ctl = Arc::clone(ctl);
        tokio::task::spawn_blocking(move || ctl.transmit(frame))
            .await
            .map_err(|e| format!("TX task failed: {e}"))?
    })
    .await;
    res.err()
        .map(|error| serde_json::json!({ "type": "TX_ERROR", "seq": seq, "error": error }))
}

/// Dead-man: releases the TX controller slot when the connection task ends for any reason.
struct TxControllerGuard {
    ctl: Option<Arc<BusModeControl>>,
    conn: u64,
}

impl Drop for TxControllerGuard {
    fn drop(&mut self) {
        let (Some(ctl), Ok(rt)) = (self.ctl.take(), tokio::runtime::Handle::try_current()) else {
            return;
        };
        let conn = self.conn;
        rt.spawn(async move { ctl.release(conn).await });
    }
}

async fn send_live_text(socket: &mut WebSocket, text: String) -> bool {
    matches!(
        tokio::time::timeout(LIVE_SEND_TIMEOUT, socket.send(Message::Text(text.into()))).await,
        Ok(Ok(()))
    )
}

/// Per-client 60 Hz loop. A slow client only lags its own broadcast receiver (`Lagged` =>
/// skipped snapshots, visible as `chronoTruncated` + `chronoSeqStart` gap); the CAN pipeline's
/// `broadcast::Sender` never waits.
async fn run_live_client(
    mut socket: WebSocket,
    mut rx: broadcast::Receiver<TelemetrySnapshotDto>,
    hello: String,
    mut shutdown: watch::Receiver<bool>,
    (state, bus_mode): (Arc<SharedAgentState>, Option<Arc<BusModeControl>>),
    mut slot: LiveSlot,
) {
    let conn = NEXT_LIVE_CONN_ID.fetch_add(1, Ordering::Relaxed);
    slot.session = Some((conn, Instant::now()));
    eprintln!(
        "[INFO] Direct client connected: conn={conn} peer={}",
        slot.peer
    );
    let _tx_guard = TxControllerGuard {
        ctl: bus_mode.clone(),
        conn,
    };
    let mut tx_limiter = TxRateLimiter::new();
    if !send_live_text(&mut socket, hello).await {
        return;
    }
    let mut accum = ChronoAccumulator::new();
    let idle = tokio::time::sleep(LIVE_IDLE_TIMEOUT);
    tokio::pin!(idle);
    loop {
        tokio::select! {
            _ = &mut idle => break,
            changed = shutdown.changed() => {
                if changed.is_err() || *shutdown.borrow() {
                    break;
                }
            }
            msg = socket.recv() => {
                let Some(Ok(msg)) = msg else { return };
                idle.as_mut().reset(tokio::time::Instant::now() + LIVE_IDLE_TIMEOUT);
                match msg {
                    Message::Text(text) => {
                        let reply = match serde_json::from_str::<ClientMsg>(text.as_str()) {
                            Ok(cmsg) => match cmsg.msg_type.as_str() {
                                "PING" => Some(serde_json::json!({
                                    "type": "PONG",
                                    "timestampMs": cmsg.timestamp_ms.unwrap_or_else(unix_now_ms),
                                })),
                                "SET_BUS_MODE" => Some(
                                    handle_set_bus_mode(&state, bus_mode.as_deref(), conn, &cmsg)
                                        .await,
                                ),
                                "PANIC_STOP" => Some(bus_mode_json(match bus_mode.as_deref() {
                                    Some(ctl) => {
                                        eprintln!("[INFO] Remote Panic Stop requested: conn={conn}");
                                        ctl.panic_stop().await
                                    }
                                    None => unavailable_reply(&state, "bus mode control unavailable"),
                                })),
                                "TX_FRAME" => {
                                    handle_tx_frame(&state, bus_mode.as_ref(), conn, &mut tx_limiter, cmsg)
                                        .await
                                }
                                _ => None,
                            },
                            // Malformed TX_FRAME (e.g. a data byte > 255): still answer with its seq.
                            Err(e) => serde_json::from_str::<serde_json::Value>(text.as_str())
                                .ok()
                                .filter(|v| v["type"] == "TX_FRAME")
                                .map(|v| serde_json::json!({
                                    "type": "TX_ERROR",
                                    "seq": v["seq"].as_u64().unwrap_or(0),
                                    "error": format!("malformed TX_FRAME: {e}"),
                                })),
                        };
                        if let Some(reply) = reply {
                            if !send_live_text(&mut socket, reply.to_string()).await {
                                return;
                            }
                        }
                    }
                    Message::Close(_) => return,
                    _ => {}
                }
            }
            snap = rx.recv() => match snap {
                Ok(snap) => {
                    accum.push(&snap);
                    let (chrono, start, truncated) = accum.drain();
                    let mut frame = coalesce_and_convert_snapshot(&snap, chrono);
                    frame.chrono_seq_start = Some(start);
                    frame.chrono_truncated = Some(truncated);
                    let env = OutboundTelemetrySnapshotEnvelope {
                        msg_type: "TELEMETRY_SNAPSHOT",
                        snapshot: &frame,
                    };
                    let Ok(payload) = serde_json::to_string(&env) else { continue };
                    if !send_live_text(&mut socket, payload).await {
                        return;
                    }
                }
                Err(broadcast::error::RecvError::Lagged(_)) => {}
                Err(broadcast::error::RecvError::Closed) => break,
            }
        }
    }
    let _ = tokio::time::timeout(LIVE_SEND_TIMEOUT, socket.send(Message::Close(None))).await;
}

/// Builds the strictly Read-Only `axum` router exposing `GET /`, `GET /index.html`,
/// `GET /api/live`, `GET /api/status`, and `GET /api/health`. Only loopback `Host` headers are
/// accepted and no auth / `/ws/live` is configured (see [`spawn_web_status_server`]).
pub fn build_status_router(state: Arc<SharedAgentState>) -> Router {
    build_router(state, None, None, None, WebRoutes::All)
}

/// Same as [`build_status_router`], additionally accepting the bind address as `Host`.
pub fn build_status_router_for_bind(
    state: Arc<SharedAgentState>,
    bind_addr: &SocketAddr,
) -> Router {
    build_router(state, Some(bind_addr), None, None, WebRoutes::All)
}

/// Which route set one listener serves (`[web] ws_bind` splits browser HMI and desktop live stream).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum WebRoutes {
    /// One listener: every route (no `ws_bind`, or `ws_bind == bind`).
    #[default]
    All,
    /// Browser web UI: `/`, `/index.html`, `/api/health`, `/api/live`, `/api/status`.
    Hmi,
    /// Desktop live endpoint: `/ws/live`, `/api/health`.
    Live,
}

fn build_router(
    state: Arc<SharedAgentState>,
    bind_addr: Option<&SocketAddr>,
    token: Option<WebToken>,
    live: Option<LiveHub>,
    routes: WebRoutes,
) -> Router {
    let policy = HostPolicy {
        bind_host: bind_addr.and_then(bind_host_name).map(Arc::from),
        any_host: token.is_some() && bind_addr.is_some_and(|a| a.ip().is_unspecified()),
    };
    let mut protected = Router::new();
    let mut public = Router::new().route("/api/health", get(handle_get_health));
    if routes != WebRoutes::Live {
        protected = protected.merge(
            Router::new()
                .route("/api/live", get(handle_get_live))
                .route("/api/status", get(handle_get_status))
                .with_state(Arc::clone(&state)),
        );
        public = public
            .route("/", get(handle_get_index))
            .route("/index.html", get(handle_get_index));
    }
    if let Some(hub) = live.filter(|_| routes != WebRoutes::Hmi) {
        protected = protected.merge(
            Router::new()
                .route("/ws/live", get(handle_ws_live))
                .with_state(Arc::new(hub)),
        );
    }
    // `route_layer`: unknown paths stay 404 instead of 401 (split listeners have disjoint routes).
    let protected = protected.route_layer(middleware::from_fn_with_state(
        token.map(Arc::new),
        bearer_guard,
    ));
    public
        .with_state(state)
        .merge(protected)
        .layer(middleware::from_fn_with_state(policy, host_guard))
}

/// Optional extras for [`spawn_web_status_server`] (contract remote-device-v1 §2).
#[derive(Default)]
pub struct WebServerOptions {
    /// Bearer token for `/ws/live`, `/api/live`, `/api/status`.
    pub token: Option<WebToken>,
    /// Serve HTTPS / WSS with this config.
    pub tls: Option<Arc<ServerConfig>>,
    /// 60 Hz pipeline snapshots; enables `GET /ws/live`.
    pub snapshots: Option<broadcast::Receiver<TelemetrySnapshotDto>>,
    /// Enables `SET_BUS_MODE` on `/ws/live`.
    pub bus_mode: Option<Arc<BusModeControl>>,
    /// Route set served by this listener.
    pub routes: WebRoutes,
}

/// Binds a `TcpListener` on `bind_addr` and spawns the read-only `axum` server with clean graceful shutdown.
pub async fn spawn_web_status_server(
    bind_addr: &str,
    state: Arc<SharedAgentState>,
    shutdown_rx: watch::Receiver<bool>,
    opts: WebServerOptions,
) -> Result<(SocketAddr, JoinHandle<()>), std::io::Error> {
    let listener = TcpListener::bind(bind_addr).await?;
    let local_addr = listener.local_addr()?;
    let live = opts.snapshots.map(|snapshots| LiveHub {
        state: Arc::clone(&state),
        snapshots,
        shutdown: shutdown_rx.clone(),
        bus_mode: opts.bus_mode,
    });
    let router = build_router(state, Some(&local_addr), opts.token, live, opts.routes);

    let mut graceful_rx = shutdown_rx;
    let graceful = async move {
        if !*graceful_rx.borrow() {
            let _ = graceful_rx.changed().await;
        }
    };
    let handle = match opts.tls {
        None => tokio::spawn(async move {
            let _ = axum::serve(
                listener,
                router.into_make_service_with_connect_info::<LivePeer>(),
            )
            .with_graceful_shutdown(graceful)
            .await;
        }),
        Some(tls) => {
            let tls_listener = TlsListener::spawn(listener, TlsAcceptor::from(tls), local_addr);
            tokio::spawn(async move {
                let _ = axum::serve(
                    tls_listener,
                    router.into_make_service_with_connect_info::<LivePeer>(),
                )
                .with_graceful_shutdown(graceful)
                .await;
            })
        }
    };

    Ok((local_addr, handle))
}

/// `axum::serve` listener yielding completed TLS sessions. Handshakes run in their own tasks
/// (with a timeout) so one stalled client never blocks `accept`.
struct TlsListener {
    rx: mpsc::Receiver<(tokio_rustls::server::TlsStream<TcpStream>, SocketAddr)>,
    local_addr: SocketAddr,
}

impl TlsListener {
    fn spawn(listener: TcpListener, acceptor: TlsAcceptor, local_addr: SocketAddr) -> Self {
        let (tx, rx) = mpsc::channel(16);
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    // `axum::serve` dropped the listener (shutdown).
                    _ = tx.closed() => break,
                    res = listener.accept() => {
                        let Ok((tcp, peer)) = res else {
                            tokio::time::sleep(Duration::from_millis(50)).await;
                            continue;
                        };
                        let acceptor = acceptor.clone();
                        let tx = tx.clone();
                        tokio::spawn(async move {
                            if let Ok(Ok(tls)) =
                                tokio::time::timeout(TLS_HANDSHAKE_TIMEOUT, acceptor.accept(tcp)).await
                            {
                                let _ = tx.send((tls, peer)).await;
                            }
                        });
                    }
                }
            }
        });
        Self { rx, local_addr }
    }
}

impl axum::serve::Listener for TlsListener {
    type Io = tokio_rustls::server::TlsStream<TcpStream>;
    type Addr = SocketAddr;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        match self.rx.recv().await {
            Some(conn) => conn,
            None => std::future::pending().await,
        }
    }

    fn local_addr(&self) -> std::io::Result<Self::Addr> {
        Ok(self.local_addr)
    }
}

/// Self-signed agent web certificate + its pin (contract remote-device-v1 §2.4).
pub struct WebTlsMaterial {
    pub server_config: Arc<ServerConfig>,
    /// SHA-256 of the certificate DER, `AB:CD:…` (upper-case, colon-separated).
    pub fingerprint: String,
    pub dir: PathBuf,
}

/// `$XDG_STATE_HOME/nexuscan/web-tls`, else `~/.local/state/nexuscan/web-tls`.
pub fn default_web_tls_dir() -> PathBuf {
    let state_home = std::env::var_os("XDG_STATE_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME")
                .or_else(|| std::env::var_os("USERPROFILE"))
                .filter(|v| !v.is_empty())
                .map(|h| PathBuf::from(h).join(".local").join("state"))
        })
        // shortcut: no HOME at all (bare service env) falls back to the temp dir, so the cert
        // (and its fingerprint) may not survive a reboot; set [web] tls_dir in that case.
        .unwrap_or_else(std::env::temp_dir);
    state_home.join("nexuscan").join("web-tls")
}

/// Upper-case, colon-separated SHA-256 of `der`.
pub fn sha256_fingerprint(der: &[u8]) -> String {
    ring::digest::digest(&ring::digest::SHA256, der)
        .as_ref()
        .iter()
        .map(|b| format!("{b:02X}"))
        .collect::<Vec<_>>()
        .join(":")
}

/// Loads `{cert,key}.pem` from `dir`, generating a self-signed pair on first start
/// (SAN: `localhost` + `hostname`; trust comes from the fingerprint pin, not the SAN).
pub fn load_or_create_web_tls(dir: &Path, hostname: &str) -> std::io::Result<WebTlsMaterial> {
    let cert_path = dir.join("cert.pem");
    let key_path = dir.join("key.pem");
    if !(cert_path.is_file() && key_path.is_file()) {
        std::fs::create_dir_all(dir)?;
        let key = rcgen::KeyPair::generate().map_err(std::io::Error::other)?;
        let mut names = vec!["localhost".to_string()];
        if !hostname.is_empty() && !hostname.eq_ignore_ascii_case("localhost") {
            names.push(hostname.to_string());
        }
        let params = rcgen::CertificateParams::new(names)
            .or_else(|_| rcgen::CertificateParams::new(vec!["localhost".to_string()]))
            .map_err(std::io::Error::other)?;
        let cert = params.self_signed(&key).map_err(std::io::Error::other)?;
        write_private_file(&key_path, key.serialize_pem().as_bytes())?;
        std::fs::write(&cert_path, cert.pem())?;
    }
    let cert = CertificateDer::from_pem_file(&cert_path).map_err(std::io::Error::other)?;
    let key = PrivateKeyDer::from_pem_file(&key_path).map_err(std::io::Error::other)?;
    let fingerprint = sha256_fingerprint(&cert);
    let server_config = ServerConfig::builder_with_provider(Arc::new(
        tokio_rustls::rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .map_err(std::io::Error::other)?
    .with_no_client_auth()
    .with_single_cert(vec![cert], key)
    .map_err(std::io::Error::other)?;
    Ok(WebTlsMaterial {
        server_config: Arc::new(server_config),
        fingerprint,
        dir: dir.to_path_buf(),
    })
}

/// Writes `path` readable by the owner only (0600 on unix).
fn write_private_file(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write as _;
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        opts.mode(0o600);
        // A pre-existing (half-written) file keeps its old mode: tighten it before writing.
        if path.exists() {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
        }
    }
    opts.open(path)?.write_all(bytes)
}

/// Self-contained, 100% offline industrial dark-mode HTML5 Edge HMI (`GET /` & `GET /index.html`).
/// Strictly Read-Only: zero external CDN/font dependencies, zero `backdrop-blur`, crisp 1px borders,
/// `tabular-nums` monospace typography, byte-change bitmask highlights, and `PASSIVE LISTEN-ONLY LOCK` badge.
pub const EDGE_HMI_INDEX_HTML: &str = r##"<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>NexusCAN — Local Read-Only Edge HMI</title>
<style>
  :root {
    --bg-base: #090d12;
    --bg-panel: #111822;
    --bg-panel-alt: #0d131c;
    --bg-row-hover: #16202e;
    --border: #1e2a3a;
    --border-strong: #2a3a50;
    --text-primary: #e6edf5;
    --text-secondary: #93a4b8;
    --text-muted: #617388;
    --emerald: #10b981;
    --emerald-bg: #08291f;
    --emerald-border: #13684a;
    --amber: #f59e0b;
    --amber-bg: #2b1d06;
    --amber-border: #784f0e;
    --red: #ef4444;
    --red-bg: #2c0b0e;
    --red-border: #7f1d1d;
    --cyan: #38bdf8;
    --cyan-bg: #082436;
    --cyan-border: #0e5880;
    --mono: ui-monospace, SFMono-Regular, Menlo, Monaco, Consolas, "Liberation Mono", "Courier New", monospace;
    --sans: -apple-system, BlinkMacSystemFont, "Segoe UI", Roboto, Helvetica, Arial, sans-serif;
  }
  * { box-sizing: border-box; margin: 0; padding: 0; }
  html, body {
    background: var(--bg-base);
    color: var(--text-primary);
    font-family: var(--sans);
    font-size: 13px;
    line-height: 1.4;
    min-height: 100vh;
  }
  .tabular {
    font-family: var(--mono);
    font-variant-numeric: tabular-nums;
  }
  /* Top Industrial Header */
  .topbar {
    background: var(--bg-panel);
    border-bottom: 1px solid var(--border);
    padding: 10px 16px;
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    justify-content: space-between;
    gap: 10px;
  }
  .brand-group {
    display: flex;
    align-items: center;
    gap: 12px;
    flex-wrap: wrap;
  }
  .brand-title {
    font-family: var(--mono);
    font-weight: 700;
    font-size: 14px;
    letter-spacing: 0.04em;
    color: var(--text-primary);
    display: flex;
    align-items: center;
    gap: 8px;
  }
  .brand-dot {
    width: 8px;
    height: 8px;
    background: var(--emerald);
    display: inline-block;
  }
  .meta-pill {
    font-family: var(--mono);
    font-variant-numeric: tabular-nums;
    font-size: 11px;
    padding: 3px 8px;
    background: var(--bg-panel-alt);
    border: 1px solid var(--border);
    color: var(--text-secondary);
  }
  .badge {
    font-family: var(--mono);
    font-variant-numeric: tabular-nums;
    font-size: 11px;
    font-weight: 700;
    letter-spacing: 0.03em;
    padding: 3px 8px;
    border: 1px solid var(--border);
    display: inline-flex;
    align-items: center;
    gap: 6px;
  }
  .badge-safety {
    background: var(--emerald-bg);
    border-color: var(--emerald-border);
    color: var(--emerald);
  }
  .badge-online {
    background: var(--emerald-bg);
    border-color: var(--emerald-border);
    color: var(--emerald);
  }
  .badge-warn {
    background: var(--amber-bg);
    border-color: var(--amber-border);
    color: var(--amber);
  }
  .badge-danger {
    background: var(--red-bg);
    border-color: var(--red-border);
    color: var(--red);
  }
  .badge-info {
    background: var(--cyan-bg);
    border-color: var(--cyan-border);
    color: var(--cyan);
  }
  .status-cluster {
    display: flex;
    align-items: center;
    gap: 8px;
    flex-wrap: wrap;
  }
  /* Main Container */
  .container {
    padding: 14px 16px 28px;
    display: flex;
    flex-direction: column;
    gap: 14px;
  }
  /* 8-Card KPI Strip */
  .kpi-grid {
    display: grid;
    grid-template-columns: repeat(auto-fit, minmax(185px, 1fr));
    gap: 10px;
  }
  .kpi-card {
    background: var(--bg-panel);
    border: 1px solid var(--border);
    padding: 10px 12px;
    display: flex;
    flex-direction: column;
    gap: 4px;
  }
  .kpi-label {
    font-size: 10px;
    font-weight: 600;
    text-transform: uppercase;
    letter-spacing: 0.06em;
    color: var(--text-muted);
  }
  .kpi-value {
    font-family: var(--mono);
    font-variant-numeric: tabular-nums;
    font-size: 18px;
    font-weight: 700;
    color: var(--text-primary);
    white-space: nowrap;
    overflow: hidden;
    text-overflow: ellipsis;
  }
  .kpi-sub {
    font-family: var(--mono);
    font-variant-numeric: tabular-nums;
    font-size: 11px;
    color: var(--text-secondary);
    white-space: nowrap;
    overflow: hidden;
    text-overflow: ellipsis;
  }
  .load-track {
    width: 100%;
    height: 5px;
    background: var(--bg-base);
    border: 1px solid var(--border);
    margin-top: 3px;
  }
  .load-fill {
    height: 100%;
    width: 0%;
    background: var(--emerald);
  }
  /* Trace Panel */
  .panel {
    background: var(--bg-panel);
    border: 1px solid var(--border);
  }
  .panel-header {
    padding: 9px 12px;
    border-bottom: 1px solid var(--border);
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    justify-content: space-between;
    gap: 10px;
    background: var(--bg-panel-alt);
  }
  .panel-title {
    font-family: var(--mono);
    font-size: 12px;
    font-weight: 700;
    letter-spacing: 0.04em;
    text-transform: uppercase;
    color: var(--text-primary);
  }
  .controls {
    display: flex;
    align-items: center;
    gap: 8px;
    flex-wrap: wrap;
  }
  .search-input {
    background: var(--bg-base);
    border: 1px solid var(--border-strong);
    color: var(--text-primary);
    font-family: var(--mono);
    font-size: 12px;
    padding: 5px 9px;
    width: 240px;
    outline: none;
  }
  .search-input:focus {
    border-color: var(--cyan);
  }
  .btn {
    background: var(--bg-panel);
    border: 1px solid var(--border-strong);
    color: var(--text-primary);
    font-family: var(--mono);
    font-size: 11px;
    font-weight: 700;
    padding: 5px 10px;
    cursor: pointer;
  }
  .btn:hover {
    border-color: var(--cyan);
  }
  .btn-paused {
    background: var(--amber-bg);
    border-color: var(--amber-border);
    color: var(--amber);
  }
  .table-wrap {
    width: 100%;
    overflow-x: auto;
  }
  table {
    width: 100%;
    border-collapse: collapse;
    font-family: var(--mono);
    font-variant-numeric: tabular-nums;
    font-size: 12px;
  }
  thead th {
    text-align: left;
    padding: 7px 10px;
    font-size: 10px;
    text-transform: uppercase;
    letter-spacing: 0.06em;
    color: var(--text-muted);
    background: var(--bg-panel-alt);
    border-bottom: 1px solid var(--border);
    white-space: nowrap;
  }
  tbody tr {
    border-bottom: 1px solid var(--border);
  }
  tbody tr:hover {
    background: var(--bg-row-hover);
  }
  tbody td {
    padding: 6px 10px;
    vertical-align: top;
  }
  .col-nowrap {
    white-space: nowrap;
  }
  .tag {
    display: inline-block;
    font-size: 10px;
    padding: 1px 4px;
    margin-left: 4px;
    border: 1px solid var(--border-strong);
    color: var(--text-secondary);
  }
  .tag-fd {
    border-color: var(--cyan-border);
    color: var(--cyan);
    background: var(--cyan-bg);
  }
  .tag-ext {
    border-color: var(--amber-border);
    color: var(--amber);
  }
  .msg-name {
    color: var(--text-secondary);
    font-size: 11px;
    margin-left: 6px;
  }
  .health-dot {
    display: inline-block;
    width: 7px;
    height: 7px;
    margin-right: 5px;
    background: var(--text-muted);
  }
  .health-nominal { background: var(--emerald); }
  .health-jitterWarning { background: var(--amber); }
  .health-timeout { background: var(--red); }
  .hex-grid {
    display: flex;
    flex-wrap: wrap;
    gap: 3px;
    max-width: 480px;
  }
  .hex-byte {
    padding: 1px 4px;
    background: var(--bg-base);
    border: 1px solid var(--border);
    color: var(--text-primary);
  }
  .hex-changed {
    background: var(--cyan-bg);
    border-color: var(--cyan-border);
    color: var(--cyan);
    font-weight: 700;
  }
  .sig-list {
    display: flex;
    flex-wrap: wrap;
    gap: 4px 8px;
  }
  .sig-chip {
    padding: 1px 6px;
    background: var(--bg-base);
    border: 1px solid var(--border);
    font-size: 11px;
    color: var(--text-primary);
  }
  .sig-retained {
    opacity: 0.62;
  }
  .sig-oor {
    border-color: var(--red-border);
    color: var(--red);
  }
  .sig-id {
    color: var(--text-muted);
    margin-right: 3px;
  }
  .sig-val {
    color: var(--emerald);
    font-weight: 700;
  }
  .empty-state {
    padding: 24px 12px;
    text-align: center;
    color: var(--text-muted);
    font-family: var(--mono);
  }
  details.raw-json {
    background: var(--bg-panel);
    border: 1px solid var(--border);
  }
  details.raw-json summary {
    padding: 9px 12px;
    cursor: pointer;
    font-family: var(--mono);
    font-size: 11px;
    font-weight: 700;
    color: var(--text-secondary);
    background: var(--bg-panel-alt);
    user-select: none;
  }
  details.raw-json pre {
    padding: 12px;
    font-family: var(--mono);
    font-variant-numeric: tabular-nums;
    font-size: 11px;
    color: var(--text-secondary);
    overflow-x: auto;
    border-top: 1px solid var(--border);
  }
</style>
</head>
<body>
  <header class="topbar">
    <div class="brand-group">
      <div class="brand-title">
        <span class="brand-dot"></span>
        <span>NexusCAN EDGE HMI</span>
      </div>
      <span class="badge badge-safety" title="Hardware CAN channel is locked to passive Listen-Only observation; TX is disabled at compile &amp; runtime">
        PASSIVE LISTEN-ONLY LOCK &middot; LISTEN-ONLY (TX LOCKED)
      </span>
      <span class="meta-pill" id="hdr-agent">Agent: --</span>
      <span class="meta-pill" id="hdr-host">Host: --</span>
      <span class="meta-pill" id="hdr-ver">v0.1.0-cli</span>
    </div>
    <div class="status-cluster">
      <span class="badge badge-warn" id="hdr-cloud">CLOUD: CONNECTING</span>
      <span class="meta-pill" id="hdr-hz">Target: -- Hz</span>
      <span class="meta-pill" id="hdr-rtt">RTT: -- ms</span>
      <span class="badge" id="hdr-capture">CAPTURE: IDLE</span>
      <span class="meta-pill" id="hdr-uptime">Up: 0s</span>
    </div>
  </header>

  <main class="container">
    <section class="kpi-grid">
      <div class="kpi-card">
        <div class="kpi-label">RX Frame Rate</div>
        <div class="kpi-value" id="kpi-fps">0 fps</div>
        <div class="kpi-sub" id="kpi-iface">can0 &middot; 500 kbps</div>
      </div>
      <div class="kpi-card">
        <div class="kpi-label">Bus Load (%)</div>
        <div class="kpi-value" id="kpi-load">0.0%</div>
        <div class="load-track"><div class="load-fill" id="kpi-load-bar"></div></div>
      </div>
      <div class="kpi-card">
        <div class="kpi-label">Total RX Frames</div>
        <div class="kpi-value" id="kpi-total-rx">0</div>
        <div class="kpi-sub" id="kpi-fwd">Forwarded: 0 snaps</div>
      </div>
      <div class="kpi-card">
        <div class="kpi-label">Active CAN IDs</div>
        <div class="kpi-value" id="kpi-active-ids">0</div>
        <div class="kpi-sub" id="kpi-bus-state">Bus: --</div>
      </div>
      <div class="kpi-card">
        <div class="kpi-label">Decoded Signals</div>
        <div class="kpi-value" id="kpi-signals">0</div>
        <div class="kpi-sub">Coalesced + Retained Mux</div>
      </div>
      <div class="kpi-card">
        <div class="kpi-label">Dropped Frames</div>
        <div class="kpi-value" id="kpi-dropped">0</div>
        <div class="kpi-sub" id="kpi-err-cnt">TEC: 0 / REC: 0</div>
      </div>
      <div class="kpi-card">
        <div class="kpi-label">Active Database</div>
        <div class="kpi-value" id="kpi-db" style="font-size:14px">Raw Hex Mode</div>
        <div class="kpi-sub" id="kpi-fd-mode">CAN-FD: --</div>
      </div>
      <div class="kpi-card">
        <div class="kpi-label">Blocked Actuation Attempts</div>
        <div class="kpi-value" id="kpi-sec">0</div>
        <div class="kpi-sub" id="kpi-reconn">Reconnects: 0</div>
      </div>
    </section>

    <section class="panel">
      <div class="panel-header">
        <div class="panel-title">Live Overwrite CAN / CAN-FD Trace Table (<span id="row-count">0</span> IDs)</div>
        <div class="controls">
          <span class="meta-pill" id="poll-state">Polling 250ms</span>
          <input type="text" id="filter-input" class="search-input" placeholder="Filter ID (0x101), Hex, Msg, Signal...">
          <button type="button" id="pause-btn" class="btn">Pause UI</button>
        </div>
      </div>
      <div class="table-wrap">
        <table>
          <thead>
            <tr>
              <th>Bus</th>
              <th>CAN ID</th>
              <th>DLC / Count</th>
              <th>Cycle (ms) / Hz</th>
              <th>Payload (Hex &middot; 300ms Delta Highlight)</th>
              <th>Decoded Signals (Read-Only)</th>
            </tr>
          </thead>
          <tbody id="trace-tbody">
            <tr><td colspan="6" class="empty-state">Waiting for live telemetry from /api/live...</td></tr>
          </tbody>
        </table>
      </div>
    </section>

    <details class="raw-json">
      <summary>Raw /api/status Diagnostic JSON</summary>
      <pre id="raw-status-pre">{}</pre>
    </details>
  </main>

<script>
(function() {
  "use strict";
  var uiPaused = false;
  var inFlight = false;
  var lastData = null;

  var pauseBtn = document.getElementById("pause-btn");
  var filterInput = document.getElementById("filter-input");
  var pollStateEl = document.getElementById("poll-state");

  function esc(str) {
    return String(str == null ? "" : str)
      .replace(/&/g, "&amp;")
      .replace(/</g, "&lt;")
      .replace(/>/g, "&gt;")
      .replace(/"/g, "&quot;");
  }

  function fmtUptime(secs) {
    var s = Math.max(0, Number(secs) || 0);
    var h = Math.floor(s / 3600);
    var m = Math.floor((s % 3600) / 60);
    var r = Math.floor(s % 60);
    if (h > 0) return h + "h " + m + "m " + r + "s";
    if (m > 0) return m + "m " + r + "s";
    return r + "s";
  }

  function fmtHexId(arbId, isExt) {
    var hex = (Number(arbId) >>> 0).toString(16).toUpperCase();
    var pad = isExt ? 8 : 3;
    while (hex.length < pad) hex = "0" + hex;
    return "0x" + hex;
  }

  function fmtByte(b) {
    var s = (Number(b) & 0xFF).toString(16).toUpperCase();
    return s.length < 2 ? "0" + s : s;
  }

  function isByteChanged(idx, lo, hi) {
    if (idx < 32) {
      return (((lo >>> 0) >>> idx) & 1) === 1;
    }
    if (idx < 64) {
      return (((hi >>> 0) >>> (idx - 32)) & 1) === 1;
    }
    return false;
  }

  function fmtNum(v) {
    var n = Number(v);
    if (!isFinite(n)) return "0";
    if (Math.abs(n - Math.round(n)) < 1e-6) return String(Math.round(n));
    return n.toFixed(3).replace(/\.?0+$/, "");
  }

  pauseBtn.addEventListener("click", function() {
    uiPaused = !uiPaused;
    pauseBtn.textContent = uiPaused ? "Resume UI" : "Pause UI";
    pauseBtn.className = uiPaused ? "btn btn-paused" : "btn";
    pollStateEl.textContent = uiPaused ? "UI Paused" : "Polling 250ms";
    if (!uiPaused && lastData) {
      renderAll(lastData);
    }
  });

  filterInput.addEventListener("input", function() {
    if (lastData) renderTable(lastData);
  });

  function renderAll(payload) {
    var st = payload.status || {};
    var buses = payload.buses || [];
    var frames = payload.frames || [];

    document.getElementById("hdr-agent").textContent = "Agent: " + (st.agentName || "--");
    document.getElementById("hdr-host").textContent = "Host: " + (st.hostname || "--");
    document.getElementById("hdr-ver").textContent = st.version || "0.1.0-cli";

    var cloudEl = document.getElementById("hdr-cloud");
    if (st.tokenRevoked) {
      cloudEl.textContent = "CLOUD: TOKEN REVOKED";
      cloudEl.className = "badge badge-danger";
    } else if (st.cloudConnected) {
      cloudEl.textContent = "CLOUD: CONNECTED";
      cloudEl.className = "badge badge-online";
    } else {
      cloudEl.textContent = "CLOUD: RECONNECTING";
      cloudEl.className = "badge badge-warn";
    }

    document.getElementById("hdr-hz").textContent = "Target: " + (st.targetHz || 0) + " Hz";
    document.getElementById("hdr-rtt").textContent = "RTT: " + (st.latencyMs || 0) + " ms";

    var capEl = document.getElementById("hdr-capture");
    if (st.capturing) {
      var sid = st.activeSessionId ? " (" + st.activeSessionId.slice(0, 8) + ")" : "";
      capEl.textContent = "CAPTURE: ACTIVE" + sid + " [" + (st.capturedFramesCount || 0) + "]";
      capEl.className = "badge badge-info";
    } else {
      capEl.textContent = "CAPTURE: IDLE";
      capEl.className = "badge";
    }

    document.getElementById("hdr-uptime").textContent = "Up: " + fmtUptime(st.uptimeSecs);

    document.getElementById("kpi-fps").textContent = Math.round(st.fpsRx || 0).toLocaleString() + " fps";
    document.getElementById("kpi-iface").textContent =
      (st.interface || "--") + " \u00b7 " + Math.round((st.bitrate || 0) / 1000) + " kbps";

    var loadPct = Math.min(100, Math.max(0, Number(st.estimatedBusLoadPct) || 0));
    document.getElementById("kpi-load").textContent = loadPct.toFixed(1) + "%";
    var loadBar = document.getElementById("kpi-load-bar");
    loadBar.style.width = loadPct.toFixed(1) + "%";
    loadBar.style.background = loadPct > 80 ? "var(--red)" : (loadPct > 50 ? "var(--amber)" : "var(--emerald)");

    document.getElementById("kpi-total-rx").textContent = Number(st.totalFramesRx || 0).toLocaleString();
    document.getElementById("kpi-fwd").textContent =
      "Forwarded: " + Number(st.snapshotsForwarded || 0).toLocaleString() + " snaps";

    document.getElementById("kpi-active-ids").textContent = String(frames.length);
    var b0 = buses[0];
    document.getElementById("kpi-bus-state").textContent = b0
      ? ("Bus 0: " + String(b0.busState || "active").toUpperCase() + " (RO)")
      : "Bus 0: LISTEN-ONLY";

    document.getElementById("kpi-signals").textContent = Number(st.decodedSignalsCount || 0).toLocaleString();
    document.getElementById("kpi-dropped").textContent = Number(st.droppedFrames || 0).toLocaleString();
    document.getElementById("kpi-err-cnt").textContent = b0
      ? ("TEC: " + (b0.txErrorCount || 0) + " / REC: " + (b0.rxErrorCount || 0))
      : "TEC: 0 / REC: 0";

    document.getElementById("kpi-db").textContent = st.activeDbName || "Raw Hex Mode";
    document.getElementById("kpi-fd-mode").textContent = st.enableFd
      ? ("CAN-FD @ " + Math.round((st.dataBitrate || 0) / 1000) + " kbps")
      : "Classical CAN 2.0";

    var secVal = Number(st.securityViolationsRejected || 0);
    var secEl = document.getElementById("kpi-sec");
    secEl.textContent = String(secVal);
    secEl.style.color = secVal > 0 ? "var(--amber)" : "var(--text-primary)";
    document.getElementById("kpi-reconn").textContent =
      "Reconnects: " + Number(st.reconnectAttempts || 0).toLocaleString();

    document.getElementById("raw-status-pre").textContent = JSON.stringify(st, null, 2);

    renderTable(payload);
  }

  function renderTable(payload) {
    var frames = payload.frames || [];
    var buses = payload.buses || [];
    var msgNames = payload.messageNames || {};
    var sigCatalog = payload.signalCatalog || {};
    var q = (filterInput.value || "").trim().toLowerCase();

    var busChannelMap = {};
    for (var b = 0; b < buses.length; b++) {
      busChannelMap[buses[b].busId] = buses[b].channelName || ("bus" + buses[b].busId);
    }

    var filtered = [];
    for (var i = 0; i < frames.length; i++) {
      var f = frames[i];
      var hexId = fmtHexId(f.arbId, f.isExtended);
      var mName = msgNames[f.messageKey] || "";
      var rawHexStr = "";
      var rb = f.rawBytes || [];
      for (var k = 0; k < rb.length; k++) {
        rawHexStr += (k > 0 ? " " : "") + fmtByte(rb[k]);
      }
      if (q) {
        var match = hexId.toLowerCase().indexOf(q) !== -1 ||
          String(f.arbId).indexOf(q) !== -1 ||
          mName.toLowerCase().indexOf(q) !== -1 ||
          rawHexStr.toLowerCase().indexOf(q) !== -1;
        if (!match && f.signals) {
          for (var sIdx = 0; sIdx < f.signals.length; sIdx++) {
            var sid = f.signals[sIdx].signalId;
            var meta = sigCatalog[sid];
            if (String(sid).indexOf(q) !== -1 || (meta && meta.name.toLowerCase().indexOf(q) !== -1)) {
              match = true;
              break;
            }
          }
        }
        if (!match) continue;
      }
      filtered.push({ frame: f, hexId: hexId, msgName: mName });
    }

    document.getElementById("row-count").textContent = String(filtered.length);
    var tbody = document.getElementById("trace-tbody");

    if (filtered.length === 0) {
      tbody.innerHTML = '<tr><td colspan="6" class="empty-state">' +
        (frames.length === 0 ? "No CAN / CAN-FD frames received yet on passive bus." : "No frames match current filter.") +
        "</td></tr>";
      return;
    }

    var html = "";
    for (var r = 0; r < filtered.length; r++) {
      var item = filtered[r];
      var fr = item.frame;
      var chLabel = busChannelMap[fr.busId] || ("B" + fr.busId);

      var tags = fr.isExtended ? '<span class="tag tag-ext">EXT</span>' : '<span class="tag">STD</span>';
      if (fr.isFd) tags += '<span class="tag tag-fd">' + (fr.isBrs ? "FD+BRS" : "FD") + "</span>";
      var nameSpan = item.msgName ? '<span class="msg-name">' + esc(item.msgName) + "</span>" : "";

      var healthCls = "health-dot health-" + esc(fr.cycleHealth || "unconfigured");
      var cycText = (Number(fr.cycleMs) || 0).toFixed(1) + " ms / " + (Number(fr.frequencyHz) || 0).toFixed(1) + " Hz";

      var bytesHtml = '<div class="hex-grid">';
      var bytesArr = fr.rawBytes || [];
      for (var bi = 0; bi < bytesArr.length; bi++) {
        var changed = isByteChanged(bi, fr.changedBytesLo || 0, fr.changedBytesHi || 0);
        bytesHtml += '<span class="hex-byte' + (changed ? " hex-changed" : "") + '">' + fmtByte(bytesArr[bi]) + "</span>";
      }
      if (bytesArr.length === 0) bytesHtml += '<span class="sig-id">--</span>';
      bytesHtml += "</div>";

      var sigsHtml = "";
      var sigs = fr.signals || [];
      if (sigs.length === 0) {
        sigsHtml = '<span class="sig-id">--</span>';
      } else {
        sigsHtml = '<div class="sig-list">';
        for (var si = 0; si < sigs.length; si++) {
          var sg = sigs[si];
          var sm = sigCatalog[sg.signalId];
          var cls = "sig-chip" + (!sg.activeInLastFrame ? " sig-retained" : "") + (sg.outOfRange ? " sig-oor" : "");
          var label = sm ? ("#" + sg.signalId + " " + esc(sm.name)) : ("#" + sg.signalId);
          var unit = (sm && sm.unit) ? (" " + esc(sm.unit)) : "";
          sigsHtml += '<span class="' + cls + '"><span class="sig-id">' + label + ':</span><span class="sig-val">' +
            fmtNum(sg.physicalValue) + unit + '</span> <span class="sig-id">(raw=' + sg.rawInt + ")</span></span>";
        }
        sigsHtml += "</div>";
      }

      html += "<tr>" +
        '<td class="col-nowrap">' + esc(chLabel) + "</td>" +
        '<td class="col-nowrap"><strong>' + esc(item.hexId) + "</strong>" + tags + nameSpan + "</td>" +
        '<td class="col-nowrap">' + (fr.dlc || 0) + ' B <span class="sig-id">(' + Number(fr.rxCount || 0).toLocaleString() + ")</span></td>" +
        '<td class="col-nowrap"><span class="' + healthCls + '"></span>' + cycText + "</td>" +
        "<td>" + bytesHtml + "</td>" +
        "<td>" + sigsHtml + "</td>" +
        "</tr>";
    }
    tbody.innerHTML = html;
  }

  // Web token from the URL fragment (`#token=...`): never sent in the request line or Referer.
  var authHeaders = {};
  var tokenMatch = /(?:^|[#&])token=([^&]+)/.exec(window.location.hash);
  if (tokenMatch) {
    authHeaders["Authorization"] = "Bearer " + decodeURIComponent(tokenMatch[1]);
  }

  async function pollLive() {
    if (inFlight) return;
    inFlight = true;
    try {
      var res = await fetch("/api/live", { cache: "no-store", headers: authHeaders });
      if (res.ok) {
        var json = await res.json();
        lastData = json;
        if (!uiPaused) {
          renderAll(json);
          pollStateEl.textContent = "Live (250ms)";
        }
      } else {
        pollStateEl.textContent = "HTTP " + res.status;
      }
    } catch (_e) {
      pollStateEl.textContent = "Agent Offline";
    } finally {
      inFlight = false;
    }
  }

  pollLive();
  setInterval(pollLive, 250);
})();
</script>
</body>
</html>
"##;

#[cfg(test)]
mod host_guard_tests {
    use super::*;

    #[test]
    fn host_allowlist_blocks_dns_rebinding() {
        for ok in [
            "localhost",
            "localhost:8080",
            "127.0.0.1:9",
            "[::1]",
            "[::1]:80",
        ] {
            assert!(web_host_allowed(ok, None), "{ok}");
        }
        for bad in [
            "evil.example",
            "evil.example:8080",
            "localhost.evil.example",
            "",
            "127.0.0.1:x",
            "::1",
        ] {
            assert!(!web_host_allowed(bad, None), "{bad}");
        }
        let lan: SocketAddr = "10.0.0.7:8080".parse().unwrap();
        let bind = bind_host_name(&lan);
        assert!(web_host_allowed("10.0.0.7:8080", bind.as_deref()));
        assert!(!web_host_allowed("10.0.0.8:8080", bind.as_deref()));
        assert_eq!(bind_host_name(&"0.0.0.0:1".parse().unwrap()), None);
    }
}

#[cfg(test)]
mod remote_tx_tests {
    use super::*;

    #[test]
    fn tx_rate_limiter_caps_per_second_window() {
        let mut l = TxRateLimiter::new();
        let t0 = l.window_start;
        assert!((0..TX_RATE_LIMIT_PER_SEC).all(|_| l.allow(t0)));
        assert!(!l.allow(t0 + Duration::from_millis(999)));
        assert_eq!(l.dropped, 1);
        assert!(l.allow(t0 + Duration::from_secs(1)));
        l.dropped = 0; // silence the Drop log in tests
    }
}
