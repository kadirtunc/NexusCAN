//! Remote agent source (`remote_direct:<host[:port]>`, contract remote-device-v1 §3): watches the
//! bus of a remote `nexuscan agent` over its `/ws/live` WebSocket as a local channel (TX only once the agent accepts Arm).
//!
//! - Transport: `wss://` (default) with SHA-256 certificate fingerprint pinning, or `ws://`
//!   (explicit prefix, plaintext for trusted VPNs). `Authorization: Bearer <token>`.
//! - A background reader thread owns the socket (non-blocking + `poll`/`WSAPoll`, never
//!   `SO_RCVTIMEO` while streaming, same reason as the CANsub channel: Windows os error 997),
//!   sends `PING` every 3 s, reconnects with 1 s → 10 s backoff on transient loss, and pushes
//!   converted [`RawCanFrame`]s into a bounded queue that [`CanChannel::recv_batch`] drains.
//! - 401/403/404 and TLS pin failures are permanent: the channel reports
//!   [`BusState::Disconnected`] with a [`CanChannel::disconnect_reason`].
//! - The token is never logged, formatted with `Debug`, or put into an error message.
//! - Bus mode (remote-agent-hw-mode-v1 §2): owned by the agent, never changed from here. After
//!   every (re)connect the HELLO `listenOnly` / `swAllowTx` are recorded (missing = Listen-Only /
//!   TX locked; no HELLO within 5 s = Listen-Only) and reported via
//!   [`CanChannel::remote_agent_mode`]. `ChannelConfig::listen_only` is not sent to the agent.
//! - Remote TX (contract remote-tx-v1 §3): [`CanChannel::set_tx_armed`] asks the agent
//!   (`SET_BUS_MODE{armTx}`, ≤ 2 s); `send_frame` only queues (bounded, never blocks) and the
//!   reader writes `TX_FRAME`. A reconnect drops the channel to disarmed (no auto re-arm).
//!   `isTx` frames from the agent are not delivered: the pipeline makes its own TX row.
//!
//! `remote_cloud:` ids are routed here too but are not implemented yet.

use std::io::{self, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicU8, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crossbeam_channel::{bounded, Receiver, RecvTimeoutError, Sender, TrySendError};
use nexus_core::frame::{RawCanFrame, FLAG_BRS, FLAG_EXTENDED, FLAG_FD, FLAG_RTR, FLAG_TX};
use nexus_core::time::now_monotonic_us;
use parking_lot::Mutex;
use rustix::event::{poll, PollFd, PollFlags, Timespec};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{
    ring as ring_provider, verify_tls12_signature, verify_tls13_signature, CryptoProvider,
};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{ClientConfig, ClientConnection, DigitallySignedStruct, SignatureScheme, StreamOwned};
use tungstenite::client::IntoClientRequest;
use tungstenite::handshake::HandshakeError;
use tungstenite::http::HeaderValue;
use tungstenite::protocol::WebSocketConfig;
use tungstenite::{Message, WebSocket};

use super::remote_wire::{Envelope, WireDecoder};
use crate::dto::{AdapterCapabilitiesDto, DeviceDescriptorDto};
use crate::error::AdapterError;
use crate::traits::{
    AdapterCapabilities, AdapterDriver, BusHealthSnapshot, BusState, CanChannel, CanFilter,
    ChannelConfig, DeviceDescriptor, ListenOnlyEnforcement, RemoteAgentMode,
};

/// [`AdapterDriver::driver_id`] of the remote agent driver.
pub const REMOTE_DIRECT_DRIVER_ID: &str = "remote_direct";
/// Device-id prefix of remote agent sources.
pub const REMOTE_DIRECT_PREFIX: &str = "remote_direct:";
/// Device-id prefix of cloud live sources (not implemented yet).
pub const REMOTE_CLOUD_PREFIX: &str = "remote_cloud:";

const DEFAULT_PORT: u16 = 8080;
const WS_PATH: &str = "/ws/live";
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const POLL: Duration = Duration::from_millis(20);
const PING_EVERY: Duration = Duration::from_secs(3);
/// Budget for the agent's HELLO after every (re)connect.
const MODE_REPLY_TIMEOUT: Duration = Duration::from_secs(5);
/// The agent streams 60 Hz snapshots; this much silence means a dead path (VPN drop without RST).
const SILENCE_RECONNECT: Duration = Duration::from_secs(10);
const BACKOFF_MIN: Duration = Duration::from_secs(1);
const BACKOFF_MAX: Duration = Duration::from_secs(10);
const QUEUE_CAPACITY: usize = 65_536;
/// Wait for the agent's `BUS_MODE` answer to an arm request.
const ARM_REPLY_TIMEOUT: Duration = Duration::from_secs(2);
/// Outbound `TX_FRAME` queue; full → `send_frame` errors immediately.
const TX_QUEUE_CAPACITY: usize = 1_024;
const TX_ERROR_LOG_EVERY: Duration = Duration::from_secs(1);
const CLOSE_BUDGET: Duration = Duration::from_millis(100);
const MAX_WS_MESSAGE: usize = 16 * 1024 * 1024;

/// Read-only remote agent driver. No discovery: profiles are entered manually.
#[derive(Debug, Default)]
pub struct RemoteDirectDriver;

impl RemoteDirectDriver {
    pub fn new() -> Self {
        Self
    }
}

impl AdapterDriver for RemoteDirectDriver {
    fn driver_id(&self) -> &'static str {
        REMOTE_DIRECT_DRIVER_ID
    }

    fn display_name(&self) -> &'static str {
        "Remote agent (direct)"
    }

    fn discover_devices(&self) -> Result<Vec<DeviceDescriptor>, AdapterError> {
        Ok(Vec::new())
    }

    fn open_channel(
        &self,
        device: &DeviceDescriptor,
        config: &ChannelConfig,
    ) -> Result<Box<dyn CanChannel>, AdapterError> {
        open_by_device_id(&device.device_id, config)
    }
}

/// Opens a `remote_direct:` source (`remote_cloud:` → not implemented error).
pub fn open_by_device_id(
    device_id: &str,
    config: &ChannelConfig,
) -> Result<Box<dyn CanChannel>, AdapterError> {
    open_with_mode_timeout(device_id, config, MODE_REPLY_TIMEOUT)
}

fn open_with_mode_timeout(
    device_id: &str,
    config: &ChannelConfig,
    mode_timeout: Duration,
) -> Result<Box<dyn CanChannel>, AdapterError> {
    let device_id = device_id.trim();
    if device_id.starts_with(REMOTE_CLOUD_PREFIX) {
        return Err(AdapterError::Driver(
            "remote_cloud: cloud live sources are not implemented yet".into(),
        ));
    }
    let suffix = device_id
        .strip_prefix(REMOTE_DIRECT_PREFIX)
        .ok_or_else(|| AdapterError::DeviceNotFound(device_id.to_string()))?;
    let token = config
        .remote_token
        .as_deref()
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .ok_or_else(|| {
            AdapterError::Driver(
                "remote agent token is missing; add the agent web token to the connection profile"
                    .into(),
            )
        })?
        .to_string();
    let pin = config
        .remote_tls_fingerprint
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(parse_fingerprint)
        .transpose()?;
    let host = config
        .network_host
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(suffix);
    let params = Params {
        target: parse_target(host)?,
        token,
        pin,
        mode_timeout,
    };
    RemoteChannel::open(device_id, params, config.bus_id)
        .map(|c| Box::new(c) as Box<dyn CanChannel>)
}

// ---------------------------------------------------------------------------------------------
// Target / fingerprint parsing
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
struct Target {
    tls: bool,
    /// Host name or IP literal without brackets.
    host: String,
    port: u16,
    /// URL authority (`host:port`, `[v6]:port`).
    authority: String,
}

/// `[ws://|wss://]host[:port][/]`, `[v6][:port]`, or a bare IPv6 literal. Default: wss, port 8080.
fn parse_target(raw: &str) -> Result<Target, AdapterError> {
    let bad = || AdapterError::Driver(format!("invalid remote agent address {raw:?}"));
    let s = raw.trim();
    let (tls, s) = if let Some(r) = s.strip_prefix("ws://") {
        (false, r)
    } else {
        (true, s.strip_prefix("wss://").unwrap_or(s))
    };
    let s = s.trim_end_matches('/');
    let (host, port) = if let Some(rest) = s.strip_prefix('[') {
        let (h, tail) = rest.split_once(']').ok_or_else(bad)?;
        match tail {
            "" => (h, DEFAULT_PORT),
            t => (
                h,
                t.strip_prefix(':')
                    .and_then(|p| p.parse().ok())
                    .ok_or_else(bad)?,
            ),
        }
    } else if s.matches(':').count() == 1 {
        let (h, p) = s.split_once(':').ok_or_else(bad)?;
        (h, p.parse().map_err(|_| bad())?)
    } else {
        (s, DEFAULT_PORT)
    };
    if host.is_empty() || port == 0 || host.contains(['/', ' ', '@']) {
        return Err(bad());
    }
    let authority = if host.contains(':') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    };
    Ok(Target {
        tls,
        host: host.to_string(),
        port,
        authority,
    })
}

