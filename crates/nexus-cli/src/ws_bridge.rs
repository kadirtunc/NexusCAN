//! Rock-solid RFC 6455 `ws://` Cloud Bridge Client, Multiplexed Frame Coalescer,
//! Chronological Trace Decimation Accumulator (`<= 320` frames), 2s RTT Heartbeat,
//! and Runtime Read-Only Cloud Safety Guard.

use std::collections::{BTreeMap, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use base64::engine::general_purpose::STANDARD as BASE64_STD;
use base64::Engine as _;
use nexus_cloud::{
    parse_inbound_cloud_message, sha256_hex, BridgeHelloFrame, BridgeTargetHz,
    BridgeTelemetryFrame, BusHealthWireDto, BusStateKind, CadenceDecimator,
    ChronologicalFrameWireDto, CloudProtocolError, CycleHealthKind, ExponentialBackoff,
    FrameTelemetryWireDto, InboundCloudMessage, LiveSignalWireDto, SchemaAckStatus,
};
use nexus_hal::{BusHealthDto, FrameTelemetryDto, TelemetrySnapshotDto};
use nexus_netdb::DatabaseSchemaDto;
use serde::Serialize;
use thiserror::Error;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::{broadcast, watch};
use tokio::time::MissedTickBehavior;

use crate::cli::CLI_VERSION;
use crate::config::{detect_host_os_label, EffectiveAgentConfig};
use crate::http_client::{connect_cloud_stream, CloudIo};
use crate::web_status::SharedAgentState;

pub const MAX_CHRONOLOGICAL_ACCUM: usize = 320;
/// Per-emission cap while the cloud requests a complete chronological stream (live test run).
pub const MAX_CHRONOLOGICAL_ACCUM_COMPLETE: usize = 16_384;
/// Response header of a rejected `/api/bridge/ws` upgrade that names the cloud error code.
const REJECT_CODE_HEADER: &str = "X-Nexus-Error-Code";
/// The only codes that end the bridge for good; a bare 401/403 may come from a reverse proxy.
const PERMANENT_REJECT_CODES: [&str; 2] =
    ["MISSING_BRIDGE_TOKEN", "INVALID_OR_REVOKED_BRIDGE_TOKEN"];
pub const DEFAULT_BACKOFF_BASE_MS: u64 = 1_000;
pub const DEFAULT_BACKOFF_MAX_MS: u64 = 15_000;
/// WP-4: without a `SCHEMA_ACK` within this window the schema is sent anyway.
const SCHEMA_ACK_TIMEOUT: Duration = Duration::from_secs(3);
const WS_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// WP-3: a frame write that cannot drain within this window means a dead / half-open link.
const WS_WRITE_TIMEOUT: Duration = Duration::from_secs(3);
/// WP-3: application `PING` every 2 s; no inbound frame for > 5 s (checked on the 3rd tick) -> reconnect.
const WS_PING_INTERVAL: Duration = Duration::from_secs(2);
const WS_INBOUND_SILENCE_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_WS_UPGRADE_HEADER_BYTES: usize = 16 * 1024;
const MAX_WS_FRAME_PAYLOAD_BYTES: usize = 8 * 1024 * 1024; // 8 MiB safety cap

#[derive(Clone, Debug)]
pub struct LoadedEdgeDatabase {
    pub db_name: String,
    pub schema: DatabaseSchemaDto,
    pub schema_sha256: String,
}

impl LoadedEdgeDatabase {
    pub fn new(db_name: String, schema: DatabaseSchemaDto, raw_bytes: &[u8]) -> Self {
        Self {
            db_name,
            schema,
            schema_sha256: sha256_hex(raw_bytes),
        }
    }
}

#[derive(Debug, Error)]
pub enum WsBridgeError {
    /// The URL is always redacted (`nexus_cloud::redact_url`): no token / credentials.
    #[error("Unsupported or invalid WebSocket URL '{0}' (expected ws(s)://host[:port]/path)")]
    InvalidWsUrl(String),

    /// WP-10: plaintext WebSocket to a non-loopback host (URL redacted).
    #[error("{msg} (refusing '{0}')", msg = nexus_cloud::TLS_NOT_SUPPORTED_MSG)]
    InsecureTransport(String),

    #[error("WebSocket TCP connect/upgrade timed out")]
    ConnectTimeout,

    #[error("WebSocket I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("WebSocket HTTP Upgrade rejected with status {status}: {detail} (code: {code:?})")]
    UpgradeRejected {
        status: u16,
        detail: String,
        /// `X-Nexus-Error-Code`; `None` when the answer did not come from the cloud gateway.
        code: Option<String>,
    },

    #[error("WebSocket frame exceeded 8 MiB safety cap")]
    FrameTooLarge,

    #[error("WebSocket write did not complete within {}s (dead link)", WS_WRITE_TIMEOUT.as_secs())]
    WriteTimeout,

    #[error("No frame from cloud for {}s (half-open link)", WS_INBOUND_SILENCE_TIMEOUT.as_secs())]
    InboundSilence,

    #[error("JSON serialization error: {0}")]
    Json(#[from] serde_json::Error),
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct OutboundSchemaUpdateEnvelope<'a> {
    #[serde(rename = "type")]
    msg_type: &'static str,
    active_db_name: &'a str,
    schema: &'a DatabaseSchemaDto,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct OutboundTelemetrySnapshotEnvelope<'a> {
    #[serde(rename = "type")]
    pub(crate) msg_type: &'static str,
    pub(crate) snapshot: &'a BridgeTelemetryFrame,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct OutboundPingEnvelope {
    #[serde(rename = "type")]
    msg_type: &'static str,
    timestamp_ms: u64,
    latency_ms: u64,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct OutboundPongEnvelope {
    #[serde(rename = "type")]
    msg_type: &'static str,
    timestamp_ms: u64,
}

#[derive(Debug)]
enum WsRecvEvent {
    Text(String),
    /// RFC 6455 ping; the caller answers with a pong outside the cancellable read.
    Ping(Vec<u8>),
    Closed {
        code: Option<u16>,
        reason: String,
    },
    Eof,
}

/// Buffered RFC 6455 WebSocket client preserving any post-`\r\n\r\n` bytes arriving
/// in the HTTP `101 Switching Protocols` TCP segment and supporting fragmented text frames
/// and 2-byte big-endian `Close` code extraction. `recv_event` is cancel-safe (used in `select!`):
/// bytes are only consumed from `read_buf` once a whole frame is buffered.
struct BufferedWsClient {
    stream: Box<dyn CloudIo>,
    read_buf: Vec<u8>,
    read_pos: usize,
    fragment_buf: Vec<u8>,
    in_text_fragment: bool,
    mask_state: u32,
}

struct ParsedWsEndpoint {
    tls: bool,
    connect_host: String,
    host_header: String,
    port: u16,
    path_and_query: String,
}

fn parse_ws_endpoint(url: &str) -> Result<ParsedWsEndpoint, WsBridgeError> {
    let trimmed = url.trim();
    let (tls, rest) = match trimmed.strip_prefix("wss://") {
        Some(rest) => (true, rest),
        None => (
            false,
            trimmed
                .strip_prefix("ws://")
                .ok_or_else(|| WsBridgeError::InvalidWsUrl(nexus_cloud::redact_url(url)))?,
        ),
    };
    let default_port = if tls { 443 } else { 80 };

    let (authority, path_part) = match rest.find('/') {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, "/api/bridge/ws"),
    };

    if authority.is_empty() {
        return Err(WsBridgeError::InvalidWsUrl(nexus_cloud::redact_url(url)));
    }

    let (connect_host, port) = if authority.starts_with('[') {
        let end_bracket = authority
            .find(']')
            .ok_or_else(|| WsBridgeError::InvalidWsUrl(nexus_cloud::redact_url(url)))?;
        let ipv6_host = &authority[1..end_bracket];
        let after = &authority[end_bracket + 1..];
        let p = if let Some(port_str) = after.strip_prefix(':') {
            port_str
                .parse::<u16>()
                .map_err(|_| WsBridgeError::InvalidWsUrl(nexus_cloud::redact_url(url)))?
        } else if after.is_empty() {
            default_port
        } else {
            return Err(WsBridgeError::InvalidWsUrl(nexus_cloud::redact_url(url)));
        };
        (ipv6_host.to_string(), p)
    } else {
        match authority.rsplit_once(':') {
            Some((h, p_str)) => {
                let p = p_str
                    .parse::<u16>()
                    .map_err(|_| WsBridgeError::InvalidWsUrl(nexus_cloud::redact_url(url)))?;
                (h.to_string(), p)
            }
            None => (authority.to_string(), default_port),
        }
    };

    if connect_host.is_empty() || authority.contains('@') {
        return Err(WsBridgeError::InvalidWsUrl(nexus_cloud::redact_url(url)));
    }
    // WP-10 / Faz 6 WP-1: plaintext only towards a loopback test server.
    if !tls && !nexus_cloud::is_loopback_host(&connect_host) {
        return Err(WsBridgeError::InsecureTransport(nexus_cloud::redact_url(
            url,
        )));
    }

    Ok(ParsedWsEndpoint {
        tls,
        connect_host,
        host_header: authority.to_string(),
        port,
        path_and_query: path_part.to_string(),
    })
}

impl BufferedWsClient {
    async fn connect(ws_url: &str, bearer_header: &str) -> Result<Self, WsBridgeError> {
        let parsed = parse_ws_endpoint(ws_url)?;
        tokio::time::timeout(WS_CONNECT_TIMEOUT, async move {
            let mut stream =
                connect_cloud_stream(&parsed.connect_host, parsed.port, parsed.tls).await?;

            let nonce_seed = unix_now_ms();
            let mut nonce_bytes = [0u8; 16];
            nonce_bytes[..8].copy_from_slice(&nonce_seed.to_le_bytes());
            nonce_bytes[8..].copy_from_slice(b"NexusCLI");
            let ws_key = BASE64_STD.encode(nonce_bytes);

            let upgrade_req = format!(
                "GET {} HTTP/1.1\r\n\
                 Host: {}\r\n\
                 Upgrade: websocket\r\n\
                 Connection: Upgrade\r\n\
                 Sec-WebSocket-Key: {}\r\n\
                 Sec-WebSocket-Version: 13\r\n\
                 User-Agent: nexuscan-cli/{}\r\n\
                 Authorization: {}\r\n\r\n",
                parsed.path_and_query, parsed.host_header, ws_key, CLI_VERSION, bearer_header,
            );
            stream.write_all(upgrade_req.as_bytes()).await?;
            stream.flush().await?;

            // Read HTTP Upgrade response into `read_buf` while preserving any trailing WS frame bytes!
            let mut read_buf = Vec::with_capacity(1024);
            let mut scratch = [0u8; 1024];
            let header_end = loop {
                if let Some(pos) = read_buf.windows(4).position(|w| w == b"\r\n\r\n") {
                    break pos;
                }
                if read_buf.len() >= MAX_WS_UPGRADE_HEADER_BYTES {
                    return Err(WsBridgeError::UpgradeRejected {
                        status: 0,
                        detail: "HTTP Upgrade headers exceeded 16 KiB".to_string(),
                        code: None,
                    });
                }
                let n = stream.read(&mut scratch).await?;
                if n == 0 {
                    return Err(WsBridgeError::UpgradeRejected {
                        status: 0,
                        detail: "EOF while reading HTTP Upgrade response".to_string(),
                        code: None,
                    });
                }
                read_buf.extend_from_slice(&scratch[..n]);
            };

            let header_text = String::from_utf8_lossy(&read_buf[..header_end]);
            let first_line = header_text.lines().next().unwrap_or("");
            let status = first_line
                .split_whitespace()
                .nth(1)
                .and_then(|s| s.parse::<u16>().ok())
                .unwrap_or(500);

            if status != 101 {
                let code = header_text
                    .lines()
                    .filter_map(|line| line.split_once(':'))
                    .find(|(name, _)| name.trim().eq_ignore_ascii_case(REJECT_CODE_HEADER))
                    .map(|(_, value)| value.trim().to_string());
                return Err(WsBridgeError::UpgradeRejected {
                    status,
                    detail: first_line.to_string(),
                    code,
                });
            }

            let read_pos = header_end + 4;
            let mask_seed = (nonce_seed as u32) ^ 0xA5C3_6E29;

            Ok(Self {
                stream,
                read_buf,
                read_pos,
                fragment_buf: Vec::new(),
                in_text_fragment: false,
                mask_state: if mask_seed == 0 {
                    0x5A3C_9E17
                } else {
                    mask_seed
                },
            })
        })
        .await
        .map_err(|_| WsBridgeError::ConnectTimeout)?
    }

    fn next_mask(&mut self) -> [u8; 4] {
        self.mask_state = self
            .mask_state
            .wrapping_mul(1_664_525)
            .wrapping_add(1_013_904_223);
        self.mask_state.to_le_bytes()
    }

    /// Removes one complete frame `(fin, opcode, unmasked payload)` from `read_buf`, or `None`
    /// (consuming nothing) while the frame is still incomplete.
    fn take_buffered_frame(&mut self) -> Result<Option<(bool, u8, Vec<u8>)>, WsBridgeError> {
        let buf = &self.read_buf[self.read_pos..];
        if buf.len() < 2 {
            return Ok(None);
        }
        let is_masked = (buf[1] & 0x80) != 0;
        let (payload_len, mut offset) = match buf[1] & 0x7F {
            126 => match buf.get(2..4) {
                Some(ext) => (u64::from(u16::from_be_bytes([ext[0], ext[1]])), 4usize),
                None => return Ok(None),
            },
            127 => match buf.get(2..10) {
                Some(ext) => {
                    let mut raw = [0u8; 8];
                    raw.copy_from_slice(ext);
                    (u64::from_be_bytes(raw), 10usize)
                }
                None => return Ok(None),
            },
            n => (u64::from(n), 2usize),
        };
        if payload_len > MAX_WS_FRAME_PAYLOAD_BYTES as u64 {
            return Err(WsBridgeError::FrameTooLarge);
        }
        let mut mask = [0u8; 4];
        if is_masked {
            match buf.get(offset..offset + 4) {
                Some(m) => mask.copy_from_slice(m),
                None => return Ok(None),
            }
            offset += 4;
        }
        let Some(raw_payload) = buf.get(offset..offset + payload_len as usize) else {
            return Ok(None);
        };
        let mut payload = raw_payload.to_vec();
        if is_masked {
            for (i, slot) in payload.iter_mut().enumerate() {
                *slot ^= mask[i & 3];
            }
        }
        let (fin, opcode) = ((buf[0] & 0x80) != 0, buf[0] & 0x0F);
        self.read_pos += offset + payload.len();
        if self.read_pos == self.read_buf.len() {
            self.read_buf.clear();
            self.read_pos = 0;
        }
        Ok(Some((fin, opcode, payload)))
    }

    async fn send_masked_frame(&mut self, opcode: u8, payload: &[u8]) -> Result<(), WsBridgeError> {
        let mask = self.next_mask();
        let len = payload.len();
        let mut frame = Vec::with_capacity(14 + len);
        frame.push(0x80 | (opcode & 0x0F)); // FIN = 1

        if len <= 125 {
            frame.push(0x80 | (len as u8));
        } else if len <= 65_535 {
            frame.push(0x80 | 126);
            frame.extend_from_slice(&(len as u16).to_be_bytes());
        } else {
            frame.push(0x80 | 127);
            frame.extend_from_slice(&(len as u64).to_be_bytes());
        }

        frame.extend_from_slice(&mask);
        for (i, &b) in payload.iter().enumerate() {
            frame.push(b ^ mask[i & 3]);
        }

        tokio::time::timeout(WS_WRITE_TIMEOUT, async {
            self.stream.write_all(&frame).await?;
            self.stream.flush().await
        })
        .await
        .map_err(|_| WsBridgeError::WriteTimeout)??;
        Ok(())
    }

    async fn send_text(&mut self, text: &str) -> Result<(), WsBridgeError> {
        self.send_masked_frame(0x01, text.as_bytes()).await
    }

    async fn recv_event(&mut self) -> Result<WsRecvEvent, WsBridgeError> {
        loop {
            let Some((fin, opcode, payload)) = self.take_buffered_frame()? else {
                let mut chunk = [0u8; 4096];
                let n = self.stream.read(&mut chunk).await?;
                if n == 0 {
                    if self.read_pos < self.read_buf.len() {
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::UnexpectedEof,
                            "EOF mid WebSocket frame",
                        )
                        .into());
                    }
                    return Ok(WsRecvEvent::Eof);
                }
                self.read_buf.extend_from_slice(&chunk[..n]);
                continue;
            };

            match opcode {
                0x01 => {
                    if fin {
                        self.fragment_buf.clear();
                        self.in_text_fragment = false;
                        return Ok(WsRecvEvent::Text(
                            String::from_utf8_lossy(&payload).into_owned(),
                        ));
                    } else {
                        self.fragment_buf.clear();
                        self.fragment_buf.extend_from_slice(&payload);
                        self.in_text_fragment = true;
                    }
                }
                0x00 => {
                    if self.in_text_fragment {
                        if self.fragment_buf.len().saturating_add(payload.len())
                            > MAX_WS_FRAME_PAYLOAD_BYTES
                        {
                            self.fragment_buf.clear();
                            self.in_text_fragment = false;
                            return Err(WsBridgeError::FrameTooLarge);
                        }
                        self.fragment_buf.extend_from_slice(&payload);
                        if fin {
                            self.in_text_fragment = false;
                            let text = String::from_utf8_lossy(&self.fragment_buf).into_owned();
                            self.fragment_buf.clear();
                            return Ok(WsRecvEvent::Text(text));
                        }
                    }
                }
                0x08 => {
                    let (code, reason) = if payload.len() >= 2 {
                        let c = u16::from_be_bytes([payload[0], payload[1]]);
                        let r = String::from_utf8_lossy(&payload[2..]).into_owned();
                        (Some(c), r)
                    } else {
                        (None, String::new())
                    };
                    return Ok(WsRecvEvent::Closed { code, reason });
                }
                0x09 => return Ok(WsRecvEvent::Ping(payload)),
                0x0A | 0x02 => {
                    // Ignore WS-level Pong or Binary frames
                }
                _ => {}
            }
        }
    }

    async fn close_gracefully(&mut self, code: u16) {
        let _ = self.send_masked_frame(0x08, &code.to_be_bytes()).await;
        let _ = tokio::time::timeout(WS_WRITE_TIMEOUT, self.stream.shutdown()).await;
    }
}

/// Converts and coalesces `nexus_hal::TelemetrySnapshotDto` frames so multiplexed branches
/// sharing `(bus_id, message_key)` merge signals oldest -> newest by `last_timestamp_us` into a
/// single authoritative `FrameTelemetryWireDto` per `(bus_id, message_key)`.
pub fn coalesce_and_convert_snapshot(
    snap: &TelemetrySnapshotDto,
    chronological_frames: Vec<ChronologicalFrameWireDto>,
) -> BridgeTelemetryFrame {
    let buses: Vec<BusHealthWireDto> = snap.buses.iter().map(convert_bus_health).collect();

    // Preserve deterministic order of first appearance while grouping by (bus_id, message_key)
    let mut group_order: Vec<(u8, String)> = Vec::with_capacity(snap.frames.len());
    let mut grouped: BTreeMap<(u8, String), Vec<&FrameTelemetryDto>> = BTreeMap::new();

    for frame in &snap.frames {
        let key = (frame.bus_id, frame.message_key.clone());
        grouped
            .entry(key.clone())
            .or_insert_with(|| {
                group_order.push(key);
                Vec::with_capacity(1)
            })
            .push(frame);
    }

    let mut coalesced_frames = Vec::with_capacity(group_order.len());
    let mut total_decoded_signals = 0u32;

    for key in group_order {
        let Some(mut entries) = grouped.remove(&key) else {
            continue;
        };

        let wire_frame = if entries.len() == 1 {
            convert_single_frame_telemetry(entries[0])
        } else {
            // Sort oldest -> newest by last_timestamp_us
            entries.sort_by_key(|e| e.last_timestamp_us);
            let newest = *entries.last().expect("non-empty mux group");
            let newest_ts = newest.last_timestamp_us;

            let mut merged_signals: BTreeMap<u32, LiveSignalWireDto> = BTreeMap::new();
            let mut total_rx_count = 0u64;
            let mut combined_changed_lo = 0u32;
            let mut combined_changed_hi = 0u32;

            for (idx, branch) in entries.iter().enumerate() {
                let is_newest_branch =
                    idx + 1 == entries.len() && branch.last_timestamp_us == newest_ts;
                total_rx_count = total_rx_count.saturating_add(branch.rx_count);
                combined_changed_lo |= branch.changed_bytes_lo;
                combined_changed_hi |= branch.changed_bytes_hi;

                for sig in &branch.signals {
                    merged_signals.insert(
                        sig.signal_id,
                        LiveSignalWireDto {
                            signal_id: sig.signal_id,
                            raw_int: sig.raw_int,
                            physical_value: sanitize_f64(sig.physical_value),
                            active_in_last_frame: is_newest_branch && sig.active_in_last_frame,
                            out_of_range: sig.out_of_range,
                            age_ms: f64::from(sig.age_ms),
                        },
                    );
                }
            }

            let active_mux_switches: BTreeMap<String, i64> = newest
                .active_mux_switches
                .iter()
                .map(|(k, &v)| (k.clone(), v))
                .collect();

            FrameTelemetryWireDto {
                bus_id: newest.bus_id,
                message_key: newest.message_key.clone(),
                arb_id: newest.arb_id,
                is_extended: newest.is_extended,
                is_fd: newest.is_fd,
                is_brs: newest.is_brs,
                is_tx: newest.is_tx,
                has_hw_timestamp: newest.has_hw_timestamp,
                dlc: newest.dlc.min(64),
                raw_bytes: newest.raw_bytes.clone(),
                changed_bytes_lo: combined_changed_lo,
                changed_bytes_hi: combined_changed_hi,
                last_timestamp_us: newest.last_timestamp_us,
                cycle_ms: sanitize_nonneg_f64(newest.cycle_ms),
                frequency_hz: sanitize_nonneg_f64(newest.frequency_hz),
                cycle_health: map_cycle_health(&newest.cycle_health),
                rx_count: total_rx_count,
                active_mux_switches,
                signals: merged_signals.into_values().collect(),
            }
        };

        total_decoded_signals =
            total_decoded_signals.saturating_add(wire_frame.signals.len() as u32);
        coalesced_frames.push(wire_frame);
    }

    BridgeTelemetryFrame {
        seq: snap.seq,
        timestamp_us: snap.timestamp_us,
        fps_rx: sanitize_nonneg_f64(snap.fps_rx),
        fps_tx: sanitize_nonneg_f64(snap.fps_tx),
        estimated_bus_load_pct: sanitize_nonneg_f64(snap.estimated_bus_load_pct).min(100.0),
        total_frames_rx: snap.total_frames_rx,
        total_frames_tx: snap.total_frames_tx,
        dropped_frames: snap.dropped_frames,
        active_ids_count: coalesced_frames.len() as u32,
        decoded_signals_count: total_decoded_signals,
        tx_panic_latched: snap.tx_panic_latched,
        buses,
        frames: coalesced_frames,
        recent_chronological: chronological_frames,
        chrono_seq_start: None,
        chrono_truncated: None,
    }
}

/// Reports the real arm state: only a direct `/ws/live` client of an `allow_remote_tx` agent can
/// arm (remote-tx-v1); the cloud path never accepts TX / arm commands.
fn convert_bus_health(b: &BusHealthDto) -> BusHealthWireDto {
    BusHealthWireDto {
        bus_id: b.bus_id,
        device_id: b.device_id.clone(),
        channel_name: b.channel_name.clone(),
        connected: b.connected,
        listen_only: b.listen_only,
        tx_armed: b.tx_armed,
        bus_state: map_bus_state(&b.bus_state),
        tx_error_count: b.tx_error_count,
        rx_error_count: b.rx_error_count,
    }
}

fn convert_single_frame_telemetry(f: &FrameTelemetryDto) -> FrameTelemetryWireDto {
    let active_mux_switches: BTreeMap<String, i64> = f
        .active_mux_switches
        .iter()
        .map(|(k, &v)| (k.clone(), v))
        .collect();

    let signals = f
        .signals
        .iter()
        .map(|s| LiveSignalWireDto {
            signal_id: s.signal_id,
            raw_int: s.raw_int,
            physical_value: sanitize_f64(s.physical_value),
            active_in_last_frame: s.active_in_last_frame,
            out_of_range: s.out_of_range,
            age_ms: f64::from(s.age_ms),
        })
        .collect();

    FrameTelemetryWireDto {
        bus_id: f.bus_id,
        message_key: f.message_key.clone(),
        arb_id: f.arb_id,
        is_extended: f.is_extended,
        is_fd: f.is_fd,
        is_brs: f.is_brs,
        is_tx: f.is_tx,
        has_hw_timestamp: f.has_hw_timestamp,
        dlc: f.dlc.min(64),
        raw_bytes: f.raw_bytes.clone(),
        changed_bytes_lo: f.changed_bytes_lo,
        changed_bytes_hi: f.changed_bytes_hi,
        last_timestamp_us: f.last_timestamp_us,
        cycle_ms: sanitize_nonneg_f64(f.cycle_ms),
        frequency_hz: sanitize_nonneg_f64(f.frequency_hz),
        cycle_health: map_cycle_health(&f.cycle_health),
        rx_count: f.rx_count,
        active_mux_switches,
        signals,
    }
}

/// Chronological frame accumulator between emitted bridge snapshots with stream-wide indexing
/// (docs/specs/test-pipelines.md §6.2). Index = frames ingested by the local pipeline
/// (`total_frames_rx + total_frames_tx + total_frames_err`), so lost frames (accumulator cap,
/// `RecvError::Lagged`, local ring wrap) show as `chrono_truncated` and an index gap.
pub struct ChronoAccumulator {
    ring: VecDeque<ChronologicalFrameWireDto>,
    complete: bool,
    end_index: u64,
    last_total: Option<u64>,
    truncated: bool,
}

impl ChronoAccumulator {
    pub fn new() -> Self {
        Self {
            ring: VecDeque::with_capacity(MAX_CHRONOLOGICAL_ACCUM),
            complete: false,
            end_index: 0,
            last_total: None,
            truncated: false,
        }
    }

    pub fn set_complete(&mut self, complete: bool) {
        self.complete = complete;
    }

    fn cap(&self) -> usize {
        if self.complete {
            MAX_CHRONOLOGICAL_ACCUM_COMPLETE
        } else {
            MAX_CHRONOLOGICAL_ACCUM
        }
    }

    pub fn push(&mut self, snap: &TelemetrySnapshotDto) {
        let total = snap
            .total_frames_rx
            .saturating_add(snap.total_frames_tx)
            .saturating_add(snap.total_frames_err);
        let incoming_start = total.saturating_sub(snap.recent_chronological.len() as u64);
        match self.last_total {
            // Local pipeline reset: indexes restart, continuity is broken.
            Some(prev) if total < prev => self.truncated = true,
            // Frames between the previous snapshot and this one never reached us.
            Some(prev) if incoming_start > prev => self.truncated = true,
            _ => {}
        }
        self.last_total = Some(total);
        self.end_index = total;
        let cap = self.cap();
        for c in &snap.recent_chronological {
            if self.ring.len() >= cap {
                self.ring.pop_front();
                self.truncated = true;
            }
            self.ring.push_back(ChronologicalFrameWireDto {
                timestamp_us: c.timestamp_us,
                bus_id: c.bus_id,
                message_key: c.message_key.clone(),
                arb_id: c.arb_id,
                is_extended: c.is_extended,
                is_fd: c.is_fd,
                is_brs: c.is_brs,
                is_tx: c.is_tx,
                is_error: c.is_error,
                dlc: c.dlc.min(64),
                raw_bytes: c.raw_bytes.clone(),
            });
        }
        while self.ring.len() > cap {
            self.ring.pop_front();
            self.truncated = true;
        }
    }

    /// Frames since the previous emission + index of the first one + truncation flag.
    pub fn drain(&mut self) -> (Vec<ChronologicalFrameWireDto>, u64, bool) {
        let start = self.end_index.saturating_sub(self.ring.len() as u64);
        let truncated = std::mem::replace(&mut self.truncated, false);
        (self.ring.drain(..).collect(), start, truncated)
    }
}

impl Default for ChronoAccumulator {
    fn default() -> Self {
        Self::new()
    }
}

fn update_local_can_metrics(state: &SharedAgentState, snap: &TelemetrySnapshotDto) {
    let coalesced = coalesce_and_convert_snapshot(snap, Vec::new());
    state.update_live_telemetry(coalesced);
}

fn map_bus_state(raw: &str) -> BusStateKind {
    match raw {
        "active" => BusStateKind::Active,
        "warning" => BusStateKind::Warning,
        "passive" => BusStateKind::Passive,
        "busOff" => BusStateKind::BusOff,
        _ => BusStateKind::Disconnected,
    }
}

fn map_cycle_health(raw: &str) -> CycleHealthKind {
    match raw {
        "nominal" => CycleHealthKind::Nominal,
        "jitterWarning" => CycleHealthKind::JitterWarning,
        "timeout" => CycleHealthKind::Timeout,
        _ => CycleHealthKind::Unconfigured,
    }
}

#[inline]
fn sanitize_f64(v: f64) -> f64 {
    if v.is_finite() {
        v
    } else {
        0.0
    }
}

#[inline]
fn sanitize_nonneg_f64(v: f64) -> f64 {
    if v.is_finite() && v > 0.0 {
        v
    } else {
        0.0
    }
}

pub(crate) fn unix_now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or(Duration::ZERO)
        .as_millis() as u64
}

