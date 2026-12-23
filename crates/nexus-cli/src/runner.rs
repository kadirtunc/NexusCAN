//! Headless Field Agent runtime orchestrator: `PipelineEngine` lifecycle,
//! local/cloud DBC loading, Read-Only Local Edge Web HMI (`/` & `/api/live` & `/api/status`),
//! WebSocket bridge supervisor, `4003` `EX_CONFIG` (`78`) termination, and clean `SIGINT` + `SIGTERM` shutdown.

use std::fs;
use std::io::Write;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use base64::engine::general_purpose::{STANDARD as BASE64_STD, STANDARD_NO_PAD as BASE64_NO_PAD};
use base64::Engine as _;
use nexus_cloud::{redact_url, DevicePairingState, ExponentialBackoff, PairingError};
use nexus_hal::{DriverRegistry, HalError, PipelineEngine, TelemetrySnapshotDto};
use serde::de::DeserializeOwned;
use serde::Deserialize;
use thiserror::Error;
use tokio::sync::{broadcast, watch};
use tokio::task::JoinHandle;

use crate::cli::{AgentPairArgs, CLI_VERSION};
use crate::config::{
    check_paired_config_writable, detect_host_os_label, detect_system_hostname,
    web_bind_is_loopback, write_paired_config, ConfigError, EffectiveAgentConfig,
};
use crate::http_client::{http_post_json, sync_project_database_from_cloud, HttpClientError};
use crate::web_status::{
    default_web_tls_dir, load_or_create_web_tls, spawn_web_status_server, AgentLiveSnapshotDto,
    AgentStatusDto, SharedAgentState, WebRoutes, WebServerOptions,
};
use crate::ws_bridge::{
    coalesce_and_convert_snapshot, run_ws_bridge_supervisor, LoadedEdgeDatabase,
    WsSupervisorOutcome,
};

static INSTANCE_SEQ: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Error)]
pub enum RunnerError {
    #[error("CAN HAL error: {0}")]
    Hal(#[from] HalError),

    #[error("Failed to read local database file '{path}': {source}")]
    DatabaseFileIo {
        path: String,
        #[source]
        source: std::io::Error,
    },

    /// The configured `[cloud] database` / `--cloud-database` does not exist.
    #[error(transparent)]
    CloudDatabase(HttpClientError),

    #[error("Failed to bind local status HTTP server on '{bind}': {source}")]
    WebBind {
        bind: String,
        #[source]
        source: std::io::Error,
    },

    /// Never contains the web token.
    #[error("Failed to load/create the web TLS certificate in '{dir}': {source}")]
    WebTls {
        dir: String,
        #[source]
        source: std::io::Error,
    },

    #[error(
        "Device token revoked or forbidden by NexusCANCloud (4003); stopping agent permanently"
    )]
    TokenRevoked4003,

    /// `require_hw_listen_only` is set and the controller cannot be put into hardware
    /// listen-only mode. Configuration / privilege problem: never retried.
    #[error("Refusing to start (require_hw_listen_only): {0}")]
    HardwareListenOnlyUnavailable(String),
}

/// Handle to a running headless telemetry agent instance (used by `nexuscan agent run` and E2E tests).
pub struct RunningAgentHandle {
    engine: Option<Arc<PipelineEngine>>,
    bus_mode: Arc<BusModeControl>,
    temp_root_dir: PathBuf,
    shared_state: Arc<SharedAgentState>,
    web_local_addr: Option<SocketAddr>,
    shutdown_tx: watch::Sender<bool>,
    ws_join: Option<JoinHandle<WsSupervisorOutcome>>,
    local_ingestor_join: Option<JoinHandle<()>>,
    /// One web server task, or two when `ws_bind` splits HMI and `/ws/live`.
    web_joins: Vec<JoinHandle<()>>,
}

impl RunningAgentHandle {
    pub fn status_snapshot(&self) -> AgentStatusDto {
        self.shared_state.snapshot()
    }

    pub fn live_snapshot(&self) -> AgentLiveSnapshotDto {
        self.shared_state.live_snapshot()
    }

    pub fn web_local_addr(&self) -> Option<SocketAddr> {
        self.web_local_addr
    }

    /// Cleanly closes the WebSocket bridge (`1000`), stops the optional `/api/status` & Edge HMI server,
    /// disconnects all CAN buses (`< 25ms`), and removes temporary runtime directories.
    pub async fn shutdown(mut self) -> AgentStatusDto {
        // Dead-man: disarm before anything else.
        self.bus_mode.shutdown().await;
        let _ = self.shutdown_tx.send(true);
        if let Some(ws_handle) = self.ws_join.take() {
            let _ = ws_handle.await;
        }
        if let Some(local_handle) = self.local_ingestor_join.take() {
            let _ = local_handle.await;
        }
        for web_handle in self.web_joins.drain(..) {
            let _ = web_handle.await;
        }

        let final_status = self.shared_state.snapshot();

        if let Some(engine) = self.engine.take() {
            let _ = tokio::task::spawn_blocking(move || {
                engine.cmd_disconnect_all_buses();
                drop(engine);
            })
            .await;
        }

        let _ = fs::remove_dir_all(&self.temp_root_dir);
        final_status
    }
}