/// `"AB:CD:…"` or plain hex, case-insensitive, 32 bytes.
fn parse_fingerprint(s: &str) -> Result<[u8; 32], AdapterError> {
    let hex: Vec<u8> = s
        .bytes()
        .filter(|b| *b != b':' && !b.is_ascii_whitespace())
        .collect();
    let bad = || {
        AdapterError::Driver(format!(
            "invalid agent TLS fingerprint {s:?} (expected 32-byte SHA-256 hex)"
        ))
    };
    if hex.len() != 64 {
        return Err(bad());
    }
    let mut out = [0u8; 32];
    for (i, pair) in hex.chunks(2).enumerate() {
        let txt = std::str::from_utf8(pair).map_err(|_| bad())?;
        out[i] = u8::from_str_radix(txt, 16).map_err(|_| bad())?;
    }
    Ok(out)
}

/// Upper-case, `:`-separated (same format the agent prints at startup).
fn format_fingerprint(fp: &[u8; 32]) -> String {
    fp.iter()
        .map(|b| format!("{b:02X}"))
        .collect::<Vec<_>>()
        .join(":")
}

// ---------------------------------------------------------------------------------------------
// TLS: fingerprint pin verifier
// ---------------------------------------------------------------------------------------------

/// Accepts exactly the pinned end-entity certificate (no chain / name check, §3.3); handshake
/// signatures are still verified with the ring provider. Records the observed fingerprint so a
/// failed handshake can report it.
#[derive(Debug)]
struct PinVerifier {
    pin: Option<[u8; 32]>,
    seen: Mutex<Option<[u8; 32]>>,
    provider: Arc<CryptoProvider>,
}

impl ServerCertVerifier for PinVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        let mut fp = [0u8; 32];
        fp.copy_from_slice(
            ring::digest::digest(&ring::digest::SHA256, end_entity.as_ref()).as_ref(),
        );
        *self.seen.lock() = Some(fp);
        if self.pin == Some(fp) {
            Ok(ServerCertVerified::assertion())
        } else {
            Err(rustls::Error::General(
                "agent certificate does not match the pinned fingerprint".into(),
            ))
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls12_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls13_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}

// ---------------------------------------------------------------------------------------------
// Connection
// ---------------------------------------------------------------------------------------------

/// Connect parameters. No `Debug`: holds the token.
struct Params {
    target: Target,
    token: String,
    pin: Option<[u8; 32]>,
    mode_timeout: Duration,
}

enum Conn {
    Plain(TcpStream),
    Tls(Box<StreamOwned<ClientConnection, TcpStream>>),
}

impl Conn {
    fn tcp(&self) -> &TcpStream {
        match self {
            Self::Plain(s) => s,
            Self::Tls(s) => &s.sock,
        }
    }
}

impl Read for Conn {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Plain(s) => s.read(buf),
            Self::Tls(s) => s.read(buf),
        }
    }
}

impl Write for Conn {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Self::Plain(s) => s.write(buf),
            Self::Tls(s) => s.write(buf),
        }
    }
    fn flush(&mut self) -> io::Result<()> {
        match self {
            Self::Plain(s) => s.flush(),
            Self::Tls(s) => s.flush(),
        }
    }
}

type Ws = WebSocket<Conn>;

/// Connect failure; `permanent` = never retried (auth / pin).
struct ConnectError {
    msg: String,
    permanent: bool,
}

impl ConnectError {
    fn transient(msg: String) -> Self {
        Self {
            msg,
            permanent: false,
        }
    }
    fn permanent(msg: String) -> Self {
        Self {
            msg,
            permanent: true,
        }
    }
}

fn ws_config() -> WebSocketConfig {
    WebSocketConfig::default()
        .max_message_size(Some(MAX_WS_MESSAGE))
        .max_frame_size(Some(MAX_WS_MESSAGE))
}

/// TCP (+ TLS) connect and WebSocket upgrade, bounded by [`CONNECT_TIMEOUT`] per step. Returns a
/// non-blocking socket.
fn connect(p: &Params) -> Result<Ws, ConnectError> {
    let t = &p.target;
    let addrs = (t.host.as_str(), t.port)
        .to_socket_addrs()
        .map_err(|e| ConnectError::transient(format!("cannot resolve {}: {e}", t.host)))?;
    let mut last = None;
    let mut tcp = None;
    for a in addrs {
        match TcpStream::connect_timeout(&a, CONNECT_TIMEOUT) {
            Ok(s) => {
                tcp = Some(s);
                break;
            }
            Err(e) => last = Some(e),
        }
    }
    let tcp = tcp.ok_or_else(|| {
        ConnectError::transient(match last {
            Some(e) => format!("cannot connect to {}: {e}", t.authority),
            None => format!("{}: no address", t.host),
        })
    })?;
    let io_err = |e: io::Error| ConnectError::transient(format!("{}: {e}", t.authority));
    tcp.set_nodelay(true).map_err(io_err)?;
    tcp.set_read_timeout(Some(CONNECT_TIMEOUT))
        .map_err(io_err)?;
    tcp.set_write_timeout(Some(CONNECT_TIMEOUT))
        .map_err(io_err)?;

    let conn = if t.tls {
        Conn::Tls(Box::new(tls_handshake(p, tcp)?))
    } else {
        Conn::Plain(tcp)
    };

    let scheme = if t.tls { "wss" } else { "ws" };
    let mut request = format!("{scheme}://{}{WS_PATH}", t.authority)
        .into_client_request()
        .map_err(|e| ConnectError::permanent(format!("invalid remote agent URL: {e}")))?;
    let auth = HeaderValue::from_str(&format!("Bearer {}", p.token)).map_err(|_| {
        ConnectError::permanent("remote agent token contains invalid characters".into())
    })?;
    request.headers_mut().insert("Authorization", auth);

    match tungstenite::client::client_with_config(request, conn, Some(ws_config())) {
        Ok((ws, _resp)) => {
            ws.get_ref().tcp().set_nonblocking(true).map_err(io_err)?;
            Ok(ws)
        }
        Err(HandshakeError::Interrupted(_)) => Err(ConnectError::transient(format!(
            "WebSocket upgrade to {} timed out",
            t.authority
        ))),
        Err(HandshakeError::Failure(tungstenite::Error::Http(resp))) => {
            let status = resp.status().as_u16();
            let what = match status {
                401 | 403 => {
                    Some("rejected the token; check the agent web token in the connection profile")
                }
                404 => Some("has no /ws/live endpoint; update the agent"),
                _ => None,
            };
            match what {
                Some(w) => Err(ConnectError::permanent(format!(
                    "remote agent {} {w} (HTTP {status})",
                    t.authority
                ))),
                None => Err(ConnectError::transient(format!(
                    "remote agent {} refused the stream (HTTP {status})",
                    t.authority
                ))),
            }
        }
        Err(HandshakeError::Failure(e)) => Err(ConnectError::transient(format!(
            "WebSocket upgrade to {} failed: {e}",
            t.authority
        ))),
    }
}

fn tls_handshake(
    p: &Params,
    tcp: TcpStream,
) -> Result<StreamOwned<ClientConnection, TcpStream>, ConnectError> {
    let t = &p.target;
    let provider = Arc::new(ring_provider::default_provider());
    let verifier = Arc::new(PinVerifier {
        pin: p.pin,
        seen: Mutex::new(None),
        provider: Arc::clone(&provider),
    });
    let config = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| ConnectError::permanent(format!("TLS setup: {e}")))?
        .dangerous()
        .with_custom_certificate_verifier(Arc::clone(&verifier) as Arc<dyn ServerCertVerifier>)
        .with_no_client_auth();
    let name = ServerName::try_from(t.host.clone()).map_err(|e| {
        ConnectError::permanent(format!("invalid TLS server name {:?}: {e}", t.host))
    })?;
    let conn = ClientConnection::new(Arc::new(config), name)
        .map_err(|e| ConnectError::permanent(format!("TLS setup: {e}")))?;
    let mut s = StreamOwned::new(conn, tcp);
    while s.conn.is_handshaking() {
        if let Err(e) = s.conn.complete_io(&mut s.sock) {
            let seen = *verifier.seen.lock();
            return Err(match (p.pin, seen) {
                (None, Some(got)) => ConnectError::permanent(format!(
                    "agent TLS fingerprint is {}; add it to the connection profile to trust this agent",
                    format_fingerprint(&got)
                )),
                (Some(want), Some(got)) if want != got => ConnectError::permanent(format!(
                    "agent TLS fingerprint changed: expected {}, got {}",
                    format_fingerprint(&want),
                    format_fingerprint(&got)
                )),
                _ => ConnectError::transient(format!("TLS handshake with {} failed: {e}", t.authority)),
            });
        }
    }
    Ok(s)
}