/// Terminal outcome of [`run_ws_bridge_supervisor`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WsSupervisorOutcome {
    /// Clean local shutdown requested via `shutdown_rx` or closed pipeline channel.
    Shutdown,
    /// Permanent token rejection/revocation (`4003` / `4001` WS close or HTTP `401` / `403` upgrade).
    RevokedForbidden4003,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SessionExitReason {
    ShutdownRequested,
    RevokedForbidden4003,
    DisconnectedRetry,
}

/// Runs the supervised WebSocket bridge loop with `ExponentialBackoff::new(1_000, 15_000)`
/// until `shutdown_rx` signals `true` (`WsSupervisorOutcome::Shutdown`) or the device token
/// is permanently rejected/revoked (`WsSupervisorOutcome::RevokedForbidden4003`).
pub async fn run_ws_bridge_supervisor(
    config: EffectiveAgentConfig,
    loaded_db: Option<LoadedEdgeDatabase>,
    mut snapshot_rx: broadcast::Receiver<TelemetrySnapshotDto>,
    shared_state: Arc<SharedAgentState>,
    mut shutdown_rx: watch::Receiver<bool>,
) -> WsSupervisorOutcome {
    let mut backoff = ExponentialBackoff::new(DEFAULT_BACKOFF_BASE_MS, DEFAULT_BACKOFF_MAX_MS);
    let Some(bearer_header) = config.token.as_ref().map(|t| t.bearer_header_value()) else {
        // Cloud bridge disabled (web-only agent): nothing to supervise.
        return WsSupervisorOutcome::Shutdown;
    };
    let connect_url = config.ws_bridge_url.clone();

    loop {
        if *shutdown_rx.borrow() {
            return WsSupervisorOutcome::Shutdown;
        }

        match BufferedWsClient::connect(&connect_url, &bearer_header).await {
            Ok(mut ws) => {
                let connected_at = Instant::now();
                shared_state.write_metrics(|m| {
                    m.cloud_connected = true;
                    m.target_hz = BridgeTargetHz::Hz20.as_u8();
                });

                let outcome = run_single_ws_session(
                    &config,
                    loaded_db.as_ref(),
                    &mut ws,
                    &mut snapshot_rx,
                    &shared_state,
                    &mut shutdown_rx,
                )
                .await;

                let stayed_healthy = connected_at.elapsed() >= Duration::from_secs(2);
                shared_state.write_metrics(|m| {
                    m.cloud_connected = false;
                    m.capturing = false;
                    m.active_session_id = None;
                });

                match outcome {
                    Ok(SessionExitReason::ShutdownRequested) => {
                        ws.close_gracefully(1000).await;
                        return WsSupervisorOutcome::Shutdown;
                    }
                    Ok(SessionExitReason::RevokedForbidden4003) => {
                        eprintln!(
                            "[ERROR] Cloud bridge closed connection with 4003/4001 (revoked or forbidden device token). Stopping reconnects."
                        );
                        shared_state.write_metrics(|m| {
                            m.revoked_stopped = true;
                        });
                        return WsSupervisorOutcome::RevokedForbidden4003;
                    }
                    Ok(SessionExitReason::DisconnectedRetry) | Err(_) => {
                        if let Err(err) = &outcome {
                            eprintln!("[WARN] Cloud bridge session ended: {err}");
                        }
                        ws.close_gracefully(1000).await;
                        if stayed_healthy {
                            backoff.reset();
                        }
                    }
                }
            }
            Err(WsBridgeError::UpgradeRejected {
                status: status @ (401 | 403),
                code: Some(code),
                ..
            }) if PERMANENT_REJECT_CODES.contains(&code.as_str()) => {
                eprintln!(
                    "[ERROR] Cloud bridge rejected HTTP Upgrade with {status} ({code}). Device token is invalid or revoked; stopping reconnects."
                );
                shared_state.write_metrics(|m| {
                    m.revoked_stopped = true;
                });
                return WsSupervisorOutcome::RevokedForbidden4003;
            }
            Err(err) => {
                eprintln!("[WARN] Cloud bridge connect attempt failed: {err}");
            }
        }

        if *shutdown_rx.borrow() {
            return WsSupervisorOutcome::Shutdown;
        }

        shared_state.write_metrics(|m| {
            m.reconnect_attempts = m.reconnect_attempts.saturating_add(1);
        });

        let wait_delay = backoff.next_delay();
        let sleep_fut = tokio::time::sleep(wait_delay);
        tokio::pin!(sleep_fut);

        // Keep draining local 60Hz snapshots during backoff so `/api/live` & `/api/status` stay live
        loop {
            tokio::select! {
                _ = &mut sleep_fut => break,
                changed = shutdown_rx.changed() => {
                    if changed.is_err() || *shutdown_rx.borrow() {
                        return WsSupervisorOutcome::Shutdown;
                    }
                }
                snap_res = snapshot_rx.recv() => {
                    match snap_res {
                        Ok(snap) => update_local_can_metrics(&shared_state, &snap),
                        Err(broadcast::error::RecvError::Lagged(_)) => {}
                        Err(broadcast::error::RecvError::Closed) => {
                            return WsSupervisorOutcome::Shutdown;
                        }
                    }
                }
            }
        }
    }
}