/// Reply to a `/ws/live` `SET_BUS_MODE` / `PANIC_STOP` request (remote-device-v1 §2.3, remote-tx-v1 §1.2).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BusModeReply {
    /// Mode actually in effect after the request.
    pub listen_only: bool,
    /// TX arm state actually in effect after the request.
    pub tx_armed: bool,
    pub ok: bool,
    pub error: Option<String>,
}

pub const REMOTE_TX_DISABLED: &str =
    "remote TX is disabled on this agent (start it with --allow-remote-tx)";

/// Validated `/ws/live` `TX_FRAME` payload (remote-tx-v1 §1.3).
#[derive(Debug, Clone)]
pub struct RemoteTxFrame {
    pub arb_id: u32,
    pub is_extended: bool,
    pub is_fd: bool,
    pub is_brs: bool,
    pub data: Vec<u8>,
}

impl RemoteTxFrame {
    /// Agent-side trust-boundary check, on top of the engine's own arm/panic interlocks.
    pub fn validate(&self, agent_fd: bool) -> Result<(), String> {
        let max_id = if self.is_extended { 0x1FFF_FFFF } else { 0x7FF };
        if self.arb_id > max_id {
            return Err(format!("arbId 0x{:X} out of range", self.arb_id));
        }
        let len = self.data.len();
        if self.is_fd {
            if !agent_fd {
                return Err("CAN-FD is disabled on this agent".into());
            }
            if !(len <= 8 || matches!(len, 12 | 16 | 20 | 24 | 32 | 48 | 64)) {
                return Err(format!("invalid CAN-FD length {len}"));
            }
        } else {
            if self.is_brs {
                return Err("BRS requires a CAN-FD frame".into());
            }
            if len > 8 {
                return Err(format!("classic CAN length {len} exceeds 8"));
            }
        }
        Ok(())
    }
}

pub const BUS_MODE_OWNED_BY_AGENT: &str = "bus hardware mode is owned by the agent";

/// Remote TX arm of Bus 0, used only by the direct `/ws/live` channel. The hardware mode
/// (Listen-Only / ACK) comes from the existing SocketCAN link or the adapter configuration
/// and is never changed at runtime
/// (remote-agent-hw-mode-v1 §1). TX arms only when `allow_remote_tx` is set, the bus is in ACK
/// mode and no other connection controls TX (single controller slot, dead-man disarm on release).
pub struct BusModeControl {
    engine: Arc<PipelineEngine>,
    state: Arc<SharedAgentState>,
    bus_id: u8,
    interface: String,
    allow_remote_tx: bool,
    /// `/ws/live` connection id that armed TX (`0` = none).
    controller: AtomicU64,
    /// Serializes arm changes; `true` once the agent is shutting down. Owned guards are moved
    /// into the blocking engine call so a cancelled request still holds the lock until it finishes.
    lock: Arc<tokio::sync::Mutex<bool>>,
}

impl BusModeControl {
    /// `SET_BUS_MODE{listenOnly?, armTx}` from connection `conn`. `listenOnly`, if present, must
    /// match the agent's mode. Any request without `armTx:true` leaves TX disarmed (remote-tx-v1 §1.2).
    pub async fn set_mode(
        &self,
        conn: u64,
        listen_only: Option<bool>,
        arm_tx: bool,
    ) -> BusModeReply {
        let closed = Arc::clone(&self.lock).lock_owned().await;
        let current = self.state.listen_only();
        let fail = |e: String| BusModeReply {
            listen_only: current,
            tx_armed: self.state.tx_armed(),
            ok: false,
            error: Some(e),
        };
        if *closed {
            return fail("agent is shutting down".into());
        }
        if listen_only.is_some_and(|lo| lo != current) {
            return fail(BUS_MODE_OWNED_BY_AGENT.into());
        }
        if arm_tx {
            if !self.allow_remote_tx {
                return fail(REMOTE_TX_DISABLED.into());
            }
            if current {
                return fail("cannot arm TX: the agent bus is in hardware Listen-Only mode".into());
            }
            let owner = self.controller.load(Ordering::Acquire);
            if owner != 0 && owner != conn {
                return fail("another client controls TX".into());
            }
        }
        if arm_tx != self.state.tx_armed() {
            if let Err(e) = self.set_armed(closed, arm_tx, conn).await {
                return fail(e);
            }
        }
        BusModeReply {
            listen_only: current,
            tx_armed: arm_tx,
            ok: true,
            error: None,
        }
    }

    /// Arms (claiming the controller slot for `conn`) or disarms Bus 0 without a reopen.
    async fn set_armed(
        &self,
        closed: tokio::sync::OwnedMutexGuard<bool>,
        arm: bool,
        conn: u64,
    ) -> Result<(), String> {
        assert!(
            !arm || self.allow_remote_tx,
            "SAFETY INVARIANT VIOLATION: TX may only be armed when allow_remote_tx is set"
        );
        if !arm {
            // Fail-safe: report disarmed before the engine call so no new TX_FRAME is accepted.
            self.controller.store(0, Ordering::Release);
            self.state.set_tx_armed(false);
        } else {
            self.controller.store(conn, Ordering::Release);
        }
        let engine = Arc::clone(&self.engine);
        let bus = self.bus_id;
        let res = tokio::task::spawn_blocking(move || {
            let _closed = closed;
            engine.cmd_arm_active_bus(bus, arm)
        })
        .await
        .map_err(|e| format!("bus arm task failed: {e}"))
        .and_then(|r| r.map_err(|e| e.to_string()));
        match res {
            Ok(health) if health.tx_armed == arm => {
                self.state.set_tx_armed(arm);
                eprintln!(
                    "[{}] {} remote TX {} (conn={conn})",
                    if arm { "WARN" } else { "INFO" },
                    self.interface,
                    if arm { "ARMED" } else { "disarmed" }
                );
                Ok(())
            }
            other => {
                if arm {
                    self.controller.store(0, Ordering::Release);
                }
                let e = match other {
                    Err(e) => e,
                    Ok(_) => "engine did not apply the TX arm state".to_string(),
                };
                eprintln!(
                    "[WARN] {} remote TX arm={arm} failed (conn={conn}): {e}",
                    self.interface
                );
                Err(e)
            }
        }
    }