// ---------------------------------------------------------------------------------------------
// Reader thread
// ---------------------------------------------------------------------------------------------

#[derive(Default)]
struct Shared {
    stop: AtomicBool,
    dropped: AtomicU64,
    state: AtomicU8,
    tec: AtomicU32,
    rec: AtomicU32,
    disconnected: AtomicBool,
    reason: Mutex<Option<String>>,
    /// Agent confirmed `txArmed` on the current session.
    tx_armed: AtomicBool,
    /// `TX_ERROR` replies (added to the reported TX error count).
    tx_rejected: AtomicU32,
    /// Agent's last HELLO: controller in ACK mode (`false` = Listen-Only, also the fail-closed
    /// default before / without a HELLO).
    agent_hw_allow_tx: AtomicBool,
    /// Agent's last HELLO: clients may arm TX.
    agent_sw_allow_tx: AtomicBool,
}

/// Channel → reader control (priority over queued `TX_FRAME`s).
enum Ctl {
    /// Arm request; dropped unanswered if `deadline` passed before the reader saw it.
    Arm(Sender<Result<(), AdapterError>>, Instant),
    Disarm,
}

impl Shared {
    fn declare_disconnected(&self, reason: String) {
        let mut slot = self.reason.lock();
        if slot.is_none() {
            *slot = Some(reason);
        }
        self.disconnected.store(true, Ordering::Release);
    }
}

enum SessionEnd {
    Stopped,
    Lost(String),
}

fn is_would_block(e: &tungstenite::Error) -> bool {
    matches!(e, tungstenite::Error::Io(io) if matches!(io.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut))
}

/// Waits ≤ `timeout` for readability (or error / hang-up, surfaced by the next read). No allocation.
fn wait_readable(sock: &TcpStream, timeout: Duration) {
    let mut fds = [PollFd::new(sock, PollFlags::IN)];
    let ts = Timespec {
        tv_sec: timeout.as_secs() as _,
        tv_nsec: timeout.subsec_nanos() as _,
    };
    let _ = poll(&mut fds, Some(&ts));
}

struct Reader {
    params: Params,
    shared: Arc<Shared>,
    tx: Sender<RawCanFrame>,
    bus_id: u8,
    decoder: WireDecoder,
    overflow: u64,
    ctl_rx: Receiver<Ctl>,
    tx_frames: Receiver<RawCanFrame>,
    tx_seq: u32,
    pending_arm: Option<(Sender<Result<(), AdapterError>>, Instant)>,
    /// `BUS_MODE` replies still owed for disarms sent this session (replies come in order).
    pending_disarm: u32,
    last_tx_err_log: Option<Instant>,
}

/// Sends one text message; `Err` only on a real (non-WouldBlock) failure.
fn send_text(ws: &mut Ws, text: String) -> Result<(), String> {
    match ws.send(Message::text(text)) {
        Err(e) if !is_would_block(&e) => Err(format!("WebSocket ended: {e}")),
        _ => Ok(()),
    }
}

/// `TX_FRAME` (remote-tx-v1 §1.3). Cold-ish path on the reader thread (one message per frame).
fn tx_frame_json(seq: u32, f: &RawCanFrame) -> String {
    use std::fmt::Write as _;
    let mut s = format!(
        r#"{{"type":"TX_FRAME","seq":{seq},"arbId":{},"isExtended":{},"isFd":{},"isBrs":{},"data":["#,
        f.arb_id,
        f.flags & FLAG_EXTENDED != 0,
        f.flags & FLAG_FD != 0,
        f.flags & FLAG_BRS != 0,
    );
    for (i, b) in f.payload().iter().enumerate() {
        let _ = write!(s, "{}{b}", if i == 0 { "" } else { "," });
    }
    s.push_str("]}");
    s
}

impl Reader {
    fn run(mut self, mut ws: Ws) {
        let authority = self.params.target.authority.clone();
        loop {
            let why = match self.session(&mut ws) {
                SessionEnd::Stopped => return,
                SessionEnd::Lost(why) => why,
            };
            drop(ws);
            // No auto re-arm (remote-tx-v1 §3): the operator arms again after a reconnect.
            self.shared.tx_armed.store(false, Ordering::SeqCst);
            self.pending_arm = None;
            eprintln!("nexus-hal: remote agent {authority}: {why}; reconnecting");
            let mut backoff = BACKOFF_MIN;
            ws = loop {
                if !self.sleep(backoff) {
                    return;
                }
                let res = connect(&self.params).and_then(|mut w| {
                    self.decoder.reset_stream();
                    self.sync_bus_mode(&mut w).map(|()| w)
                });
                match res {
                    Ok(w) => break w,
                    Err(e) if e.permanent => {
                        self.shared.declare_disconnected(e.msg);
                        return;
                    }
                    Err(e) => {
                        eprintln!("nexus-hal: remote agent {authority}: {}", e.msg);
                        backoff = (backoff * 2).min(BACKOFF_MAX);
                    }
                }
            };
        }
    }

    /// Sleeps `d` in [`POLL`] slices; `false` if stopped.
    fn sleep(&self, d: Duration) -> bool {
        let end = Instant::now() + d;
        while Instant::now() < end {
            if self.shared.stop.load(Ordering::Acquire) {
                return false;
            }
            thread::sleep(POLL);
        }
        !self.shared.stop.load(Ordering::Acquire)
    }

    fn session(&mut self, ws: &mut Ws) -> SessionEnd {
        let mut last_rx = Instant::now();
        let mut next_ping = Instant::now() + PING_EVERY;
        self.pending_disarm = 0;
        loop {
            // Control first (a disarm queued right before close must still go out).
            if let Err(why) = self.pump_tx(ws) {
                return SessionEnd::Lost(why);
            }
            if self.shared.stop.load(Ordering::Acquire) {
                // A disarm queued between the pump above and this check still goes out.
                let _ = self.pump_tx(ws);
                let _ = ws.close(None);
                let _ = ws.flush();
                return SessionEnd::Stopped;
            }
            loop {
                match ws.read() {
                    Ok(Message::Text(t)) => {
                        last_rx = Instant::now();
                        if let Some(env) = self.handle_text(t.as_str()) {
                            if let Err(why) = self.on_control(ws, &env) {
                                return SessionEnd::Lost(why);
                            }
                        }
                    }
                    Ok(Message::Close(_)) => {
                        return SessionEnd::Lost("agent closed the stream".into())
                    }
                    Ok(_) => last_rx = Instant::now(),
                    Err(e) if is_would_block(&e) => break,
                    Err(e) => return SessionEnd::Lost(format!("WebSocket ended: {e}")),
                }
            }
            let now = Instant::now();
            let res = if now >= next_ping {
                next_ping = now + PING_EVERY;
                let ping = format!(
                    r#"{{"type":"PING","timestampMs":{}}}"#,
                    now_monotonic_us() / 1000
                );
                ws.send(Message::text(ping))
            } else {
                ws.flush()
            };
            if let Err(e) = res {
                if !is_would_block(&e) {
                    return SessionEnd::Lost(format!("WebSocket ended: {e}"));
                }
            }
            if last_rx.elapsed() > SILENCE_RECONNECT {
                return SessionEnd::Lost(format!(
                    "no data from agent for {} s",
                    SILENCE_RECONNECT.as_secs()
                ));
            }
            wait_readable(ws.get_ref().tcp(), POLL);
        }
    }

