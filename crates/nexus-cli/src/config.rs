//! `/etc/nexuscan/agent.toml` schema parser, CLI override merger, CAN interface
//! resolver (`resolve_hal_device_id`), and `listen_only` (default `true`, ACK mode opt-in) resolution.

use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};

use nexus_cloud::{DeviceApiToken, PairingError};
use nexus_hal::ChannelConfigDto;
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::cli::AgentRunArgs;

pub const DEFAULT_CAN_INTERFACE: &str = "can0";
pub const DEFAULT_NOMINAL_BITRATE: u32 = 500_000;
pub const DEFAULT_DATA_BITRATE: u32 = 2_000_000;
pub const DEFAULT_ENABLE_FD: bool = true;
pub const DEFAULT_AUTO_SYNC_DBC: bool = true;
pub const DEFAULT_WEB_BIND: &str = "127.0.0.1:8080";
pub const DEFAULT_MOCK_FPS_PRESET: u32 = 500;

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("Failed to read configuration file '{path}': {source}")]
    Io {
        path: String,
        #[source]
        source: std::io::Error,
    },

    #[error("Malformed TOML in configuration file: {0}")]
    TomlParse(#[from] toml::de::Error),

    #[error("Missing required configuration '{field}' (provide via {hint})")]
    MissingRequiredField {
        field: &'static str,
        hint: &'static str,
    },

    #[error("Invalid device API token: {0}")]
    InvalidToken(#[from] PairingError),

    #[error("Invalid URL for '{field}': {detail}")]
    InvalidUrl { field: &'static str, detail: String },

    #[error("Invalid CAN bitrate configuration: {0}")]
    InvalidBitrate(String),

    /// Never carries the token itself.
    #[error("Invalid web token ([web] token / NEXUSCAN_WEB_TOKEN / --web-token): {0}")]
    InvalidWebToken(&'static str),

    #[error("Refusing to start: {0}")]
    InsecureWebBind(String),

    /// `detail` never quotes file content (it holds the device token).
    #[error("Cannot update configuration file '{path}': {detail}")]
    Update { path: String, detail: String },

    #[error("Contradictory configuration: {0}")]
    Contradictory(&'static str),
}

/// Env var overriding `[web] token` (contract remote-device-v1 §2.2).
pub const WEB_TOKEN_ENV: &str = "NEXUSCAN_WEB_TOKEN";
pub const MIN_WEB_TOKEN_LEN: usize = 32;

/// Bearer token guarding the agent web server; `Debug` never prints the secret.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct WebToken(String);

impl WebToken {
    pub fn new(raw: impl Into<String>) -> Self {
        Self(raw.into().trim().to_string())
    }

    pub fn expose_secret(&self) -> &str {
        &self.0
    }

    fn validate(&self) -> Result<(), ConfigError> {
        if self.0.len() < MIN_WEB_TOKEN_LEN {
            return Err(ConfigError::InvalidWebToken(
                "must be at least 32 characters",
            ));
        }
        if !self.0.bytes().all(|b| b.is_ascii_graphic()) {
            return Err(ConfigError::InvalidWebToken(
                "must be printable ASCII without whitespace",
            ));
        }
        Ok(())
    }
}

impl std::fmt::Debug for WebToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("WebToken(<redacted>)")
    }
}

/// `true` for `127.x` / `::1` / `localhost[:port]` binds.
pub fn web_bind_is_loopback(bind: &str) -> bool {
    match bind.parse::<std::net::SocketAddr>() {
        Ok(addr) => addr.ip().is_loopback(),
        Err(_) => bind
            .rsplit_once(':')
            .is_some_and(|(host, _)| host.eq_ignore_ascii_case("localhost")),
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AgentSectionToml {
    pub name: Option<String>,
    pub hostname: Option<String>,
    pub device_id: Option<String>,
    pub listen_only: Option<bool>,
    /// Fail-closed hardware Listen-Only (also accepted under `[can]`, which takes precedence).
    pub require_hw_listen_only: Option<bool>,
    /// Owner consent for remote TX over `/ws/live` (contract remote-tx-v1 §0.1). Default `false`.
    pub allow_remote_tx: Option<bool>,
    /// remote-agent-hw-mode-v1 §0: `listen_only = !hw_allow_tx` (also under `[can]`).
    pub hw_allow_tx: Option<bool>,
    /// Fallback for `allow_remote_tx` at the same configuration layer (also under `[can]`).
    pub sw_allow_tx: Option<bool>,
    pub auto_sync_dbc: Option<bool>,
    pub dbc_path: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct CloudSectionToml {
    pub url: Option<String>,
    pub ws_bridge_url: Option<String>,
    pub project_id: Option<String>,
    pub project_slug: Option<String>,
    pub token: Option<String>,
    /// Name or id of the project database to auto-sync (absent = the first one).
    pub database: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct CanSectionToml {
    pub interface: Option<String>,
    pub bitrate: Option<u32>,
    pub enable_fd: Option<bool>,
    pub data_bitrate: Option<u32>,
    pub listen_only: Option<bool>,
    /// Fail-closed: refuse to start unless the controller is in hardware listen-only mode.
    pub require_hw_listen_only: Option<bool>,
    pub allow_remote_tx: Option<bool>,
    pub hw_allow_tx: Option<bool>,
    pub sw_allow_tx: Option<bool>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct WebSectionToml {
    pub enabled: Option<bool>,
    pub bind: Option<String>,
    /// Separate `/ws/live` listener; absent or equal to `bind` = one listener for all routes.
    pub ws_bind: Option<String>,
    pub token: Option<WebToken>,
    pub tls: Option<bool>,
    pub tls_dir: Option<String>,
    pub allow_plaintext: Option<bool>,
}

/// Exact TOML schema matching `/etc/nexuscan/agent.toml` generated by `NexusCANCloud`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AgentTomlFile {
    pub agent: AgentSectionToml,
    pub cloud: CloudSectionToml,
    pub can: CanSectionToml,
    pub web: WebSectionToml,
}

impl AgentTomlFile {
    pub fn from_file(path: &Path) -> Result<Self, ConfigError> {
        let raw = fs::read_to_string(path).map_err(|source| ConfigError::Io {
            path: path.display().to_string(),
            source,
        })?;
        parse_agent_toml_str(&raw)
    }
}

pub fn parse_agent_toml_str(raw_toml: &str) -> Result<AgentTomlFile, ConfigError> {
    Ok(toml::from_str::<AgentTomlFile>(raw_toml)?)
}

/// Fails before a pairing code is requested if the one-time token could not be stored afterwards.
pub(crate) fn check_paired_config_writable(
    path: &Path,
    cloud_url: &str,
) -> Result<(), ConfigError> {
    render_paired_toml(path, cloud_url, "", "")?;
    let (tmp, _file) =
        create_private_tmp(&symlink_target(path)).map_err(|e| update_error(path, e))?;
    fs::remove_file(tmp).map_err(|e| update_error(path, e))
}

/// Atomically stores the paired `[cloud] url / project_id / token` in `path` (0600 on unix),
/// keeping all other keys and comments.
pub(crate) fn write_paired_config(
    path: &Path,
    cloud_url: &str,
    project_id: &str,
    token: &DeviceApiToken,
) -> Result<(), ConfigError> {
    let text = render_paired_toml(path, cloud_url, project_id, token.expose_secret())?;
    let target = symlink_target(path);
    let (tmp, mut file) = create_private_tmp(&target).map_err(|e| update_error(path, e))?;
    let stored = (|| {
        file.write_all(text.as_bytes())?;
        // The agent service may run as the file's owner, not as the user who pairs.
        #[cfg(unix)]
        if let Ok(old) = fs::metadata(&target) {
            use std::os::unix::fs::MetadataExt;
            std::os::unix::fs::fchown(&file, Some(old.uid()), Some(old.gid()))?;
        }
        file.sync_all()?;
        fs::rename(&tmp, &target)
    })();
    stored.map_err(|e| {
        let _ = fs::remove_file(&tmp);
        update_error(path, e)
    })
}

/// The file to replace: what a symlink points to, not the link itself.
fn symlink_target(path: &Path) -> PathBuf {
    fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

fn update_error(path: &Path, detail: impl ToString) -> ConfigError {
    ConfigError::Update {
        path: path.display().to_string(),
        detail: detail.to_string(),
    }
}

/// Creates a new owner-only file next to `target`, so that the final rename is atomic.
fn create_private_tmp(target: &Path) -> std::io::Result<(PathBuf, fs::File)> {
    let mut name = std::ffi::OsString::from(".");
    name.push(target.file_name().unwrap_or_default());
    name.push(format!(".{}.tmp", std::process::id()));
    let tmp = target.with_file_name(name);
    let mut opts = fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
    let file = opts.open(&tmp)?;
    Ok((tmp, file))
}

fn render_paired_toml(
    path: &Path,
    cloud_url: &str,
    project_id: &str,
    token: &str,
) -> Result<String, ConfigError> {
    let raw = match fs::read_to_string(path) {
        Ok(raw) => raw,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(update_error(path, e)),
    };
    // `TomlError`'s Display quotes the offending line, which may be the token line.
    let mut doc = raw
        .parse::<toml_edit::DocumentMut>()
        .map_err(|e| update_error(path, format!("malformed TOML: {}", e.message())))?;

    let cloud = doc
        .entry("cloud")
        .or_insert_with(toml_edit::table)
        .as_table_like_mut()
        .ok_or_else(|| update_error(path, "'cloud' is not a table"))?;
    let same_cloud = cloud
        .get("url")
        .and_then(toml_edit::Item::as_str)
        .is_some_and(|old| old.trim().trim_end_matches('/') == cloud_url);
    if !same_cloud {
        // An old bridge URL would send the new token to the previous cloud.
        cloud.remove("ws_bridge_url");
    }
    set_toml_str(cloud, "url", cloud_url);
    set_toml_str(cloud, "project_id", project_id);
    set_toml_str(cloud, "token", token);

    // The cloud closes with 4003 when HELLO names another device than the token does.
    if let Some(agent) = doc.get_mut("agent").and_then(|i| i.as_table_like_mut()) {
        if agent.contains_key("device_id") {
            set_toml_str(agent, "device_id", "auto");
        }
    }
    Ok(doc.to_string())
}

/// Sets `key`, keeping the comments around an existing entry.
fn set_toml_str(table: &mut dyn toml_edit::TableLike, key: &str, val: &str) {
    let mut new = toml_edit::Value::from(val);
    if let Some(item) = table.get_mut(key) {
        if let Some(old) = item.as_value() {
            *new.decor_mut() = old.decor().clone();
        }
        *item = toml_edit::Item::Value(new);
    } else {
        table.insert(key, toml_edit::Item::Value(new));
    }
}

/// Validated, safety-locked runtime configuration resolved from built-in defaults -> `agent.toml` -> CLI flags.
///
/// ### Field Safety
/// `listen_only` locks TX. On SocketCAN, the agent inherits the running controller mode.
/// TX can only be armed by a direct `/ws/live` client with `allow_remote_tx` (remote-tx-v1).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EffectiveAgentConfig {
    pub agent_name: String,
    pub hostname: String,
    pub device_id: Option<String>,
    pub listen_only: bool,
    /// Fail-closed hardware Listen-Only (`--require-hw-listen-only` / `require_hw_listen_only`):
    /// the agent refuses to start on a software-only listen-only channel. Default `false`.
    pub require_hw_listen_only: bool,
    /// `--allow-remote-tx` / `allow_remote_tx`: a direct `/ws/live` client may arm TX. Default `false`.
    pub allow_remote_tx: bool,
    pub auto_sync_dbc: bool,
    pub dbc_path: Option<PathBuf>,
    /// Cloud fields are empty strings when the cloud bridge is disabled (`token == None`).
    pub cloud_url: String,
    pub ws_bridge_url: String,
    pub project_id: String,
    pub project_slug: Option<String>,
    /// `--cloud-database` / `[cloud] database`: name or id of the database to auto-sync.
    pub cloud_database: Option<String>,
    /// `None` = no NexusCANCloud bridge (web-only agent, contract remote-device-v1 §2.3).
    pub token: Option<DeviceApiToken>,
    pub interface: String,
    pub resolved_device_id: String,
    pub bitrate: u32,
    pub enable_fd: bool,
    pub data_bitrate: u32,
    pub web_enabled: bool,
    pub web_bind: String,
    /// `Some(addr)` only when it differs from `web_bind`: `/ws/live` is served there and not on `web_bind`.
    pub ws_bind: Option<String>,
    /// Bearer token for `/ws/live`, `/api/live`, `/api/status` (required on non-loopback binds).
    pub web_token: Option<WebToken>,
    pub web_tls: bool,
    /// Override for `$XDG_STATE_HOME/nexuscan/web-tls`.
    pub web_tls_dir: Option<PathBuf>,
    pub web_allow_plaintext: bool,
}

/// One config layer may set an axis under its legacy and its new name; they must agree.
fn alias_axis(
    legacy: Option<bool>,
    new: Option<bool>,
    conflict: &'static str,
) -> Result<Option<bool>, ConfigError> {
    match (legacy, new) {
        (Some(a), Some(b)) if a != b => Err(ConfigError::Contradictory(conflict)),
        (a, b) => Ok(a.or(b)),
    }
}

impl EffectiveAgentConfig {
    /// Loads optional `--config <agent.toml>` if specified, merges CLI flags, and validates all fields.
    pub fn from_cli_and_optional_file(cli: &AgentRunArgs) -> Result<Self, ConfigError> {
        let toml_cfg = match &cli.config_path {
            Some(path) => Some(AgentTomlFile::from_file(path)?),
            None => None,
        };
        Self::resolve(toml_cfg, cli)
    }

    /// Deterministic 3-layer merge: Built-in Defaults -> `agent.toml` -> CLI Overrides.
    pub fn resolve(
        toml_opt: Option<AgentTomlFile>,
        cli: &AgentRunArgs,
    ) -> Result<Self, ConfigError> {
        let t = toml_opt.unwrap_or_default();

        // 1. Listen-Only (`!hw_allow_tx`): CLI -> [can] -> [agent]; default resolved after 1b.
        const HW_CONFLICT: &str = "listen_only and hw_allow_tx disagree (listen_only = !hw_allow_tx); remove one of the two";
        let explicit_listen_only =
            alias_axis(cli.listen_only, cli.hw_allow_tx.map(|v| !v), HW_CONFLICT)?
                .or(alias_axis(
                    t.can.listen_only,
                    t.can.hw_allow_tx.map(|v| !v),
                    HW_CONFLICT,
                )?)
                .or(alias_axis(
                    t.agent.listen_only,
                    t.agent.hw_allow_tx.map(|v| !v),
                    HW_CONFLICT,
                )?);

        // 1b. Fail-closed hardware Listen-Only: CLI -> [can] -> [agent] -> default false.
        let require_hw_listen_only = cli
            .require_hw_listen_only
            .or(t.can.require_hw_listen_only)
            .or(t.agent.require_hw_listen_only)
            .unwrap_or(false);
        // Headless agent defaults to ACK mode (CLAUDE.md §3.4 exception): a lone Listen-Only
        // node never ACKs, so senders retransmit forever. `require_hw_listen_only` implies passive.
        let listen_only = explicit_listen_only.unwrap_or(require_hw_listen_only);
        if require_hw_listen_only && !listen_only {
            return Err(ConfigError::Contradictory(
                "require_hw_listen_only = true conflicts with listen_only = false (ACK mode); remove one of the two",
            ));
        }

        // 1c. Remote TX consent: CLI -> [can] -> [agent]. Prefer the explicit remote permission
        // within each layer. Consent only permits an arm request; every session starts disarmed.
        let allow_remote_tx = cli
            .allow_remote_tx
            .or(cli.sw_allow_tx)
            .or(t.can.allow_remote_tx)
            .or(t.can.sw_allow_tx)
            .or(t.agent.allow_remote_tx)
            .or(t.agent.sw_allow_tx)
            .unwrap_or(false);
        if allow_remote_tx && listen_only {
            return Err(ConfigError::Contradictory(
                "remote TX permission requires hw_allow_tx = true (TX cannot be armed in hardware Listen-Only)",
            ));
        }

        // 2. Hostname & Agent Name
        let hostname = non_empty_opt(cli.hostname.as_deref())
            .or_else(|| non_empty_opt(t.agent.hostname.as_deref()))
            .unwrap_or_else(detect_system_hostname);

        let agent_name = non_empty_opt(cli.agent_name.as_deref())
            .or_else(|| non_empty_opt(t.agent.name.as_deref()))
            .unwrap_or_else(|| format!("Headless Agent ({hostname})"));

        let device_id = non_empty_opt(cli.device_id.as_deref())
            .or_else(|| non_empty_opt(t.agent.device_id.as_deref()));

        // 3. Database sync & local DBC path
        let auto_sync_dbc = cli
            .auto_sync_dbc
            .or(t.agent.auto_sync_dbc)
            .unwrap_or(DEFAULT_AUTO_SYNC_DBC);

        let dbc_path = cli
            .dbc_path
            .clone()
            .filter(|p| !p.as_os_str().is_empty())
            .or_else(|| non_empty_opt(t.agent.dbc_path.as_deref()).map(PathBuf::from));

        // 4. Cloud URL, Token, Project ID, and derived WS Bridge URL. The cloud bridge is
        // optional: enabled as soon as a cloud URL or token is configured, then all are required.
        let cloud_url_opt = non_empty_opt(cli.cloud_url.as_deref())
            .or_else(|| non_empty_opt(t.cloud.url.as_deref()));
        let cloud_token_opt =
            non_empty_opt(cli.token.as_deref()).or_else(|| non_empty_opt(t.cloud.token.as_deref()));
        let project_slug = non_empty_opt(cli.project_slug.as_deref())
            .or_else(|| non_empty_opt(t.cloud.project_slug.as_deref()));
        let cloud_database = non_empty_opt(cli.cloud_database.as_deref())
            .or_else(|| non_empty_opt(t.cloud.database.as_deref()));
        let (cloud_url, ws_bridge_url, project_id, token) =
            if cloud_url_opt.is_none() && cloud_token_opt.is_none() {
                (String::new(), String::new(), String::new(), None)
            } else {
                let raw_cloud_url = cloud_url_opt.ok_or(ConfigError::MissingRequiredField {
                    field: "cloud.url",
                    hint: "--cloud <http://host:port> or [cloud].url in agent.toml",
                })?;
                let cloud_url = raw_cloud_url.trim_end_matches('/').to_string();
                if !cloud_url.starts_with("http://") && !cloud_url.starts_with("https://") {
                    return Err(ConfigError::InvalidUrl {
                        field: "cloud.url",
                        detail: format!(
                            "expected http:// or https:// scheme, got '{}'",
                            nexus_cloud::redact_url(&cloud_url)
                        ),
                    });
                }

                let project_id = non_empty_opt(cli.project_id.as_deref())
                    .or_else(|| non_empty_opt(t.cloud.project_id.as_deref()))
                    .ok_or(ConfigError::MissingRequiredField {
                        field: "cloud.project_id",
                        hint: "--project <uuid> or [cloud].project_id in agent.toml",
                    })?;

                let raw_token = cloud_token_opt.ok_or(ConfigError::MissingRequiredField {
                    field: "cloud.token",
                    hint: "--token nxc_tok_... or [cloud].token in agent.toml",
                })?;
                let token = DeviceApiToken::parse(raw_token)?;

                let ws_bridge_url = match non_empty_opt(cli.ws_bridge_url.as_deref())
                    .or_else(|| non_empty_opt(t.cloud.ws_bridge_url.as_deref()))
                {
                    Some(explicit_ws) => {
                        if !explicit_ws.starts_with("ws://") && !explicit_ws.starts_with("wss://") {
                            return Err(ConfigError::InvalidUrl {
                                field: "cloud.ws_bridge_url",
                                detail: format!(
                                    "expected ws:// or wss:// scheme, got '{}'",
                                    nexus_cloud::redact_url(&explicit_ws)
                                ),
                            });
                        }
                        explicit_ws
                    }
                    None => derive_ws_bridge_url(&cloud_url)?,
                };
                (cloud_url, ws_bridge_url, project_id, Some(token))
            };

        // 5. CAN Interface & Bitrates
        let interface = non_empty_opt(cli.interface.as_deref())
            .or_else(|| non_empty_opt(t.can.interface.as_deref()))
            .unwrap_or_else(|| DEFAULT_CAN_INTERFACE.to_string());
        let resolved_device_id = resolve_hal_device_id(&interface);

        let bitrate = cli
            .bitrate
            .or(t.can.bitrate)
            .unwrap_or(DEFAULT_NOMINAL_BITRATE);
        if bitrate == 0 {
            return Err(ConfigError::InvalidBitrate(
                "nominal bitrate must be > 0 bps".to_string(),
            ));
        }

        let enable_fd = cli
            .enable_fd
            .or(t.can.enable_fd)
            .unwrap_or(DEFAULT_ENABLE_FD);

        let data_bitrate = cli
            .data_bitrate
            .or(t.can.data_bitrate)
            .unwrap_or(DEFAULT_DATA_BITRATE);
        if enable_fd && data_bitrate == 0 {
            return Err(ConfigError::InvalidBitrate(
                "CAN-FD data_bitrate must be > 0 bps when enable_fd is true".to_string(),
            ));
        }

        // 6. Optional Local Read-Only Web Status Server
        let (web_enabled, web_bind) = if cli.web_disabled {
            (
                false,
                non_empty_opt(t.web.bind.as_deref())
                    .unwrap_or_else(|| DEFAULT_WEB_BIND.to_string()),
            )
        } else if let Some(cli_bind) = non_empty_opt(cli.web_bind.as_deref()) {
            (true, cli_bind)
        } else {
            (
                t.web.enabled.unwrap_or(false),
                non_empty_opt(t.web.bind.as_deref())
                    .unwrap_or_else(|| DEFAULT_WEB_BIND.to_string()),
            )
        };

        // 7. Web auth / TLS (contract remote-device-v1 §2.2, §2.4). CLI > env > TOML.
        let web_token = cli
            .web_token
            .clone()
            .or_else(|| std::env::var(WEB_TOKEN_ENV).ok().map(WebToken::new))
            .or_else(|| t.web.token.clone().map(|tok| WebToken::new(tok.0)))
            .filter(|tok| !tok.expose_secret().is_empty());
        if let Some(tok) = &web_token {
            tok.validate()?;
        }
        let ws_bind = non_empty_opt(cli.ws_bind.as_deref())
            .or_else(|| non_empty_opt(t.web.ws_bind.as_deref()))
            .filter(|b| *b != web_bind);
        let binds: Vec<&str> = std::iter::once(web_bind.as_str())
            .chain(ws_bind.as_deref())
            .collect();
        let any_public = binds.iter().any(|b| !web_bind_is_loopback(b));
        let web_tls = cli.web_tls.or(t.web.tls).unwrap_or(any_public);
        let web_allow_plaintext = cli.allow_plaintext || t.web.allow_plaintext.unwrap_or(false);
        let web_tls_dir = non_empty_opt(t.web.tls_dir.as_deref()).map(PathBuf::from);
        for bind in binds
            .iter()
            .filter(|b| web_enabled && !web_bind_is_loopback(b))
        {
            if web_token.is_none() {
                return Err(ConfigError::InsecureWebBind(format!(
                    "web bind '{bind}' is not loopback and no web token is set \
                     (set [web] token, {WEB_TOKEN_ENV} or --web-token, >= {MIN_WEB_TOKEN_LEN} chars)"
                )));
            }
            if !web_tls && !web_allow_plaintext {
                return Err(ConfigError::InsecureWebBind(format!(
                    "web bind '{bind}' is not loopback and TLS is off \
                     (enable [web] tls or set [web] allow_plaintext = true / --allow-plaintext)"
                )));
            }
        }
        if token.is_none() && !web_enabled {
            return Err(ConfigError::MissingRequiredField {
                field: "cloud.token or web",
                hint: "--token/--cloud ([cloud] section) for NexusCANCloud, or --web <ip:port> / [web] enabled = true for the direct /ws/live stream",
            });
        }

        Ok(Self {
            agent_name,
            hostname,
            device_id,
            listen_only,
            require_hw_listen_only,
            allow_remote_tx,
            auto_sync_dbc,
            dbc_path,
            cloud_url,
            ws_bridge_url,
            project_id,
            project_slug,
            cloud_database,
            token,
            interface,
            resolved_device_id,
            bitrate,
            enable_fd,
            data_bitrate,
            web_enabled,
            web_bind,
            ws_bind,
            web_token,
            web_tls,
            web_tls_dir,
            web_allow_plaintext,
        })
    }

    /// Builds the `nexus_hal` [`ChannelConfigDto`] with the configured `listen_only`.
    pub fn to_channel_config_dto(&self) -> ChannelConfigDto {
        let is_mock = self.resolved_device_id.starts_with("mock:");
        ChannelConfigDto {
            bus_id: 0,
            bitrate: self.bitrate,
            data_bitrate: self.data_bitrate,
            enable_fd: self.enable_fd,
            listen_only: self.listen_only,
            require_hardware_listen_only: self.require_hw_listen_only,
            socketcan_attach_only: true,
            mock_fps_preset: if is_mock {
                Some(DEFAULT_MOCK_FPS_PRESET)
            } else {
                None
            },
            ..ChannelConfigDto::default()
        }
    }

    /// Returns `Some(id)` ONLY if an explicit non-empty, non-`"auto"` `device_id` was configured.
    /// When `None`, `NexusCANCloud` binds device identity directly from `Bearer nxc_tok_...` on WS upgrade.
    pub fn explicit_device_id(&self) -> Option<&str> {
        self.device_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("auto"))
    }

    pub fn cloud_enabled(&self) -> bool {
        self.token.is_some()
    }
}

/// Derives `ws://.../api/bridge/ws` or `wss://.../api/bridge/ws` from `cloud_url`.
pub fn derive_ws_bridge_url(cloud_url: &str) -> Result<String, ConfigError> {
    let trimmed = cloud_url.trim().trim_end_matches('/');
    if let Some(rest) = trimmed.strip_prefix("https://") {
        if rest.is_empty() {
            return Err(ConfigError::InvalidUrl {
                field: "cloud.url",
                detail: "missing host after https://".to_string(),
            });
        }
        Ok(format!("wss://{rest}/api/bridge/ws"))
    } else if let Some(rest) = trimmed.strip_prefix("http://") {
        if rest.is_empty() {
            return Err(ConfigError::InvalidUrl {
                field: "cloud.url",
                detail: "missing host after http://".to_string(),
            });
        }
        Ok(format!("ws://{rest}/api/bridge/ws"))
    } else {
        Err(ConfigError::InvalidUrl {
            field: "cloud.url",
            detail: format!(
                "expected http:// or https:// URL, got '{}'",
                nexus_cloud::redact_url(cloud_url)
            ),
        })
    }
}

/// Maps a user/TOML interface name (`"mock0"`, `"can0"`, `"vcan0"`, `"/dev/ttyUSB0"`, `"COM3"`, etc.)
/// to the canonical `nexus-hal` `DriverRegistry` `device_id`.
pub fn resolve_hal_device_id(iface: &str) -> String {
    let trimmed = iface.trim();
    match trimmed {
        "mock0" | "mock:mock0" => "mock:mock0".to_string(),
        "mock1" | "mock:mock1" => "mock:mock1".to_string(),
        other if other.contains(':') => other.to_string(),
        other if other.starts_with("/dev/") || other.to_ascii_uppercase().starts_with("COM") => {
            format!("slcan:{other}")
        }
        other => format!("socketcan:{other}"),
    }
}

pub fn detect_system_hostname() -> String {
    if let Ok(env_host) = std::env::var("HOSTNAME") {
        if let Some(clean) = non_empty_opt(Some(&env_host)) {
            return clean;
        }
    }
    if let Ok(env_comp) = std::env::var("COMPUTERNAME") {
        if let Some(clean) = non_empty_opt(Some(&env_comp)) {
            return clean;
        }
    }
    if let Ok(etc_hostname) = fs::read_to_string("/etc/hostname") {
        if let Some(clean) = non_empty_opt(Some(&etc_hostname)) {
            return clean;
        }
    }
    "nexuscan-edge".to_string()
}

pub fn detect_host_os_label() -> String {
    format!("{} ({})", std::env::consts::OS, std::env::consts::ARCH)
}

fn non_empty_opt(val: Option<&str>) -> Option<String> {
    val.map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
}