    /// `PANIC_STOP` from any authenticated client: disarm, keep the bus mode.
    pub async fn panic_stop(&self) -> BusModeReply {
        let closed = Arc::clone(&self.lock).lock_owned().await;
        let listen_only = self.state.listen_only();
        let res = if listen_only {
            Ok(())
        } else {
            self.set_armed(closed, false, 0).await
        };
        BusModeReply {
            listen_only,
            tx_armed: self.state.tx_armed(),
            ok: res.is_ok(),
            error: res.err(),
        }
    }

    /// Dead-man: connection `conn` is gone (close / error / idle timeout); disarm if it was the
    /// TX controller. ACK mode is kept.
    pub async fn release(&self, conn: u64) {
        let closed = Arc::clone(&self.lock).lock_owned().await;
        if conn != 0 && self.controller.load(Ordering::Acquire) == conn {
            let _ = self.set_armed(closed, false, conn).await;
        }
    }

    /// True when `conn` armed TX and the arm is still in effect.
    pub fn is_controller(&self, conn: u64) -> bool {
        conn != 0 && self.controller.load(Ordering::Acquire) == conn && self.state.tx_armed()
    }

    /// Sends one validated `TX_FRAME` on Bus 0. The engine re-checks Listen-Only / arm / panic.
    /// Blocks up to the engine's TX-completion timeout (50 ms): call off the async loop.
    pub fn transmit(&self, frame: RemoteTxFrame) -> Result<(), String> {
        self.engine
            .cmd_transmit_raw_frame(
                self.bus_id,
                frame.arb_id,
                frame.is_extended,
                frame.is_fd,
                frame.is_brs,
                frame.data,
                None,
                None,
            )
            .map(|_| ())
            .map_err(|e| e.to_string())
    }

    /// Agent shutdown: refuse further requests and disarm immediately.
    async fn shutdown(&self) {
        let mut closed = Arc::clone(&self.lock).lock_owned().await;
        *closed = true;
        if self.state.tx_armed() || self.controller.load(Ordering::Acquire) != 0 {
            let _ = self.set_armed(closed, false, 0).await;
        }
    }
}

fn create_isolated_runtime_dirs() -> (PathBuf, PathBuf, PathBuf) {
    let pid = std::process::id();
    let seq = INSTANCE_SEQ.fetch_add(1, Ordering::Relaxed);
    let dir_name = if seq == 0 {
        format!("nexuscan-agent-{pid}")
    } else {
        format!("nexuscan-agent-{pid}-{seq}")
    };
    let root = std::env::temp_dir().join(dir_name);
    let projects = root.join("projects");
    let traces = root.join("traces");
    let _ = fs::create_dir_all(&projects);
    let _ = fs::create_dir_all(&traces);
    (root, projects, traces)
}