async fn run_single_ws_session(
    config: &EffectiveAgentConfig,
    loaded_db: Option<&LoadedEdgeDatabase>,
    ws: &mut BufferedWsClient,
    snapshot_rx: &mut broadcast::Receiver<TelemetrySnapshotDto>,
    shared_state: &Arc<SharedAgentState>,
    shutdown_rx: &mut watch::Receiver<bool>,
) -> Result<SessionExitReason, WsBridgeError> {
    // Plane-1 handshake: the schema follows only if the cloud does not know its SHA-256.
    let hello = BridgeHelloFrame::new(
        config.explicit_device_id().unwrap_or("auto"),
        &config.project_id,
        CLI_VERSION,
        detect_host_os_label(),
        BridgeTargetHz::Hz20,
        loaded_db.map(|d| d.schema_sha256.clone()),
        loaded_db.map(|d| d.db_name.clone()),
    );
    ws.send_text(&serde_json::to_string(&hello)?).await?;

    // The database still to be sent on this connection, at most once.
    let mut unsent_db = loaded_db;
    let mut awaiting_ack = true;
    let ack_timeout = tokio::time::sleep(SCHEMA_ACK_TIMEOUT);
    tokio::pin!(ack_timeout);

    let mut decimator = CadenceDecimator::new(BridgeTargetHz::Hz20);
    let mut chrono_accum = ChronoAccumulator::new();
    let mut last_rtt_ms: u64 = 0;

    let mut ping_interval = tokio::time::interval(WS_PING_INTERVAL);
    ping_interval.set_missed_tick_behavior(MissedTickBehavior::Delay);
    // Consume initial tick at t=0 so first periodic PING fires at +2s
    ping_interval.tick().await;
    // WP-3: the cloud answers every PING with PONG, so silence means a half-open link.
    let mut last_inbound = Instant::now();

    loop {
        tokio::select! {
            biased;

            changed = shutdown_rx.changed() => {
                if changed.is_err() || *shutdown_rx.borrow() {
                    return Ok(SessionExitReason::ShutdownRequested);
                }
            }

            ws_ev = ws.recv_event() => {
                let ws_ev = ws_ev?;
                last_inbound = Instant::now();
                match ws_ev {
                    WsRecvEvent::Ping(payload) => ws.send_masked_frame(0x0A, &payload).await?,
                    WsRecvEvent::Text(raw_text) => {
                        let ack = handle_inbound_text_frame(
                            &raw_text,
                            ws,
                            &mut decimator,
                            &mut chrono_accum,
                            &mut last_rtt_ms,
                            shared_state,
                        )
                        .await?;
                        awaiting_ack &= ack.is_none();
                        if ack == Some(SchemaAckStatus::UploadRequired) {
                            send_schema_once(ws, &mut unsent_db).await?;
                        }
                    }
                    WsRecvEvent::Closed {
                        code: Some(code @ (4001 | 4003)),
                        reason,
                    } => {
                        if !reason.is_empty() {
                            eprintln!("[ERROR] Cloud bridge {code} close reason: {reason}");
                        }
                        ws.close_gracefully(code).await;
                        return Ok(SessionExitReason::RevokedForbidden4003);
                    }
                    WsRecvEvent::Closed { code, reason } => {
                        ws.close_gracefully(code.unwrap_or(1000)).await;
                        if code.is_some() || !reason.is_empty() {
                            eprintln!(
                                "[INFO] Cloud bridge WebSocket closed (code={code:?}, reason='{reason}')"
                            );
                        }
                        return Ok(SessionExitReason::DisconnectedRetry);
                    }
                    WsRecvEvent::Eof => {
                        return Ok(SessionExitReason::DisconnectedRetry);
                    }
                }
            }

            () = &mut ack_timeout, if awaiting_ack => {
                awaiting_ack = false;
                send_schema_once(ws, &mut unsent_db).await?;
            }

            _ = ping_interval.tick() => {
                if last_inbound.elapsed() >= WS_INBOUND_SILENCE_TIMEOUT {
                    return Err(WsBridgeError::InboundSilence);
                }
                let ping_msg = OutboundPingEnvelope {
                    msg_type: "PING",
                    timestamp_ms: unix_now_ms(),
                    latency_ms: last_rtt_ms,
                };
                let ping_json = serde_json::to_string(&ping_msg)?;
                ws.send_text(&ping_json).await?;
            }

            snap_res = snapshot_rx.recv() => {
                match snap_res {
                    Ok(snap) => {
                        chrono_accum.push(&snap);

                        if decimator.should_emit(snap.timestamp_us) {
                            let (drained_chrono, chrono_start, chrono_truncated) =
                                chrono_accum.drain();
                            let mut bridge_frame = coalesce_and_convert_snapshot(&snap, drained_chrono);
                            bridge_frame.chrono_seq_start = Some(chrono_start);
                            bridge_frame.chrono_truncated = Some(chrono_truncated);

                            let env = OutboundTelemetrySnapshotEnvelope {
                                msg_type: "TELEMETRY_SNAPSHOT",
                                snapshot: &bridge_frame,
                            };
                            let payload = serde_json::to_string(&env)?;
                            let send_res = ws.send_text(&payload).await;

                            shared_state.update_live_telemetry(bridge_frame);
                            send_res?;

                            shared_state.write_metrics(|m| {
                                m.snapshots_forwarded = m.snapshots_forwarded.saturating_add(1);
                            });
                        } else {
                            update_local_can_metrics(shared_state, &snap);
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(_skipped)) => {
                        // Zero local hot-path backpressure: resume from freshest snapshot!
                    }
                    Err(broadcast::error::RecvError::Closed) => {
                        return Ok(SessionExitReason::ShutdownRequested);
                    }
                }
            }
        }
    }
}

async fn send_schema_once(
    ws: &mut BufferedWsClient,
    unsent_db: &mut Option<&LoadedEdgeDatabase>,
) -> Result<(), WsBridgeError> {
    let Some(db) = unsent_db.take() else {
        return Ok(());
    };
    let update = OutboundSchemaUpdateEnvelope {
        msg_type: "BRIDGE_SCHEMA_UPDATE",
        active_db_name: &db.db_name,
        schema: &db.schema,
    };
    ws.send_text(&serde_json::to_string(&update)?).await
}

/// Applies one cloud frame; returns the status of a `SCHEMA_ACK`.
async fn handle_inbound_text_frame(
    raw_text: &str,
    ws: &mut BufferedWsClient,
    decimator: &mut CadenceDecimator,
    chrono: &mut ChronoAccumulator,
    last_rtt_ms: &mut u64,
    shared_state: &Arc<SharedAgentState>,
) -> Result<Option<SchemaAckStatus>, WsBridgeError> {
    match parse_inbound_cloud_message(raw_text) {
        Ok(InboundCloudMessage::RateControl(rc)) => {
            decimator.set_target_hz(rc.target_hz);
            chrono.set_complete(rc.complete_chrono);
            shared_state.write_metrics(|m| {
                m.target_hz = rc.target_hz.as_u8();
            });
        }
        Ok(InboundCloudMessage::CaptureStatus(cs)) => {
            shared_state.write_metrics(|m| {
                m.capturing = cs.capturing;
                m.active_session_id = cs.active_session_id;
                m.captured_frames_count = cs.captured_frames_count;
            });
        }
        Ok(InboundCloudMessage::Ping { timestamp_ms }) => {
            let pong = OutboundPongEnvelope {
                msg_type: "PONG",
                timestamp_ms,
            };
            let pong_json = serde_json::to_string(&pong)?;
            ws.send_text(&pong_json).await?;
        }
        Ok(InboundCloudMessage::Pong { timestamp_ms }) => {
            let rtt = unix_now_ms().saturating_sub(timestamp_ms);
            *last_rtt_ms = rtt;
            shared_state.write_metrics(|m| {
                m.latency_ms = rtt;
            });
        }
        Ok(InboundCloudMessage::SchemaAck(ack)) => {
            let label = match ack.status {
                SchemaAckStatus::Known => "known",
                SchemaAckStatus::UploadRequired => "upload_required",
            };
            shared_state.write_metrics(|m| {
                m.last_schema_ack_status = Some(label.to_string());
            });
            return Ok(Some(ack.status));
        }
        Ok(InboundCloudMessage::BridgeError { code, message }) => {
            eprintln!("[WARN] Cloud bridge error [{code}]: {message}");
        }
        Err(err) => reject_inbound_cloud_error(err, shared_state),
    }
    Ok(None)
}

/// Counts forbidden actuation commands (incl. `SET_BUS_MODE`) in `security_violations_rejected`.
fn reject_inbound_cloud_error(err: CloudProtocolError, shared_state: &SharedAgentState) {
    match err {
        CloudProtocolError::ForbiddenRemoteActuationCommand(cmd) => {
            shared_state.write_metrics(|m| {
                m.security_violations_rejected = m.security_violations_rejected.saturating_add(1);
            });
            eprintln!(
                "[SECURITY] Blocked forbidden remote actuation command '{cmd}' — Read-Only Listen-Only invariant enforced!"
            );
        }
        other_err => {
            eprintln!("[WARN] Ignored unrecognized/malformed cloud frame: {other_err}");
        }
    }
}

#[cfg(test)]
mod wp10_url_tests {
    use super::*;

    #[test]
    fn cloud_set_bus_mode_is_rejected_and_counted() {
        let argv = ["agent", "run", "--iface", "mock0", "--web", "127.0.0.1:0"];
        let crate::cli::CliCommand::AgentRun(args) = crate::cli::parse_cli_args(argv).unwrap()
        else {
            panic!("expected AgentRun");
        };
        let cfg = crate::config::EffectiveAgentConfig::resolve(None, &args).unwrap();
        let state = SharedAgentState::new(&cfg, None, None);
        for raw in [
            r#"{"type":"SET_BUS_MODE","listenOnly":false}"#,
            r#"{"type":"set_bus_mode","listenOnly":true}"#,
            r#"{"type":"SET_BUS_MODE","listenOnly":false,"armTx":true}"#,
            r#"{"type":"TX_FRAME","seq":1,"arbId":256,"isExtended":false,"isFd":false,"isBrs":false,"data":[1]}"#,
            r#"{"type":"PANIC_STOP"}"#,
        ] {
            let err = parse_inbound_cloud_message(raw).expect_err("must not parse");
            assert!(
                matches!(err, CloudProtocolError::ForbiddenRemoteActuationCommand(_)),
                "{err:?}"
            );
            reject_inbound_cloud_error(err, &state);
        }
        let st = state.snapshot();
        assert_eq!(st.security_violations_rejected, 5);
        assert!(!st.listen_only && !st.tx_armed);
    }

    #[test]
    fn ws_endpoint_is_loopback_only_and_errors_never_contain_the_token() {
        assert!(
            parse_ws_endpoint("ws://127.0.0.1:3000/api/bridge/ws?token=nxc_tok_secret").is_ok()
        );
        assert!(parse_ws_endpoint("ws://[::1]:3000/api/bridge/ws").is_ok());
        assert!(parse_ws_endpoint("ws://localhost/api/bridge/ws").is_ok());
        let tls = parse_ws_endpoint("wss://cloud.nexuscan.io/api/bridge/ws?token=nxc_tok_secret")
            .expect("wss allowed for remote hosts");
        assert!(tls.tls && tls.port == 443 && tls.connect_host == "cloud.nexuscan.io");
        for bad in [
            "ws://cloud.nexuscan.io/api/bridge/ws?token=nxc_tok_secret",
            "ws://192.168.0.10:3000/api/bridge/ws?token=nxc_tok_secret",
        ] {
            let err = parse_ws_endpoint(bad).err().expect("refused");
            let msg = err.to_string();
            assert!(matches!(err, WsBridgeError::InsecureTransport(_)), "{msg}");
            assert!(msg.contains("use https:// or wss://"), "{msg}");
            assert!(!msg.contains("nxc_tok_secret"), "token leaked: {msg}");
        }
        for invalid in [
            "http://127.0.0.1:3000/?token=nxc_tok_secret",
            "ws://127.0.0.1:notaport/?token=nxc_tok_secret",
            "ws://:3000/?token=nxc_tok_secret",
            "ws://u:nxc_tok_secret@127.0.0.1:3000/",
        ] {
            let err = parse_ws_endpoint(invalid).err().expect("invalid");
            let msg = err.to_string();
            assert!(matches!(err, WsBridgeError::InvalidWsUrl(_)), "{msg}");
            assert!(!msg.contains("nxc_tok_secret"), "token leaked: {msg}");
        }
    }
}

/// Wire parity with NexusCANCloud (WP-12): its QA validates the same files with Zod.
#[cfg(test)]
mod wire_fixture_tests {
    use super::*;
    use serde_json::{json, to_value, Value};

    const DBC: &str = r#"VERSION ""
BU_: BMS
BO_ 256 Pack: 8 BMS
 SG_ Page M : 0|8@1+ (1,0) [0|1] "" BMS
 SG_ Voltage m0 : 8|16@1+ (0.1,0) [0|1000] "V" BMS
 SG_ Current m1 : 8|16@1- (0.1,0) [-500|500] "A" BMS
VAL_ 256 Page 0 "Volt" 1 "Amp" ;
"#;

    fn snapshot() -> TelemetrySnapshotDto {
        let frame = |ts: u64, page: i64, signals: Value| {
            json!({
                "busId": 0, "messageKey": "std:0x100", "arbId": 256, "isExtended": false,
                "isFd": true, "isBrs": true, "isTx": false, "hasHwTimestamp": true, "dlc": 8,
                "rawBytes": [page, 16, 14, 0, 0, 0, 0, 0], "changedBytesLo": 6, "changedBytesHi": 0,
                "lastTimestampUs": ts, "cycleMs": 10.0, "frequencyHz": 100.0,
                "cycleHealth": "nominal", "rxCount": 21, "activeMuxSwitches": { "Page": page },
                "signals": signals,
            })
        };
        let signal = |id: u32, raw: i64, phys: f64| {
            json!({
                "signalId": id, "rawInt": raw, "physicalValue": phys, "activeInLastFrame": true,
                "outOfRange": false, "ageMs": 5,
            })
        };
        serde_json::from_value(json!({
            "seq": 7, "timestampUs": 250_000, "fpsRx": 100.0, "fpsTx": 0.0,
            "estimatedBusLoadPct": 12.5, "totalFramesRx": 42, "totalFramesTx": 0,
            "totalFramesErr": 1, "droppedFrames": 0, "activeIdsCount": 1,
            "decodedSignalsCount": 3, "txPanicLatched": false,
            "buses": [{
                "busId": 0, "deviceId": "socketcan:can0", "channelName": "can0",
                "connected": true, "listenOnly": false, "txArmed": false, "busState": "active",
                "txErrorCount": 0, "rxErrorCount": 0,
            }],
            "frames": [
                frame(230_000, 0, json!([signal(0, 0, 0.0), signal(1, 3600, 360.0)])),
                frame(240_000, 1, json!([signal(0, 1, 1.0), signal(2, -125, -12.5)])),
            ],
            "recentChronological": [],
        }))
        .unwrap()
    }

    #[test]
    fn outbound_frames_match_the_shared_fixtures() {
        let chrono = |arb_id: u32, is_error: bool| ChronologicalFrameWireDto {
            timestamp_us: 240_000,
            bus_id: 0,
            message_key: format!("std:0x{arb_id:X}"),
            arb_id,
            is_extended: false,
            is_fd: !is_error,
            is_brs: !is_error,
            is_tx: false,
            is_error,
            dlc: 2,
            raw_bytes: vec![1, 16],
        };
        let mut frame =
            coalesce_and_convert_snapshot(&snapshot(), vec![chrono(256, false), chrono(4, true)]);
        frame.chrono_seq_start = Some(41);
        frame.chrono_truncated = Some(false);

        let (_, schema) = nexus_netdb::parse_and_compile(
            DBC.as_bytes(),
            Some("pack.dbc"),
            &nexus_netdb::ParseOptions::default(),
        )
        .unwrap();
        let hello = |sha: Option<String>, db: Option<String>| {
            to_value(BridgeHelloFrame::new(
                "auto",
                "proj-1",
                CLI_VERSION,
                "linux (x86_64)",
                BridgeTargetHz::Hz20,
                sha,
                db,
            ))
        };
        let produced = [
            (
                "bridge_hello",
                hello(
                    Some(sha256_hex(DBC.as_bytes())),
                    Some("pack.dbc".to_string()),
                ),
            ),
            ("bridge_hello_no_database", hello(None, None)),
            (
                "bridge_schema_update",
                to_value(OutboundSchemaUpdateEnvelope {
                    msg_type: "BRIDGE_SCHEMA_UPDATE",
                    active_db_name: "pack.dbc",
                    schema: &schema,
                }),
            ),
            (
                "telemetry_snapshot",
                to_value(OutboundTelemetrySnapshotEnvelope {
                    msg_type: "TELEMETRY_SNAPSHOT",
                    snapshot: &frame,
                }),
            ),
            (
                "ping",
                to_value(OutboundPingEnvelope {
                    msg_type: "PING",
                    timestamp_ms: 1_700_000_000_123,
                    latency_ms: 12,
                }),
            ),
            (
                "pong",
                to_value(OutboundPongEnvelope {
                    msg_type: "PONG",
                    timestamp_ms: 1_700_000_000_123,
                }),
            ),
        ];
        let dir = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../nexus-cloud/tests/fixtures/bridge-wire"
        );
        for (name, value) in produced {
            let expected = json!({ "direction": "outbound", "frame": value.unwrap() });
            let path = format!("{dir}/outbound_{name}.json");
            let file: Value =
                serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
            assert_eq!(file, expected, "{path}");
        }
    }
}