    /// Arm / disarm requests (priority), arm timeout, then queued `TX_FRAME`s (only while armed;
    /// otherwise they are discarded).
    fn pump_tx(&mut self, ws: &mut Ws) -> Result<(), String> {
        let lo = self.agent_listen_only();
        while let Ok(c) = self.ctl_rx.try_recv() {
            match c {
                Ctl::Disarm => {
                    self.shared.tx_armed.store(false, Ordering::SeqCst);
                    send_text(
                        ws,
                        format!(r#"{{"type":"SET_BUS_MODE","listenOnly":{lo},"armTx":false}}"#),
                    )?;
                    self.pending_disarm += 1;
                }
                Ctl::Arm(reply, deadline) if Instant::now() < deadline => {
                    send_text(
                        ws,
                        format!(r#"{{"type":"SET_BUS_MODE","listenOnly":{lo},"armTx":true}}"#),
                    )?;
                    // Answer before the waiting channel gives up (it waits until `deadline`).
                    let answer_by = (Instant::now() + ARM_REPLY_TIMEOUT).min(deadline);
                    self.pending_arm = Some((reply, answer_by));
                }
                Ctl::Arm(..) => {}
            }
        }
        if let Some((_, deadline)) = &self.pending_arm {
            if Instant::now() >= *deadline {
                if let Some((reply, _)) = self.pending_arm.take() {
                    let _ = reply.send(Err(AdapterError::SafetyLock(
                        "agent does not support remote TX (too old?)".into(),
                    )));
                }
                // A late arm on the agent must not outlive our refusal.
                send_text(
                    ws,
                    format!(r#"{{"type":"SET_BUS_MODE","listenOnly":{lo},"armTx":false}}"#),
                )?;
                self.pending_disarm += 1;
            }
        }
        while let Ok(f) = self.tx_frames.try_recv() {
            if self.shared.tx_armed.load(Ordering::SeqCst) {
                self.tx_seq = self.tx_seq.wrapping_add(1);
                send_text(ws, tx_frame_json(self.tx_seq, &f))?;
            }
        }
        Ok(())
    }

    /// `BUS_MODE` / `TX_ERROR` outside the connect handshake.
    fn on_control(&mut self, ws: &mut Ws, env: &Envelope) -> Result<(), String> {
        match env.kind.as_str() {
            "BUS_MODE" => {
                let armed = env.ok == Some(true) && env.tx_armed == Some(true);
                if self.pending_disarm > 0 {
                    self.pending_disarm -= 1;
                } else if let Some((reply, _)) = self.pending_arm.take() {
                    let res = if armed {
                        Ok(())
                    } else {
                        Err(AdapterError::SafetyLock(format!(
                            "remote agent refused to arm TX: {}",
                            env.error.as_deref().unwrap_or("no reason given")
                        )))
                    };
                    // Before the reply: the caller may send, or disarm again, as soon as it wakes.
                    self.shared.tx_armed.store(armed, Ordering::SeqCst);
                    let delivered = reply.send(res).is_ok();
                    if armed && !delivered {
                        // Nobody waits any more: the pipeline treats the arm as failed.
                        self.shared.tx_armed.store(false, Ordering::SeqCst);
                        let lo = self.agent_listen_only();
                        send_text(
                            ws,
                            format!(r#"{{"type":"SET_BUS_MODE","listenOnly":{lo},"armTx":false}}"#),
                        )?;
                        self.pending_disarm += 1;
                    }
                    return Ok(());
                }
                // Unsolicited (e.g. another client's Panic Stop): follow a disarm, never an arm.
                if !armed {
                    self.shared.tx_armed.store(false, Ordering::SeqCst);
                }
            }
            "TX_ERROR" => {
                let n = self.shared.tx_rejected.fetch_add(1, Ordering::Relaxed) + 1;
                if self
                    .last_tx_err_log
                    .is_none_or(|t| t.elapsed() >= TX_ERROR_LOG_EVERY)
                {
                    self.last_tx_err_log = Some(Instant::now());
                    eprintln!(
                        "nexus-hal: remote agent {}: TX_FRAME seq {} rejected: {} ({n} total)",
                        self.params.target.authority,
                        env.seq.unwrap_or(0),
                        env.error.as_deref().unwrap_or("?")
                    );
                }
            }
            _ => {}
        }
        Ok(())
    }

    /// Agent HW Listen-Only as last reported; echoed in arm/disarm `SET_BUS_MODE` because older
    /// agents require the field.
    fn agent_listen_only(&self) -> bool {
        !self.shared.agent_hw_allow_tx.load(Ordering::Acquire)
    }

    /// After every (re)connect: waits for HELLO and records the agent's mode (never changes it,
    /// remote-agent-hw-mode-v1 §2). No HELLO by the deadline = Listen-Only. Snapshots meanwhile
    /// are decoded as usual.
    fn sync_bus_mode(&mut self, ws: &mut Ws) -> Result<(), ConnectError> {
        // Fail closed until this session's HELLO says otherwise.
        self.shared
            .agent_hw_allow_tx
            .store(false, Ordering::Release);
        self.shared
            .agent_sw_allow_tx
            .store(false, Ordering::Release);
        let deadline = Instant::now() + self.params.mode_timeout;
        let mut next_ping = Instant::now() + PING_EVERY;
        let lost = |e: tungstenite::Error| ConnectError::transient(format!("WebSocket ended: {e}"));
        loop {
            if self.shared.stop.load(Ordering::Acquire) {
                return Err(ConnectError::transient("stopped".into()));
            }
            loop {
                let text = match ws.read() {
                    Ok(Message::Text(t)) => t,
                    Ok(Message::Close(_)) => {
                        return Err(ConnectError::transient("agent closed the stream".into()))
                    }
                    Ok(_) => continue,
                    Err(e) if is_would_block(&e) => break,
                    Err(e) => return Err(lost(e)),
                };
                let Some(env) = self.handle_text(text.as_str()) else {
                    continue;
                };
                if env.kind == "HELLO" {
                    // Agents predating ACK mode / remote TX omit the fields.
                    let hw = !env.listen_only.unwrap_or(true);
                    let sw = env.tx_allowed.or(env.sw_allow_tx).unwrap_or(false);
                    self.shared.agent_hw_allow_tx.store(hw, Ordering::Release);
                    self.shared.agent_sw_allow_tx.store(sw, Ordering::Release);
                    return Ok(());
                }
            }
            let now = Instant::now();
            if now >= deadline {
                // No HELLO at all from an old agent: it is Listen-Only (already recorded).
                return Ok(());
            }
            let res = if now >= next_ping {
                next_ping = now + PING_EVERY;
                ws.send(Message::text(format!(
                    r#"{{"type":"PING","timestampMs":{}}}"#,
                    now_monotonic_us() / 1000
                )))
            } else {
                ws.flush()
            };
            if let Err(e) = res {
                if !is_would_block(&e) {
                    return Err(lost(e));
                }
            }
            wait_readable(ws.get_ref().tcp(), POLL);
        }
    }

    /// Decodes snapshots; returns any other (control) envelope to the caller.
    fn handle_text(&mut self, text: &str) -> Option<Envelope> {
        let env = serde_json::from_str::<Envelope>(text).ok()?;
        match env.kind.as_str() {
            "HELLO" => eprintln!(
                "nexus-hal: remote agent {}: connected to '{}' (interface {}, {})",
                self.params.target.authority,
                env.agent_name.as_deref().unwrap_or("?"),
                env.interface.as_deref().unwrap_or("?"),
                if env.listen_only.unwrap_or(true) {
                    "Listen-Only"
                } else {
                    "ACK mode"
                }
            ),
            "TELEMETRY_SNAPSHOT" => {
                let snap = env.snapshot?;
                let (state, tec, rec) = snap.health();
                self.shared.state.store(state.to_u8(), Ordering::Release);
                self.shared.tec.store(tec, Ordering::Relaxed);
                self.shared.rec.store(rec, Ordering::Relaxed);
                let (tx, overflow) = (&self.tx, &mut self.overflow);
                self.decoder
                    .decode(&snap, self.bus_id, now_monotonic_us, |f| {
                        // remote-tx-v1 §1.5: the pipeline already produced this frame's TX row.
                        if f.flags & FLAG_TX != 0 {
                            return;
                        }
                        if let Err(TrySendError::Full(_)) = tx.try_send(f) {
                            *overflow += 1;
                        }
                    });
                self.shared
                    .dropped
                    .store(self.decoder.lost + self.overflow, Ordering::Relaxed);
                return None;
            }
            _ => {}
        }
        Some(env)
    }
}

// ---------------------------------------------------------------------------------------------
// Channel
// ---------------------------------------------------------------------------------------------

/// Read-only remote agent channel.
pub struct RemoteChannel {
    descriptor: DeviceDescriptor,
    rx: Receiver<RawCanFrame>,
    shared: Arc<Shared>,
    reader: Option<JoinHandle<()>>,
    closed: bool,
    ctl: Sender<Ctl>,
    tx_frames: Sender<RawCanFrame>,
}

impl RemoteChannel {
    fn open(device_id: &str, params: Params, bus_id: u8) -> Result<Self, AdapterError> {
        let mut ws = connect(&params).map_err(|e| AdapterError::Driver(e.msg))?;
        let authority = params.target.authority.clone();
        let (tx, rx) = bounded(QUEUE_CAPACITY);
        let (ctl, ctl_rx) = bounded(16);
        let (tx_frames, tx_frames_rx) = bounded(TX_QUEUE_CAPACITY);
        let shared = Arc::new(Shared::default());
        let mut reader = Reader {
            params,
            shared: Arc::clone(&shared),
            tx,
            bus_id,
            decoder: WireDecoder::default(),
            overflow: 0,
            ctl_rx,
            tx_frames: tx_frames_rx,
            tx_seq: 0,
            pending_arm: None,
            pending_disarm: 0,
            last_tx_err_log: None,
        };
        reader
            .sync_bus_mode(&mut ws)
            .map_err(|e| AdapterError::Driver(e.msg))?;
        let handle = thread::Builder::new()
            .name(format!("remote-agent-{authority}"))
            .spawn(move || reader.run(ws))
            .map_err(AdapterError::Io)?;
        Ok(Self {
            descriptor: DeviceDescriptorDto {
                device_id: device_id.to_string(),
                driver_id: REMOTE_DIRECT_DRIVER_ID.into(),
                channel_name: authority.clone(),
                display_name: format!("Remote agent {authority}"),
                capabilities: AdapterCapabilitiesDto {
                    supports_fd: true,
                    supports_listen_only: true,
                    supports_hw_timestamps: true,
                    max_bitrate: 0,
                    is_virtual: false,
                },
            },
            rx,
            shared,
            reader: Some(handle),
            closed: false,
            ctl,
            tx_frames,
        })
    }
}

impl CanChannel for RemoteChannel {
    fn descriptor(&self) -> &DeviceDescriptor {
        &self.descriptor
    }

    fn capabilities(&self) -> &AdapterCapabilities {
        &self.descriptor.capabilities
    }

    /// Stops the reader within [`CLOSE_BUDGET`]; a reader stuck in a (≤ 5 s) reconnect attempt is
    /// detached and exits on its own once that attempt returns.
    fn close(&mut self) -> Result<(), AdapterError> {
        self.closed = true;
        self.shared.stop.store(true, Ordering::Release);
        if let Some(h) = self.reader.take() {
            let end = Instant::now() + CLOSE_BUDGET;
            while !h.is_finished() && Instant::now() < end {
                thread::sleep(Duration::from_millis(2));
            }
            if h.is_finished() {
                let _ = h.join();
            }
        }
        Ok(())
    }

    fn recv_batch(
        &mut self,
        out_batch: &mut [RawCanFrame],
        timeout_ms: u32,
    ) -> Result<usize, AdapterError> {
        if self.closed {
            return Err(AdapterError::ChannelClosed);
        }
        if out_batch.is_empty() {
            return Ok(0);
        }
        match self
            .rx
            .recv_timeout(Duration::from_millis(u64::from(timeout_ms)))
        {
            Ok(f) => out_batch[0] = f,
            Err(RecvTimeoutError::Timeout) => {
                return if self.shared.disconnected.load(Ordering::Acquire) {
                    Err(AdapterError::ChannelClosed)
                } else {
                    Ok(0)
                };
            }
            Err(RecvTimeoutError::Disconnected) => return Err(AdapterError::ChannelClosed),
        }
        let mut n = 1;
        while n < out_batch.len() {
            match self.rx.try_recv() {
                Ok(f) => {
                    out_batch[n] = f;
                    n += 1;
                }
                Err(_) => break,
            }
        }
        Ok(n)
    }

    /// Queues the frame for the reader thread (never blocks). `Ok` = handed to the agent link;
    /// the agent's own rejection arrives later as `TX_ERROR` (counted in `tx_error_count`).
    fn send_frame(&mut self, frame: &RawCanFrame) -> Result<(), AdapterError> {
        if self.closed {
            return Err(AdapterError::ChannelClosed);
        }
        if !self.shared.agent_hw_allow_tx.load(Ordering::Acquire) {
            return Err(AdapterError::ListenOnlyMode);
        }
        if frame.flags & FLAG_RTR != 0 {
            return Err(AdapterError::UnsupportedCapability(
                "remote agents do not transmit RTR frames".into(),
            ));
        }
        if !self.shared.tx_armed.load(Ordering::SeqCst) {
            return Err(AdapterError::Driver(
                "remote agent TX is not armed (arm the bus again after a reconnect)".into(),
            ));
        }
        self.tx_frames.try_send(*frame).map_err(|e| match e {
            TrySendError::Full(_) => AdapterError::Driver("remote TX queue is full".into()),
            TrySendError::Disconnected(_) => AdapterError::ChannelClosed,
        })
    }

    fn set_tx_armed(&mut self, armed: bool) -> Result<(), AdapterError> {
        if !armed {
            self.shared.tx_armed.store(false, Ordering::SeqCst);
            if self.shared.agent_hw_allow_tx.load(Ordering::Acquire) {
                let _ = self.ctl.try_send(Ctl::Disarm);
            }
            return Ok(());
        }
        if self.closed || self.shared.disconnected.load(Ordering::Acquire) {
            return Err(AdapterError::ChannelClosed);
        }
        if !self.shared.agent_hw_allow_tx.load(Ordering::Acquire) {
            return Err(AdapterError::ListenOnlyMode);
        }
        let (reply, verdict) = bounded(1);
        let start = Instant::now();
        // The reader answers by `start + 2.1 s` (timeout verdict included); we wait 100 ms more.
        let answer_by = start + ARM_REPLY_TIMEOUT + Duration::from_millis(100);
        let wait = ARM_REPLY_TIMEOUT + Duration::from_millis(200);
        self.ctl
            .try_send(Ctl::Arm(reply, answer_by))
            .map_err(|_| AdapterError::Driver("remote agent control queue is full".into()))?;
        match verdict.recv_timeout(wait) {
            Ok(res) => res,
            Err(RecvTimeoutError::Timeout) => Err(AdapterError::SafetyLock(
                "agent does not support remote TX (too old?)".into(),
            )),
            Err(RecvTimeoutError::Disconnected) => Err(AdapterError::SafetyLock(
                "remote agent connection was lost while arming TX".into(),
            )),
        }
    }

    fn set_filters(&mut self, _filters: &[CanFilter]) -> Result<(), AdapterError> {
        Ok(())
    }

    fn health(&self) -> BusHealthSnapshot {
        let state = if self.shared.disconnected.load(Ordering::Acquire) {
            BusState::Disconnected
        } else {
            BusState::from_u8(self.shared.state.load(Ordering::Acquire))
        };
        BusHealthSnapshot {
            state,
            tx_error_count: self
                .shared
                .tec
                .load(Ordering::Relaxed)
                .saturating_add(self.shared.tx_rejected.load(Ordering::Relaxed)),
            rx_error_count: self.shared.rec.load(Ordering::Relaxed),
        }
    }

    fn listen_only_enforcement(&self) -> ListenOnlyEnforcement {
        ListenOnlyEnforcement::Hardware
    }

    fn driver_dropped_frames(&self) -> u64 {
        self.shared.dropped.load(Ordering::Relaxed)
    }

    fn disconnect_reason(&self) -> Option<String> {
        self.shared.reason.lock().clone()
    }

    fn remote_agent_mode(&self) -> Option<RemoteAgentMode> {
        Some(RemoteAgentMode {
            hw_allow_tx: self.shared.agent_hw_allow_tx.load(Ordering::Acquire),
            sw_allow_tx: self.shared.agent_sw_allow_tx.load(Ordering::Acquire),
        })
    }
}

impl Drop for RemoteChannel {
    fn drop(&mut self) {
        if !self.closed {
            let _ = self.close();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;
    use tungstenite::handshake::server::{ErrorResponse, Request, Response};

    const TOKEN: &str = "test-token-0123456789abcdef0123456789";

    fn cfg(token: Option<&str>) -> ChannelConfig {
        ChannelConfig {
            bus_id: 2,
            remote_token: token.map(str::to_string),
            ..ChannelConfig::default()
        }
    }

    fn snapshot_json() -> String {
        let fd: Vec<u8> = (0..64).collect();
        serde_json::json!({
            "type": "TELEMETRY_SNAPSHOT",
            "snapshot": {
                "seq": 1, "droppedFrames": 0, "chronoSeqStart": 100, "buses": [],
                "recentChronological": [
                    {"timestampUs": 10, "busId": 0, "messageKey": "STD:0x123", "arbId": 0x123,
                     "isExtended": false, "isFd": false, "isTx": false, "dlc": 2, "rawBytes": [1, 2]},
                    {"timestampUs": 20, "busId": 1, "messageKey": "EXT:0x1", "arbId": 1,
                     "isExtended": true, "isFd": true, "isBrs": true, "isTx": false, "dlc": 64, "rawBytes": fd}
                ]
            }
        })
        .to_string()
    }

    /// Plaintext agent stub: checks the Bearer token, sends HELLO + one snapshot, then echoes
    /// until the client goes away.
    #[allow(clippy::result_large_err)] // tungstenite's callback signature
    fn spawn_agent() -> (String, thread::JoinHandle<bool>) {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap();
        let h = thread::spawn(move || {
            let (s, _) = l.accept().unwrap();
            s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let cb = |req: &Request, resp: Response| -> Result<Response, ErrorResponse> {
                let ok = req
                    .headers()
                    .get("authorization")
                    .and_then(|v| v.to_str().ok())
                    == Some(&format!("Bearer {TOKEN}"));
                if ok {
                    Ok(resp)
                } else {
                    let mut e = ErrorResponse::new(None);
                    *e.status_mut() = tungstenite::http::StatusCode::UNAUTHORIZED;
                    Err(e)
                }
            };
            let Ok(mut ws) = tungstenite::accept_hdr(s, cb) else {
                return false;
            };
            ws.send(Message::text(
                r#"{"type":"HELLO","agentName":"bbb","interface":"can0","extra":1}"#,
            ))
            .unwrap();
            ws.send(Message::text(r#"{"type":"SOMETHING_NEW","x":1}"#))
                .unwrap();
            ws.send(Message::text(snapshot_json())).unwrap();
            // Expected seq 102, got 105: 3 frames lost on the agent → client path.
            ws.send(Message::text(
                r#"{"type":"TELEMETRY_SNAPSHOT","snapshot":{"chronoSeqStart":105,"recentChronological":[]}}"#,
            ))
            .unwrap();
            while ws.read().is_ok() {}
            true
        });
        (format!("ws://{addr}"), h)
    }

    #[test]
    fn remote_target_parsing() {
        let t = parse_target("10.0.0.5").unwrap();
        assert_eq!(
            (t.tls, t.port, t.authority.as_str()),
            (true, 8080, "10.0.0.5:8080")
        );
        let t = parse_target("ws://bb.local:9000/").unwrap();
        assert_eq!((t.tls, t.host.as_str(), t.port), (false, "bb.local", 9000));
        let t = parse_target("wss://[fd00::1]:8443").unwrap();
        assert_eq!(
            (t.tls, t.host.as_str(), t.authority.as_str()),
            (true, "fd00::1", "[fd00::1]:8443")
        );
        assert_eq!(parse_target("fd00::1").unwrap().authority, "[fd00::1]:8080");
        assert!(parse_target("").is_err());
        assert!(parse_target("host:notaport").is_err());
    }

    #[test]
    fn remote_fingerprint_parse_and_compare() {
        let fp: [u8; 32] = core::array::from_fn(|i| i as u8 * 7);
        let txt = format_fingerprint(&fp);
        assert_eq!(&txt[..8], "00:07:0E");
        assert_eq!(parse_fingerprint(&txt).unwrap(), fp);
        assert_eq!(
            parse_fingerprint(&txt.replace(':', "").to_lowercase()).unwrap(),
            fp
        );
        assert!(parse_fingerprint("AB:CD").is_err());
        assert!(parse_fingerprint(&"zz".repeat(32)).is_err());
    }

    #[test]
    fn remote_read_only_and_token_required() {
        let e = open_by_device_id("remote_direct:127.0.0.1:1", &cfg(None))
            .err()
            .unwrap();
        assert!(e.to_string().contains("token is missing"));
        let e = open_by_device_id("remote_cloud:abc", &cfg(Some(TOKEN)))
            .err()
            .unwrap();
        assert!(e.to_string().contains("not implemented"));
        assert!(RemoteDirectDriver::new()
            .discover_devices()
            .unwrap()
            .is_empty());
    }

    #[test]
    fn remote_end_to_end_plaintext_frames_arrive() {
        let (url, agent) = spawn_agent();
        let mut ch = open_by_device_id(&format!("remote_direct:{url}"), &cfg(Some(TOKEN))).unwrap();
        assert_eq!(
            ch.listen_only_enforcement(),
            ListenOnlyEnforcement::Hardware
        );
        assert!(matches!(
            ch.send_frame(&ch_frame()),
            Err(AdapterError::ListenOnlyMode)
        ));
        let mut buf = [ch_frame(); 16];
        let mut got = Vec::new();
        let end = Instant::now() + Duration::from_secs(3);
        while got.len() < 2 && Instant::now() < end {
            let n = ch.recv_batch(&mut buf, 10).unwrap();
            got.extend_from_slice(&buf[..n]);
        }
        assert_eq!(got.len(), 2);
        assert_eq!((got[0].bus_id, got[0].arb_id, got[0].dlc), (2, 0x123, 2));
        assert_eq!((got[1].bus_id, got[1].dlc, got[1].data[63]), (2, 64, 63));
        assert_eq!(got[1].timestamp_us - got[0].timestamp_us, 10);
        while ch.driver_dropped_frames() == 0 && Instant::now() < end {
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(ch.driver_dropped_frames(), 3, "chronoSeqStart gap");
        assert_eq!(ch.health().state, BusState::Active);
        let t = Instant::now();
        ch.close().unwrap();
        assert!(
            t.elapsed() <= Duration::from_millis(150),
            "close took {:?}",
            t.elapsed()
        );
        assert!(agent.join().unwrap());
    }

    #[test]
    fn remote_wrong_token_is_permanent_401() {
        let (url, agent) = spawn_agent();
        let bad = "wrong-token-secret-value-xyz";
        let e = open_by_device_id(&format!("remote_direct:{url}"), &cfg(Some(bad)))
            .err()
            .unwrap();
        let msg = e.to_string();
        assert!(msg.contains("HTTP 401"), "{msg}");
        assert!(!msg.contains(bad));
        assert!(!agent.join().unwrap());
    }

    #[test]
    fn remote_tls_pin_required_then_accepted() {
        let key = rcgen::KeyPair::generate().unwrap();
        let cert = rcgen::CertificateParams::new(vec!["agent.local".into()])
            .unwrap()
            .self_signed(&key)
            .unwrap();
        let der = cert.der().to_vec();
        let mut want = [0u8; 32];
        want.copy_from_slice(ring::digest::digest(&ring::digest::SHA256, &der).as_ref());
        let server_cfg = Arc::new(
            rustls::ServerConfig::builder_with_provider(
                Arc::new(ring_provider::default_provider()),
            )
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(
                vec![CertificateDer::from(der)],
                rustls::pki_types::PrivateKeyDer::Pkcs8(key.serialize_der().into()),
            )
            .unwrap(),
        );
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap();
        let srv = thread::spawn(move || {
            for _ in 0..3 {
                let (s, _) = l.accept().unwrap();
                s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
                let conn = rustls::ServerConnection::new(Arc::clone(&server_cfg)).unwrap();
                let tls = StreamOwned::new(conn, s);
                if let Ok(mut ws) = tungstenite::accept(tls) {
                    ws.send(Message::text(snapshot_json())).unwrap();
                    while ws.read().is_ok() {}
                }
            }
        });
        let id = format!("remote_direct:{addr}");
        let e = open_by_device_id(&id, &cfg(Some(TOKEN)))
            .err()
            .unwrap()
            .to_string();
        assert!(
            e.contains(&format!(
                "agent TLS fingerprint is {}",
                format_fingerprint(&want)
            )),
            "{e}"
        );
        let mut c = cfg(Some(TOKEN));
        c.remote_tls_fingerprint = Some(format_fingerprint(&[0xAB; 32]));
        let e = open_by_device_id(&id, &c).err().unwrap().to_string();
        assert!(e.contains("agent TLS fingerprint changed"), "{e}");
        c.remote_tls_fingerprint = Some(format_fingerprint(&want).to_lowercase());
        let mut ch = open_by_device_id(&id, &c).unwrap();
        let mut buf = [ch_frame(); 4];
        let mut n = 0;
        let end = Instant::now() + Duration::from_secs(3);
        while n < 2 && Instant::now() < end {
            n += ch.recv_batch(&mut buf[n..], 10).unwrap();
        }
        assert_eq!(n, 2);
        ch.close().unwrap();
        srv.join().unwrap();
    }

    /// Agent stub for bus-mode tests: sends `hello` (if non-empty) and one snapshot, then records
    /// every text message received until the client closes.
    fn spawn_mode_agent(hello: &'static str) -> (String, thread::JoinHandle<Vec<String>>) {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap();
        let h = thread::spawn(move || {
            let (s, _) = l.accept().unwrap();
            s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let mut ws = tungstenite::accept(s).unwrap();
            if !hello.is_empty() {
                ws.send(Message::text(hello)).unwrap();
            }
            ws.send(Message::text(snapshot_json())).unwrap();
            let mut got = Vec::new();
            while let Ok(m) = ws.read() {
                if let Message::Text(t) = m {
                    got.push(t.to_string());
                }
            }
            got
        });
        (format!("ws://{addr}"), h)
    }

    fn ack_cfg() -> ChannelConfig {
        ChannelConfig {
            listen_only: false,
            ..cfg(Some(TOKEN))
        }
    }

    /// remote-agent-hw-mode-v1 §2: the agent's HELLO mode is recorded, never changed: no
    /// `SET_BUS_MODE` whatever `ChannelConfig::listen_only` says.
    #[test]
    fn remote_mode_is_reported_never_set() {
        const ACK: &str = r#"{"type":"HELLO","agentName":"bbb","interface":"can0","listenOnly":false,"swAllowTx":true}"#;
        const LO: &str = r#"{"type":"HELLO","agentName":"bbb","interface":"can0","listenOnly":true,"swAllowTx":false}"#;
        const LEGACY_ACK: &str = r#"{"type":"HELLO","listenOnly":false,"txAllowed":true}"#;
        const DISARMED_ACK: &str =
            r#"{"type":"HELLO","listenOnly":false,"txAllowed":true,"swAllowTx":false}"#;
        for (hello, hw, sw) in [
            (ACK, true, true),
            (LO, false, false),
            (LEGACY_ACK, true, true),
            (DISARMED_ACK, true, true),
        ] {
            for cfg_lo in [true, false] {
                let (url, agent) = spawn_mode_agent(hello);
                let c = ChannelConfig {
                    listen_only: cfg_lo,
                    ..cfg(Some(TOKEN))
                };
                let mut ch = open_by_device_id(&format!("remote_direct:{url}"), &c).unwrap();
                assert_eq!(
                    ch.remote_agent_mode(),
                    Some(RemoteAgentMode {
                        hw_allow_tx: hw,
                        sw_allow_tx: sw
                    })
                );
                let e = ch.send_frame(&ch_frame()).unwrap_err();
                if hw {
                    assert!(e.to_string().contains("not armed"), "{e}");
                } else {
                    assert!(matches!(e, AdapterError::ListenOnlyMode), "{e}");
                    assert!(matches!(
                        ch.set_tx_armed(true),
                        Err(AdapterError::ListenOnlyMode)
                    ));
                }
                ch.close().unwrap();
                assert!(!agent
                    .join()
                    .unwrap()
                    .iter()
                    .any(|t| t.contains("SET_BUS_MODE")));
            }
        }
    }

    /// Old agent: HELLO without the mode fields, or no HELLO at all → Listen-Only, TX locked.
    #[test]
    fn remote_old_agent_is_listen_only() {
        for hello in [
            r#"{"type":"HELLO","agentName":"bbb","interface":"can0"}"#,
            "",
        ] {
            let (url, agent) = spawn_mode_agent(hello);
            let t = Instant::now();
            let mut ch = open_with_mode_timeout(
                &format!("remote_direct:{url}"),
                &ack_cfg(),
                Duration::from_millis(300),
            )
            .unwrap();
            assert!(t.elapsed() < Duration::from_secs(3));
            assert_eq!(
                ch.remote_agent_mode(),
                Some(RemoteAgentMode {
                    hw_allow_tx: false,
                    sw_allow_tx: false
                })
            );
            assert!(matches!(
                ch.send_frame(&ch_frame()),
                Err(AdapterError::ListenOnlyMode)
            ));
            ch.close().unwrap();
            assert!(!agent
                .join()
                .unwrap()
                .iter()
                .any(|t| t.contains("SET_BUS_MODE")));
        }
    }

    #[derive(Clone, Copy, PartialEq)]
    enum ArmReply {
        Accept,
        Refuse,
        Silent,
        /// Accept, then drop the connection; the second session accepts again.
        AcceptThenDrop,
    }

    /// ACK-mode agent stub for remote TX: HELLO (`listenOnly:false`), one snapshot with an RX
    /// frame (0x100) and an `isTx` frame (0x200), then answers `SET_BUS_MODE` per `reply`.
    /// Returns every text message received (all sessions).
    fn spawn_tx_agent(reply: ArmReply) -> (String, thread::JoinHandle<Vec<String>>) {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap();
        let h = thread::spawn(move || {
            let mut got = Vec::new();
            let sessions = if reply == ArmReply::AcceptThenDrop {
                2
            } else {
                1
            };
            for session in 0..sessions {
                let (s, _) = l.accept().unwrap();
                s.set_read_timeout(Some(Duration::from_secs(8))).unwrap();
                let mut ws = tungstenite::accept(s).unwrap();
                ws.send(Message::text(
                    r#"{"type":"HELLO","agentName":"bbb","interface":"can0","listenOnly":false,"swAllowTx":true}"#,
                ))
                .unwrap();
                ws.send(Message::text(serde_json::json!({
                    "type": "TELEMETRY_SNAPSHOT",
                    "snapshot": {"chronoSeqStart": 1, "recentChronological": [
                        {"timestampUs": 10, "arbId": 0x100, "isTx": false, "dlc": 1, "rawBytes": [7]},
                        {"timestampUs": 20, "arbId": 0x200, "isTx": true, "dlc": 1, "rawBytes": [8]}
                    ]}
                }).to_string()))
                .unwrap();
                while let Ok(m) = ws.read() {
                    let Message::Text(t) = m else { continue };
                    got.push(t.to_string());
                    let Ok(v) = serde_json::from_str::<serde_json::Value>(&t) else {
                        continue;
                    };
                    if v["type"] != "SET_BUS_MODE" {
                        continue;
                    }
                    let arm = v["armTx"] == serde_json::Value::Bool(true);
                    let answer = match (arm, reply) {
                        (true, ArmReply::Silent) => None,
                        (true, ArmReply::Refuse) => Some(
                            r#"{"type":"BUS_MODE","listenOnly":false,"txArmed":false,"ok":false,"error":"remote TX is disabled on this agent (start it with --allow-remote-tx)"}"#,
                        ),
                        (true, _) => Some(
                            r#"{"type":"BUS_MODE","listenOnly":false,"txArmed":true,"ok":true,"error":null}"#,
                        ),
                        (false, _) => Some(
                            r#"{"type":"BUS_MODE","listenOnly":false,"txArmed":false,"ok":true,"error":null}"#,
                        ),
                    };
                    if let Some(a) = answer {
                        ws.send(Message::text(a)).unwrap();
                    }
                    if arm && reply == ArmReply::AcceptThenDrop && session == 0 {
                        ws.send(Message::text(r#"{"type":"TX_ERROR","seq":1,"error":"x"}"#))
                            .unwrap();
                        thread::sleep(Duration::from_millis(100));
                        break; // drop the TCP connection without a close frame
                    }
                }
            }
            got
        });
        (format!("ws://{addr}"), h)
    }

    fn tx_frames_of(got: &[String]) -> Vec<serde_json::Value> {
        got.iter()
            .filter_map(|t| serde_json::from_str::<serde_json::Value>(t).ok())
            .filter(|v| v["type"] == "TX_FRAME")
            .collect()
    }

    fn arm_tx_values(got: &[String]) -> Vec<bool> {
        got.iter()
            .filter_map(|t| serde_json::from_str::<serde_json::Value>(t).ok())
            .filter(|v| v["type"] == "SET_BUS_MODE")
            .map(|v| v["armTx"] == serde_json::Value::Bool(true))
            .collect()
    }

    #[test]
    fn remote_tx_arm_accepted_sends_tx_frames_and_drops_is_tx_rx() {
        let (url, agent) = spawn_tx_agent(ArmReply::Accept);
        let mut ch = open_by_device_id(&format!("remote_direct:{url}"), &ack_cfg()).unwrap();
        ch.set_tx_armed(true).unwrap();
        let mut classic = ch_frame();
        classic.arb_id = 0x123;
        classic.dlc = 3;
        classic.data[..3].copy_from_slice(&[1, 2, 3]);
        let mut fd = ch_frame();
        fd.arb_id = 0x18FF_50E5;
        fd.dlc = 64;
        fd.flags = FLAG_EXTENDED | FLAG_FD | FLAG_BRS;
        fd.data = core::array::from_fn(|i| i as u8);
        ch.send_frame(&classic).unwrap();
        ch.send_frame(&fd).unwrap();
        // Only the RX frame arrives; the agent's `isTx` echo is not delivered.
        let mut buf = [ch_frame(); 16];
        let mut got = Vec::new();
        let end = Instant::now() + Duration::from_millis(500);
        while Instant::now() < end {
            let n = ch.recv_batch(&mut buf, 10).unwrap();
            got.extend_from_slice(&buf[..n]);
        }
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].arb_id, 0x100);
        ch.set_tx_armed(false).unwrap();
        assert!(ch.send_frame(&classic).is_err(), "disarmed");
        ch.close().unwrap();
        let msgs = agent.join().unwrap();
        assert_eq!(arm_tx_values(&msgs), vec![true, false]);
        let tx = tx_frames_of(&msgs);
        assert_eq!(tx.len(), 2);
        assert_eq!(tx[0]["arbId"], 0x123);
        assert_eq!(tx[0]["isExtended"], false);
        assert_eq!(tx[0]["isFd"], false);
        assert_eq!(tx[0]["data"], serde_json::json!([1, 2, 3]));
        assert_eq!(tx[1]["arbId"], 0x18FF_50E5u32);
        assert_eq!(
            (&tx[1]["isExtended"], &tx[1]["isFd"], &tx[1]["isBrs"]),
            (
                &serde_json::Value::Bool(true),
                &serde_json::Value::Bool(true),
                &serde_json::Value::Bool(true)
            )
        );
        assert_eq!(
            tx[1]["data"],
            serde_json::json!((0..64).collect::<Vec<u8>>())
        );
        assert_eq!(
            tx[1]["seq"].as_u64().unwrap(),
            tx[0]["seq"].as_u64().unwrap() + 1
        );
    }

    #[test]
    fn remote_tx_arm_refused_by_agent_is_safety_lock() {
        let (url, agent) = spawn_tx_agent(ArmReply::Refuse);
        let mut ch = open_by_device_id(&format!("remote_direct:{url}"), &ack_cfg()).unwrap();
        let e = ch.set_tx_armed(true).unwrap_err();
        assert!(
            matches!(&e, AdapterError::SafetyLock(m) if m.contains("start it with --allow-remote-tx")),
            "{e}"
        );
        assert!(ch.send_frame(&ch_frame()).is_err());
        ch.close().unwrap();
        assert!(tx_frames_of(&agent.join().unwrap()).is_empty());
    }

    #[test]
    fn remote_tx_arm_timeout_reports_old_agent_and_disarms() {
        let (url, agent) = spawn_tx_agent(ArmReply::Silent);
        let mut ch = open_by_device_id(&format!("remote_direct:{url}"), &ack_cfg()).unwrap();
        let t = Instant::now();
        let e = ch.set_tx_armed(true).unwrap_err();
        assert!(
            t.elapsed() < Duration::from_millis(2_400),
            "{:?}",
            t.elapsed()
        );
        assert!(
            e.to_string()
                .contains("agent does not support remote TX (too old?)"),
            "{e}"
        );
        assert!(ch.send_frame(&ch_frame()).is_err());
        thread::sleep(Duration::from_millis(100));
        ch.close().unwrap();
        assert_eq!(arm_tx_values(&agent.join().unwrap()), vec![true, false]);
    }

    #[test]
    fn remote_tx_reconnect_drops_to_disarmed_until_rearmed() {
        let (url, agent) = spawn_tx_agent(ArmReply::AcceptThenDrop);
        let mut ch = open_by_device_id(&format!("remote_direct:{url}"), &ack_cfg()).unwrap();
        ch.set_tx_armed(true).unwrap();
        // Connection drops: TX refused without any re-arm.
        let end = Instant::now() + Duration::from_secs(3);
        while ch.send_frame(&ch_frame()).is_ok() && Instant::now() < end {
            thread::sleep(Duration::from_millis(10));
        }
        assert!(matches!(
            ch.send_frame(&ch_frame()),
            Err(AdapterError::Driver(m)) if m.contains("not armed")
        ));
        assert!(ch.health().tx_error_count >= 1, "TX_ERROR counted");
        // After the reconnect (1 s backoff) the operator can arm again.
        let end = Instant::now() + Duration::from_secs(6);
        let mut rearmed = false;
        while !rearmed && Instant::now() < end {
            rearmed = ch.set_tx_armed(true).is_ok();
        }
        assert!(rearmed);
        ch.send_frame(&ch_frame()).unwrap();
        ch.close().unwrap();
        let msgs = agent.join().unwrap();
        assert_eq!(arm_tx_values(&msgs).first(), Some(&true));
        assert!(arm_tx_values(&msgs).iter().filter(|a| **a).count() >= 2);
    }

    #[test]
    fn remote_tx_queue_full_errors_without_blocking() {
        let (ctl, _ctl_rx) = bounded(16);
        let (tx_frames, _tx_rx) = bounded(TX_QUEUE_CAPACITY);
        let (_rx_tx, rx) = bounded(1);
        let shared = Arc::new(Shared::default());
        shared.tx_armed.store(true, Ordering::SeqCst);
        shared.agent_hw_allow_tx.store(true, Ordering::SeqCst);
        let mut ch = RemoteChannel {
            descriptor: DeviceDescriptorDto {
                device_id: "remote_direct:x".into(),
                driver_id: REMOTE_DIRECT_DRIVER_ID.into(),
                channel_name: "x".into(),
                display_name: "x".into(),
                capabilities: AdapterCapabilitiesDto {
                    supports_fd: true,
                    supports_listen_only: true,
                    supports_hw_timestamps: true,
                    max_bitrate: 0,
                    is_virtual: false,
                },
            },
            rx,
            shared,
            reader: None,
            closed: false,
            ctl,
            tx_frames,
        };
        for _ in 0..TX_QUEUE_CAPACITY {
            ch.send_frame(&ch_frame()).unwrap();
        }
        let t = Instant::now();
        let e = ch.send_frame(&ch_frame()).unwrap_err();
        assert!(t.elapsed() < Duration::from_millis(5));
        assert!(e.to_string().contains("queue is full"), "{e}");
        let mut rtr = ch_frame();
        rtr.flags = FLAG_RTR;
        assert!(ch.send_frame(&rtr).is_err());
    }

    /// Pipeline end to end: arm reaches the agent, Panic Stop sends `armTx:false`; an agent
    /// refusal fails the arm and leaves the bus disarmed.
    #[test]
    fn remote_tx_pipeline_arm_panic_and_refusal() {
        use crate::pipeline::PipelineEngine;
        for reply in [ArmReply::Accept, ArmReply::Refuse] {
            let (url, agent) = spawn_tx_agent(reply);
            let engine = PipelineEngine::new();
            let dto = engine
                .cmd_connect_bus(format!("remote_direct:{url}"), ack_cfg())
                .unwrap();
            assert_eq!(
                (dto.agent_hw_allow_tx, dto.agent_sw_allow_tx),
                (Some(true), Some(true))
            );
            let r = engine.cmd_arm_active_bus(dto.bus_id, true);
            if reply == ArmReply::Accept {
                assert!(r.unwrap().tx_armed);
                engine.cmd_panic_stop_tx();
                thread::sleep(Duration::from_millis(100));
            } else {
                assert!(
                    matches!(&r, Err(crate::error::HalError::SafetyLock(m)) if m.contains("--allow-remote-tx")),
                    "{r:?}"
                );
                let (_, health) = engine
                    .capture_bus_arm_target(dto.bus_id, Duration::from_secs(1))
                    .unwrap();
                assert!(!health.tx_armed);
            }
            engine.cmd_disconnect_bus(dto.bus_id).unwrap();
            let arms = arm_tx_values(&agent.join().unwrap());
            assert_eq!(arms.first(), Some(&true));
            if reply == ArmReply::Accept {
                assert_eq!(arms.get(1), Some(&false), "Panic Stop → armTx:false");
            }
        }
    }

    fn ch_frame() -> RawCanFrame {
        RawCanFrame {
            timestamp_us: 0,
            arb_id: 0,
            bus_id: 0,
            dlc: 0,
            flags: 0,
            _reserved: 0,
            data: [0; 64],
        }
    }
}