async fn run_local_telemetry_ingestor(
    mut rx: broadcast::Receiver<TelemetrySnapshotDto>,
    shared_state: Arc<SharedAgentState>,
    mut shutdown_rx: watch::Receiver<bool>,
) {
    const JOURNAL_INTERVAL: Duration = Duration::from_secs(30);
    let mut journal_tick = tokio::time::interval_at(
        tokio::time::Instant::now() + JOURNAL_INTERVAL,
        JOURNAL_INTERVAL,
    );
    journal_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut bus_connected = true;
    let mut tx_armed = false;
    let mut total_tx = 0u64;
    let mut reported_tx = 0u64;
    loop {
        tokio::select! {
            changed = shutdown_rx.changed() => {
                if changed.is_err() || *shutdown_rx.borrow() {
                    break;
                }
            }
            _ = journal_tick.tick() => {
                let status = shared_state.snapshot();
                let tx_frames = total_tx.saturating_sub(reported_tx);
                reported_tx = total_tx;
                let can_mode = if status.listen_only { "listen_only" } else { "ack" };
                eprintln!(
                    "[INFO] Agent status: interface={} can_connected={bus_connected} hw_mode={can_mode} live_clients={} cloud_connected={} tx_armed={tx_armed} tx_active_in_window={} tx_frames_in_window={tx_frames} tx_total={total_tx} rx_total={} rx_fps={:.1} dropped={} uptime_s={}",
                    status.interface,
                    shared_state.live_client_count(),
                    status.cloud_connected,
                    tx_frames > 0,
                    status.total_frames_rx,
                    status.fps_rx,
                    status.dropped_frames,
                    status.uptime_secs,
                );
            }
            res = rx.recv() => {
                match res {
                    Ok(snap) => {
                        let bus = snap.buses.iter().find(|bus| bus.bus_id == 0 && bus.connected);
                        let connected = bus.is_some();
                        if connected != bus_connected {
                            eprintln!(
                                "[{}] Agent CAN channel {}: interface={}",
                                if connected { "INFO" } else { "WARN" },
                                if connected { "connected" } else { "disconnected" },
                                shared_state.snapshot().interface,
                            );
                            bus_connected = connected;
                        }
                        tx_armed = bus.is_some_and(|bus| bus.tx_armed);
                        total_tx = snap.total_frames_tx;
                        let coalesced = coalesce_and_convert_snapshot(&snap, Vec::new());
                        shared_state.update_live_telemetry(coalesced);
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => {}
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
        }
    }
}

/// Starts the `PipelineEngine`, opens Bus `0` (Listen-Only unless `listen_only = false`; TX disarmed),
/// loads/syncs any `.dbc`/`.kcd` database, starts the optional Read-Only Edge Web HMI,
/// and spawns the `NexusCANCloud` WebSocket bridge task.
pub async fn spawn_agent_runtime(
    config: EffectiveAgentConfig,
) -> Result<RunningAgentHandle, RunnerError> {
    let (config, hardware_listen_only) = resolve_running_link(config)?;
    let (temp_root_dir, projects_dir, traces_dir) = create_isolated_runtime_dirs();
    let engine = Arc::new(PipelineEngine::with_storage_dirs(
        DriverRegistry::with_builtin_drivers(),
        projects_dir,
        traces_dir,
    ));

    // 1. Open CAN / CAN-FD Bus 0 in the configured mode (Listen-Only unless listen_only = false)
    let channel_cfg = config.to_channel_config_dto();
    assert_eq!(
        channel_cfg.listen_only, config.listen_only,
        "SAFETY INVARIANT VIOLATION: ChannelConfigDto.listen_only must match the configuration"
    );

    let bus_health =
        match engine.cmd_connect_bus(config.resolved_device_id.clone(), channel_cfg.clone()) {
            Ok(h) => h,
            Err(e) => {
                let _ = fs::remove_dir_all(&temp_root_dir);
                if e.is_hw_listen_only_unavailable() {
                    return Err(RunnerError::HardwareListenOnlyUnavailable(e.to_string()));
                }
                return Err(RunnerError::Hal(e));
            }
        };
    assert!(
        bus_health.listen_only == config.listen_only && !bus_health.tx_armed,
        "SAFETY INVARIANT VIOLATION: connected bus must report the configured listen_only and tx_armed=false"
    );

    eprintln!(
        "[INFO] Opened CAN channel '{}' ({}) at {} bps (FD: {}, data: {} bps, Listen-Only: {})",
        bus_health.channel_name,
        bus_health.device_id,
        config.bitrate,
        config.enable_fd,
        config.data_bitrate,
        config.listen_only
    );
    if hardware_listen_only == Some(false) {
        eprintln!(
            "[INFO] {} controller is in its existing ACK mode.",
            bus_health.channel_name
        );
    }

    // 2. Load local `--dbc` database OR auto-sync active project database from Cloud
    let loaded_db: Option<LoadedEdgeDatabase> = if let Some(local_dbc) = &config.dbc_path {
        let raw_bytes = match fs::read(local_dbc) {
            Ok(b) => b,
            Err(source) => {
                engine.cmd_disconnect_all_buses();
                let _ = fs::remove_dir_all(&temp_root_dir);
                return Err(RunnerError::DatabaseFileIo {
                    path: local_dbc.display().to_string(),
                    source,
                });
            }
        };
        let file_name = local_dbc
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("local.dbc")
            .to_string();
        let b64 = BASE64_STD.encode(&raw_bytes);
        let schema = match engine.cmd_load_database_content(file_name.clone(), b64, false) {
            Ok(s) => s,
            Err(e) => {
                engine.cmd_disconnect_all_buses();
                let _ = fs::remove_dir_all(&temp_root_dir);
                return Err(RunnerError::Hal(e));
            }
        };
        eprintln!(
            "[INFO] Loaded local database '{}' ({} messages, {} signals)",
            file_name,
            schema.messages.len(),
            schema.signals.len()
        );
        Some(LoadedEdgeDatabase::new(file_name, schema, &raw_bytes))
    } else if let (true, Some(cloud_token)) = (config.auto_sync_dbc, config.token.as_ref()) {
        match sync_project_database_from_cloud(
            &config.cloud_url,
            &config.project_id,
            cloud_token,
            config.cloud_database.as_deref(),
        )
        .await
        {
            Ok(Some(synced)) => {
                let raw_bytes = BASE64_STD
                    .decode(synced.content_base64.trim())
                    .or_else(|_| BASE64_NO_PAD.decode(synced.content_base64.trim()))
                    .unwrap_or_default();
                match engine.cmd_load_database_content(
                    synced.file_name.clone(),
                    synced.content_base64,
                    false,
                ) {
                    Ok(schema) => {
                        eprintln!(
                            "[INFO] Auto-synced cloud database '{}' ({} messages, {} signals)",
                            synced.file_name,
                            schema.messages.len(),
                            schema.signals.len()
                        );
                        Some(LoadedEdgeDatabase::new(
                            synced.file_name,
                            schema,
                            &raw_bytes,
                        ))
                    }
                    Err(err) => {
                        eprintln!(
                            "[WARN] Cloud database '{}' could not be compiled ({err}); streaming raw CAN frames.",
                            synced.file_name
                        );
                        None
                    }
                }
            }
            Ok(None) => {
                eprintln!(
                    "[INFO] Project '{}' has 0 cloud databases; streaming raw CAN frames.",
                    config.project_id
                );
                None
            }
            Err(err @ HttpClientError::DatabaseNotFound { .. }) => {
                engine.cmd_disconnect_all_buses();
                let _ = fs::remove_dir_all(&temp_root_dir);
                return Err(RunnerError::CloudDatabase(err));
            }
            Err(err) => {
                eprintln!("[INFO] Cloud DBC auto-sync skipped ({err}); streaming raw CAN frames.");
                None
            }
        }
    } else {
        None
    };

    let shared_state = Arc::new(SharedAgentState::with_hardware_mode(
        &config,
        hardware_listen_only,
        loaded_db.as_ref().map(|d| d.db_name.clone()),
        loaded_db.as_ref().map(|d| &d.schema),
    ));
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let bus_mode = Arc::new(BusModeControl {
        engine: Arc::clone(&engine),
        state: Arc::clone(&shared_state),
        bus_id: channel_cfg.bus_id,
        interface: config.interface.clone(),
        allow_remote_tx: config.allow_remote_tx,
        controller: AtomicU64::new(0),
        lock: Arc::new(tokio::sync::Mutex::new(false)),
    });

    // 3. Optional Read-Only Local Edge Web HMI & `/api/status` Server
    let mut web_local_addr = None;
    let mut web_joins = Vec::new();
    if config.web_enabled {
        let tls = if config.web_tls {
            let dir = config
                .web_tls_dir
                .clone()
                .unwrap_or_else(default_web_tls_dir);
            match load_or_create_web_tls(&dir, &config.hostname) {
                Ok(material) => {
                    println!("TLS fingerprint (SHA-256): {}", material.fingerprint);
                    eprintln!("[INFO] Web TLS certificate: {}", material.dir.display());
                    shared_state.set_tls_fingerprint(material.fingerprint);
                    Some(material.server_config)
                }
                Err(source) => {
                    engine.cmd_disconnect_all_buses();
                    let _ = fs::remove_dir_all(&temp_root_dir);
                    return Err(RunnerError::WebTls {
                        dir: dir.display().to_string(),
                        source,
                    });
                }
            }
        } else {
            let public = std::iter::once(&config.web_bind)
                .chain(config.ws_bind.as_ref())
                .find(|b| !web_bind_is_loopback(b));
            if let Some(bind) = public {
                println!(
                    "[WARN] plaintext: web server on '{bind}' without TLS (allow_plaintext) - use only on a VPN / trusted network"
                );
            }
            None
        };
        let (http, ws) = if tls.is_some() {
            ("https", "wss")
        } else {
            ("http", "ws")
        };
        let token_hint = if config.web_token.is_some() {
            "  (open with #token=<token> appended)"
        } else {
            ""
        };
        let listeners = match &config.ws_bind {
            None => vec![(config.web_bind.as_str(), WebRoutes::All)],
            Some(ws_bind) => vec![
                (config.web_bind.as_str(), WebRoutes::Hmi),
                (ws_bind.as_str(), WebRoutes::Live),
            ],
        };
        for (bind, routes) in listeners {
            let opts = WebServerOptions {
                token: config.web_token.clone(),
                tls: tls.clone(),
                snapshots: (routes != WebRoutes::Hmi).then(|| engine.subscribe()),
                bus_mode: Some(Arc::clone(&bus_mode)),
                routes,
            };
            match spawn_web_status_server(
                bind,
                Arc::clone(&shared_state),
                shutdown_rx.clone(),
                opts,
            )
            .await
            {
                Ok((addr, join)) => {
                    match routes {
                        WebRoutes::All => eprintln!(
                            "[INFO] Web HMI (browser): {http}://{addr}/{token_hint}; API: {http}://{addr}/api/status, desktop live endpoint: {ws}://{addr}/ws/live, auth: {}",
                            if config.web_token.is_some() { "Bearer token" } else { "none (loopback)" }
                        ),
                        WebRoutes::Hmi => {
                            eprintln!("[INFO] Web HMI (browser): {http}://{addr}/{token_hint}");
                        }
                        WebRoutes::Live => {
                            eprintln!("[INFO] Desktop live endpoint: {ws}://{addr}/ws/live");
                        }
                    }
                    if routes != WebRoutes::Live {
                        web_local_addr = Some(addr);
                    }
                    web_joins.push(join);
                }
                Err(source) => {
                    // Stop a listener that already started before cleaning up.
                    let _ = shutdown_tx.send(true);
                    for join in web_joins {
                        let _ = join.await;
                    }
                    engine.cmd_disconnect_all_buses();
                    let _ = fs::remove_dir_all(&temp_root_dir);
                    return Err(RunnerError::WebBind {
                        bind: bind.to_string(),
                        source,
                    });
                }
            }
        }
    }

    // 4. Spawn dedicated 60Hz local state updater so `/api/live` & `/` work 100% offline
    let local_rx = engine.subscribe();
    let local_state = Arc::clone(&shared_state);
    let local_shutdown = shutdown_rx.clone();
    let local_ingestor_join = tokio::spawn(async move {
        run_local_telemetry_ingestor(local_rx, local_state, local_shutdown).await;
    });

    // 5. Subscribe to 60Hz `StateTable` telemetry and spawn non-blocking WebSocket bridge
    // supervisor (only when NexusCANCloud is configured; otherwise the agent is web-only).
    let ws_join = if config.cloud_enabled() {
        let snapshot_rx = engine.subscribe();
        let ws_state = Arc::clone(&shared_state);
        let ws_shutdown = shutdown_rx.clone();
        Some(tokio::spawn(async move {
            run_ws_bridge_supervisor(config, loaded_db, snapshot_rx, ws_state, ws_shutdown).await
        }))
    } else {
        eprintln!("[INFO] No NexusCANCloud configured: running web-only (CAN + local web server).");
        None
    };

    Ok(RunningAgentHandle {
        engine: Some(engine),
        bus_mode,
        temp_root_dir,
        shared_state,
        web_local_addr,
        shutdown_tx,
        ws_join,
        local_ingestor_join: Some(local_ingestor_join),
        web_joins,
    })
}

/// Adopts kernel link settings before opening the agent socket. The configured
/// Listen-Only request can still lock software TX on a controller in ACK mode.
fn resolve_running_link(
    config: EffectiveAgentConfig,
) -> Result<(EffectiveAgentConfig, Option<bool>), RunnerError> {
    #[cfg(target_os = "linux")]
    if let Some(iface) = config.resolved_device_id.strip_prefix("socketcan:") {
        let link = nexus_hal::SocketCanDriver::existing_link(iface).map_err(HalError::from)?;
        let mut config = config;
        config.bitrate = link.bitrate.unwrap_or(config.bitrate);
        config.enable_fd &= link.enable_fd;
        if config.enable_fd {
            config.data_bitrate = link.data_bitrate.unwrap_or(config.data_bitrate);
        }
        if link.listen_only == Some(true) {
            config.listen_only = true;
            config.allow_remote_tx = false;
        }
        return Ok((config, link.listen_only));
    }
    Ok((config, None))
}

const PAIR_POLL_INTERVAL: Duration = Duration::from_secs(2);
const PAIR_POLL_MAX_BACKOFF_MS: u64 = 15_000;

/// Never carries the device or poll token.
#[derive(Debug, Error)]
enum PairError {
    #[error(transparent)]
    Config(#[from] ConfigError),
    #[error(transparent)]
    Http(#[from] HttpClientError),
    #[error(transparent)]
    Pairing(#[from] PairingError),
    #[error("The cloud approved the pairing without a token or project; pair again")]
    IncompleteApproval,
    #[error("Pairing code expired before it was approved; run 'nexuscan agent pair' again")]
    Expired,
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PairInitResponse {
    pairing_code: String,
    poll_token: String,
    expires_in_sec: u32,
}

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum PairPollStatus {
    Pending,
    Approved,
    Expired,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PairPollResponse {
    status: PairPollStatus,
    token_once: Option<String>,
    project_id: Option<String>,
}

/// `nexuscan agent pair`: returns the process exit code.
pub fn execute_agent_pair(
    args: &AgentPairArgs,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> i32 {
    let result = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(PairError::from)
        .and_then(|rt| rt.block_on(pair_with_cloud(args, PAIR_POLL_INTERVAL, stdout, stderr)));
    match result {
        Ok(()) => 0,
        Err(err) => {
            let _ = writeln!(stderr, "Pairing failed: {err}");
            1
        }
    }
}

async fn pair_with_cloud(
    args: &AgentPairArgs,
    poll_interval: Duration,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> Result<(), PairError> {
    let cloud_url = args.cloud_url.trim().trim_end_matches('/');
    check_paired_config_writable(&args.config_path, cloud_url)?;

    let hostname = detect_system_hostname();
    let request = serde_json::json!({
        "deviceName": args.device_name.clone().unwrap_or_else(|| format!("Headless Agent ({hostname})")),
        "hostname": hostname,
        "hostOs": detect_host_os_label(),
        "nexusCanVersion": CLI_VERSION,
        "adapterSummary": "Headless CAN/CAN-FD agent",
    });
    let init: PairInitResponse = pair_post(cloud_url, "request", &request).await?;
    let deadline = Instant::now() + Duration::from_secs(init.expires_in_sec.into());
    let mut state = DevicePairingState::begin(&init.pairing_code, init.poll_token)?;
    if let DevicePairingState::PendingApproval { pairing_code, .. } = &state {
        writeln!(stdout, "Pairing code: {pairing_code}")?;
        writeln!(
            stdout,
            "Approve it at {} within {} s. Waiting ...",
            redact_url(cloud_url),
            init.expires_in_sec
        )?;
        stdout.flush()?;
    }

    let base_ms = u64::try_from(poll_interval.as_millis()).unwrap_or(u64::MAX);
    let mut backoff = ExponentialBackoff::new(base_ms.saturating_mul(2), PAIR_POLL_MAX_BACKOFF_MS);
    let mut delay = poll_interval;
    while let DevicePairingState::PendingApproval { poll_token, .. } = &state {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            state.mark_expired();
            break;
        }
        tokio::time::sleep(delay.min(remaining)).await;

        let body = serde_json::json!({ "pollToken": poll_token });
        match pair_post::<PairPollResponse>(cloud_url, "poll", &body).await {
            Ok(poll) => {
                backoff.reset();
                delay = poll_interval;
                match poll.status {
                    PairPollStatus::Pending => {}
                    PairPollStatus::Expired => state.mark_expired(),
                    PairPollStatus::Approved => {
                        let (Some(project_id), Some(token)) = (poll.project_id, poll.token_once)
                        else {
                            return Err(PairError::IncompleteApproval);
                        };
                        state.complete_approval(project_id, token)?;
                    }
                }
            }
            Err(
                err @ (HttpClientError::Timeout
                | HttpClientError::Io(_)
                | HttpClientError::MalformedResponse(_)
                | HttpClientError::HttpStatus {
                    status: 429 | 500..=599,
                    ..
                }),
            ) => {
                delay = backoff.next_delay();
                let _ = writeln!(stderr, "[WARN] {err}; retrying in {} s", delay.as_secs());
            }
            Err(err) => return Err(err.into()),
        }
    }

    let DevicePairingState::Paired { project_id, token } = state else {
        return Err(PairError::Expired);
    };
    write_paired_config(&args.config_path, cloud_url, &project_id, &token)?;
    let path = args.config_path.display();
    writeln!(stdout, "Paired with project {project_id}. Saved to {path}.")?;
    writeln!(
        stdout,
        "Start the agent: nexuscan agent run --config {path}"
    )?;
    Ok(())
}

async fn pair_post<T: DeserializeOwned>(
    cloud_url: &str,
    step: &str,
    body: &serde_json::Value,
) -> Result<T, HttpClientError> {
    let bytes = http_post_json(&format!("{cloud_url}/api/bridge/pair/{step}"), body).await?;
    // serde errors can quote the response, which carries the tokens.
    serde_json::from_slice(&bytes)
        .map_err(|_| HttpClientError::MalformedResponse(format!("unexpected pair/{step} reply")))
}

/// Runs the headless field telemetry agent until `SIGINT` (`Ctrl+C`), `SIGTERM`, or permanent
/// `4003` token revocation occurs, performing deterministic graceful hardware & server cleanup.
pub async fn run_agent_until_signal(config: EffectiveAgentConfig) -> Result<(), RunnerError> {
    let mut handle = spawn_agent_runtime(config).await?;
    let Some(mut ws_join) = handle.ws_join.take() else {
        wait_for_os_termination_signal().await;
        eprintln!("[INFO] Shutdown signal received; closing CAN channels...");
        let _ = handle.shutdown().await;
        eprintln!("[INFO] NexusCAN headless agent stopped cleanly.");
        return Ok(());
    };

    tokio::select! {
        _ = wait_for_os_termination_signal() => {
            handle.ws_join = Some(ws_join);
            eprintln!("[INFO] Shutdown signal received; closing WebSocket bridge and CAN channels...");
            let _ = handle.shutdown().await;
            eprintln!("[INFO] NexusCAN headless agent stopped cleanly.");
            Ok(())
        }
        ws_res = &mut ws_join => {
            match ws_res {
                Ok(WsSupervisorOutcome::RevokedForbidden4003) => {
                    eprintln!(
                        "[ERROR] Cloud token revoked/forbidden (4003); closing CAN channels and exiting with EX_CONFIG (78)..."
                    );
                    let _ = handle.shutdown().await;
                    Err(RunnerError::TokenRevoked4003)
                }
                _ => {
                    let _ = handle.shutdown().await;
                    Ok(())
                }
            }
        }
    }
}

async fn wait_for_os_termination_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        match signal(SignalKind::terminate()) {
            Ok(mut sigterm) => {
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => {}
                    _ = sigterm.recv() => {}
                }
            }
            Err(_) => {
                let _ = tokio::signal::ctrl_c().await;
            }
        }
    }

    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;

    fn f(arb_id: u32, is_extended: bool, is_fd: bool, is_brs: bool, len: usize) -> RemoteTxFrame {
        RemoteTxFrame {
            arb_id,
            is_extended,
            is_fd,
            is_brs,
            data: vec![0; len],
        }
    }

    #[test]
    fn remote_tx_frame_validation_matrix() {
        assert!(f(0x7FF, false, false, false, 8).validate(false).is_ok());
        assert!(f(0x800, false, false, false, 1).validate(true).is_err());
        assert!(f(0x1FFF_FFFF, true, false, false, 0)
            .validate(false)
            .is_ok());
        assert!(f(0x2000_0000, true, false, false, 0)
            .validate(true)
            .is_err());
        assert!(f(0x100, false, false, false, 9).validate(true).is_err());
        assert!(f(0x100, false, false, true, 1).validate(true).is_err());
        assert!(f(0x100, false, true, false, 8).validate(false).is_err());
        for ok in [0, 5, 8, 12, 16, 20, 24, 32, 48, 64] {
            assert!(
                f(0x100, false, true, true, ok).validate(true).is_ok(),
                "{ok}"
            );
        }
        for bad in [9, 13, 33, 65] {
            assert!(
                f(0x100, false, true, false, bad).validate(true).is_err(),
                "{bad}"
            );
        }
    }

    const OLD_TOML: &str = r#"# bench 3
[agent]
name = "Bench" # keep me
device_id = "dev-old"

[cloud]
# rotated by IT
url = "https://old.example" # previous
ws_bridge_url = "wss://old.example/api/bridge/ws"
token = "nxc_tok_old_old_old_old"
database = "bms.dbc"

[can]
interface = "vcan0" # lab
"#;
    const NEW_TOKEN: &str = "nxc_tok_pairing_test_0123456789";

    /// Runs `agent pair` against a mock cloud that answers the polls with `replies`, then `pending`.
    async fn pair_against(
        dir: &std::path::Path,
        expires_in_sec: u32,
        replies: Vec<(u16, serde_json::Value)>,
    ) -> (Result<(), PairError>, String) {
        use axum::{extract::Json, http::StatusCode, routing::post, Router};
        use serde_json::{json, Value};

        let replies = Arc::new(parking_lot::Mutex::new(VecDeque::from(replies)));
        let router = Router::new()
            .route(
                "/api/bridge/pair/request",
                post(move |Json(body): Json<Value>| async move {
                    assert_eq!(body["deviceName"], "Bench rig");
                    let init = json!({
                        "pairingCode": "NXC-AB12-CD34", "pollToken": "poll-secret-1",
                        "expiresAt": "2026-12-24T00:00:00Z", "expiresInSec": expires_in_sec,
                    });
                    (StatusCode::CREATED, Json(init))
                }),
            )
            .route(
                "/api/bridge/pair/poll",
                post(move |Json(body): Json<Value>| async move {
                    assert_eq!(body["pollToken"], "poll-secret-1");
                    let pending = json!({ "status": "pending", "tokenOnce": null, "device": null, "projectId": null });
                    let (code, reply) = replies.lock().pop_front().unwrap_or((200, pending));
                    (StatusCode::from_u16(code).unwrap(), Json(reply))
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let cloud_url = format!("http://{}/", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, router).await });

        let args = AgentPairArgs {
            cloud_url,
            device_name: Some("Bench rig".to_string()),
            config_path: dir.join("agent.toml"),
        };
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let res = pair_with_cloud(&args, Duration::from_millis(20), &mut out, &mut err).await;
        server.abort();
        out.extend(err);
        if let Err(e) = &res {
            out.extend(e.to_string().into_bytes());
        }
        let output = String::from_utf8(out).unwrap();
        assert!(
            !output.contains("nxc_tok_") && !output.contains("poll-secret"),
            "{output}"
        );
        (res, output)
    }

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("nexuscan-{name}-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[tokio::test]
    async fn pairing_survives_429_and_updates_only_the_cloud_credentials() {
        let dir = temp_dir("pair-ok");
        let path = dir.join("agent.toml");
        fs::write(&path, OLD_TOML).unwrap();
        let approved = serde_json::json!({
            "status": "approved", "tokenOnce": NEW_TOKEN, "device": null, "projectId": "proj-1",
        });
        let replies = vec![(429, serde_json::json!({})), (200, approved)];
        let (res, output) = pair_against(&dir, 30, replies).await;
        res.unwrap();
        assert!(
            output.contains("NXC-AB12-CD34") && output.contains("429"),
            "{output}"
        );

        let text = fs::read_to_string(&path).unwrap();
        let url = text
            .lines()
            .find_map(|l| l.strip_prefix("url = \"")?.strip_suffix("\" # previous"))
            .expect("url line keeps its comment");
        assert!(
            url.starts_with("http://127.0.0.1:") && !url.ends_with('/'),
            "{url}"
        );
        let expected = OLD_TOML
            .replace("dev-old", "auto")
            .replace("https://old.example\" #", &format!("{url}\" #"))
            .replace("ws_bridge_url = \"wss://old.example/api/bridge/ws\"\n", "")
            .replace("nxc_tok_old_old_old_old", NEW_TOKEN)
            .replace("\"bms.dbc\"\n", "\"bms.dbc\"\nproject_id = \"proj-1\"\n");
        assert_eq!(text, expected);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        assert_eq!(
            fs::read_dir(&dir).unwrap().count(),
            1,
            "no temporary file left"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn pairing_expiry_and_rejection_leave_the_config_untouched() {
        let dir = temp_dir("pair-fail");
        let path = dir.join("agent.toml");
        fs::write(&path, OLD_TOML).unwrap();

        let (res, _) = pair_against(&dir, 1, vec![]).await;
        assert!(matches!(res, Err(PairError::Expired)), "{res:?}");
        let expired = serde_json::json!({ "status": "expired", "tokenOnce": null, "device": null, "projectId": null });
        let (res, _) = pair_against(&dir, 30, vec![(200, expired)]).await;
        assert!(matches!(res, Err(PairError::Expired)), "{res:?}");
        let (res, _) = pair_against(&dir, 30, vec![(400, serde_json::json!({}))]).await;
        assert!(matches!(res, Err(PairError::Http(_))), "{res:?}");
        assert_eq!(fs::read_to_string(&path).unwrap(), OLD_TOML);

        // A broken file is refused before a code is requested, without quoting the token line.
        fs::write(&path, "[cloud]\ntoken = \"nxc_tok_broken_broken\n").unwrap();
        let (res, output) = pair_against(&dir, 30, vec![]).await;
        assert!(
            matches!(res, Err(PairError::Config(_))) && !output.contains("NXC-"),
            "{output}"
        );
        let _ = fs::remove_dir_all(&dir);
    }
}
