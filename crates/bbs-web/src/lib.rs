//! # bbs-web
//!
//! The web admin UI plugin for Supply Drop BBS. Serves an Axum HTTP server
//! with a Vue 3 SPA embedded via `rust-embed` and a JSON REST API.
//!
//! ## Architecture
//!
//! ```text
//! ┌─────────────────────────────────────────────────────────┐
//! │  WebPlugin (Plugin impl)                                │
//! │  ┌─────────────────────────────────────────────────┐    │
//! │  │  Axum router                                    │    │
//! │  │  POST /api/v1/auth/login                        │    │
//! │  │  GET  /api/v1/auth/whoami          (auth)       │    │
//! │  │  POST /api/v1/auth/logout          (auth)       │    │
//! │  │  GET  /api/v1/status               (auth)       │    │
//! │  │  GET  /api/v1/transports           (auth)       │    │
//! │  │  GET  /api/v1/transports/:name/stats (auth)     │    │
//! │  │  GET  /api/v1/transports/:name/history (auth)   │    │
//! │  │  GET  /api/v1/native-plugins       (auth)       │    │
//! │  │  PATCH /api/v1/native-plugins/:name (auth)      │    │
//! │  │  GET  /api/v1/adverts              (auth)       │    │
//! │  │  POST /api/v1/adverts/send         (auth)       │    │
//! │  │  GET  /api/v1/sessions             (auth)       │    │
//! │  │  GET  /api/v1/users                (auth)       │    │
//! │  │  PATCH /api/v1/users/:username     (auth)       │    │
//! │  │  GET  /api/v1/rooms                (auth)       │    │
//! │  │  POST /api/v1/rooms                (auth)       │    │
//! │  │  DELETE /api/v1/rooms/:id          (auth)       │    │
//! │  │  GET  /api/v1/rooms/:id/messages   (auth)       │    │
//! │  │  DELETE /api/v1/messages/:id       (auth)       │    │
//! │  │  GET  /api/v1/audit-log            (auth)       │    │
//! │  │  GET  /api/v1/stats                (auth)       │    │
//! │  │  GET  /api/v1/settings             (auth)       │    │
//! │  │  GET  /api/v1/config               (auth)       │    │
//! │  │  PATCH /api/v1/config              (auth)       │    │
//! │  │  GET  /api/v1/access-policy        (auth)       │    │
//! │  │  PATCH /api/v1/access-policy       (auth)       │    │
//! │  │  GET  /api/v1/radio-config         (auth)       │    │
//! │  │  PATCH /api/v1/radio-config        (auth)       │    │
//! │  │  GET  /api/v1/errors               (auth)       │    │
//! │  │  GET  /api/v1/metrics              (auth)       │    │
//! │  │  GET  /api/v1/sse/logs             (auth)       │    │
//! │  │  GET  /api/v1/sse/errors           (auth)       │    │
//! │  │  GET  /api/v1/sse/rss-alert        (auth)       │    │
//! │  │  POST /api/v1/backups              (auth)       │    │
//! │  │  GET  /api/v1/backups              (auth)       │    │
//! │  │  GET  /api/v1/backups/:filename    (auth)       │    │
//! │  │  DELETE /api/v1/backups/:filename  (auth)       │    │
//! │  │  POST /api/v1/backups/:filename/restore (auth)  │    │
//! │  │  POST /api/v1/backups/restore      (auth)       │    │
//! │  │  POST /api/v1/backups/restore/apply(auth)       │    │
//! │  │  GET  /api/v1/plugins              (auth)       │    │
//! │  │  POST /api/v1/plugins              (auth)       │    │
//! │  │  DELETE /api/v1/plugins/:name      (auth)       │    │
//! │  │  PATCH /api/v1/plugins/:name       (auth)       │    │
//! │  │  POST /api/v1/plugins/:name/restart (auth)      │    │
//! │  │  GET  /api/v1/plugins/:name/logs   (auth)       │    │
//! │  │  GET  /*               → rust-embed SPA         │    │
//! │  └─────────────────────────────────────────────────┘    │
//! └─────────────────────────────────────────────────────────┘
//! ```
//!
//! ## Auth
//!
//! BBS users with Aide+ permission (level ≥ 50) can log in to the web admin.
//! Sessions are in-memory UUIDs stored in an HttpOnly cookie.
//!
//! [ADR-0003]: https://github.com/Mesh-America/supply-drop-bbs/blob/main/docs/adr/0003-web-ui-as-plugin.md

#![allow(missing_docs)]

pub mod error_tracker;
pub mod log_capture;
pub mod metrics;
pub mod rss_monitor;

use std::collections::HashMap;
use std::convert::Infallible;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use error_tracker::{ErrorEntry, ErrorStore};
use rss_monitor::RssAlert;

use async_trait::async_trait;
use axum::extract::{DefaultBodyLimit, Multipart, Path, Query, Request, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::middleware::{self, Next};
use axum::response::sse::{Event, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, patch, post};
use axum::{Extension, Json, Router};
use axum_extra::extract::cookie::{Cookie, SameSite};
use axum_extra::extract::CookieJar;
use bbs_core::restore_stage::{backup_filename_is_safe, is_backup_file_name};
use bbs_plugin_api::error::{HostError, PluginError};
use bbs_plugin_api::event::{DomainEvent, MessageRecipient};
use bbs_plugin_api::host::Host;
use bbs_plugin_api::plugin::Plugin;
use bbs_plugin_api::registry::{PluginRegistryApi, ProcessPluginConfig, RegistryError};
use bbs_plugin_api::transport::TransportStats;
use bbs_plugin_api::PermissionLevel;
use rust_embed::RustEmbed;
use serde::{Deserialize, Deserializer, Serialize};
use tokio::net::TcpListener;
use tokio::sync::{broadcast, watch};
use tokio_stream::wrappers::BroadcastStream;
use tokio_stream::StreamExt as _;
use tracing::{info, warn};
use uuid::Uuid;

// ── Static assets (embedded at compile time) ──────────────────────────────────

#[derive(RustEmbed)]
#[folder = "web/dist/"]
struct StaticFiles;

// ── WebConfig ─────────────────────────────────────────────────────────────────

/// Configuration for the web admin plugin.
///
/// Deserialized from `[plugins.web]` in the operator's TOML config.
/// Only valid when the binary is compiled with `--features admin-web`.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct WebConfig {
    /// Whether to start the web listener.
    #[serde(default = "default_enabled")]
    pub enabled: bool,

    /// Address to bind. Defaults to `127.0.0.1:8080`.
    #[serde(default = "default_bind")]
    pub bind: String,

    /// Public origin URL for CSRF and `SameSite` cookie policy.
    ///
    /// Required when `bind` is not a loopback address.
    #[serde(default)]
    pub external_origin: Option<String>,

    /// Set the `Secure` flag on session cookies. Disable only for
    /// local development without TLS.
    #[serde(default = "default_cookie_secure")]
    pub cookie_secure: bool,

    /// Expose Prometheus metrics at `GET /metrics`. Default `false`.
    #[serde(default)]
    pub prometheus: bool,

    /// Override the Content-Security-Policy header.
    #[serde(default)]
    pub csp: Option<String>,

    /// Path to the main config file to include in each backup snapshot.
    ///
    /// Defaults to `config.toml` in the current working directory.
    /// Set to an empty string to disable config backup.
    #[serde(default = "default_config_path")]
    pub config_path: Option<String>,
}

impl Default for WebConfig {
    fn default() -> Self {
        Self {
            enabled: default_enabled(),
            bind: default_bind(),
            external_origin: None,
            cookie_secure: default_cookie_secure(),
            prometheus: false,
            csp: None,
            config_path: default_config_path(),
        }
    }
}

fn default_enabled() -> bool {
    true
}
fn default_bind() -> String {
    "127.0.0.1:8080".to_owned()
}
fn default_cookie_secure() -> bool {
    true
}
fn default_config_path() -> Option<String> {
    Some("config.toml".to_owned())
}

// ── Web session store ─────────────────────────────────────────────────────────

const SESSION_COOKIE: &str = "bbs_web_session";
const SESSION_TTL_SECS: u64 = 12 * 60 * 60; // 12 h
const LOG_CHANNEL_CAP: usize = 256;

use log_capture::LogBuffer;

#[derive(Debug)]
struct WebSession {
    username: String,
    permission_level: u8,
    expires_at: Instant,
}

/// Identity injected into request extensions by `auth_middleware`.
#[derive(Debug, Clone)]
struct CurrentUser {
    username: String,
    permission_level: u8,
}

/// The session token a request was authorised with, injected alongside
/// [`CurrentUser`] so a long-lived response (an SSE stream) can re-check it.
#[derive(Debug, Clone)]
struct SessionToken(String);

/// What [`AppState::authorize`] decided about a request.
enum Authorized {
    /// Proceed as this user.
    Yes(CurrentUser),
    /// No session, or the account may no longer hold one: 401.
    No,
    /// The account could not be checked. The session is kept, the request
    /// is not served: 503, try again.
    Unavailable,
}

/// How often a live SSE stream re-checks the session that opened it. Quoted
/// in docs/USER_GUIDE.md and docs/ARCHITECTURE.md.
const SSE_REAUTH_SECS: u64 = 15;

// ── Transport flags ───────────────────────────────────────────────────────────

/// Which built-in transports are compiled in and/or currently enabled.
///
/// Injected by `main.rs` via [`WebPlugin::set_active_transports`] before
/// `start()` is called. Exposed at `GET /api/v1/transports` so the web UI
/// can conditionally show transport-specific pages, and at
/// `GET /api/v1/native-plugins` for the plugin management panel.
#[derive(Debug, Clone, Copy, Default, Serialize)]
pub struct TransportFlags {
    /// MeshCore radio transport enabled.
    pub meshcore: bool,
    /// Meshtastic radio transport enabled.
    pub meshtastic: bool,
    /// Whether MeshCore was compiled into this binary.
    pub compiled_mesh: bool,
    /// Whether Meshtastic was compiled into this binary.
    pub compiled_meshtastic: bool,
    /// Whether the CLI (Unix socket) transport was compiled into this binary.
    pub compiled_cli: bool,
}

// ── Shared state ──────────────────────────────────────────────────────────────

type LogReloadFn = Arc<dyn Fn(&str) -> Result<(), String> + Send + Sync>;

struct AppState {
    host: Arc<dyn Host>,
    config: WebConfig,
    /// Directory where backup files are stored.
    ///
    /// Sourced from `[backup] directory` in the operator config and injected
    /// by the host binary after plugin init via [`WebPlugin::set_backup_dir`].
    /// When `None` the backup endpoints return 400 (`backup_dir not configured`).
    backup_dir: std::sync::Mutex<Option<String>>,
    /// The BBS's data directory, sourced from `[bbs] data_dir` and injected
    /// by the host binary after plugin init via [`WebPlugin::set_data_dir`].
    /// Used to stage a restore (an uploaded file, or a backup already in the
    /// backup directory) where `main.rs`'s startup check will find it
    /// (issues #195 and #309).
    data_dir: std::sync::Mutex<Option<String>>,
    /// Directory holding monthly audit log archives.
    ///
    /// Sourced from `[audit] directory` in the operator config and injected by
    /// the host binary via [`WebPlugin::set_audit_archive_dir`]. When `None`
    /// the archive endpoints return 400 (`audit archive directory not
    /// configured`).
    audit_archive_dir: std::sync::Mutex<Option<String>>,
    /// Serializes the whole validate-and-stage / confirm sequence for a
    /// restore so two concurrent uploads (or an upload racing a confirm)
    /// can't clobber the shared `pending_restore*.db` paths — an async
    /// mutex, not `std::sync::Mutex`, since the guard must be held across
    /// `.await` points (file I/O, running migrations against the upload).
    restore_lock: tokio::sync::Mutex<()>,
    /// Serialises Meshtastic radio saves, so the file, the running transport's
    /// copy and the radio see concurrent saves in the same order.
    meshtastic_radio_lock: Arc<tokio::sync::Mutex<()>>,
    /// Set once a confirmed restore has scheduled the process exit. The exit
    /// happens shortly after the confirm releases `restore_lock`, so this
    /// keeps a queued restore request from overwriting the confirmed file in
    /// that window.
    restore_confirmed: AtomicBool,
    /// Random per-process id served by the public health endpoint. The
    /// Backups page compares it before and after a restore to tell that the
    /// service has restarted, whatever else has changed in the meantime (an
    /// expired session, a proxy error, a restart too quick to look down).
    boot_id: String,
    sessions: Mutex<HashMap<String, WebSession>>,
    started_at: Instant,
    log_tx: broadcast::Sender<String>,
    /// Domain-event-only ring buffer (BBS sessions, auth, messages).
    /// Used as fallback when no application-level log buffer is injected.
    log_buf: std::sync::Arc<Mutex<LogBuffer>>,
    /// Application-level log buffer shared with the LogCaptureLayer in main.rs.
    /// When set, combines tracing events + BBS domain events; preferred by api_logs.
    ext_log_buf: std::sync::Mutex<Option<Arc<Mutex<LogBuffer>>>>,
    plugin_registry: std::sync::Mutex<Option<Arc<dyn PluginRegistryApi>>>,
    active_transports: std::sync::Mutex<TransportFlags>,
    /// Per-transport operational metrics sources, keyed by transport name.
    /// Populated by the host binary after plugin init; served at
    /// `GET /api/v1/transports/:name/stats`.
    transport_stats: std::sync::Mutex<HashMap<String, Arc<dyn TransportStats>>>,
    pending_restart: AtomicBool,
    log_reload: std::sync::Mutex<Option<LogReloadFn>>,
    error_store: std::sync::Mutex<Option<Arc<Mutex<ErrorStore>>>>,
    error_tx: std::sync::Mutex<Option<broadcast::Sender<ErrorEntry>>>,
    rss_alert_tx: std::sync::Mutex<Option<broadcast::Sender<RssAlert>>>,
}

impl AppState {
    fn new(host: Arc<dyn Host>, config: WebConfig) -> Self {
        let (log_tx, _) = broadcast::channel(LOG_CHANNEL_CAP);
        Self {
            host,
            config,
            backup_dir: std::sync::Mutex::new(None),
            data_dir: std::sync::Mutex::new(None),
            audit_archive_dir: std::sync::Mutex::new(None),
            restore_lock: tokio::sync::Mutex::new(()),
            meshtastic_radio_lock: Arc::new(tokio::sync::Mutex::new(())),
            restore_confirmed: AtomicBool::new(false),
            boot_id: Uuid::new_v4().to_string(),
            sessions: Mutex::new(HashMap::new()),
            started_at: Instant::now(),
            log_tx,
            log_buf: std::sync::Arc::new(Mutex::new(LogBuffer::new())),
            ext_log_buf: std::sync::Mutex::new(None),
            plugin_registry: std::sync::Mutex::new(None),
            active_transports: std::sync::Mutex::new(TransportFlags::default()),
            transport_stats: std::sync::Mutex::new(HashMap::new()),
            pending_restart: AtomicBool::new(false),
            log_reload: std::sync::Mutex::new(None),
            error_store: std::sync::Mutex::new(None),
            error_tx: std::sync::Mutex::new(None),
            rss_alert_tx: std::sync::Mutex::new(None),
        }
    }

    /// Return the configured backup directory, if any.
    fn backup_dir(&self) -> Option<String> {
        self.backup_dir.lock().expect("backup_dir poisoned").clone()
    }

    /// Return the BBS's data directory, if injected.
    fn data_dir(&self) -> Option<String> {
        self.data_dir.lock().expect("data_dir poisoned").clone()
    }

    /// Return the audit archive directory, if any.
    fn audit_archive_dir(&self) -> Option<String> {
        self.audit_archive_dir
            .lock()
            .expect("audit_archive_dir poisoned")
            .clone()
    }

    fn create_session(&self, username: String, permission_level: u8) -> String {
        let token = Uuid::new_v4().to_string();
        let mut sessions = self.sessions.lock().expect("sessions poisoned");
        sessions.insert(
            token.clone(),
            WebSession {
                username,
                permission_level,
                expires_at: Instant::now() + std::time::Duration::from_secs(SESSION_TTL_SECS),
            },
        );
        token
    }

    /// The session as cached at login, if `token` names one that hasn't
    /// expired. This is a cache lookup, not an authorisation check: nothing
    /// that serves a request may call it directly. [`Self::authorize`] is the
    /// check, and checks the account behind the cache.
    fn cached_session(&self, token: &str) -> Option<CurrentUser> {
        let mut sessions = self.sessions.lock().expect("sessions poisoned");
        match sessions.get(token) {
            Some(s) if s.expires_at > Instant::now() => Some(CurrentUser {
                username: s.username.clone(),
                permission_level: s.permission_level,
            }),
            _ => {
                sessions.remove(token);
                None
            }
        }
    }

    /// Authorise a request carrying `token`, checking the account behind the
    /// session against the host rather than trusting what was cached at login.
    ///
    /// The cached level and the 12-hour expiry used to be the whole check, so
    /// a sysop demoted or banned from anywhere but this web process (the CLI,
    /// the BBS's `.USER`/`BAN` commands, the database) kept full admin access
    /// until the session expired (#380). Now an account that is gone, banned,
    /// suspended or below Aide (the floor web login applies) loses every
    /// session it holds here, and a level change is picked up on the next
    /// request.
    ///
    /// If the account can't be read, or the host doesn't implement the
    /// check, the request is refused as unavailable and the session kept: a
    /// transient storage error neither serves a possibly-revoked session nor
    /// signs a sysop out, and a host without the check never gets to trade
    /// on a cached level.
    async fn authorize(&self, token: &str) -> Authorized {
        let Some(cached) = self.cached_session(token) else {
            return Authorized::No;
        };
        match self.host.admin_account_level(&cached.username).await {
            Ok(Some(level)) if level >= PermissionLevel::Aide => {
                let level = level as u8;
                // The session may have been logged out or invalidated while
                // the account was being read; a request is only served on a
                // session that still exists.
                match self
                    .sessions
                    .lock()
                    .expect("sessions poisoned")
                    .get_mut(token)
                {
                    Some(s) => s.permission_level = level,
                    None => return Authorized::No,
                }
                Authorized::Yes(CurrentUser {
                    username: cached.username,
                    permission_level: level,
                })
            }
            Ok(_) => {
                info!(
                    username = %cached.username,
                    "web: ending admin sessions for an account that may no longer use them"
                );
                self.invalidate_sessions_for(&cached.username);
                Authorized::No
            }
            Err(e) => {
                warn!(
                    username = %cached.username,
                    "web: could not re-check the account behind a session, refusing the request: {e}"
                );
                Authorized::Unavailable
            }
        }
    }

    fn remove_session(&self, token: &str) {
        self.sessions
            .lock()
            .expect("sessions poisoned")
            .remove(token);
    }

    /// Remove all web sessions for `username`: after a ban or level change
    /// made through this API, and from [`Self::authorize`] when a request
    /// finds the account changed from elsewhere.
    fn invalidate_sessions_for(&self, username: &str) {
        self.sessions
            .lock()
            .expect("sessions poisoned")
            .retain(|_, s| s.username != username);
    }
}

// ── WebPlugin ─────────────────────────────────────────────────────────────────

/// The web admin plugin.
pub struct WebPlugin {
    state: Arc<AppState>,
    listener_slot: Mutex<Option<TcpListener>>,
    shutdown_tx: watch::Sender<bool>,
}

#[async_trait]
impl Plugin for WebPlugin {
    type Config = WebConfig;

    fn name(&self) -> &'static str {
        "web"
    }

    fn version(&self) -> &'static str {
        env!("CARGO_PKG_VERSION")
    }

    async fn init(config: Self::Config, host: Arc<dyn Host>) -> Result<Self, PluginError> {
        if !config.enabled {
            return Ok(Self {
                state: Arc::new(AppState::new(host, config)),
                listener_slot: Mutex::new(None),
                shutdown_tx: watch::channel(false).0,
            });
        }

        let addr: SocketAddr = config.bind.parse().map_err(|e| {
            PluginError::InvalidConfig(format!(
                "web.bind {:?} is not a valid address: {e}",
                config.bind
            ))
        })?;

        let listener = TcpListener::bind(addr)
            .await
            .map_err(|e| PluginError::StartFailed(format!("web: could not bind {addr}: {e}")))?;

        info!(addr = %addr, "web admin: listener bound");

        if !addr.ip().is_loopback() && config.external_origin.is_none() {
            warn!(
                bind = %addr,
                "web admin is exposed on a non-loopback address without \
                 `web.external_origin` set — CSRF Origin validation is disabled. \
                 Set `web.external_origin = \"https://your-domain\"` to enable it."
            );
        }

        let (shutdown_tx, _) = watch::channel(false);
        Ok(Self {
            state: Arc::new(AppState::new(host, config)),
            listener_slot: Mutex::new(Some(listener)),
            shutdown_tx,
        })
    }

    async fn start(&self) -> Result<(), PluginError> {
        if !self.state.config.enabled {
            info!("web admin: disabled in config — skipping");
            return Ok(());
        }

        let listener = self
            .listener_slot
            .lock()
            .expect("listener_slot poisoned")
            .take()
            .ok_or_else(|| PluginError::StartFailed("web admin already started".into()))?;

        // Spawn domain-event → SSE + ring-buffer log bridge.
        let log_tx = self.state.log_tx.clone();
        let log_buf = std::sync::Arc::clone(&self.state.log_buf);
        let ext_log_buf = self
            .state
            .ext_log_buf
            .lock()
            .expect("ext_log_buf poisoned")
            .clone();
        let mut events = self.state.host.events();
        tokio::spawn(async move {
            loop {
                match events.recv().await {
                    Ok(event) => {
                        let line = format_domain_event(&event);
                        log_buf.lock().expect("log_buf poisoned").push(line.clone());
                        if let Some(ref buf) = ext_log_buf {
                            buf.lock().expect("ext_log_buf poisoned").push(line.clone());
                        }
                        let _ = log_tx.send(line);
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
                        let warn = format!("[warn] event stream lagged by {n}");
                        log_buf.lock().expect("log_buf poisoned").push(warn.clone());
                        if let Some(ref buf) = ext_log_buf {
                            buf.lock().expect("ext_log_buf poisoned").push(warn.clone());
                        }
                        let _ = log_tx.send(warn);
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }
        });

        // Start RSS trend monitor and store its broadcast sender in shared state.
        let rss_tx = rss_monitor::start();
        *self
            .state
            .rss_alert_tx
            .lock()
            .expect("rss_alert_tx poisoned") = Some(rss_tx);

        let state = Arc::clone(&self.state);
        let mut shutdown_rx = self.shutdown_tx.subscribe();

        let app = build_router(state);

        tokio::spawn(async move {
            let serve = axum::serve(listener, app);
            tokio::select! {
                result = serve => {
                    if let Err(e) = result {
                        warn!("web admin server error: {e}");
                    }
                }
                _ = shutdown_rx.changed() => {
                    info!("web admin: shutdown signal received");
                }
            }
        });

        info!(
            bind = %self.state.config.bind,
            "web admin started — open http://{}/", self.state.config.bind
        );
        Ok(())
    }

    async fn stop(&self) -> Result<(), PluginError> {
        let _ = self.shutdown_tx.send(true);
        info!("web admin stop requested");
        Ok(())
    }
}

impl WebPlugin {
    /// Inject the process plugin registry so the web API can manage plugins.
    ///
    /// Must be called before `start()`.  Safe to call with `None` to disable
    /// plugin management endpoints (they return 501 in that case).
    pub fn set_plugin_registry(&self, registry: Arc<dyn PluginRegistryApi>) {
        *self
            .state
            .plugin_registry
            .lock()
            .expect("plugin_registry poisoned") = Some(registry);
    }

    /// Inject which built-in transports are active.
    ///
    /// Must be called before `start()`. Exposed at `GET /api/v1/transports`
    /// so the SPA can conditionally show transport-specific nav items.
    pub fn set_active_transports(&self, flags: TransportFlags) {
        *self
            .state
            .active_transports
            .lock()
            .expect("active_transports poisoned") = flags;
    }

    /// Register a transport's operational-metrics source.
    ///
    /// `name` is the transport name as used in the session registry and API
    /// paths (e.g. `"meshcore"`). The snapshot is served at
    /// `GET /api/v1/transports/:name/stats`. Call before `start()`.
    pub fn register_transport_stats(
        &self,
        name: impl Into<String>,
        stats: Arc<dyn TransportStats>,
    ) {
        self.state
            .transport_stats
            .lock()
            .expect("transport_stats poisoned")
            .insert(name.into(), stats);
    }

    /// Inject the tracing-subscriber reload handle so the web API can change
    /// the log level at runtime without a restart.
    ///
    /// Must be called before `start()`.
    pub fn set_log_reload(&self, reload: LogReloadFn) {
        *self.state.log_reload.lock().expect("log_reload poisoned") = Some(reload);
    }

    /// Inject the application-level log buffer shared with the `LogCaptureLayer`.
    ///
    /// When set, `GET /api/v1/logs` returns tracing-level events (INFO/WARN/ERROR)
    /// from all crates in addition to BBS domain events.  Must be called before
    /// `start()`.
    pub fn set_log_buffer(&self, buf: Arc<Mutex<LogBuffer>>) {
        *self.state.ext_log_buf.lock().expect("ext_log_buf poisoned") = Some(buf);
    }

    /// Inject the error tracker store and broadcast sender.
    ///
    /// Must be called before `start()`.  Enables the `GET /api/v1/errors`
    /// endpoint and the `GET /api/v1/sse/errors` stream.
    pub fn set_error_store(
        &self,
        store: Arc<Mutex<ErrorStore>>,
        tx: broadcast::Sender<ErrorEntry>,
    ) {
        *self.state.error_store.lock().expect("error_store poisoned") = Some(store);
        *self.state.error_tx.lock().expect("error_tx poisoned") = Some(tx);
    }

    /// Set the directory where backup files are stored.
    ///
    /// Always sourced from `[backup] directory` in the operator config —
    /// there is no separate `[plugins.web] backup_dir` setting. Safe to call
    /// at any time, including after `start()`: request handlers read this
    /// value live from its `Mutex` rather than caching it at startup.
    pub fn set_backup_dir(&self, dir: Option<String>) {
        *self.state.backup_dir.lock().expect("backup_dir poisoned") = dir;
    }

    /// Set the BBS's data directory, used to stage restore uploads where
    /// `main.rs`'s startup check will find them. Sourced from `[bbs]
    /// data_dir`. Safe to call at any time, including after `start()`: request
    /// handlers read this value live from its `Mutex` rather than caching it
    /// at startup.
    pub fn set_data_dir(&self, dir: Option<String>) {
        *self.state.data_dir.lock().expect("data_dir poisoned") = dir;
    }

    /// Set the directory holding monthly audit log archives, sourced from
    /// `[audit] directory`. Safe to call at any time, including after
    /// `start()`: request handlers read this value live from its `Mutex`.
    pub fn set_audit_archive_dir(&self, dir: Option<String>) {
        *self
            .state
            .audit_archive_dir
            .lock()
            .expect("audit_archive_dir poisoned") = dir;
    }
}

// ── Router ────────────────────────────────────────────────────────────────────

/// Fallback CSP used when `web.csp` is not set in config.
///
/// Allows same-origin scripts/styles/connections only. `unsafe-inline` is
/// required for SPA frameworks that inline styles; `data:` for embedded images.
const DEFAULT_CSP: &str = "default-src 'self'; script-src 'self' 'unsafe-inline'; \
     style-src 'self' 'unsafe-inline'; img-src 'self' data: blob:; \
     connect-src 'self'; font-src 'self' data:";

async fn security_headers_middleware(
    State(state): State<Arc<AppState>>,
    req: Request,
    next: Next,
) -> Response {
    let mut response = next.run(req).await;
    let csp = state.config.csp.as_deref().unwrap_or(DEFAULT_CSP);
    if let Ok(val) = HeaderValue::from_str(csp) {
        response
            .headers_mut()
            .insert(header::CONTENT_SECURITY_POLICY, val);
    } else {
        warn!(
            csp,
            "web.csp value is not a valid HTTP header value — skipped"
        );
    }
    // Additional hardening headers that require no configuration.
    response.headers_mut().insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    response
        .headers_mut()
        .insert(header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    response.headers_mut().insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("strict-origin-when-cross-origin"),
    );
    response
}

fn build_router(state: Arc<AppState>) -> Router {
    let protected_api = Router::new()
        .route("/auth/whoami", get(api_whoami))
        .route("/auth/logout", post(api_logout))
        .route("/status", get(api_status))
        .route("/transports", get(api_active_transports))
        .route("/transports/:name/stats", get(api_transport_stats))
        .route("/transports/:name/history", get(api_transport_history))
        .route("/native-plugins", get(api_list_native_plugins))
        .route("/native-plugins/:name", patch(api_update_native_plugin))
        .route("/adverts", get(api_adverts))
        .route("/adverts", delete(api_adverts_clear))
        .route("/adverts/send", post(api_adverts_send))
        .route("/contacts", get(api_contacts))
        .route("/contacts/:pubkey", delete(api_delete_contact))
        .route("/sessions", get(api_list_sessions))
        .route("/sessions/:id", delete(api_kill_session))
        .route("/users", get(api_list_users))
        .route("/users/:username", patch(api_update_user))
        .route("/rooms", get(api_list_rooms).post(api_create_room))
        .route("/rooms/:id", patch(api_update_room).delete(api_delete_room))
        .route("/rooms/:id/messages", get(api_list_messages))
        .route("/messages/search", get(api_search_messages))
        .route("/messages/:id", delete(api_delete_message))
        .route("/audit-log", get(api_audit_log))
        .route("/stats", get(api_stats))
        .route("/reports", get(api_reports))
        .route("/settings", get(api_settings))
        .route("/config", get(api_get_config).patch(api_patch_config))
        .route(
            "/access-policy",
            get(api_get_access_policy).patch(api_patch_access_policy),
        )
        .route(
            "/radio-config",
            get(api_get_radio_config).patch(api_patch_radio_config),
        )
        .route("/radio-config/apply", post(api_apply_radio_config))
        .route(
            "/meshtastic-radio-config",
            get(api_get_meshtastic_radio_config).patch(api_patch_meshtastic_radio_config),
        )
        .route(
            "/meshtastic-owner",
            get(api_get_meshtastic_owner).patch(api_patch_meshtastic_owner),
        )
        .route("/meshtastic-security", get(api_get_meshtastic_security))
        .route("/meshtastic-device", get(api_get_meshtastic_device))
        .route("/meshtastic-reboot", post(api_reboot_meshtastic))
        .route("/node-identity", get(api_get_node_identity))
        .route("/node-identity/export-key", post(api_export_node_key))
        .route("/node-identity/import-key", post(api_import_node_key))
        .route("/restart", post(api_restart))
        .route("/logs", get(api_logs))
        .route("/sse/logs", get(api_sse_logs))
        .route("/sse/events", get(api_sse_events))
        .route("/sse/errors", get(api_sse_errors))
        .route("/sse/rss-alert", get(api_sse_rss_alert))
        .route("/errors", get(api_errors))
        .route("/metrics", get(api_metrics))
        .route("/backups", get(api_list_backups).post(api_trigger_backup))
        .route(
            "/backups/:filename",
            get(api_download_backup).delete(api_delete_backup),
        )
        .route("/backups/:filename/restore", post(api_stage_backup_restore))
        .route("/audit-archives", get(api_list_audit_archives))
        .route(
            "/audit-archives/:filename",
            get(api_download_audit_archive).delete(api_delete_audit_archive),
        )
        .route(
            "/backups/restore",
            post(api_upload_restore).layer(DefaultBodyLimit::max(RESTORE_UPLOAD_MAX_BYTES)),
        )
        .route("/backups/restore/apply", post(api_apply_restore))
        .route("/plugins", get(api_list_plugins).post(api_add_plugin))
        .route(
            "/plugins/:name",
            delete(api_remove_plugin).patch(api_update_plugin),
        )
        .route("/plugins/:name/restart", post(api_restart_plugin))
        .route("/plugins/:name/logs", get(api_plugin_logs))
        .route_layer(middleware::from_fn_with_state(
            Arc::clone(&state),
            auth_middleware,
        ));

    let public_api = Router::new()
        .route("/auth/login", post(api_login))
        .route("/health", get(api_health));

    Router::new()
        .nest("/api/v1", protected_api)
        .nest("/api/v1", public_api)
        .fallback(spa_handler)
        .layer(middleware::from_fn_with_state(
            Arc::clone(&state),
            security_headers_middleware,
        ))
        .with_state(state)
}

// ── Auth middleware ───────────────────────────────────────────────────────────

/// Check that the `Origin` header matches the configured `external_origin`.
///
/// Returns `false` (reject) when `external_origin` is set and the request
/// carries an `Origin` that doesn't match it.  Requests with no `Origin`
/// header (same-origin navigations, server-side fetches) are always allowed.
fn origin_allowed(state: &AppState, headers: &HeaderMap) -> bool {
    let Some(expected) = state.config.external_origin.as_deref() else {
        return true; // no CSRF origin check configured
    };
    let Some(origin) = headers.get(header::ORIGIN) else {
        return true; // no Origin header — not a cross-site request
    };
    origin.as_bytes() == expected.trim_end_matches('/').as_bytes()
}

async fn auth_middleware(
    State(state): State<Arc<AppState>>,
    jar: CookieJar,
    mut req: Request,
    next: Next,
) -> Response {
    if !origin_allowed(&state, req.headers()) {
        return (
            StatusCode::FORBIDDEN,
            Json(json_error("origin not allowed")),
        )
            .into_response();
    }

    let token = jar
        .get(SESSION_COOKIE)
        .map(|c| c.value().to_owned())
        .unwrap_or_default();

    match state.authorize(&token).await {
        Authorized::Yes(user) => {
            req.extensions_mut().insert(user);
            req.extensions_mut().insert(SessionToken(token));
            next.run(req).await
        }
        Authorized::No => (
            StatusCode::UNAUTHORIZED,
            Json(json_error("not authenticated")),
        )
            .into_response(),
        Authorized::Unavailable => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json_error("could not check the session; try again")),
        )
            .into_response(),
    }
}

// ── Auth handlers ─────────────────────────────────────────────────────────────

#[derive(Serialize)]
struct WhoamiResponse {
    username: String,
    is_sysop: bool,
    permission_level: u8,
}

async fn api_whoami(Extension(user): Extension<CurrentUser>) -> impl IntoResponse {
    Json(WhoamiResponse {
        is_sysop: user.permission_level >= 100,
        permission_level: user.permission_level,
        username: user.username,
    })
}

#[derive(Deserialize)]
struct LoginRequest {
    username: String,
    password: String,
}

#[derive(Serialize)]
struct LoginResponse {
    ok: bool,
    username: String,
    permission_level: u8,
}

async fn api_login(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    jar: CookieJar,
    Json(body): Json<LoginRequest>,
) -> Response {
    if !origin_allowed(&state, &headers) {
        return (
            StatusCode::FORBIDDEN,
            Json(json_error("origin not allowed")),
        )
            .into_response();
    }
    let level = match state
        .host
        .admin_verify_credentials(&body.username, &body.password)
        .await
    {
        Ok(l) => l,
        Err(HostError::NotFound(_) | HostError::PermissionDenied { .. }) => {
            return (
                StatusCode::UNAUTHORIZED,
                Json(json_error("invalid credentials")),
            )
                .into_response();
        }
        Err(e) => {
            warn!("login error: {e}");
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json_error("login failed")),
            )
                .into_response();
        }
    };

    let level_u8 = level as u8;
    let token = state.create_session(body.username.clone(), level_u8);
    let mut cookie = Cookie::new(SESSION_COOKIE, token);
    cookie.set_http_only(true);
    cookie.set_same_site(SameSite::Strict);
    cookie.set_path("/");
    if state.config.cookie_secure {
        cookie.set_secure(true);
    }

    (
        jar.add(cookie),
        Json(LoginResponse {
            ok: true,
            username: body.username,
            permission_level: level_u8,
        }),
    )
        .into_response()
}

async fn api_logout(State(state): State<Arc<AppState>>, jar: CookieJar) -> Response {
    if let Some(c) = jar.get(SESSION_COOKIE) {
        state.remove_session(c.value());
    }
    let removal = Cookie::build((SESSION_COOKIE, "")).path("/").build();
    (jar.remove(removal), Json(serde_json::json!({"ok": true}))).into_response()
}

// ── Status ────────────────────────────────────────────────────────────────────

#[derive(Serialize)]
struct StatusResponse {
    version: &'static str,
    uptime_secs: u64,
}

async fn api_status(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    Json(StatusResponse {
        version: env!("CARGO_PKG_VERSION"),
        uptime_secs: state.started_at.elapsed().as_secs(),
    })
}

async fn api_active_transports(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    let flags = *state
        .active_transports
        .lock()
        .expect("active_transports poisoned");
    Json(flags)
}

/// Operational-metrics snapshot for a single transport.
///
/// Returns the transport's live counters (delivery rates, link health) as JSON.
/// 404 if the named transport did not register a metrics source — either it is
/// not compiled in / enabled, or it has no stats to report.
async fn api_transport_stats(
    State(state): State<Arc<AppState>>,
    Path(name): Path<String>,
) -> Response {
    let stats = {
        let map = state
            .transport_stats
            .lock()
            .expect("transport_stats poisoned");
        map.get(&name).cloned()
    };
    match stats {
        Some(stats) => Json(stats.snapshot()).into_response(),
        None => (
            StatusCode::NOT_FOUND,
            Json(json_error(&format!("no metrics for transport '{name}'"))),
        )
            .into_response(),
    }
}

/// Historical metric samples for a transport, oldest first, for trend display.
///
/// Returns a JSON array (possibly empty if the transport keeps no history).
/// 404 if the named transport did not register a metrics source.
async fn api_transport_history(
    State(state): State<Arc<AppState>>,
    Path(name): Path<String>,
) -> Response {
    let stats = {
        let map = state
            .transport_stats
            .lock()
            .expect("transport_stats poisoned");
        map.get(&name).cloned()
    };
    match stats {
        Some(stats) => Json(stats.history()).into_response(),
        None => (
            StatusCode::NOT_FOUND,
            Json(json_error(&format!("no metrics for transport '{name}'"))),
        )
            .into_response(),
    }
}

// ── Native plugins ────────────────────────────────────────────────────────────

#[derive(Serialize)]
struct NativePluginInfo {
    name: &'static str,
    label: &'static str,
    compiled_in: bool,
    enabled: bool,
    connection_type: Option<String>,
}

#[derive(Serialize)]
struct NativePluginsResponse {
    plugins: Vec<NativePluginInfo>,
    pending_restart: bool,
}

#[derive(Deserialize)]
struct UpdateNativePluginBody {
    enabled: Option<bool>,
}

async fn api_list_native_plugins(
    State(state): State<Arc<AppState>>,
    Extension(user): Extension<CurrentUser>,
) -> Response {
    if user.permission_level < 100 {
        return (StatusCode::FORBIDDEN, Json(json_error("sysop required"))).into_response();
    }

    let pending_restart = state.pending_restart.load(Ordering::Relaxed);
    let flags = *state
        .active_transports
        .lock()
        .expect("active_transports poisoned");
    let config_val = state
        .config
        .config_path
        .as_deref()
        .filter(|p| !p.is_empty())
        .and_then(|p| read_config_toml(p).ok());

    let plugins = vec![
        NativePluginInfo {
            name: "mesh",
            label: "MeshCore",
            compiled_in: flags.compiled_mesh,
            enabled: config_val
                .as_ref()
                .and_then(|v| toml_plugin_bool(v, "mesh", "enabled"))
                .unwrap_or(true),
            connection_type: config_val
                .as_ref()
                .and_then(|v| toml_plugin_str(v, "mesh", "connection_type")),
        },
        NativePluginInfo {
            name: "meshtastic",
            label: "Meshtastic",
            compiled_in: flags.compiled_meshtastic,
            enabled: config_val
                .as_ref()
                .and_then(|v| toml_plugin_bool(v, "meshtastic", "enabled"))
                .unwrap_or(false),
            connection_type: config_val
                .as_ref()
                .and_then(|v| toml_plugin_str(v, "meshtastic", "connection_type")),
        },
        NativePluginInfo {
            name: "cli",
            label: "CLI (Unix socket)",
            compiled_in: flags.compiled_cli,
            enabled: config_val
                .as_ref()
                .and_then(|v| toml_plugin_bool(v, "cli", "enabled"))
                .unwrap_or(true),
            connection_type: None,
        },
    ];

    Json(NativePluginsResponse {
        plugins,
        pending_restart,
    })
    .into_response()
}

async fn api_update_native_plugin(
    State(state): State<Arc<AppState>>,
    Extension(user): Extension<CurrentUser>,
    Path(name): Path<String>,
    Json(body): Json<UpdateNativePluginBody>,
) -> Response {
    if user.permission_level < 100 {
        return (StatusCode::FORBIDDEN, Json(json_error("sysop required"))).into_response();
    }

    let Some(enabled) = body.enabled else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json_error("enabled field is required")),
        )
            .into_response();
    };

    let flags = *state
        .active_transports
        .lock()
        .expect("active_transports poisoned");
    let compiled_in = match name.as_str() {
        "mesh" => flags.compiled_mesh,
        "meshtastic" => flags.compiled_meshtastic,
        "cli" => flags.compiled_cli,
        _ => {
            return (
                StatusCode::NOT_FOUND,
                Json(json_error("unknown native plugin")),
            )
                .into_response()
        }
    };

    if !compiled_in {
        return (
            StatusCode::BAD_REQUEST,
            Json(json_error("plugin not compiled into this binary")),
        )
            .into_response();
    }

    let path = match &state.config.config_path {
        Some(p) if !p.is_empty() => p.clone(),
        _ => {
            return (
                StatusCode::NOT_FOUND,
                Json(json_error(
                    "config_path not set in [plugins.web] — cannot write config",
                )),
            )
                .into_response()
        }
    };

    let path_for_lock = std::path::PathBuf::from(&path);
    let name_for_edit = name.clone();
    let write_result = bbs_core::config_lock::with_config_lock(&path_for_lock, move || {
        let raw = std::fs::read_to_string(&path).map_err(|e| {
            std::io::Error::new(e.kind(), format!("could not read config file: {e}"))
        })?;
        let mut doc = raw
            .parse::<toml_edit::DocumentMut>()
            .map_err(|e| std::io::Error::other(format!("could not parse config file: {e}")))?;
        // ensure_table/ensure_subtable return Err instead of panicking when
        // a section exists but isn't a table (supply-drop-bbs-bn3 / #276).
        let plugins = bbs_core::toml_util::ensure_table(&mut doc, "plugins")
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e))?;
        let plugin = bbs_core::toml_util::ensure_subtable(plugins, name_for_edit.as_str())
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e))?;
        plugin.insert("enabled", toml_edit::value(enabled));
        bbs_core::config_lock::atomic_write_file(
            std::path::Path::new(&path),
            doc.to_string().as_bytes(),
        )
        .map_err(|e| std::io::Error::other(format!("could not write config file: {e}")))
    })
    .await;

    if let Err(e) = write_result {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json_error(&format!("{e}"))),
        )
            .into_response();
    }

    state.pending_restart.store(true, Ordering::Relaxed);

    let action = if enabled {
        "enable_native_plugin"
    } else {
        "disable_native_plugin"
    };
    let _ = state
        .host
        .admin_write_audit(&format!("web:{}", user.username), action, Some(&name), None)
        .await;

    Json(serde_json::json!({ "ok": true, "pending_restart": true })).into_response()
}

// ── Adverts ───────────────────────────────────────────────────────────────────

#[derive(Serialize)]
struct AdvertResponse {
    ts: i64,
    pubkey: String,
    name: String,
    #[serde(rename = "type")]
    adv_type: u8,
    type_name: String,
    lat: f64,
    lon: f64,
    transport: String,
    protected: bool,
}

fn to_advert_response(r: bbs_plugin_api::AdvertRecord) -> AdvertResponse {
    let protected = r.is_currently_protected();
    AdvertResponse {
        ts: r.last_seen_secs,
        pubkey: r.pubkey_hex,
        // `r.name` is a remote mesh node's self-reported display name,
        // stored verbatim by AdvertBus with no sanitization (bbs-plugin-api
        // has no dependency on bbs-core, so it can't reach
        // bbs_core::mesh_name itself) -- any node can broadcast Unicode
        // display-spoofing codepoints (e.g. U+202E RIGHT-TO-LEFT OVERRIDE)
        // in its advert, and this is the response every consumer of the
        // Discovered Contacts / Contacts panels renders. Sanitize at this
        // display boundary rather than at storage, so protection-eligibility
        // matching and anything else keyed on the raw name is unaffected
        // (supply-drop-bbs / #228).
        name: bbs_core::mesh_name::strip_display_spoofing_codepoints(&r.name),
        adv_type: r.adv_type,
        type_name: adv_type_name(&r.transport, r.adv_type).to_owned(),
        lat: r.lat,
        lon: r.lon,
        protected,
        transport: r.transport,
    }
}

/// `GET /api/v1/adverts` — "Discovered Contacts": every record the bus has
/// ever seen, protected or not.
async fn api_adverts(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    let records = state.host.advert_bus().list();
    let out: Vec<AdvertResponse> = records.into_iter().map(to_advert_response).collect();
    Json(out)
}

/// `GET /api/v1/contacts` — "Contacts": only currently-protected records.
async fn api_contacts(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    let records = state.host.advert_bus().list_protected();
    let out: Vec<AdvertResponse> = records.into_iter().map(to_advert_response).collect();
    Json(out)
}

/// Decode a hex pubkey (as emitted by `AdvertResponse.pubkey`, always
/// lowercase, though this function itself accepts either case since
/// `is_ascii_hexdigit`/`from_str_radix` both do) back into the raw 32 bytes
/// `AdvertBus` keys records by. `None` for anything not exactly 64 valid
/// hex characters.
fn decode_pubkey_hex(s: &str) -> Option<[u8; 32]> {
    // `u8::from_str_radix` accepts a leading `+` for unsigned types (e.g.
    // "+1" parses as 1), which isn't a hex digit — reject anything that
    // isn't purely `[0-9a-fA-F]` up front (found by audit) so this
    // function's contract ("64 valid hex characters") actually holds.
    if s.len() != 64 || !s.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let mut out = [0u8; 32];
    for (i, chunk) in s.as_bytes().chunks(2).enumerate() {
        let byte_str = std::str::from_utf8(chunk).ok()?;
        out[i] = u8::from_str_radix(byte_str, 16).ok()?;
    }
    Some(out)
}

/// `DELETE /api/v1/contacts/:pubkey` — manually delete a single protected
/// contact.
///
/// Clears local protection immediately (`AdvertBus::unprotect`) and
/// best-effort attempts the matching native radio-side removal for the
/// record's transport. A removal failure is logged but does not fail the
/// request — the local unprotect has already succeeded, matching this
/// feature's existing best-effort framing for the delete direction
/// (specs/001-persist-mesh-contacts/research.md Decision 12). Aide access
/// required (permission level >= 50) — a new precedent for this crate
/// (Decision 11).
async fn api_delete_contact(
    State(state): State<Arc<AppState>>,
    Extension(caller): Extension<CurrentUser>,
    Path(pubkey_hex): Path<String>,
) -> Response {
    if caller.permission_level < 50 {
        return (
            StatusCode::FORBIDDEN,
            Json(json_error("aide access required")),
        )
            .into_response();
    }
    let Some(pubkey) = decode_pubkey_hex(&pubkey_hex) else {
        return (StatusCode::BAD_REQUEST, Json(json_error("invalid pubkey"))).into_response();
    };
    let Some(record) = state.host.advert_bus().unprotect(&pubkey) else {
        return (
            StatusCode::NOT_FOUND,
            Json(json_error("contact not found or not protected")),
        )
            .into_response();
    };

    // Use the record's own canonical (always-lowercase, `hex_encode`-produced)
    // pubkey_hex for logging/audit rather than the raw path param, whose
    // casing a caller controls (found by the Phase 6 hostile audit).
    let canonical_pubkey_hex = &record.pubkey_hex;

    let removal_result = if record.transport == "meshtastic" {
        match record.node_num {
            Some(node_num) => state.host.admin_remove_meshtastic_favorite(node_num).await,
            None => Err(HostError::NotSupported(
                "meshtastic contact has no node_num on record".into(),
            )),
        }
    } else {
        state.host.admin_remove_meshcore_contact(pubkey).await
    };
    if let Err(e) = removal_result {
        warn!(pubkey = %canonical_pubkey_hex, transport = %record.transport, "native contact removal failed: {e}");
    }

    let actor_str = format!("web:{}", caller.username);
    if let Err(e) = state
        .host
        .admin_write_audit(
            &actor_str,
            "delete_contact",
            Some(canonical_pubkey_hex),
            None,
        )
        .await
    {
        warn!("audit write failed: {e}");
    }

    StatusCode::NO_CONTENT.into_response()
}

/// `DELETE /api/v1/adverts` — flush unprotected in-memory advert records.
///
/// Useful after correcting device clocks or clearing stale, never-messaged
/// discovered contacts. Protected contacts (visible in `GET /api/v1/contacts`)
/// survive this call — see `AdvertBus::clear_unprotected`'s own doc comment
/// for why. The bus repopulates automatically as adverts arrive or on the
/// next BBS reconnect (which triggers a fresh `GetContacts` scan). Sysop-only
/// — this previously had no permission check at all.
async fn api_adverts_clear(
    State(state): State<Arc<AppState>>,
    Extension(caller): Extension<CurrentUser>,
) -> Response {
    if caller.permission_level < 100 {
        return (StatusCode::FORBIDDEN, Json(json_error("sysop required"))).into_response();
    }
    let removed = state.host.advert_bus().clear_unprotected();
    let actor_str = format!("web:{}", caller.username);
    if let Err(e) = state
        .host
        .admin_write_audit(
            &actor_str,
            "clear_unprotected_adverts",
            None,
            Some(&format!("{removed} record(s) removed")),
        )
        .await
    {
        warn!("audit write failed: {e}");
    }
    StatusCode::NO_CONTENT.into_response()
}

/// Human-readable advert "type", interpreted per transport.
///
/// MeshCore uses its advert-type byte; Meshtastic reports the device role
/// (`Config.DeviceConfig.Role`) which we surface as the type instead.
fn adv_type_name(transport: &str, t: u8) -> &'static str {
    if transport == "meshtastic" {
        return meshtastic_role_name(t);
    }
    match t {
        1 => "chat",
        2 => "repeater",
        3 => "room",
        4 => "sensor",
        _ => "unknown",
    }
}

/// Map a Meshtastic device role value to a short label.
fn meshtastic_role_name(role: u8) -> &'static str {
    match role {
        0 => "client",
        1 => "client_mute",
        2 => "router",
        3 => "router_client",
        4 => "repeater",
        5 => "tracker",
        6 => "sensor",
        7 => "tak",
        8 => "client_hidden",
        9 => "lost_and_found",
        10 => "tak_tracker",
        11 => "router_late",
        12 => "client_base",
        _ => "unknown",
    }
}

#[derive(Deserialize)]
struct SendAdvertRequest {
    #[serde(default = "default_flood")]
    flood: bool,
}
fn default_flood() -> bool {
    true
}

#[derive(Serialize)]
struct SendAdvertResponse {
    ok: bool,
    flood: bool,
    sent_at: i64,
}

async fn api_adverts_send(
    State(state): State<Arc<AppState>>,
    Json(body): Json<SendAdvertRequest>,
) -> Response {
    let bus = state.host.advert_bus();
    let queued = bus.request_send(body.flood);

    if !queued {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json_error("mesh transport not running")),
        )
            .into_response();
    }

    let sent_at = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64);

    Json(SendAdvertResponse {
        ok: true,
        flood: body.flood,
        sent_at,
    })
    .into_response()
}

// ── Sessions ──────────────────────────────────────────────────────────────────

async fn api_list_sessions(State(state): State<Arc<AppState>>) -> Response {
    match state.host.admin_list_sessions().await {
        Ok(s) => Json(s).into_response(),
        Err(e) => server_error(&e.to_string()),
    }
}

async fn api_kill_session(
    State(state): State<Arc<AppState>>,
    Extension(caller): Extension<CurrentUser>,
    Path(id): Path<u64>,
) -> Response {
    if caller.permission_level < 100 {
        return (
            StatusCode::FORBIDDEN,
            Json(json_error("sysop required to kill sessions")),
        )
            .into_response();
    }
    match state.host.admin_kill_session(id).await {
        Ok(true) => {
            let actor_str = format!("web:{}", caller.username);
            if let Err(e) = state
                .host
                .admin_write_audit(&actor_str, "kill_session", Some(&format!("{id}")), None)
                .await
            {
                warn!("audit write failed: {e}");
            }
            Json(serde_json::json!({"ok": true})).into_response()
        }
        Ok(false) => (StatusCode::NOT_FOUND, Json(json_error("session not found"))).into_response(),
        Err(e) => server_error(&e.to_string()),
    }
}

// ── Users ─────────────────────────────────────────────────────────────────────

#[derive(Deserialize)]
struct ListUsersQuery {
    status: Option<u8>,
    #[serde(default = "default_page_size")]
    limit: u32,
    #[serde(default)]
    offset: u32,
}

fn default_page_size() -> u32 {
    100
}

async fn api_list_users(
    State(state): State<Arc<AppState>>,
    Query(q): Query<ListUsersQuery>,
) -> Response {
    match state
        .host
        .admin_list_users(q.status, q.limit, q.offset)
        .await
    {
        Ok(u) => Json(u).into_response(),
        Err(e) => server_error(&e.to_string()),
    }
}

#[derive(Deserialize)]
struct UpdateUserBody {
    status: Option<u8>,
    permission_level: Option<u8>,
    password: Option<String>,
    /// Suspend for this many days (1-5) instead of a permanent ban
    /// (supply-drop-bbs-ax3 / #280). Mutually exclusive with `status` in
    /// the same request — send them as separate PATCHes if both are
    /// somehow needed.
    suspend_days: Option<u8>,
}

async fn api_update_user(
    State(state): State<Arc<AppState>>,
    Extension(caller): Extension<CurrentUser>,
    Path(username): Path<String>,
    Json(body): Json<UpdateUserBody>,
) -> Response {
    if body.status.is_none()
        && body.permission_level.is_none()
        && body.password.is_none()
        && body.suspend_days.is_none()
    {
        return (
            StatusCode::BAD_REQUEST,
            Json(json_error(
                "at least one of status, permission_level, password, or suspend_days is required",
            )),
        )
            .into_response();
    }
    if body.status.is_some() && body.suspend_days.is_some() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json_error(
                "status and suspend_days are mutually exclusive in one request",
            )),
        )
            .into_response();
    }
    // Only Sysop (level 100) may change permission levels or reset passwords.
    if body.permission_level.is_some() && caller.permission_level < 100 {
        return (
            StatusCode::FORBIDDEN,
            Json(json_error("sysop required to change permission level")),
        )
            .into_response();
    }
    if body.password.is_some() && caller.permission_level < 100 {
        return (
            StatusCode::FORBIDDEN,
            Json(json_error("sysop required to reset a password")),
        )
            .into_response();
    }
    if let Some(ref pw) = body.password {
        if pw.len() < 6 {
            return (
                StatusCode::BAD_REQUEST,
                Json(json_error("password must be at least 6 characters")),
            )
                .into_response();
        }
    }

    // A sysop must not lock themselves out by changing their own status,
    // permission level, or suspending themselves. (Resetting one's own
    // password is still allowed.)
    if (body.status.is_some() || body.permission_level.is_some() || body.suspend_days.is_some())
        && caller.username.eq_ignore_ascii_case(&username)
    {
        return (
            StatusCode::FORBIDDEN,
            Json(json_error(
                "you can't change your own status, permission level, or suspend yourself",
            )),
        )
            .into_response();
    }

    let actor_str = format!("web:{}", caller.username);

    if body.status.is_some() || body.permission_level.is_some() {
        match state
            .host
            .admin_update_user(&username, body.status, body.permission_level)
            .await
        {
            Ok(()) => {
                // Invalidate web sessions whenever status or permission level changes so
                // a banned or demoted user cannot continue using a cached web token.
                state.invalidate_sessions_for(&username);
                if let Some(s) = body.status {
                    let action = match s {
                        1 => "ban",
                        2 => "delete_user",
                        _ => "unban",
                    };
                    if let Err(e) = state
                        .host
                        .admin_write_audit(&actor_str, action, Some(username.as_str()), None)
                        .await
                    {
                        warn!("audit write failed: {e}");
                    }
                }
                if let Some(lvl) = body.permission_level {
                    let detail = format!("level -> {lvl}");
                    if let Err(e) = state
                        .host
                        .admin_write_audit(
                            &actor_str,
                            "set_permission",
                            Some(username.as_str()),
                            Some(&detail),
                        )
                        .await
                    {
                        warn!("audit write failed: {e}");
                    }
                }
            }
            Err(HostError::NotFound(_)) => {
                return (StatusCode::NOT_FOUND, Json(json_error("user not found"))).into_response();
            }
            Err(e) => return server_error(&e.to_string()),
        }
    }

    if let Some(ref pw) = body.password {
        match state.host.admin_set_password(&username, pw).await {
            Ok(()) => {
                if let Err(e) = state
                    .host
                    .admin_write_audit(&actor_str, "reset_password", Some(username.as_str()), None)
                    .await
                {
                    warn!("audit write failed: {e}");
                }
            }
            Err(HostError::NotFound(_)) => {
                return (StatusCode::NOT_FOUND, Json(json_error("user not found"))).into_response();
            }
            Err(e) => return server_error(&e.to_string()),
        }
    }

    if let Some(days) = body.suspend_days {
        match state.host.admin_suspend_user(&username, days).await {
            Ok(()) => {
                // Same rationale as the ban/unban path above: a cached web
                // token for the now-suspended user must not keep working.
                state.invalidate_sessions_for(&username);
                let detail = format!("{{\"days\":{days}}}");
                if let Err(e) = state
                    .host
                    .admin_write_audit(
                        &actor_str,
                        "timeout",
                        Some(username.as_str()),
                        Some(&detail),
                    )
                    .await
                {
                    warn!("audit write failed: {e}");
                }
            }
            Err(HostError::NotFound(_)) => {
                return (StatusCode::NOT_FOUND, Json(json_error("user not found"))).into_response();
            }
            Err(HostError::PreconditionFailed(msg)) => {
                return (StatusCode::BAD_REQUEST, Json(json_error(&msg))).into_response();
            }
            Err(e) => return server_error(&e.to_string()),
        }
    }

    Json(serde_json::json!({"ok": true})).into_response()
}

// ── Rooms ─────────────────────────────────────────────────────────────────────

async fn api_list_rooms(State(state): State<Arc<AppState>>) -> Response {
    match state.host.admin_list_rooms().await {
        Ok(r) => Json(r).into_response(),
        Err(e) => server_error(&e.to_string()),
    }
}

#[derive(Deserialize)]
struct CreateRoomBody {
    name: String,
    description: Option<String>,
}

async fn api_create_room(
    State(state): State<Arc<AppState>>,
    Extension(caller): Extension<CurrentUser>,
    Json(body): Json<CreateRoomBody>,
) -> Response {
    if caller.permission_level < 100 {
        return (
            StatusCode::FORBIDDEN,
            Json(json_error("sysop required to create rooms")),
        )
            .into_response();
    }
    let name = body.name.trim();
    if name.is_empty() || name.len() > 64 {
        return (
            StatusCode::BAD_REQUEST,
            Json(json_error("room name must be 1–64 characters")),
        )
            .into_response();
    }
    if body.description.as_deref().map(str::len).unwrap_or(0) > 512 {
        return (
            StatusCode::BAD_REQUEST,
            Json(json_error("description max 512 characters")),
        )
            .into_response();
    }
    match state
        .host
        .admin_create_room(name, body.description.as_deref())
        .await
    {
        Ok(room) => {
            let actor_str = format!("web:{}", caller.username);
            if let Err(e) = state
                .host
                .admin_write_audit(&actor_str, "create_room", Some(name), None)
                .await
            {
                warn!("audit write failed: {e}");
            }
            (StatusCode::CREATED, Json(room)).into_response()
        }
        Err(e) => server_error(&e.to_string()),
    }
}

#[derive(Deserialize)]
struct UpdateRoomBody {
    // Absent key → leave unchanged, null → clear, string → set. See
    // `deserialize_some` (issue #194's twin bug: a plain `Option<Value>`
    // here could not tell "absent" from "explicit null", so clearing a
    // room's description via the web UI silently no-opped).
    #[serde(default, deserialize_with = "deserialize_some")]
    description: Option<Option<String>>,
    read_only: Option<bool>,
    min_permission_level: Option<u8>,
    /// `"oldest_first"` or `"newest_first"`: how `N` orders unread messages
    /// in this room (#420). Absent = leave unchanged.
    read_order: Option<String>,
}

async fn api_update_room(
    State(state): State<Arc<AppState>>,
    Extension(caller): Extension<CurrentUser>,
    Path(id): Path<i64>,
    Json(body): Json<UpdateRoomBody>,
) -> Response {
    if caller.permission_level < 100 {
        return (
            StatusCode::FORBIDDEN,
            Json(json_error("sysop required to edit rooms")),
        )
            .into_response();
    }

    // Mail (2), Aides (3), and Sysop (4) have fixed permissions and read-only settings.
    if (2..=4).contains(&id) && (body.read_only.is_some() || body.min_permission_level.is_some()) {
        return (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json_error(
                "permission level and read-only are locked for this room",
            )),
        )
            .into_response();
    }

    // The Mail room is private and ignores the read order.
    if id == 2 && body.read_order.is_some() {
        return (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json_error("the Mail room has no read order")),
        )
            .into_response();
    }
    // Validate up front so a bad value cannot leave the other fields half-applied.
    if let Some(order) = body.read_order.as_deref() {
        if !matches!(order, "oldest_first" | "newest_first") {
            return (
                StatusCode::BAD_REQUEST,
                Json(json_error(
                    "read_order must be \"oldest_first\" or \"newest_first\"",
                )),
            )
                .into_response();
        }
    }

    // Every field this PATCH changes, for the audit detail (description text
    // is left out: it can be long, and the audit row only needs to say it
    // changed).
    let mut changed: Vec<String> = Vec::new();
    match &body.description {
        Some(Some(_)) => changed.push("description=set".to_owned()),
        Some(None) => changed.push("description=cleared".to_owned()),
        None => {}
    }
    if let Some(v) = body.read_only {
        changed.push(format!("read_only={v}"));
    }
    if let Some(v) = body.min_permission_level {
        changed.push(format!("min_permission_level={v}"));
    }
    if let Some(v) = body.read_order.as_deref() {
        changed.push(format!("read_order={v}"));
    }
    let other_fields = changed.len() - usize::from(body.read_order.is_some());

    let mut result = state
        .host
        .admin_update_room(
            id,
            body.description,
            body.read_only,
            body.min_permission_level,
        )
        .await;
    if let (Ok(_), Some(order)) = (&result, body.read_order.as_deref()) {
        result = match state.host.admin_set_room_read_order(id, order).await {
            Ok(room) => Ok(room),
            Err(e) if other_fields > 0 => {
                // The first write already landed; say so rather than report a
                // clean failure. No audit row: the PATCH did not complete.
                return server_error(&format!(
                    "the other room changes were saved, but setting the read order failed: {e}"
                ));
            }
            Err(e) => Err(e),
        };
    }
    match result {
        Ok(room) => {
            // Audited only once every write has succeeded.
            let actor_str = format!("web:{}", caller.username);
            let detail = (!changed.is_empty()).then(|| changed.join(", "));
            if let Err(e) = state
                .host
                .admin_write_audit(&actor_str, "edit_room", Some(&room.name), detail.as_deref())
                .await
            {
                warn!("audit write failed: {e}");
            }
            Json(room).into_response()
        }
        Err(HostError::NotFound(_)) => {
            (StatusCode::NOT_FOUND, Json(json_error("room not found"))).into_response()
        }
        Err(e) => server_error(&e.to_string()),
    }
}

async fn api_delete_room(
    State(state): State<Arc<AppState>>,
    Extension(caller): Extension<CurrentUser>,
    Path(id): Path<i64>,
) -> Response {
    if caller.permission_level < 100 {
        return (
            StatusCode::FORBIDDEN,
            Json(json_error("sysop required to delete rooms")),
        )
            .into_response();
    }
    match state.host.admin_delete_room(id).await {
        Ok(true) => {
            let actor_str = format!("web:{}", caller.username);
            if let Err(e) = state
                .host
                .admin_write_audit(&actor_str, "delete_room", Some(&format!("id={id}")), None)
                .await
            {
                warn!("audit write failed: {e}");
            }
            Json(serde_json::json!({"ok": true})).into_response()
        }
        Ok(false) => (
            StatusCode::NOT_FOUND,
            Json(json_error("room not found or protected")),
        )
            .into_response(),
        Err(e) => server_error(&e.to_string()),
    }
}

// ── Messages ──────────────────────────────────────────────────────────────────

#[derive(Deserialize)]
struct ListMessagesQuery {
    #[serde(default = "default_page_size")]
    limit: u32,
    after_id: Option<i64>,
}

async fn api_list_messages(
    State(state): State<Arc<AppState>>,
    Path(room_id): Path<i64>,
    Query(q): Query<ListMessagesQuery>,
) -> Response {
    // Room 2 is the Mail room — DMs are private and must never be exposed here.
    if room_id == 2 {
        return (
            StatusCode::FORBIDDEN,
            Json(json_error("mail room messages are private")),
        )
            .into_response();
    }
    match state
        .host
        .admin_list_messages(room_id, q.limit, q.after_id)
        .await
    {
        Ok(m) => Json(m).into_response(),
        Err(e) => server_error(&e.to_string()),
    }
}

#[derive(Deserialize)]
struct SearchMessagesQuery {
    sender: Option<String>,
    q: Option<String>,
    #[serde(default = "default_page_size")]
    limit: u32,
}

async fn api_search_messages(
    State(state): State<Arc<AppState>>,
    Query(params): Query<SearchMessagesQuery>,
) -> Response {
    match state
        .host
        .admin_search_messages(params.sender.as_deref(), params.q.as_deref(), params.limit)
        .await
    {
        Ok(m) => Json(m).into_response(),
        Err(e) => server_error(&e.to_string()),
    }
}

async fn api_delete_message(
    State(state): State<Arc<AppState>>,
    Extension(caller): Extension<CurrentUser>,
    Path(id): Path<i64>,
) -> Response {
    if caller.permission_level < 100 {
        return (StatusCode::FORBIDDEN, Json(json_error("sysop required"))).into_response();
    }
    match state.host.admin_delete_message(id).await {
        Ok(true) => {
            let actor_str = format!("web:{}", caller.username);
            if let Err(e) = state
                .host
                .admin_write_audit(&actor_str, "delete_message", Some(&format!("#{id}")), None)
                .await
            {
                warn!("audit write failed: {e}");
            }
            Json(serde_json::json!({"ok": true})).into_response()
        }
        Ok(false) => (StatusCode::NOT_FOUND, Json(json_error("message not found"))).into_response(),
        Err(e) => server_error(&e.to_string()),
    }
}

// ── Audit log ─────────────────────────────────────────────────────────────────

#[derive(Deserialize)]
struct AuditLogQuery {
    #[serde(default = "default_page_size")]
    limit: u32,
    #[serde(default)]
    offset: u32,
    action: Option<String>,
}

async fn api_audit_log(
    State(state): State<Arc<AppState>>,
    Query(q): Query<AuditLogQuery>,
) -> Response {
    match state
        .host
        .admin_audit_log(q.limit, q.offset, q.action.as_deref())
        .await
    {
        Ok(entries) => Json(entries).into_response(),
        Err(e) => server_error(&e.to_string()),
    }
}

// ── Audit log archives (#362) ─────────────────────────────────────────────────
//
// Sysop-only, all three: an archive is the full record of privileged actions
// for a month, so reading one out of the system and removing one are both
// held to the same bar as taking a database backup. Nothing here archives on
// request or clears the live log — archiving happens on a schedule in the host
// binary, and the live log has no endpoint that can empty it.

async fn api_list_audit_archives(
    State(state): State<Arc<AppState>>,
    Extension(caller): Extension<CurrentUser>,
) -> Response {
    if caller.permission_level < 100 {
        return (StatusCode::FORBIDDEN, Json(json_error("sysop required"))).into_response();
    }
    let Some(dir) = state.audit_archive_dir() else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json_error("audit archive directory not configured")),
        )
            .into_response();
    };
    match state.host.admin_list_audit_archives(&dir).await {
        Ok(list) => Json(list).into_response(),
        Err(e) => server_error(&e.to_string()),
    }
}

async fn api_download_audit_archive(
    State(state): State<Arc<AppState>>,
    Extension(caller): Extension<CurrentUser>,
    Path(filename): Path<String>,
) -> Response {
    if caller.permission_level < 100 {
        return (StatusCode::FORBIDDEN, Json(json_error("sysop required"))).into_response();
    }
    // The archive directory can be shared with database backups and the
    // restore's working files; this serves only this feature's own archives.
    if !bbs_core::audit_archive::is_audit_archive(&filename) {
        return (
            StatusCode::BAD_REQUEST,
            Json(json_error("not an audit log archive")),
        )
            .into_response();
    }
    let Some(dir) = state.audit_archive_dir() else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json_error("audit archive directory not configured")),
        )
            .into_response();
    };
    let path = std::path::Path::new(&dir).join(&filename);
    // An archive is a regular file the BBS wrote. Anything else wearing the
    // name — a link pointing out of the directory in particular — is not
    // served, matching the O_NOFOLLOW the archive writer opens with.
    match tokio::fs::symlink_metadata(&path).await {
        Ok(meta) if meta.is_file() => {}
        Ok(_) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json_error("not an audit log archive")),
            )
                .into_response()
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return (StatusCode::NOT_FOUND, Json(json_error("archive not found"))).into_response()
        }
        Err(e) => return server_error(&e.to_string()),
    }
    match tokio::fs::read(&path).await {
        Ok(bytes) => (
            StatusCode::OK,
            [
                (header::CONTENT_TYPE, "application/zip".to_owned()),
                (
                    header::CONTENT_DISPOSITION,
                    format!("attachment; filename=\"{filename}\""),
                ),
            ],
            bytes,
        )
            .into_response(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            (StatusCode::NOT_FOUND, Json(json_error("archive not found"))).into_response()
        }
        Err(e) => server_error(&e.to_string()),
    }
}

async fn api_delete_audit_archive(
    State(state): State<Arc<AppState>>,
    Extension(caller): Extension<CurrentUser>,
    Path(filename): Path<String>,
) -> Response {
    if caller.permission_level < 100 {
        return (StatusCode::FORBIDDEN, Json(json_error("sysop required"))).into_response();
    }
    if !bbs_core::audit_archive::is_audit_archive(&filename) {
        return (
            StatusCode::BAD_REQUEST,
            Json(json_error("not an audit log archive")),
        )
            .into_response();
    }
    let Some(dir) = state.audit_archive_dir() else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json_error("audit archive directory not configured")),
        )
            .into_response();
    };
    match state.host.admin_delete_audit_archive(&dir, &filename).await {
        Ok(()) => {
            // Deleting a month of audit history is itself worth recording.
            let actor = format!("web:{}", caller.username);
            if let Err(e) = state
                .host
                .admin_write_audit(&actor, "delete_audit_archive", Some(&filename), None)
                .await
            {
                tracing::warn!("could not audit the audit-archive deletion: {e}");
            }
            StatusCode::NO_CONTENT.into_response()
        }
        Err(HostError::NotFound(_)) => {
            (StatusCode::NOT_FOUND, Json(json_error("archive not found"))).into_response()
        }
        Err(e) => server_error(&e.to_string()),
    }
}

// ── Stats ─────────────────────────────────────────────────────────────────────

async fn api_stats(State(state): State<Arc<AppState>>) -> Response {
    match state.host.admin_stats().await {
        Ok(s) => Json(s).into_response(),
        Err(e) => server_error(&e.to_string()),
    }
}

async fn api_reports(State(state): State<Arc<AppState>>) -> Response {
    match state.host.admin_reports().await {
        Ok(r) => Json(r).into_response(),
        Err(e) => server_error(&e.to_string()),
    }
}

// ── Error report ─────────────────────────────────────────────────────────────

async fn api_errors(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    let store_guard = state.error_store.lock().expect("error_store poisoned");
    let entries = match store_guard.as_ref() {
        Some(store) => store
            .lock()
            .expect("error_store inner poisoned")
            .list_sorted(),
        None => vec![],
    };
    Json(entries)
}

async fn api_sse_errors(
    State(state): State<Arc<AppState>>,
    Extension(token): Extension<SessionToken>,
) -> Sse<impl tokio_stream::Stream<Item = Result<Event, Infallible>>> {
    let rx_opt = state
        .error_tx
        .lock()
        .expect("error_tx poisoned")
        .as_ref()
        .map(|tx| tx.subscribe());

    let stream: Box<dyn tokio_stream::Stream<Item = Result<Event, Infallible>> + Send + Unpin> =
        match rx_opt {
            Some(rx) => Box::new(BroadcastStream::new(rx).filter_map(|res| {
                match res {
                    Ok(entry) => serde_json::to_string(&entry)
                        .ok()
                        .map(|json| Ok(Event::default().event("error_alert").data(json))),
                    Err(_) => None,
                }
            })),
            None => Box::new(tokio_stream::empty()),
        };

    Sse::new(end_when_revoked(state, token, stream))
        .keep_alive(axum::response::sse::KeepAlive::default())
}

async fn api_sse_rss_alert(
    State(state): State<Arc<AppState>>,
    Extension(token): Extension<SessionToken>,
) -> Sse<impl tokio_stream::Stream<Item = Result<Event, Infallible>>> {
    let rx_opt = state
        .rss_alert_tx
        .lock()
        .expect("rss_alert_tx poisoned")
        .as_ref()
        .map(|tx| tx.subscribe());

    let stream: Box<dyn tokio_stream::Stream<Item = Result<Event, Infallible>> + Send + Unpin> =
        match rx_opt {
            Some(rx) => Box::new(BroadcastStream::new(rx).filter_map(|res| {
                match res {
                    Ok(alert) => serde_json::to_string(&alert)
                        .ok()
                        .map(|json| Ok(Event::default().event("rss_alert").data(json))),
                    Err(_) => None,
                }
            })),
            None => Box::new(tokio_stream::empty()),
        };

    Sse::new(end_when_revoked(state, token, stream))
        .keep_alive(axum::response::sse::KeepAlive::default())
}

// ── System metrics ───────────────────────────────────────────────────────────

async fn api_metrics() -> Response {
    match tokio::task::spawn_blocking(metrics::collect).await {
        Ok(snapshot) => Json(snapshot).into_response(),
        Err(e) => server_error(&format!("metrics collection panicked: {e}")),
    }
}

// ── Settings ──────────────────────────────────────────────────────────────────

#[derive(Serialize)]
struct SettingsResponse {
    backup_dir: Option<String>,
    audit_archive_dir: Option<String>,
}

async fn api_settings(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    Json(SettingsResponse {
        backup_dir: state.backup_dir(),
        audit_archive_dir: state.audit_archive_dir(),
    })
}

// ── Config read / write ───────────────────────────────────────────────────────

/// One entry in the `presets` list returned by `GET /api/v1/radio-config`.
#[derive(Debug, Clone, Serialize)]
struct RadioPresetDetail {
    name: &'static str,
    frequency_hz: u64,
    bandwidth_hz: u32,
    spreading_factor: u8,
    coding_rate: u8,
    tx_power_dbm: i32,
}

/// Response body for `GET /api/v1/radio-config`.
#[derive(Debug, Serialize)]
struct RadioConfigResponse {
    preset: Option<String>,
    frequency_hz: Option<u64>,
    bandwidth_hz: Option<u32>,
    spreading_factor: Option<u8>,
    coding_rate: Option<u8>,
    tx_power_dbm: Option<i32>,
    /// MeshCore connection type: `"serial"`, `"tcp"`, or `"hat"`.
    connection_type: Option<String>,
    /// Serial port path (only set when `connection_type` is `"serial"`).
    serial_port: Option<String>,
    /// Routing path-hash width in bytes (`2` or `3`). Lives at `[plugins.mesh]`,
    /// not `[plugins.mesh.radio]` — it's a companion-protocol setting, not a
    /// physical radio parameter, but it belongs on the same settings panel.
    /// `None` means "not set in file" (the transport still applies its own
    /// default of 3).
    path_bytes: Option<u8>,
    /// MeshCore region the BBS's adverts (and other floods) are scoped to, at
    /// `[plugins.mesh].advert_scope`. `None` when unset.
    advert_scope: Option<String>,
    /// Full preset details for populating the UI dropdown and auto-filling fields.
    presets: Vec<RadioPresetDetail>,
}

/// Patch body for `PATCH /api/v1/radio-config`.
/// Absent key → leave unchanged, `null` → clear, a value → set. See
/// `deserialize_some` (same issue #194 bug: a plain `Option<Value>` here
/// could not tell "absent" from "explicit null", so clearing any of these
/// fields via the web UI silently no-opped).
#[derive(Debug, Deserialize)]
struct RadioConfigPatch {
    /// Named preset. `null` clears it; a string sets it.
    #[serde(default, deserialize_with = "deserialize_some")]
    preset: Option<Option<String>>,
    /// Carrier frequency in Hz. `null` clears it.
    #[serde(default, deserialize_with = "deserialize_some")]
    frequency_hz: Option<Option<u64>>,
    /// Channel bandwidth in Hz. `null` clears it.
    #[serde(default, deserialize_with = "deserialize_some")]
    bandwidth_hz: Option<Option<u64>>,
    /// LoRa spreading factor (7–12). `null` clears it.
    #[serde(default, deserialize_with = "deserialize_some")]
    spreading_factor: Option<Option<u64>>,
    /// Coding rate denominator (5–8). `null` clears it.
    #[serde(default, deserialize_with = "deserialize_some")]
    coding_rate: Option<Option<u64>>,
    /// TX power in dBm. `null` clears it.
    #[serde(default, deserialize_with = "deserialize_some")]
    tx_power_dbm: Option<Option<i64>>,
    /// Routing path-hash width in bytes: `2` or `3`. `null` clears it (falls
    /// back to the transport's default of 3).
    #[serde(default, deserialize_with = "deserialize_some")]
    path_bytes: Option<Option<i64>>,
    /// MeshCore region name (`usa` or `#usa`). `null` or an empty string clears
    /// it; an invalid name is a 400.
    #[serde(default, deserialize_with = "deserialize_some")]
    advert_scope: Option<Option<String>>,
}

/// Editable subset of the BBS configuration, returned by GET /api/v1/config.
///
/// Only fields that are safe to change via the web UI are included.
/// All fields are `Option` so the frontend can distinguish "not set in file"
/// from "explicitly set to the default value".
#[derive(Debug, Default, Serialize, Deserialize)]
struct ConfigResponse {
    config_file: Option<String>,
    /// Whether the config file is writable by this process.
    writable: bool,
    /// Server's system timezone (best-effort; TZ env → /etc/timezone → UTC).
    server_timezone: String,
    bbs_name: Option<String>,
    /// True when `bbs_name` contains Unicode display-spoofing codepoints
    /// (supply-drop-bbs-wrh / #293) — `validate_mesh_node_name` accepts
    /// them (see its doc comment), but `truncate_mesh_node_name` silently
    /// strips them before the name is actually broadcast over the mesh, so
    /// the stored value and the broadcast value have diverged. Lets the
    /// settings UI warn the sysop instead of leaving that gap invisible.
    bbs_name_has_hidden_codepoints: bool,
    bbs_starting_room: Option<String>,
    bbs_welcome_msg: Option<String>,
    bbs_timezone: Option<String>,
    location_latitude: Option<f64>,
    location_longitude: Option<f64>,
    location_share_in_advert: Option<bool>,
    backup_enabled: Option<bool>,
    backup_interval_hours: Option<u32>,
    backup_keep_daily: Option<u32>,
    backup_keep_weekly: Option<u32>,
    security_session_web_secs: Option<u64>,
    security_session_mesh_secs: Option<u64>,
    security_login_rate_per_min: Option<u32>,
    security_command_rate_per_min: Option<u32>,
    logging_level: Option<String>,
}

/// Fields accepted by PATCH /api/v1/config.
/// `None` means "leave this field unchanged".
#[derive(Debug, Deserialize)]
struct ConfigPatch {
    bbs_name: Option<String>,
    bbs_starting_room: Option<String>,
    bbs_welcome_msg: Option<String>,
    bbs_timezone: Option<String>,
    // Absent key → leave unchanged, `null` → clear, a number → set. See
    // `deserialize_some` (same issue #194 bug: a plain `Option<Value>` here
    // could not tell "absent" from "explicit null", so unchecking "use my
    // location" in the web UI silently no-opped).
    #[serde(default, deserialize_with = "deserialize_some")]
    location_latitude: Option<Option<f64>>,
    #[serde(default, deserialize_with = "deserialize_some")]
    location_longitude: Option<Option<f64>>,
    location_share_in_advert: Option<bool>,
    backup_enabled: Option<bool>,
    backup_interval_hours: Option<u32>,
    backup_keep_daily: Option<u32>,
    backup_keep_weekly: Option<u32>,
    security_session_web_secs: Option<u64>,
    security_session_mesh_secs: Option<u64>,
    security_login_rate_per_min: Option<u32>,
    security_command_rate_per_min: Option<u32>,
    logging_level: Option<String>,
}

async fn api_health(State(state): State<Arc<AppState>>) -> Response {
    Json(serde_json::json!({ "status": "ok", "boot_id": state.boot_id })).into_response()
}

async fn api_restart(
    State(state): State<Arc<AppState>>,
    Extension(user): Extension<CurrentUser>,
) -> Response {
    if user.permission_level < 100 {
        return (StatusCode::FORBIDDEN, Json(json_error("sysop required"))).into_response();
    }

    if std::env::var("INVOCATION_ID").is_err() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json_error(
                "not running under systemd — restart manually: sudo systemctl restart supply-drop-bbs",
            )),
        )
            .into_response();
    }

    let _ = state
        .host
        .admin_write_audit(
            &format!("web:{}", user.username),
            "service_restart",
            None,
            None,
        )
        .await;

    // Exit the process and let systemd's `Restart=` policy start a fresh
    // instance (picking up the new binary/config). We deliberately do NOT shell
    // out to `sudo systemctl restart`: the unit runs as a non-root user with
    // `NoNewPrivileges=true`, so `sudo` cannot escalate ("no new privileges flag
    // is set") and the restart silently fails. Exiting works without any
    // privileges. A non-zero code triggers `Restart=on-failure`; `Restart=always`
    // restarts on any exit. The short delay lets the 202 response flush first.
    tracing::warn!("web admin: service restart requested — exiting for systemd to restart");
    tokio::spawn(async {
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        std::process::exit(1);
    });

    (
        StatusCode::ACCEPTED,
        Json(serde_json::json!({ "message": "restart initiated" })),
    )
        .into_response()
}

fn system_timezone() -> String {
    if let Ok(tz) = std::env::var("TZ") {
        if !tz.is_empty() {
            return tz;
        }
    }
    if let Ok(content) = std::fs::read_to_string("/etc/timezone") {
        let tz = content.trim().to_owned();
        if !tz.is_empty() {
            return tz;
        }
    }
    "UTC".to_owned()
}

/// Preset names mirrored from `src/mesh_presets.rs`.
/// Duplicated here because `bbs-web` does not depend on the main binary.
/// Full preset data mirrored from `src/mesh_presets.rs`.
/// Duplicated here because `bbs-web` does not depend on the main binary.
const RADIO_PRESETS: &[RadioPresetDetail] = &[
    RadioPresetDetail {
        name: "Australia",
        frequency_hz: 915_800_000,
        bandwidth_hz: 250_000,
        spreading_factor: 10,
        coding_rate: 5,
        tx_power_dbm: 20,
    },
    RadioPresetDetail {
        name: "Australia (Narrow)",
        frequency_hz: 916_575_000,
        bandwidth_hz: 62_500,
        spreading_factor: 7,
        coding_rate: 5,
        tx_power_dbm: 20,
    },
    RadioPresetDetail {
        name: "Australia SA, WA, QLD",
        frequency_hz: 923_125_000,
        bandwidth_hz: 62_500,
        spreading_factor: 8,
        coding_rate: 5,
        tx_power_dbm: 20,
    },
    RadioPresetDetail {
        name: "Czech Republic",
        frequency_hz: 869_432_000,
        bandwidth_hz: 62_500,
        spreading_factor: 7,
        coding_rate: 5,
        tx_power_dbm: 14,
    },
    RadioPresetDetail {
        name: "EU 433MHz",
        frequency_hz: 433_650_000,
        bandwidth_hz: 250_000,
        spreading_factor: 11,
        coding_rate: 5,
        tx_power_dbm: 20,
    },
    RadioPresetDetail {
        name: "EU/UK (Long Range)",
        frequency_hz: 869_525_000,
        bandwidth_hz: 250_000,
        spreading_factor: 11,
        coding_rate: 5,
        tx_power_dbm: 14,
    },
    RadioPresetDetail {
        name: "EU/UK (Medium Range)",
        frequency_hz: 869_525_000,
        bandwidth_hz: 250_000,
        spreading_factor: 10,
        coding_rate: 5,
        tx_power_dbm: 14,
    },
    RadioPresetDetail {
        name: "EU/UK (Narrow)",
        frequency_hz: 869_618_000,
        bandwidth_hz: 62_500,
        spreading_factor: 8,
        coding_rate: 5,
        tx_power_dbm: 14,
    },
    RadioPresetDetail {
        name: "New Zealand",
        frequency_hz: 917_375_000,
        bandwidth_hz: 250_000,
        spreading_factor: 11,
        coding_rate: 5,
        tx_power_dbm: 20,
    },
    RadioPresetDetail {
        name: "New Zealand (Narrow)",
        frequency_hz: 917_375_000,
        bandwidth_hz: 62_500,
        spreading_factor: 7,
        coding_rate: 5,
        tx_power_dbm: 20,
    },
    RadioPresetDetail {
        name: "Portugal 433",
        frequency_hz: 433_375_000,
        bandwidth_hz: 62_500,
        spreading_factor: 9,
        coding_rate: 5,
        tx_power_dbm: 20,
    },
    RadioPresetDetail {
        name: "Portugal 869",
        frequency_hz: 869_618_000,
        bandwidth_hz: 62_500,
        spreading_factor: 7,
        coding_rate: 5,
        tx_power_dbm: 14,
    },
    RadioPresetDetail {
        name: "Switzerland",
        frequency_hz: 869_618_000,
        bandwidth_hz: 62_500,
        spreading_factor: 8,
        coding_rate: 5,
        tx_power_dbm: 14,
    },
    RadioPresetDetail {
        name: "USA Arizona",
        frequency_hz: 908_205_000,
        bandwidth_hz: 62_500,
        spreading_factor: 10,
        coding_rate: 5,
        tx_power_dbm: 20,
    },
    RadioPresetDetail {
        name: "USA/Canada",
        frequency_hz: 910_525_000,
        bandwidth_hz: 62_500,
        spreading_factor: 7,
        coding_rate: 5,
        tx_power_dbm: 20,
    },
    RadioPresetDetail {
        name: "Vietnam",
        frequency_hz: 920_250_000,
        bandwidth_hz: 250_000,
        spreading_factor: 11,
        coding_rate: 5,
        tx_power_dbm: 20,
    },
    RadioPresetDetail {
        name: "Off-Grid 433",
        frequency_hz: 433_000_000,
        bandwidth_hz: 250_000,
        spreading_factor: 11,
        coding_rate: 8,
        tx_power_dbm: 20,
    },
    RadioPresetDetail {
        name: "Off-Grid 869",
        frequency_hz: 869_000_000,
        bandwidth_hz: 250_000,
        spreading_factor: 11,
        coding_rate: 8,
        tx_power_dbm: 14,
    },
    RadioPresetDetail {
        name: "Off-Grid 918",
        frequency_hz: 918_000_000,
        bandwidth_hz: 250_000,
        spreading_factor: 11,
        coding_rate: 8,
        tx_power_dbm: 20,
    },
];

fn read_config_toml(path: &str) -> Result<toml::Value, String> {
    let raw =
        std::fs::read_to_string(path).map_err(|e| format!("could not read config file: {e}"))?;
    raw.parse::<toml::Value>()
        .map_err(|e| format!("could not parse config file: {e}"))
}

fn toml_str_field(val: &toml::Value, section: &str, key: &str) -> Option<String> {
    val.get(section)?.get(key)?.as_str().map(str::to_owned)
}

fn toml_bool_field(val: &toml::Value, section: &str, key: &str) -> Option<bool> {
    val.get(section)?.get(key)?.as_bool()
}

fn toml_u32_field(val: &toml::Value, section: &str, key: &str) -> Option<u32> {
    val.get(section)?.get(key)?.as_integer().map(|i| i as u32)
}

fn toml_u64_field(val: &toml::Value, section: &str, key: &str) -> Option<u64> {
    val.get(section)?.get(key)?.as_integer().map(|i| i as u64)
}

fn toml_f64_field(val: &toml::Value, section: &str, key: &str) -> Option<f64> {
    val.get(section)?.get(key)?.as_float()
}

fn toml_radio_str(val: &toml::Value, key: &str) -> Option<String> {
    val.get("plugins")?
        .get("mesh")?
        .get("radio")?
        .get(key)?
        .as_str()
        .map(str::to_owned)
}

fn toml_radio_u64(val: &toml::Value, key: &str) -> Option<u64> {
    val.get("plugins")?
        .get("mesh")?
        .get("radio")?
        .get(key)?
        .as_integer()
        .map(|i| i as u64)
}

fn toml_radio_u32(val: &toml::Value, key: &str) -> Option<u32> {
    val.get("plugins")?
        .get("mesh")?
        .get("radio")?
        .get(key)?
        .as_integer()
        .map(|i| i as u32)
}

fn toml_radio_i32(val: &toml::Value, key: &str) -> Option<i32> {
    val.get("plugins")?
        .get("mesh")?
        .get("radio")?
        .get(key)?
        .as_integer()
        .map(|i| i as i32)
}

/// Set a scalar key in `[plugins.mesh.radio]`, creating the table path as
/// needed. Returns `Err` (never panics — supply-drop-bbs-bn3 / #276) if any
/// segment of that path already exists in `config.toml` but isn't a table.
fn doc_set_radio_field(
    doc: &mut toml_edit::DocumentMut,
    key: &str,
    val: toml_edit::Value,
) -> Result<(), String> {
    let plugins = bbs_core::toml_util::ensure_table(doc, "plugins")?;
    let mesh = bbs_core::toml_util::ensure_subtable(plugins, "mesh")?;
    let radio = bbs_core::toml_util::ensure_subtable(mesh, "radio")?;
    radio.insert(key, toml_edit::Item::Value(val));
    Ok(())
}

/// Remove a key from `[plugins.mesh.radio]` if the table path exists.
fn doc_remove_radio_field(doc: &mut toml_edit::DocumentMut, key: &str) {
    if let Some(plugins) = doc.get_mut("plugins") {
        if let Some(mesh) = plugins.as_table_mut().and_then(|t| t.get_mut("mesh")) {
            if let Some(radio) = mesh.as_table_mut().and_then(|t| t.get_mut("radio")) {
                if let Some(t) = radio.as_table_mut() {
                    t.remove(key);
                }
            }
        }
    }
}

/// Set a scalar key directly in `[plugins.mesh]` (one level up from
/// [`doc_set_radio_field`], which nests under `.radio`), creating the table
/// path as needed. Returns `Err` (never panics — supply-drop-bbs-bn3 /
/// #276) if any segment of that path already exists but isn't a table.
fn doc_set_mesh_field(
    doc: &mut toml_edit::DocumentMut,
    key: &str,
    val: toml_edit::Value,
) -> Result<(), String> {
    let plugins = bbs_core::toml_util::ensure_table(doc, "plugins")?;
    // A table that only exists to hold `[plugins.mesh]` needs no header of its own.
    if plugins.is_empty() {
        plugins.set_implicit(true);
    }
    let mesh = bbs_core::toml_util::ensure_subtable(plugins, "mesh")?;
    mesh.insert(key, toml_edit::Item::Value(val));
    Ok(())
}

/// Remove a key from `[plugins.mesh]` if the table path exists.
fn doc_remove_mesh_field(doc: &mut toml_edit::DocumentMut, key: &str) {
    if let Some(plugins) = doc.get_mut("plugins") {
        if let Some(mesh) = plugins.as_table_mut().and_then(|t| t.get_mut("mesh")) {
            if let Some(t) = mesh.as_table_mut() {
                t.remove(key);
            }
        }
    }
}

/// Remove a key from a section in a [`toml_edit::DocumentMut`], if it exists.
fn doc_remove_key(doc: &mut toml_edit::DocumentMut, section: &str, key: &str) {
    if let Some(item) = doc.get_mut(section) {
        if let Some(t) = item.as_table_mut() {
            t.remove(key);
        }
    }
}

/// The effective `[bbs].name` and GPS-location-sharing state a [`ConfigPatch`]
/// would produce once applied to `doc`, for validating the combination
/// against [`bbs_core::mesh_name`]'s byte budget *before* writing anything.
///
/// Each of `bbs_name`, `location_share_in_advert`, `location_latitude` and
/// `location_longitude` falls back independently to whatever `doc` already
/// has on disk when the patch doesn't touch it — so a patch that only
/// flips `share_in_advert`, or only changes the name, still gets validated
/// against the *resulting* combined state, not just the field it touches.
///
/// Uses `.get()` chains, not `doc["section"]["key"]` bracket indexing —
/// `toml_edit::DocumentMut`'s `Index` impl *panics* on a missing key
/// (`.expect("index not found")`), and an empty/partial config.toml missing
/// `[bbs]` or `[location]` entirely is a first-class supported shape
/// (`config::load()`'s own doc comment: "an empty config file ... is valid").
/// A request as simple as an empty-body `PATCH {}` against such a file would
/// panic the handler outright — and under the `release-min` build profile
/// (`panic = "abort"`, used for shipped release-tag builds), that takes down
/// the whole process for every connected user, not just the one request.
fn effective_advert_name_sharing(
    patch: &ConfigPatch,
    doc: &toml_edit::DocumentMut,
) -> (String, bool) {
    let doc_location = doc.get("location");
    let effective_name = patch
        .bbs_name
        .clone()
        .or_else(|| {
            doc.get("bbs")
                .and_then(|t| t.get("name"))
                .and_then(|v| v.as_str())
                .map(str::to_owned)
        })
        // Matches config::default_bbs_name() — must be a real fallback name,
        // not "", which validate_mesh_node_name rejects as Empty and would
        // permanently block every future PATCH (even an unrelated one) on a
        // config missing [bbs].name.
        .unwrap_or_else(|| "Supply Drop BBS".to_owned());
    let effective_sharing = patch.location_share_in_advert.unwrap_or_else(|| {
        doc_location
            .and_then(|t| t.get("share_in_advert"))
            .and_then(|v| v.as_bool())
            .unwrap_or(true)
    });
    let effective_lat = match patch.location_latitude {
        Some(v) => v,
        None => doc_location
            .and_then(|t| t.get("latitude"))
            .and_then(|v| v.as_float()),
    };
    let effective_lon = match patch.location_longitude {
        Some(v) => v,
        None => doc_location
            .and_then(|t| t.get("longitude"))
            .and_then(|v| v.as_float()),
    };
    let sharing_location = effective_sharing && effective_lat.is_some() && effective_lon.is_some();
    (effective_name, sharing_location)
}

/// Read a bool from `[plugins.<plugin>].<key>`.
fn toml_plugin_bool(val: &toml::Value, plugin: &str, key: &str) -> Option<bool> {
    val.get("plugins")?.get(plugin)?.get(key)?.as_bool()
}

/// Read a string from `[plugins.<plugin>].<key>`.
fn toml_plugin_str(val: &toml::Value, plugin: &str, key: &str) -> Option<String> {
    val.get("plugins")?
        .get(plugin)?
        .get(key)?
        .as_str()
        .map(str::to_owned)
}

/// Read `[plugins.<plugin>].<key>` as text whether it is written as a string, an
/// integer or a boolean. The config loader accepts a region named `2024` written
/// as a bare number, so a reader that only takes strings would show it as unset
/// and a save would then delete it.
fn toml_plugin_text(val: &toml::Value, plugin: &str, key: &str) -> Option<String> {
    match val.get("plugins")?.get(plugin)?.get(key)? {
        toml::Value::String(s) => Some(s.clone()),
        toml::Value::Integer(i) => Some(i.to_string()),
        toml::Value::Boolean(b) => Some(b.to_string()),
        _ => None,
    }
}

/// Read a small integer from `[plugins.<plugin>].<key>`.
fn toml_plugin_u8(val: &toml::Value, plugin: &str, key: &str) -> Option<u8> {
    val.get("plugins")?
        .get(plugin)?
        .get(key)?
        .as_integer()
        .map(|i| i as u8)
}

async fn api_get_config(
    State(state): State<Arc<AppState>>,
    Extension(user): Extension<CurrentUser>,
) -> Response {
    if user.permission_level < 100 {
        return (StatusCode::FORBIDDEN, Json(json_error("sysop required"))).into_response();
    }

    let path = match &state.config.config_path {
        Some(p) if !p.is_empty() => p.clone(),
        _ => {
            return (
                StatusCode::NOT_FOUND,
                Json(json_error(
                    "config_path not set in [plugins.web] — cannot read config",
                )),
            )
                .into_response()
        }
    };

    let val = match read_config_toml(&path) {
        Ok(v) => v,
        Err(e) => return (StatusCode::INTERNAL_SERVER_ERROR, Json(json_error(&e))).into_response(),
    };

    let writable = std::fs::OpenOptions::new().write(true).open(&path).is_ok();

    let bbs_name = toml_str_field(&val, "bbs", "name");
    let bbs_name_has_hidden_codepoints = bbs_name
        .as_deref()
        .is_some_and(|n| bbs_core::mesh_name::strip_display_spoofing_codepoints(n) != n);

    let resp = ConfigResponse {
        config_file: Some(path),
        writable,
        server_timezone: system_timezone(),
        bbs_name,
        bbs_name_has_hidden_codepoints,
        bbs_starting_room: toml_str_field(&val, "bbs", "starting_room"),
        bbs_welcome_msg: toml_str_field(&val, "bbs", "welcome_msg"),
        bbs_timezone: toml_str_field(&val, "bbs", "timezone"),
        location_latitude: toml_f64_field(&val, "location", "latitude"),
        location_longitude: toml_f64_field(&val, "location", "longitude"),
        location_share_in_advert: toml_bool_field(&val, "location", "share_in_advert"),
        backup_enabled: toml_bool_field(&val, "backup", "enabled"),
        backup_interval_hours: toml_u32_field(&val, "backup", "interval_hours"),
        backup_keep_daily: toml_u32_field(&val, "backup", "keep_daily"),
        backup_keep_weekly: toml_u32_field(&val, "backup", "keep_weekly"),
        security_session_web_secs: toml_u64_field(&val, "security", "session_lifetime_web_secs"),
        security_session_mesh_secs: toml_u64_field(&val, "security", "session_lifetime_mesh_secs"),
        security_login_rate_per_min: toml_u32_field(&val, "security", "login_rate_per_min"),
        security_command_rate_per_min: toml_u32_field(&val, "security", "command_rate_per_min"),
        logging_level: toml_str_field(&val, "logging", "level"),
    };

    Json(resp).into_response()
}

async fn api_patch_config(
    State(state): State<Arc<AppState>>,
    Extension(user): Extension<CurrentUser>,
    Json(patch): Json<ConfigPatch>,
) -> Response {
    if user.permission_level < 100 {
        return (StatusCode::FORBIDDEN, Json(json_error("sysop required"))).into_response();
    }

    let path = match &state.config.config_path {
        Some(p) if !p.is_empty() => p.clone(),
        _ => {
            return (
                StatusCode::NOT_FOUND,
                Json(json_error(
                    "config_path not set in [plugins.web] — cannot write config",
                )),
            )
                .into_response()
        }
    };

    // Everything from read through write is one locked critical section —
    // including validation. Validating against a `doc` read outside the
    // lock (the original bug this closes, supply-drop-bbs / #227) lets a
    // concurrent writer invalidate what was just checked before this
    // request's own write lands, e.g. defeating the mesh-name byte-budget
    // cross-check below by racing a location/name change in between.
    //
    // The in-memory side effects (log-level reload, `Host` location state)
    // below are applied INSIDE this same locked section too, right after
    // the file write succeeds — not after the lock is released
    // (supply-drop-bbs-zea / #278). Two concurrent PATCH requests each
    // holding the lock only for their own turn still apply their side
    // effects in the same order their file writes committed in; applying
    // them after release let a slower request's stale side effects land
    // after a faster, later request's ones, leaving in-memory state
    // permanently diverged from what was actually on disk. Both side
    // effects are synchronous (no `.await`), so this doesn't block a tokio
    // worker any more than the file write itself already does on this
    // blocking-pool thread.
    let path_for_lock = std::path::PathBuf::from(&path);
    let state_for_lock = Arc::clone(&state);
    let write_result: std::io::Result<()> =
        bbs_core::config_lock::with_config_lock(&path_for_lock, move || {
            let raw = std::fs::read_to_string(&path)
                .map_err(|e| std::io::Error::other(format!("could not read config file: {e}")))?;
            let mut doc = raw
                .parse::<toml_edit::DocumentMut>()
                .map_err(|e| std::io::Error::other(format!("could not parse config file: {e}")))?;

            // Validate logging level before mutating anything.
            if let Some(ref level) = patch.logging_level {
                match level.to_ascii_uppercase().as_str() {
                    "TRACE" | "DEBUG" | "INFO" | "WARN" | "ERROR" => {}
                    _ => {
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::InvalidInput,
                            "logging_level must be one of TRACE, DEBUG, INFO, WARN, ERROR",
                        ));
                    }
                }
            }

            // Validate bbs.name before mutating anything. It doubles as the
            // MeshCore advert node name, which the firmware caps at 31 bytes
            // — 23 if the advert also shares a GPS location (see
            // bbs_core::mesh_name). Check the *effective* name and
            // location-sharing state this patch would produce — whichever of
            // the two this request doesn't touch falls back to what's
            // already on disk — so changing either the name or the sharing
            // toggle alone still catches a combination that would silently
            // stop advertising.
            let (effective_name, sharing_location) = effective_advert_name_sharing(&patch, &doc);
            if let Err(e) =
                bbs_core::mesh_name::validate_mesh_node_name(&effective_name, sharing_location)
            {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    e.to_string(),
                ));
            }

            // Apply patches — only touch keys explicitly present in the request.
            if let Some(v) = patch.bbs_name {
                // ensure_table/ensure_subtable return Err instead of
                // panicking when a section exists but isn't a table
                // (supply-drop-bbs-bn3 / #276) — mapped to InvalidInput so
                // it comes back as a 400 like the other validation errors
                // in this closure, instead of a 500 or (under release-min)
                // a process abort.
                bbs_core::toml_util::ensure_table(&mut doc, "bbs")
                    .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e))?
                    .insert("name", toml_edit::value(v));
            }
            if let Some(v) = patch.bbs_starting_room {
                bbs_core::toml_util::ensure_table(&mut doc, "bbs")
                    .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e))?
                    .insert("starting_room", toml_edit::value(v));
            }
            if let Some(v) = patch.bbs_welcome_msg {
                bbs_core::toml_util::ensure_table(&mut doc, "bbs")
                    .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e))?
                    .insert("welcome_msg", toml_edit::value(v));
            }
            if let Some(v) = patch.bbs_timezone {
                bbs_core::toml_util::ensure_table(&mut doc, "bbs")
                    .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e))?
                    .insert("timezone", toml_edit::value(v));
            }
            // Latitude/longitude: absent → leave unchanged, `null` → remove
            // the key, a number → set it.
            let location_touched =
                patch.location_latitude.is_some() || patch.location_longitude.is_some();
            if let Some(v) = patch.location_latitude {
                match v {
                    None => doc_remove_key(&mut doc, "location", "latitude"),
                    Some(f) => {
                        bbs_core::toml_util::ensure_table(&mut doc, "location")
                            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e))?
                            .insert("latitude", toml_edit::value(f));
                    }
                }
            }
            if let Some(v) = patch.location_longitude {
                match v {
                    None => doc_remove_key(&mut doc, "location", "longitude"),
                    Some(f) => {
                        bbs_core::toml_util::ensure_table(&mut doc, "location")
                            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e))?
                            .insert("longitude", toml_edit::value(f));
                    }
                }
            }
            let share_in_advert_touched = patch.location_share_in_advert.is_some();
            if let Some(v) = patch.location_share_in_advert {
                bbs_core::toml_util::ensure_table(&mut doc, "location")
                    .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e))?
                    .insert("share_in_advert", toml_edit::value(v));
            }
            if let Some(v) = patch.backup_enabled {
                bbs_core::toml_util::ensure_table(&mut doc, "backup")
                    .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e))?
                    .insert("enabled", toml_edit::value(v));
            }
            if let Some(v) = patch.backup_interval_hours {
                bbs_core::toml_util::ensure_table(&mut doc, "backup")
                    .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e))?
                    .insert("interval_hours", toml_edit::value(v as i64));
            }
            if let Some(v) = patch.backup_keep_daily {
                bbs_core::toml_util::ensure_table(&mut doc, "backup")
                    .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e))?
                    .insert("keep_daily", toml_edit::value(v as i64));
            }
            if let Some(v) = patch.backup_keep_weekly {
                bbs_core::toml_util::ensure_table(&mut doc, "backup")
                    .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e))?
                    .insert("keep_weekly", toml_edit::value(v as i64));
            }
            if let Some(v) = patch.security_session_web_secs {
                bbs_core::toml_util::ensure_table(&mut doc, "security")
                    .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e))?
                    .insert("session_lifetime_web_secs", toml_edit::value(v as i64));
            }
            if let Some(v) = patch.security_session_mesh_secs {
                bbs_core::toml_util::ensure_table(&mut doc, "security")
                    .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e))?
                    .insert("session_lifetime_mesh_secs", toml_edit::value(v as i64));
            }
            if let Some(v) = patch.security_login_rate_per_min {
                bbs_core::toml_util::ensure_table(&mut doc, "security")
                    .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e))?
                    .insert("login_rate_per_min", toml_edit::value(v as i64));
            }
            if let Some(v) = patch.security_command_rate_per_min {
                bbs_core::toml_util::ensure_table(&mut doc, "security")
                    .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e))?
                    .insert("command_rate_per_min", toml_edit::value(v as i64));
            }
            let logging_level_changed = patch.logging_level.is_some();
            if let Some(v) = patch.logging_level {
                bbs_core::toml_util::ensure_table(&mut doc, "logging")
                    .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e))?
                    .insert("level", toml_edit::value(v.to_ascii_uppercase()));
            }

            bbs_core::config_lock::atomic_write_file(
                std::path::Path::new(&path),
                doc.to_string().as_bytes(),
            )
            .map_err(|e| std::io::Error::other(format!("could not write config file: {e}")))?;

            // Resolve the in-memory side effects from the now-written `doc`
            // and apply them right here, still inside the lock (see this
            // function's opening comment / #278) — rather than handing
            // values back out for the caller to apply after the lock is
            // released.
            let resolved_logging_level = logging_level_changed
                .then(|| {
                    doc.get("logging")
                        .and_then(|s| s.get("level"))
                        .and_then(|v| v.as_str())
                        .map(str::to_owned)
                })
                .flatten();
            let new_location = location_touched.then(|| {
                match (
                    doc.get("location")
                        .and_then(|s| s.get("latitude"))
                        .and_then(|v| v.as_float()),
                    doc.get("location")
                        .and_then(|s| s.get("longitude"))
                        .and_then(|v| v.as_float()),
                ) {
                    (Some(lat), Some(lon)) => Some((lat, lon)),
                    _ => None,
                }
            });
            let new_share_in_advert = share_in_advert_touched.then(|| {
                doc.get("location")
                    .and_then(|s| s.get("share_in_advert"))
                    .and_then(|v| v.as_bool())
                    .unwrap_or(true)
            });

            // Apply log level change immediately without a restart.
            if let Some(level) = resolved_logging_level {
                if let Some(reload) = state_for_lock
                    .log_reload
                    .lock()
                    .expect("log_reload poisoned")
                    .as_ref()
                {
                    if let Err(e) = reload(&level) {
                        warn!("log level reload failed: {e}");
                    } else {
                        info!(level, "log level changed at runtime");
                    }
                }
            }

            // Update in-memory GPS location so the mesh transport picks it
            // up on next reconnect without a restart. One call, not two
            // independent writes — see Host::set_advert_location_state's
            // doc comment (supply-drop-bbs / #274).
            state_for_lock
                .host
                .set_advert_location_state(new_location, new_share_in_advert);

            Ok(())
        })
        .await;

    if let Err(e) = write_result {
        return if e.kind() == std::io::ErrorKind::InvalidInput {
            (StatusCode::BAD_REQUEST, Json(json_error(&e.to_string()))).into_response()
        } else {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json_error(&format!("{e}"))),
            )
                .into_response()
        };
    }

    // Audit log — best-effort.
    let _ = state
        .host
        .admin_write_audit(
            &format!("web:{}", user.username),
            "config_change",
            None,
            None,
        )
        .await;

    Json(serde_json::json!({
        "ok": true,
        "message": "Config saved. Log level takes effect immediately; other changes require a restart."
    }))
    .into_response()
}

// ── Access policy ─────────────────────────────────────────────────────────────

/// Response body for `GET /api/v1/access-policy`.
#[derive(Debug, Serialize)]
struct AccessPolicyResponse {
    require_verify: bool,
    guest_room: Option<String>,
    guest_room_id: Option<i64>,
}

/// Patch body for `PATCH /api/v1/access-policy`.
/// Only fields explicitly included in the request are changed.
#[derive(Debug, Deserialize)]
struct AccessPolicyPatch {
    /// When present, sets `require_verify`.
    require_verify: Option<bool>,
    /// Absent key → leave unchanged. `null` → disable the guest room.
    /// A string → set the guest-room name. See `deserialize_some` (issue
    /// #194: a plain `Option<Value>` here could not tell "absent" from
    /// "explicit null", so disabling the guest room silently no-opped).
    #[serde(default, deserialize_with = "deserialize_some")]
    guest_room: Option<Option<String>>,
}

async fn api_get_access_policy(
    State(state): State<Arc<AppState>>,
    Extension(user): Extension<CurrentUser>,
) -> Response {
    if user.permission_level < 100 {
        return (StatusCode::FORBIDDEN, Json(json_error("sysop required"))).into_response();
    }
    match state.host.admin_get_access_policy().await {
        Ok(p) => Json(AccessPolicyResponse {
            require_verify: p.require_verify,
            guest_room: p.guest_room,
            guest_room_id: p.guest_room_id,
        })
        .into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json_error(&format!("{e}"))),
        )
            .into_response(),
    }
}

async fn api_patch_access_policy(
    State(state): State<Arc<AppState>>,
    Extension(user): Extension<CurrentUser>,
    Json(patch): Json<AccessPolicyPatch>,
) -> Response {
    if user.permission_level < 100 {
        return (StatusCode::FORBIDDEN, Json(json_error("sysop required"))).into_response();
    }

    if let Some(rv) = patch.require_verify {
        if let Err(e) = state.host.admin_set_require_verify(rv).await {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json_error(&format!("set require_verify: {e}"))),
            )
                .into_response();
        }
    }

    if let Some(name) = patch.guest_room {
        if let Err(e) = state.host.admin_set_guest_room(name).await {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json_error(&format!("set guest_room: {e}"))),
            )
                .into_response();
        }
    }

    // Audit — best-effort.
    let _ = state
        .host
        .admin_write_audit(
            &format!("web:{}", user.username),
            "access_policy_change",
            None,
            None,
        )
        .await;

    // Return the updated policy so the frontend can refresh without a second GET.
    match state.host.admin_get_access_policy().await {
        Ok(p) => Json(AccessPolicyResponse {
            require_verify: p.require_verify,
            guest_room: p.guest_room,
            guest_room_id: p.guest_room_id,
        })
        .into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json_error(&format!("{e}"))),
        )
            .into_response(),
    }
}

// ── Radio config ──────────────────────────────────────────────────────────────

async fn api_get_radio_config(
    State(state): State<Arc<AppState>>,
    Extension(user): Extension<CurrentUser>,
) -> Response {
    if user.permission_level < 100 {
        return (StatusCode::FORBIDDEN, Json(json_error("sysop required"))).into_response();
    }

    let path = match &state.config.config_path {
        Some(p) if !p.is_empty() => p.clone(),
        _ => {
            return (
                StatusCode::NOT_FOUND,
                Json(json_error(
                    "config_path not set in [plugins.web] — cannot read config",
                )),
            )
                .into_response()
        }
    };

    let val = match read_config_toml(&path) {
        Ok(v) => v,
        Err(e) => return (StatusCode::INTERNAL_SERVER_ERROR, Json(json_error(&e))).into_response(),
    };

    let connection_type = toml_plugin_str(&val, "mesh", "connection_type");
    let serial_port = toml_plugin_str(&val, "mesh", "serial_port");

    Json(RadioConfigResponse {
        preset: toml_radio_str(&val, "preset"),
        frequency_hz: toml_radio_u64(&val, "frequency_hz"),
        bandwidth_hz: toml_radio_u32(&val, "bandwidth_hz"),
        spreading_factor: toml_radio_u32(&val, "spreading_factor").map(|v| v as u8),
        coding_rate: toml_radio_u32(&val, "coding_rate").map(|v| v as u8),
        tx_power_dbm: toml_radio_i32(&val, "tx_power_dbm"),
        connection_type,
        serial_port,
        path_bytes: toml_plugin_u8(&val, "mesh", "path_bytes"),
        advert_scope: toml_plugin_text(&val, "mesh", "advert_scope"),
        presets: RADIO_PRESETS.to_vec(),
    })
    .into_response()
}

async fn api_patch_radio_config(
    State(state): State<Arc<AppState>>,
    Extension(user): Extension<CurrentUser>,
    Json(patch): Json<RadioConfigPatch>,
) -> Response {
    if user.permission_level < 100 {
        return (StatusCode::FORBIDDEN, Json(json_error("sysop required"))).into_response();
    }

    let path = match &state.config.config_path {
        Some(p) if !p.is_empty() => p.clone(),
        _ => {
            return (
                StatusCode::NOT_FOUND,
                Json(json_error(
                    "config_path not set in [plugins.web] — cannot write config",
                )),
            )
                .into_response()
        }
    };

    // Checked before anything is written: a name the radio cannot hold would
    // make the config fail to load at the next start.
    let advert_scope_edit: Option<Option<String>> = match &patch.advert_scope {
        None => None,
        Some(None) => Some(None),
        Some(Some(s)) if s.trim().is_empty() => Some(None),
        Some(Some(s)) => match meshcore_companion::normalize_region_name(s) {
            Ok(name) => Some(Some(name)),
            Err(e) => {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json_error(&format!("advert_scope: {e}"))),
                )
                    .into_response()
            }
        },
    };

    // Read through write is one locked critical section — see
    // api_patch_config's comment (same rationale, supply-drop-bbs / #227).
    let path_for_lock = std::path::PathBuf::from(&path);
    let path_for_closure = path.clone();
    let write_result = bbs_core::config_lock::with_config_lock(&path_for_lock, move || {
        let raw = std::fs::read_to_string(&path_for_closure)
            .map_err(|e| std::io::Error::other(format!("could not read config file: {e}")))?;
        let mut doc = raw
            .parse::<toml_edit::DocumentMut>()
            .map_err(|e| std::io::Error::other(format!("could not parse config file: {e}")))?;

        // Apply patches — absent → leave unchanged, `null` → clear the key, a
        // value → set it.
        // doc_set_radio_field/doc_set_mesh_field return Err instead of
        // panicking when a section exists but isn't a table
        // (supply-drop-bbs-bn3 / #276) — map to InvalidInput so it comes
        // back as a 400, same as the other validation errors in this
        // closure, instead of a 500 or (under release-min) a process abort.
        if let Some(v) = patch.preset {
            match v {
                None => doc_remove_radio_field(&mut doc, "preset"),
                Some(s) => doc_set_radio_field(&mut doc, "preset", toml_edit::Value::from(s))
                    .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e))?,
            }
        }
        if let Some(v) = patch.frequency_hz {
            match v {
                None => doc_remove_radio_field(&mut doc, "frequency_hz"),
                Some(n) => {
                    doc_set_radio_field(&mut doc, "frequency_hz", toml_edit::Value::from(n as i64))
                        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e))?
                }
            }
        }
        if let Some(v) = patch.bandwidth_hz {
            match v {
                None => doc_remove_radio_field(&mut doc, "bandwidth_hz"),
                Some(n) => {
                    doc_set_radio_field(&mut doc, "bandwidth_hz", toml_edit::Value::from(n as i64))
                        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e))?
                }
            }
        }
        if let Some(v) = patch.spreading_factor {
            match v {
                None => doc_remove_radio_field(&mut doc, "spreading_factor"),
                Some(n) => doc_set_radio_field(
                    &mut doc,
                    "spreading_factor",
                    toml_edit::Value::from(n as i64),
                )
                .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e))?,
            }
        }
        if let Some(v) = patch.coding_rate {
            match v {
                None => doc_remove_radio_field(&mut doc, "coding_rate"),
                Some(n) => {
                    doc_set_radio_field(&mut doc, "coding_rate", toml_edit::Value::from(n as i64))
                        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e))?
                }
            }
        }
        if let Some(v) = patch.tx_power_dbm {
            match v {
                None => doc_remove_radio_field(&mut doc, "tx_power_dbm"),
                Some(n) => doc_set_radio_field(&mut doc, "tx_power_dbm", toml_edit::Value::from(n))
                    .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e))?,
            }
        }
        if let Some(v) = patch.path_bytes {
            match v {
                None => doc_remove_mesh_field(&mut doc, "path_bytes"),
                Some(n) if n == 2 || n == 3 => {
                    doc_set_mesh_field(&mut doc, "path_bytes", toml_edit::Value::from(n))
                        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e))?
                }
                Some(_) => {} // out-of-range value: silently ignored, same as before
            }
        }
        if let Some(v) = &advert_scope_edit {
            match v {
                None => doc_remove_mesh_field(&mut doc, "advert_scope"),
                Some(name) => {
                    let plugins = bbs_core::toml_util::ensure_table(&mut doc, "plugins")
                        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e))?;
                    if plugins.is_empty() {
                        plugins.set_implicit(true);
                    }
                    let mesh = bbs_core::toml_util::ensure_subtable(plugins, "mesh")
                        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e))?;
                    // Untouched when the file already holds this region (a hand
                    // written `#usa` and its comments are left as they are).
                    let already = mesh
                        .get("advert_scope")
                        .and_then(toml_edit::Item::as_str)
                        .and_then(|s| meshcore_companion::normalize_region_name(s).ok())
                        .is_some_and(|s| s == *name);
                    if !already {
                        bbs_core::toml_util::set_string_keeping_comments(
                            mesh,
                            "advert_scope",
                            name,
                        );
                    }
                }
            }
        }

        let serialized = doc.to_string();
        bbs_core::config_lock::atomic_write_file(
            std::path::Path::new(&path_for_closure),
            serialized.as_bytes(),
        )
        .map_err(|e| std::io::Error::other(format!("could not write config file: {e}")))?;

        // Parse what was just written, still inside the lock, so the
        // response reflects exactly this request's write — a separate
        // unlocked re-read after the lock releases could observe a
        // different writer's change instead (supply-drop-bbs / #227).
        serialized
            .parse::<toml::Value>()
            .map_err(|e| std::io::Error::other(format!("could not parse just-written config: {e}")))
    })
    .await;

    let val = match write_result {
        Ok(v) => v,
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json_error(&format!("{e}"))),
            )
                .into_response()
        }
    };

    // Audit log — best-effort.
    let _ = state
        .host
        .admin_write_audit(
            &format!("web:{}", user.username),
            "radio_config_change",
            None,
            None,
        )
        .await;

    Json(RadioConfigResponse {
        preset: toml_radio_str(&val, "preset"),
        frequency_hz: toml_radio_u64(&val, "frequency_hz"),
        bandwidth_hz: toml_radio_u32(&val, "bandwidth_hz"),
        spreading_factor: toml_radio_u32(&val, "spreading_factor").map(|v| v as u8),
        coding_rate: toml_radio_u32(&val, "coding_rate").map(|v| v as u8),
        tx_power_dbm: toml_radio_i32(&val, "tx_power_dbm"),
        connection_type: toml_plugin_str(&val, "mesh", "connection_type"),
        serial_port: toml_plugin_str(&val, "mesh", "serial_port"),
        path_bytes: toml_plugin_u8(&val, "mesh", "path_bytes"),
        advert_scope: toml_plugin_text(&val, "mesh", "advert_scope"),
        presets: RADIO_PRESETS.to_vec(),
    })
    .into_response()
}

// ── Radio config apply (MeshCore) ────────────────────────────────────────────

#[derive(Debug, Deserialize)]
struct ApplyRadioBody {
    frequency_hz: u32,
    bandwidth_hz: u32,
    spreading_factor: u8,
    coding_rate: u8,
    tx_power_dbm: i8,
}

async fn api_apply_radio_config(
    State(state): State<Arc<AppState>>,
    Extension(user): Extension<CurrentUser>,
    Json(body): Json<ApplyRadioBody>,
) -> Response {
    if user.permission_level < 100 {
        return (StatusCode::FORBIDDEN, Json(json_error("sysop required"))).into_response();
    }
    let params = bbs_plugin_api::MeshRadioParams {
        frequency_hz: body.frequency_hz,
        bandwidth_hz: body.bandwidth_hz,
        spreading_factor: body.spreading_factor,
        coding_rate: body.coding_rate,
        tx_power_dbm: body.tx_power_dbm,
    };
    match state.host.admin_apply_mesh_radio(params).await {
        Ok(()) => Json(serde_json::json!({ "ok": true })).into_response(),
        Err(e) => {
            let status = match &e {
                HostError::Internal(_) => StatusCode::SERVICE_UNAVAILABLE,
                HostError::NotSupported(_) => StatusCode::SERVICE_UNAVAILABLE,
                _ => StatusCode::INTERNAL_SERVER_ERROR,
            };
            (status, Json(json_error(&format!("{e}")))).into_response()
        }
    }
}

// ── Meshtastic config.toml helpers ───────────────────────────────────────────

/// Region name for a known Meshtastic region code, or `None` for UNSET or an
/// unknown code (never saved as "UNSET": that would be written back to the
/// device as region 0 on the next connect, which disables TX).
fn meshtastic_region_name(n: i32) -> Option<&'static str> {
    bbs_plugin_api::meshtastic::region_by_value(n).map(|c| c.name)
}

/// Preset name for a known Meshtastic modem preset value, or `None` for an
/// unknown one (never guessed as LONG_FAST: a guess would be saved to
/// config.toml and forced onto the device on every connect).
fn meshtastic_preset_name(n: i32) -> Option<&'static str> {
    bbs_plugin_api::meshtastic::preset_by_value(n).map(|c| c.name)
}

/// What a web save does to `modem_preset` in `[plugins.meshtastic.radio]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PresetSave {
    /// Leave the line as it is (the save didn't touch the modem settings).
    Keep,
    /// Pin this known `ModemPreset` value: the BBS keeps the radio on it.
    Pin(i32),
    /// Remove the line: the BBS leaves the radio's modem settings alone on
    /// connect instead of forcing a preset over them (GitHub issue #418).
    Unpin,
}

/// What a web save writes into `[plugins.meshtastic.radio]`.
#[derive(Debug, Clone, Copy)]
struct MeshtasticRadioSave {
    /// Region code; UNSET (0) or an unknown code leaves the saved region as is.
    region_int: i32,
    preset: PresetSave,
    hops: u32,
    rx_boosted_gain: bool,
    ignore_mqtt: bool,
    tx_enabled: bool,
}

/// Write the Meshtastic radio settings into `[plugins.meshtastic.radio]` in
/// the operator config file. Returns the section as it now stands in the file
/// (`Ok(Some(..))`), which is what the running transport is then told to
/// apply, or `Ok(None)` when no config path is configured.
async fn save_meshtastic_radio_to_config(
    config_path: &Option<String>,
    save: MeshtasticRadioSave,
) -> Result<Option<bbs_plugin_api::MeshtasticAutoApplyRadio>, String> {
    let path = match config_path {
        Some(p) if !p.is_empty() => std::path::PathBuf::from(p),
        _ => return Ok(None),
    };
    // Read through write is one locked critical section — see
    // api_patch_config's comment (same rationale, supply-drop-bbs / #227).
    // Uses the async `with_config_lock`, not `with_config_lock_sync`,
    // because this is called from an async axum handler — the sync
    // variant would block that handler's tokio worker thread on lock
    // contention and the read/write themselves.
    let path_for_closure = path.clone();
    let section = bbs_core::config_lock::with_config_lock(&path, move || {
        let raw = std::fs::read_to_string(&path_for_closure)?;
        let mut doc = raw
            .parse::<toml_edit::DocumentMut>()
            .map_err(std::io::Error::other)?;

        // Ensure [plugins.meshtastic.radio] table path exists.
        // ensure_table/ensure_subtable return Err instead of panicking when
        // a section exists but isn't a table (supply-drop-bbs-bn3 / #276).
        let plugins = bbs_core::toml_util::ensure_table(&mut doc, "plugins")
            .map_err(std::io::Error::other)?;
        let mt = bbs_core::toml_util::ensure_subtable(plugins, "meshtastic")
            .map_err(std::io::Error::other)?;
        let radio =
            bbs_core::toml_util::ensure_subtable(mt, "radio").map_err(std::io::Error::other)?;

        // An UNSET or unknown region leaves the saved region as it is.
        if let Some(region) = meshtastic_region_name(save.region_int) {
            radio.insert(
                "region",
                toml_edit::Item::Value(toml_edit::Value::from(region)),
            );
        }
        match save.preset {
            PresetSave::Keep => {}
            PresetSave::Pin(p) => match meshtastic_preset_name(p) {
                Some(name) => {
                    radio.insert(
                        "modem_preset",
                        toml_edit::Item::Value(toml_edit::Value::from(name)),
                    );
                }
                // Never guess a name for an unknown value.
                None => {
                    radio.remove("modem_preset");
                }
            },
            PresetSave::Unpin => {
                radio.remove("modem_preset");
            }
        }
        radio.insert(
            "hops",
            toml_edit::Item::Value(toml_edit::Value::from(i64::from(save.hops))),
        );
        radio.insert(
            "rx_boosted_gain",
            toml_edit::Item::Value(toml_edit::Value::from(save.rx_boosted_gain)),
        );
        radio.insert(
            "ignore_mqtt",
            toml_edit::Item::Value(toml_edit::Value::from(save.ignore_mqtt)),
        );
        radio.insert(
            "tx_enabled",
            toml_edit::Item::Value(toml_edit::Value::from(save.tx_enabled)),
        );
        let section = bbs_plugin_api::MeshtasticAutoApplyRadio {
            region: radio
                .get("region")
                .and_then(|v| v.as_str())
                .map(str::to_owned),
            modem_preset: radio
                .get("modem_preset")
                .and_then(|v| v.as_str())
                .map(str::to_owned),
            hops: save.hops,
            tx_enabled: save.tx_enabled,
            rx_boosted_gain: save.rx_boosted_gain,
            ignore_mqtt: save.ignore_mqtt,
        };

        bbs_core::config_lock::atomic_write_file(&path_for_closure, doc.to_string().as_bytes())?;
        Ok(section)
    })
    .await
    .map_err(|e| format!("{e}"))?;
    Ok(Some(section))
}

/// The preset `[plugins.meshtastic.radio]` pins in the config file, as its
/// `ModemPreset` value. `None` when nothing (or an unknown name) is pinned,
/// or the file can't be read.
fn meshtastic_pinned_preset(config_path: &Option<String>) -> Option<i32> {
    let path = config_path.as_deref().filter(|p| !p.is_empty())?;
    let doc = read_config_toml(path).ok()?;
    let name = doc
        .get("plugins")?
        .get("meshtastic")?
        .get("radio")?
        .get("modem_preset")?
        .as_str()?;
    bbs_plugin_api::meshtastic::preset_by_name(name).map(|c| c.value)
}

/// Write short_name and/or long_name into `[plugins.meshtastic]`
/// in the operator config file.
async fn save_meshtastic_owner_to_config(
    config_path: &Option<String>,
    short_name: Option<String>,
    long_name: Option<String>,
) -> Result<bool, String> {
    let path = match config_path {
        Some(p) if !p.is_empty() => std::path::PathBuf::from(p),
        _ => return Ok(false),
    };
    if short_name.is_none() && long_name.is_none() {
        return Ok(true);
    }
    // Read through write is one locked critical section — see
    // api_patch_config's comment (same rationale, supply-drop-bbs / #227).
    // Uses the async `with_config_lock`, not `with_config_lock_sync`, for
    // the same reason as `save_meshtastic_radio_to_config` above.
    let path_for_closure = path.clone();
    bbs_core::config_lock::with_config_lock(&path, move || {
        let raw = std::fs::read_to_string(&path_for_closure)?;
        let mut doc = raw
            .parse::<toml_edit::DocumentMut>()
            .map_err(std::io::Error::other)?;

        // ensure_table/ensure_subtable return Err instead of panicking when
        // a section exists but isn't a table (supply-drop-bbs-bn3 / #276).
        let plugins = bbs_core::toml_util::ensure_table(&mut doc, "plugins")
            .map_err(std::io::Error::other)?;
        let mt = bbs_core::toml_util::ensure_subtable(plugins, "meshtastic")
            .map_err(std::io::Error::other)?;

        if let Some(sn) = short_name {
            mt.insert(
                "short_name",
                toml_edit::Item::Value(toml_edit::Value::from(sn)),
            );
        }
        if let Some(ln) = long_name {
            mt.insert(
                "long_name",
                toml_edit::Item::Value(toml_edit::Value::from(ln)),
            );
        }

        bbs_core::config_lock::atomic_write_file(&path_for_closure, doc.to_string().as_bytes())
    })
    .await
    .map_err(|e| format!("{e}"))?;
    Ok(true)
}

// ── Meshtastic radio config ───────────────────────────────────────────────────

/// `POST /api/v1/meshtastic-reboot` — reboot the connected Meshtastic radio.
/// On boot the firmware re-broadcasts its NodeInfo, so neighbours re-acquire
/// the node — the firmware-supported way to force a re-announce on demand.
async fn api_reboot_meshtastic(
    State(state): State<Arc<AppState>>,
    Extension(user): Extension<CurrentUser>,
) -> Response {
    if user.permission_level < 100 {
        return (StatusCode::FORBIDDEN, Json(json_error("sysop required"))).into_response();
    }
    // 5s gives the HTTP response time to leave before the radio drops off.
    match state.host.admin_reboot_meshtastic(5).await {
        Ok(()) => Json(serde_json::json!({
            "ok": true,
            "message": "Radio reboot requested. It will drop off for ~30s, then re-announce \
                        itself to the mesh on boot.",
        }))
        .into_response(),
        Err(HostError::NotSupported(_)) | Err(HostError::Internal(_)) => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json_error("Meshtastic transport not connected")),
        )
            .into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json_error(&format!("{e}"))),
        )
            .into_response(),
    }
}

/// `GET /api/v1/meshtastic-device` — combined snapshot (LoRa + owner + security)
/// served from the config captured during the last connect-time sync. One call,
/// no device round-trip; used to populate the Settings page on load.
async fn api_get_meshtastic_device(
    State(state): State<Arc<AppState>>,
    Extension(user): Extension<CurrentUser>,
) -> Response {
    if user.permission_level < 100 {
        return (StatusCode::FORBIDDEN, Json(json_error("sysop required"))).into_response();
    }
    match state.host.admin_get_meshtastic_snapshot().await {
        Ok(snapshot) => {
            // Add the preset config.toml pins, so the page shows what the BBS
            // will do on connect, not just what the radio is on (wat8.7).
            let config_path = state.config.config_path.clone();
            let pinned =
                tokio::task::spawn_blocking(move || meshtastic_pinned_preset(&config_path))
                    .await
                    .unwrap_or(None);
            let mut body = serde_json::to_value(snapshot).unwrap_or_default();
            if let Some(obj) = body.as_object_mut() {
                obj.insert("pinned_modem_preset".into(), serde_json::json!(pinned));
            }
            Json(body).into_response()
        }
        Err(HostError::NotSupported(_)) | Err(HostError::Internal(_)) => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json_error("Meshtastic transport not connected")),
        )
            .into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json_error(&format!("{e}"))),
        )
            .into_response(),
    }
}

async fn api_get_meshtastic_radio_config(
    State(state): State<Arc<AppState>>,
    Extension(user): Extension<CurrentUser>,
) -> Response {
    if user.permission_level < 100 {
        return (StatusCode::FORBIDDEN, Json(json_error("sysop required"))).into_response();
    }
    match state.host.admin_get_meshtastic_lora().await {
        Ok(config) => {
            // Also report the pinned preset, so a refresh shows what the BBS
            // will do on connect even if the page's snapshot load failed.
            let config_path = state.config.config_path.clone();
            let pinned =
                tokio::task::spawn_blocking(move || meshtastic_pinned_preset(&config_path))
                    .await
                    .unwrap_or(None);
            let mut body = serde_json::to_value(config).unwrap_or_default();
            if let Some(obj) = body.as_object_mut() {
                obj.insert("pinned_modem_preset".into(), serde_json::json!(pinned));
            }
            Json(body).into_response()
        }
        Err(HostError::NotSupported(_)) | Err(HostError::Internal(_)) => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json_error("Meshtastic transport not connected")),
        )
            .into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json_error(&format!("{e}"))),
        )
            .into_response(),
    }
}

/// PATCH body for `/meshtastic-radio-config`. Every field is optional: the
/// handler merges the body onto the radio's current LoRa config, so a field
/// left out keeps the radio's value (supply-drop-bbs-wat8.2). A client that
/// sends the full `MeshtasticLoRaConfig` still works.
#[derive(Debug, Default, Deserialize)]
struct PatchMeshtasticRadioBody {
    use_preset: Option<bool>,
    modem_preset: Option<i32>,
    bandwidth: Option<u32>,
    spread_factor: Option<u32>,
    coding_rate: Option<u32>,
    frequency_offset: Option<f32>,
    region: Option<i32>,
    hop_limit: Option<u32>,
    tx_enabled: Option<bool>,
    tx_power: Option<i32>,
    channel_num: Option<u32>,
    override_frequency: Option<f32>,
    sx126x_rx_boosted_gain: Option<bool>,
    ignore_mqtt: Option<bool>,
    /// Whether the BBS keeps the radio on its modem preset (pins
    /// `modem_preset` in config.toml) or leaves the modem settings alone.
    /// When left out: a body with no `use_preset` or `modem_preset` keeps the
    /// pin as it is; otherwise (older clients) it pins exactly when the merged
    /// config is a known preset.
    manage_preset: Option<bool>,
}

impl PatchMeshtasticRadioBody {
    /// The body overlaid onto `base`.
    fn onto(
        &self,
        base: &bbs_plugin_api::MeshtasticLoRaConfig,
    ) -> bbs_plugin_api::MeshtasticLoRaConfig {
        bbs_plugin_api::MeshtasticLoRaConfig {
            use_preset: self.use_preset.unwrap_or(base.use_preset),
            modem_preset: self.modem_preset.unwrap_or(base.modem_preset),
            bandwidth: self.bandwidth.unwrap_or(base.bandwidth),
            spread_factor: self.spread_factor.unwrap_or(base.spread_factor),
            coding_rate: self.coding_rate.unwrap_or(base.coding_rate),
            frequency_offset: self.frequency_offset.unwrap_or(base.frequency_offset),
            region: self.region.unwrap_or(base.region),
            hop_limit: self.hop_limit.unwrap_or(base.hop_limit),
            tx_enabled: self.tx_enabled.unwrap_or(base.tx_enabled),
            tx_power: self.tx_power.unwrap_or(base.tx_power),
            channel_num: self.channel_num.unwrap_or(base.channel_num),
            override_frequency: self.override_frequency.unwrap_or(base.override_frequency),
            sx126x_rx_boosted_gain: self
                .sx126x_rx_boosted_gain
                .unwrap_or(base.sx126x_rx_boosted_gain),
            ignore_mqtt: self.ignore_mqtt.unwrap_or(base.ignore_mqtt),
        }
    }
}

/// Check a merged LoRa config before anything is saved or sent, with the same
/// rules the transport enforces (`lora_for_web_write` in bbs-meshtastic):
/// never region 0 (UNSET stops the radio transmitting; 0 keeps the radio's
/// region), no unknown region or preset unless it is the radio's own, and no
/// custom mode without modem values (a radio on a preset reports them as 0).
fn validate_meshtastic_lora(
    merged: &mut bbs_plugin_api::MeshtasticLoRaConfig,
    current: &bbs_plugin_api::MeshtasticLoRaConfig,
) -> Result<(), String> {
    let current_region = current.region;
    if merged.region == 0 {
        merged.region = current_region;
    }
    if merged.region == 0 {
        return Err("the radio has no region set; choose your region before saving".into());
    }
    if meshtastic_region_name(merged.region).is_none() && merged.region != current_region {
        return Err(format!("unknown region code {}", merged.region));
    }
    // An unknown preset is never sent unless the radio is already on it.
    if merged.use_preset
        && meshtastic_preset_name(merged.modem_preset).is_none()
        && !(current.use_preset && current.modem_preset == merged.modem_preset)
    {
        return Err(format!("unknown modem preset {}", merged.modem_preset));
    }
    if !merged.use_preset
        && (merged.bandwidth == 0 || merged.spread_factor == 0 || merged.coding_rate == 0)
    {
        return Err(
            "custom modem settings need a bandwidth, spreading factor and coding rate; \
             load the current settings from the device first, or choose a modem preset"
                .into(),
        );
    }
    Ok(())
}

async fn api_patch_meshtastic_radio_config(
    State(state): State<Arc<AppState>>,
    Extension(user): Extension<CurrentUser>,
    Json(body): Json<PatchMeshtasticRadioBody>,
) -> Response {
    if user.permission_level < 100 {
        return (StatusCode::FORBIDDEN, Json(json_error("sysop required"))).into_response();
    }
    let bad_request = |msg: &str| (StatusCode::BAD_REQUEST, Json(json_error(msg))).into_response();
    // One save at a time: two concurrent saves could otherwise reach the file
    // in one order and the running transport in the other, leaving the BBS
    // applying a section the file no longer has.
    // An owned guard, so the spawned save task below can hold it even if this
    // handler is dropped (client disconnect) part-way through.
    let radio_guard = state.meshtastic_radio_lock.clone().lock_owned().await;

    // The radio's current LoRa config, if the transport has it. The body is
    // merged onto it, so fields the page leaves out keep the radio's values.
    let current = state
        .host
        .admin_get_meshtastic_snapshot()
        .await
        .ok()
        .and_then(|s| s.lora);
    let merged = match &current {
        Some(current) => {
            let mut merged = body.onto(current);
            if let Err(e) = validate_meshtastic_lora(&mut merged, current) {
                return bad_request(&e);
            }
            Some(merged)
        }
        None => None,
    };

    // What goes into config.toml. Without the radio's config, the body must
    // carry the settings the file holds, and is checked on its own.
    let (region_int, use_preset, modem_preset, hops, tx_enabled, rx_boosted_gain, ignore_mqtt) =
        match &merged {
            Some(m) => (
                m.region,
                m.use_preset,
                m.modem_preset,
                m.hop_limit,
                m.tx_enabled,
                m.sx126x_rx_boosted_gain,
                m.ignore_mqtt,
            ),
            None => {
                let (Some(h), Some(tx), Some(rx), Some(mqtt)) = (
                    body.hop_limit,
                    body.tx_enabled,
                    body.sx126x_rx_boosted_gain,
                    body.ignore_mqtt,
                ) else {
                    return bad_request(
                        "the radio hasn't reported its settings, so hop_limit, tx_enabled, \
                         sx126x_rx_boosted_gain and ignore_mqtt are all required",
                    );
                };
                let region = body.region.unwrap_or(0);
                if region != 0 && meshtastic_region_name(region).is_none() {
                    return bad_request(&format!("unknown region code {region}"));
                }
                (
                    region,
                    body.use_preset.unwrap_or(false),
                    body.modem_preset.unwrap_or(0),
                    h,
                    tx,
                    rx,
                    mqtt,
                )
            }
        };

    // What happens to the pinned preset (wat8.7). "Don't manage" unpins even
    // if the radio is on a preset right now. A body that says nothing about
    // the modem leaves the pin alone, whatever mode the radio is in.
    let known_preset = use_preset && meshtastic_preset_name(modem_preset).is_some();
    let says_modem = body.use_preset.is_some() || body.modem_preset.is_some();
    let preset = match body.manage_preset {
        Some(false) => PresetSave::Unpin,
        Some(true) if known_preset => PresetSave::Pin(modem_preset),
        Some(true) => {
            return bad_request("manage_preset needs use_preset and a known modem_preset");
        }
        None if !says_modem => PresetSave::Keep,
        // Older clients send the whole config: pin exactly when it's a preset.
        None if known_preset => PresetSave::Pin(modem_preset),
        None => PresetSave::Unpin,
    };
    let save = MeshtasticRadioSave {
        region_int,
        preset,
        hops,
        rx_boosted_gain,
        ignore_mqtt,
        tx_enabled,
    };

    // Save first, then tell the running transport what it now applies on each
    // connect (before the radio write, so the reconnect after the write's
    // reboot uses it — #418, wat8.7). Both run in a spawned task the handler
    // awaits, so a client that disconnects mid-save can't leave the file
    // updated and the running copy stale. Nothing goes to the transport when
    // nothing was saved: the running copy then still matches the file.
    let config_path = state.config.config_path.clone();
    let host = state.host.clone();
    let persisted = tokio::spawn(async move {
        // The task owns the lock while it saves and updates the transport,
        // and hands it back for the radio write.
        let guard = radio_guard;
        let saved = save_meshtastic_radio_to_config(&config_path, save).await?;
        let update = match &saved {
            Some(section) => Some(host.admin_set_meshtastic_auto_apply(section.clone()).await),
            None => None,
        };
        Ok::<_, String>((saved.is_some(), update, guard))
    })
    .await
    .unwrap_or_else(|e| {
        Err(format!(
            "the save task failed ({e}); config.toml may or may not have been updated"
        ))
    });
    let (saved_to_file, update, _radio_guard) = match persisted {
        Ok(p) => p,
        // If config.toml can't be written, send nothing to the radio: a radio
        // write without a matching config would be undone by the next connect
        // or restart (e3et, wat8.3).
        Err(e) => {
            tracing::warn!("meshtastic radio: could not save to config.toml: {e}");
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json_error(&format!(
                    "Could not save config.toml ({e}). Nothing was sent to the radio."
                ))),
            )
                .into_response();
        }
    };
    // If the running transport didn't take the update, don't write the radio
    // either: the reboot that follows a LoRa write would re-apply the old
    // settings. NotSupported means no transport is running, so there is no
    // running copy to be stale.
    if let Some(Err(e)) = &update {
        if !matches!(e, HostError::NotSupported(_)) {
            tracing::warn!("meshtastic radio: could not update the running transport: {e}");
            return Json(serde_json::json!({
                "ok": true,
                "saved": true,
                "applied": false,
                "confirmed": false,
                "message": format!(
                    "Saved to config.toml, but the running BBS didn't take the update ({e}), \
                     so nothing was sent to the radio. Restart the BBS to apply the saved \
                     settings."
                ),
            }))
            .into_response();
        }
    }

    let Some(merged) = merged else {
        // Nothing to write to: the radio isn't connected or hasn't synced.
        return if saved_to_file {
            Json(serde_json::json!({
                "ok": true,
                "saved": true,
                "applied": false,
                "confirmed": false,
                "message": "Saved to config.toml. The radio hasn't reported its settings \
                            (it may not be connected), so nothing was sent to it. The saved \
                            region, modem preset, hop limit, TX, RX boosted gain and MQTT \
                            settings are applied when the BBS next connects to it (or after a \
                            restart, if the Meshtastic transport isn't running); TX power, \
                            channel and frequency changes are not kept.",
            }))
            .into_response()
        } else {
            (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json_error(
                    "Nothing was saved: no config file is set and the radio hasn't reported \
                     its settings.",
                )),
            )
                .into_response()
        };
    };

    match state.host.admin_set_meshtastic_lora(merged).await {
        Ok(()) => {
            // Read back the device's actual config to confirm the write landed.
            // A LoRa parameter *change* makes the device reboot, in which case
            // the read-back times out — report applied-but-not-yet-confirmed.
            tokio::time::sleep(std::time::Duration::from_millis(600)).await;
            match state.host.admin_get_meshtastic_lora().await {
                Ok(device) => Json(serde_json::json!({
                    "ok": true,
                    "saved": saved_to_file,
                    "applied": true,
                    "confirmed": true,
                    "device_config": device,
                }))
                .into_response(),
                Err(_) => Json(serde_json::json!({
                    "ok": true,
                    "saved": saved_to_file,
                    "applied": true,
                    "confirmed": false,
                    "message": "Settings sent. The device may be rebooting to apply them; \
                                use \"refresh from device\" in a few seconds to confirm.",
                }))
                .into_response(),
            }
        }
        Err(e) => {
            if saved_to_file {
                Json(serde_json::json!({
                    "ok": true,
                    "saved": true,
                    "applied": false,
                    "confirmed": false,
                    "message": format!(
                        "Saved to config.toml, but the radio didn't take the settings now \
                         ({e}). The saved settings are applied when the BBS next connects \
                         to it."
                    ),
                }))
                .into_response()
            } else {
                (
                    StatusCode::SERVICE_UNAVAILABLE,
                    Json(json_error(&format!(
                        "The radio didn't take the settings ({e}), and no config file is set, \
                         so nothing was saved."
                    ))),
                )
                    .into_response()
            }
        }
    }
}

// ── Meshtastic owner / user info ──────────────────────────────────────────────

#[derive(Debug, Deserialize)]
struct PatchMeshtasticOwnerBody {
    long_name: Option<String>,
    short_name: Option<String>,
}

async fn api_get_meshtastic_owner(
    State(state): State<Arc<AppState>>,
    Extension(user): Extension<CurrentUser>,
) -> Response {
    if user.permission_level < 100 {
        return (StatusCode::FORBIDDEN, Json(json_error("sysop required"))).into_response();
    }
    match state.host.admin_get_meshtastic_owner().await {
        Ok(info) => Json(info).into_response(),
        Err(HostError::NotSupported(_)) => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json_error("Meshtastic transport not connected")),
        )
            .into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json_error(&format!("{e}"))),
        )
            .into_response(),
    }
}

async fn api_patch_meshtastic_owner(
    State(state): State<Arc<AppState>>,
    Extension(user): Extension<CurrentUser>,
    Json(body): Json<PatchMeshtasticOwnerBody>,
) -> Response {
    if user.permission_level < 100 {
        return (StatusCode::FORBIDDEN, Json(json_error("sysop required"))).into_response();
    }

    // Always save short/long name to config.toml first.
    let config_path = &state.config.config_path;
    let saved = save_meshtastic_owner_to_config(
        config_path,
        body.short_name.clone(),
        body.long_name.clone(),
    )
    .await;
    if let Err(ref e) = saved {
        tracing::warn!("meshtastic owner: could not save to config.toml: {e}");
    }

    // Then try to push to the live device via the transport.
    match state
        .host
        .admin_set_meshtastic_owner(body.long_name, body.short_name)
        .await
    {
        Ok(()) => {
            // Read back the device's actual owner info to confirm. A name change
            // does not reboot the device, so this read-back is reliable.
            tokio::time::sleep(std::time::Duration::from_millis(600)).await;
            match state.host.admin_get_meshtastic_owner().await {
                Ok(owner) => Json(serde_json::json!({
                    "ok": true,
                    "saved": saved.is_ok(),
                    "applied": true,
                    "confirmed": true,
                    "device_owner": owner,
                }))
                .into_response(),
                Err(_) => Json(serde_json::json!({
                    "ok": true,
                    "saved": saved.is_ok(),
                    "applied": true,
                    "confirmed": false,
                    "message": "Name sent. Use \"Load from device\" in a few seconds to confirm.",
                }))
                .into_response(),
            }
        }
        Err(HostError::NotSupported(_)) => {
            if saved.unwrap_or(false) {
                Json(serde_json::json!({
                    "ok": true,
                    "saved": true,
                    "applied": false,
                    "confirmed": false,
                    "message": "Saved to config.toml. The device is not connected right now; \
                                this name will be applied automatically the next time the BBS \
                                connects to it.",
                }))
                .into_response()
            } else {
                (
                    StatusCode::SERVICE_UNAVAILABLE,
                    Json(json_error(
                        "Meshtastic transport not connected and no config path configured",
                    )),
                )
                    .into_response()
            }
        }
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json_error(&format!("{e}"))),
        )
            .into_response(),
    }
}

// ── Meshtastic security / PKC info ────────────────────────────────────────────

async fn api_get_meshtastic_security(
    State(state): State<Arc<AppState>>,
    Extension(user): Extension<CurrentUser>,
) -> Response {
    if user.permission_level < 100 {
        return (StatusCode::FORBIDDEN, Json(json_error("sysop required"))).into_response();
    }
    match state.host.admin_get_meshtastic_security().await {
        Ok(info) => Json(info).into_response(),
        Err(HostError::NotSupported(_)) => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json_error("Meshtastic transport not connected")),
        )
            .into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json_error(&format!("{e}"))),
        )
            .into_response(),
    }
}

// ── Node identity ─────────────────────────────────────────────────────────────

#[derive(Debug, Serialize)]
struct NodeIdentityResponse {
    /// Current node public key hex (64 chars), or null if not yet connected.
    pubkey: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ImportKeyBody {
    /// 64-char hex private key.
    key: String,
}

async fn api_get_node_identity(
    State(state): State<Arc<AppState>>,
    Extension(user): Extension<CurrentUser>,
) -> Response {
    if user.permission_level < 100 {
        return (StatusCode::FORBIDDEN, Json(json_error("sysop required"))).into_response();
    }
    Json(NodeIdentityResponse {
        pubkey: state.host.node_pubkey(),
    })
    .into_response()
}

async fn api_export_node_key(
    State(state): State<Arc<AppState>>,
    Extension(user): Extension<CurrentUser>,
) -> Response {
    if user.permission_level < 100 {
        return (StatusCode::FORBIDDEN, Json(json_error("sysop required"))).into_response();
    }
    match state.host.admin_export_node_key().await {
        Ok(hex) => Json(serde_json::json!({ "key": hex })).into_response(),
        Err(e) => {
            // Matches api_import_node_key/api_apply_mesh_radio's mapping: a
            // transport-unavailable or device-didn't-reply-in-time error
            // (both surface as HostError::Internal) is a routine, expected
            // condition for a sysop to retry, not a server bug — keep it
            // distinguishable from a genuine 500.
            let status = match &e {
                HostError::Internal(_) => StatusCode::SERVICE_UNAVAILABLE,
                _ => StatusCode::INTERNAL_SERVER_ERROR,
            };
            (status, Json(json_error(&format!("{e}")))).into_response()
        }
    }
}

async fn api_import_node_key(
    State(state): State<Arc<AppState>>,
    Extension(user): Extension<CurrentUser>,
    Json(body): Json<ImportKeyBody>,
) -> Response {
    if user.permission_level < 100 {
        return (StatusCode::FORBIDDEN, Json(json_error("sysop required"))).into_response();
    }
    match state.host.admin_import_node_key(body.key).await {
        Ok(()) => Json(serde_json::json!({ "ok": true })).into_response(),
        Err(e) => {
            // PreconditionFailed = bad key from the client (400).
            // Internal / NotSupported = transport unavailable or server fault (503/500).
            let status = match &e {
                HostError::PreconditionFailed(_) => StatusCode::BAD_REQUEST,
                HostError::Internal(_) => StatusCode::SERVICE_UNAVAILABLE,
                _ => StatusCode::INTERNAL_SERVER_ERROR,
            };
            (status, Json(json_error(&format!("{e}")))).into_response()
        }
    }
}

// ── HTTP log poll ─────────────────────────────────────────────────────────────

#[derive(serde::Deserialize)]
struct LogsQuery {
    after: Option<u64>,
}

#[derive(serde::Serialize)]
struct LogsResponse {
    /// Next cursor value to send as `?after=N` on the following request.
    cursor: u64,
    lines: Vec<String>,
}

async fn api_logs(
    State(state): State<Arc<AppState>>,
    Query(q): Query<LogsQuery>,
) -> impl IntoResponse {
    let after = q.after.unwrap_or(0);
    // Prefer the application log buffer (tracing events + BBS events) when
    // available; fall back to the BBS-only domain event buffer.
    let (cursor, lines) =
        if let Some(ref buf) = *state.ext_log_buf.lock().expect("ext_log_buf poisoned") {
            buf.lock().expect("ext_log_buf inner poisoned").since(after)
        } else {
            state.log_buf.lock().expect("log_buf poisoned").since(after)
        };
    Json(LogsResponse { cursor, lines })
}

// ── SSE log stream ────────────────────────────────────────────────────────────

/// End `events` once the session that opened it stops authorising.
///
/// The middleware checks a session when the stream opens, and an SSE stream
/// then stays open indefinitely, so without this a revoked session kept
/// receiving the live log after logout, a ban or a demotion. The session is
/// re-checked every [`SSE_REAUTH_SECS`] seconds; the user guide and
/// architecture doc quote that figure, so change them together.
fn end_when_revoked<S>(
    state: Arc<AppState>,
    token: SessionToken,
    events: S,
) -> impl tokio_stream::Stream<Item = Result<Event, Infallible>> + Send + 'static
where
    S: tokio_stream::Stream<Item = Result<Event, Infallible>> + Send + 'static,
{
    end_when_revoked_every(
        state,
        token,
        events,
        std::time::Duration::from_secs(SSE_REAUTH_SECS),
    )
}

/// [`end_when_revoked`] with the re-check period as a parameter, for tests.
fn end_when_revoked_every<S>(
    state: Arc<AppState>,
    token: SessionToken,
    events: S,
    period: std::time::Duration,
) -> impl tokio_stream::Stream<Item = Result<Event, Infallible>> + Send + 'static
where
    S: tokio_stream::Stream<Item = Result<Event, Infallible>> + Send + 'static,
{
    enum Tick {
        Event(Result<Event, Infallible>),
        StillAuthorized,
        End,
    }
    let checks = tokio_stream::iter(std::iter::repeat(())).then(move |()| {
        let state = Arc::clone(&state);
        let token = token.0.clone();
        async move {
            tokio::time::sleep(period).await;
            // Anything but a yes ends the stream, including "couldn't check":
            // the client reconnects and gets a plain answer.
            match state.authorize(&token).await {
                Authorized::Yes(_) => Tick::StillAuthorized,
                Authorized::No | Authorized::Unavailable => Tick::End,
            }
        }
    });
    events
        .map(Tick::Event)
        .merge(checks)
        .take_while(|t| !matches!(t, Tick::End))
        .filter_map(|t| match t {
            Tick::Event(e) => Some(e),
            _ => None,
        })
}

async fn api_sse_logs(
    State(state): State<Arc<AppState>>,
    Extension(token): Extension<SessionToken>,
) -> Sse<impl tokio_stream::Stream<Item = Result<Event, Infallible>>> {
    let rx = state.log_tx.subscribe();

    // Prepend a one-shot "[system] connected" event so the client can
    // immediately verify the stream is delivering data (not just keeping
    // the connection alive with empty comments).
    let connect_msg = Ok(Event::default().data("[system] log stream connected"));
    let init = tokio_stream::once(connect_msg);

    let live = BroadcastStream::new(rx).filter_map(|result| match result {
        Ok(line) => Some(Ok(Event::default().data(line))),
        Err(_lagged) => None,
    });

    Sse::new(end_when_revoked(
        state,
        token,
        tokio_stream::StreamExt::chain(init, live),
    ))
    .keep_alive(axum::response::sse::KeepAlive::default())
}

// ── SSE domain events ─────────────────────────────────────────────────────────

async fn api_sse_events(
    State(state): State<Arc<AppState>>,
    Extension(token): Extension<SessionToken>,
) -> Sse<impl tokio_stream::Stream<Item = Result<Event, Infallible>>> {
    let rx = state.host.events();

    let stream = BroadcastStream::new(rx).filter_map(|result| match result {
        Ok(event) => {
            let kind = match &event {
                DomainEvent::UserCreated { .. } => Some("user_created"),
                DomainEvent::UserValidated { .. } => Some("user_validated"),
                _ => None,
            };
            kind.map(|k| Ok(Event::default().event(k).data("{}")))
        }
        Err(_) => None,
    });

    Sse::new(end_when_revoked(state, token, stream))
        .keep_alive(axum::response::sse::KeepAlive::default())
}

// ── Backups ───────────────────────────────────────────────────────────────────

async fn api_trigger_backup(
    State(state): State<Arc<AppState>>,
    Extension(caller): Extension<CurrentUser>,
) -> Response {
    if caller.permission_level < 100 {
        return (StatusCode::FORBIDDEN, Json(json_error("sysop required"))).into_response();
    }
    let dir = match state.backup_dir() {
        Some(d) => d,
        None => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json_error("backup_dir not configured")),
            )
                .into_response()
        }
    };

    // One `.zip` holding the database and, when the config file's location is
    // known, the `config.toml` it runs with, so a restore can bring the
    // settings back too. The automatic and CLI backups make the same bundle.
    match state
        .host
        .admin_trigger_backup_bundle(&dir, state.config.config_path.as_deref())
        .await
    {
        Ok(record) => (StatusCode::CREATED, Json(record)).into_response(),
        Err(e) => server_error(&e.to_string()),
    }
}

async fn api_list_backups(
    State(state): State<Arc<AppState>>,
    Extension(caller): Extension<CurrentUser>,
) -> Response {
    if caller.permission_level < 100 {
        return (StatusCode::FORBIDDEN, Json(json_error("sysop required"))).into_response();
    }
    let dir = match state.backup_dir() {
        Some(d) => d,
        None => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json_error("backup_dir not configured")),
            )
                .into_response()
        }
    };
    match state.host.admin_list_backups(&dir).await {
        Ok(records) => Json(records).into_response(),
        Err(e) => server_error(&e.to_string()),
    }
}

async fn api_download_backup(
    State(state): State<Arc<AppState>>,
    Extension(caller): Extension<CurrentUser>,
    Path(filename): Path<String>,
) -> Response {
    if caller.permission_level < 100 {
        return (StatusCode::FORBIDDEN, Json(json_error("sysop required"))).into_response();
    }
    if !backup_filename_is_safe(&filename) {
        return (
            StatusCode::BAD_REQUEST,
            Json(json_error("invalid filename")),
        )
            .into_response();
    }
    if bbs_core::restore_stage::is_restore_working_file(&filename) {
        return (StatusCode::NOT_FOUND, Json(json_error("not found"))).into_response();
    }

    let dir = match state.backup_dir() {
        Some(d) => d,
        None => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json_error("backup_dir not configured")),
            )
                .into_response()
        }
    };

    let path = std::path::Path::new(&dir).join(&filename);
    match tokio::fs::read(&path).await {
        Ok(bytes) => (
            StatusCode::OK,
            [
                (header::CONTENT_TYPE, "application/octet-stream".to_owned()),
                (
                    header::CONTENT_DISPOSITION,
                    format!("attachment; filename=\"{filename}\""),
                ),
            ],
            bytes,
        )
            .into_response(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            (StatusCode::NOT_FOUND, Json(json_error("file not found"))).into_response()
        }
        Err(e) => server_error(&e.to_string()),
    }
}

async fn api_delete_backup(
    State(state): State<Arc<AppState>>,
    Extension(caller): Extension<CurrentUser>,
    Path(filename): Path<String>,
) -> Response {
    if caller.permission_level < 100 {
        return (StatusCode::FORBIDDEN, Json(json_error("sysop required"))).into_response();
    }
    // Path traversal guard (SYN-13).
    if !backup_filename_is_safe(&filename) {
        return (
            StatusCode::BAD_REQUEST,
            Json(json_error("invalid filename")),
        )
            .into_response();
    }
    if !is_backup_file_name(&filename) {
        return (
            StatusCode::BAD_REQUEST,
            Json(json_error("not a backup file")),
        )
            .into_response();
    }
    let dir = match state.backup_dir() {
        Some(d) => d,
        None => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json_error("backup_dir not configured")),
            )
                .into_response()
        }
    };

    match state.host.admin_delete_backup(&dir, &filename).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(HostError::NotFound(_)) => {
            (StatusCode::NOT_FOUND, Json(json_error("not found"))).into_response()
        }
        Err(e) => server_error(&e.to_string()),
    }
}

/// 409 for a restore request that arrives after a confirmed restore has
/// scheduled the process exit (see `AppState::restore_confirmed`).
fn restore_already_confirmed() -> Response {
    (
        StatusCode::CONFLICT,
        Json(json_error(
            "a restore is already confirmed and the service is restarting",
        )),
    )
        .into_response()
}

/// Query string of `POST /api/v1/backups/:filename/restore`.
#[derive(Debug, Deserialize)]
struct StageBackupQuery {
    /// Confirm the restore in the same request, without releasing the restore
    /// lock in between (see `api_stage_backup_restore`).
    #[serde(default)]
    apply: bool,
    /// With `apply`, restore the backup's `config.toml` (its settings) too.
    /// On by default; `config=false` restores the database only.
    #[serde(default = "restore_config_default")]
    config: bool,
}

/// Query string of `POST /api/v1/backups/restore/apply`.
#[derive(Debug, Deserialize)]
struct ApplyRestoreQuery {
    /// Restore the staged backup's `config.toml` (its settings) too. On by
    /// default; `config=false` restores the database only.
    #[serde(default = "restore_config_default")]
    config: bool,
}

fn restore_config_default() -> bool {
    true
}

/// Confirms the staged restore: promotes it to the name `main.rs`'s startup
/// check acts on, then, when running under systemd, exits so the service
/// manager restarts the process and the swap happens. Without systemd there is
/// nothing to restart the process, so the restore is confirmed and the
/// operator restarts the BBS themselves; the swap then happens on that start.
/// The response says which of the two happened in `restart_required`.
/// Taking the lock guard by reference makes holding `restore_lock` a
/// compile-time requirement of every caller.
///
/// The work runs in a spawned task: a client that disconnects mid-request
/// drops the handler's future, and dropping it between promoting the file
/// and scheduling the exit would leave a confirmed restore armed with the
/// process still running, to be applied by some later unrelated restart.
async fn confirm_staged_restore(
    state: &Arc<AppState>,
    caller: &CurrentUser,
    data_dir: &str,
    include_config: bool,
    _restore_guard: &tokio::sync::MutexGuard<'_, ()>,
) -> Response {
    let state = Arc::clone(state);
    let caller = caller.clone();
    let data_dir = data_dir.to_owned();
    match tokio::spawn(async move {
        confirm_staged_restore_now(&state, &caller, &data_dir, include_config).await
    })
    .await
    {
        Ok(response) => response,
        Err(e) => server_error(&format!("confirming the restore: {e}")),
    }
}

/// The body of `confirm_staged_restore`, run to completion in its own task.
async fn confirm_staged_restore_now(
    state: &AppState,
    caller: &CurrentUser,
    data_dir: &str,
    include_config: bool,
) -> Response {
    if let Err(e) = state
        .host
        .admin_apply_staged_restore_with(data_dir, include_config)
        .await
    {
        return (
            StatusCode::BAD_REQUEST,
            Json(json_error(&format!(
                "the staged restore could not be confirmed: {e}"
            ))),
        )
            .into_response();
    }

    let _ = state
        .host
        .admin_write_audit(
            &format!("web:{}", caller.username),
            "restore_applied",
            None,
            Some(if include_config {
                "settings (config.toml) restored too, when the backup has them"
            } else {
                "database only; settings not restored"
            }),
        )
        .await;

    if std::env::var("INVOCATION_ID").is_err() {
        tracing::warn!(
            "web admin: database restore confirmed — not running under systemd, \
             restart the BBS to apply it"
        );
        return Json(serde_json::json!({
            "message": "restore confirmed — not running under systemd, so restart \
                        the BBS yourself to apply it",
            "restart_required": true
        }))
        .into_response();
    }

    tracing::warn!("web admin: database restore confirmed — exiting to apply it on restart");
    state.restore_confirmed.store(true, Ordering::SeqCst);
    tokio::spawn(async {
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        std::process::exit(1);
    });

    (
        StatusCode::ACCEPTED,
        Json(serde_json::json!({
            "message": "restore applying — service is restarting",
            "restart_required": false
        })),
    )
        .into_response()
}

/// `POST /api/v1/backups/:filename/restore` — validates a backup that is
/// already in the backup directory and stages it for restore, so a sysop can
/// restore it straight from the Backups page without downloading and
/// re-uploading it (issue #309). On its own it does NOT confirm anything:
/// the destructive step stays the separate `api_apply_restore` call
/// (issue #195). With `?apply=true` (only `true` or `false` parse) it also
/// confirms the restore before returning, under the same lock hold, so a
/// concurrent web upload or stage can't slip a different database in between
/// the two steps; that is what the Backups page uses. The lock is in-process,
/// so it does not cover the CLI's `restore stage`, which is a separate process.
///
/// The backup is copied into the data directory first and the copy is what
/// gets staged, because `Database::stage_restore` consumes the file it is
/// given (it renames it into place and may rewrite it while extracting a
/// zip). The original stays in the backup directory untouched. Symlinks are
/// not followed, and files above the same 2 GiB cap as the upload endpoint
/// are refused (use `supply-drop-bbs restore stage` for those).
async fn api_stage_backup_restore(
    State(state): State<Arc<AppState>>,
    Extension(caller): Extension<CurrentUser>,
    Path(filename): Path<String>,
    Query(query): Query<StageBackupQuery>,
) -> Response {
    if caller.permission_level < 100 {
        return (StatusCode::FORBIDDEN, Json(json_error("sysop required"))).into_response();
    }
    if !backup_filename_is_safe(&filename) {
        return (
            StatusCode::BAD_REQUEST,
            Json(json_error("invalid filename")),
        )
            .into_response();
    }
    // The two kinds of file the backup list returns.
    if !is_backup_file_name(&filename) {
        return (
            StatusCode::BAD_REQUEST,
            Json(json_error("only .db and .zip backups can be restored")),
        )
            .into_response();
    }
    let Some(backup_dir) = state.backup_dir() else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json_error("backup_dir not configured")),
        )
            .into_response();
    };
    let Some(data_dir) = state.data_dir() else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json_error("data_dir not configured")),
        )
            .into_response();
    };
    // Same lock as the upload and confirm handlers: they all share the one
    // pending_restore.staged.db path.
    let restore_guard = state.restore_lock.lock().await;
    if state.restore_confirmed.load(Ordering::SeqCst) {
        return restore_already_confirmed();
    }

    let source = std::path::Path::new(&backup_dir).join(&filename);
    if let Err(e) = state
        .host
        .admin_stage_backup_restore(&source.to_string_lossy(), &data_dir)
        .await
    {
        return match e {
            HostError::NotFound(_) => {
                (StatusCode::NOT_FOUND, Json(json_error("backup not found"))).into_response()
            }
            HostError::PreconditionFailed(msg) => {
                (StatusCode::BAD_REQUEST, Json(json_error(&msg))).into_response()
            }
            HostError::Internal(msg) => server_error(&msg),
            other => (
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(json_error(&other.to_string())),
            )
                .into_response(),
        };
    }

    let _ = state
        .host
        .admin_write_audit(
            &format!("web:{}", caller.username),
            "restore_staged",
            Some(&filename),
            None,
        )
        .await;

    if query.apply {
        return confirm_staged_restore(&state, &caller, &data_dir, query.config, &restore_guard)
            .await;
    }
    Json(serde_json::json!({
        "message": "backup validated and staged — confirm it with \
                    POST /api/v1/backups/restore/apply"
    }))
    .into_response()
}

/// axum's own default multipart/request body limit is 2 MiB — far too small
/// for a real database backup. This route raises it just for itself (not
/// the whole API) to a generous ceiling; the endpoint is sysop-gated, so the
/// only downside of a large cap is disk/memory use by an already-trusted
/// operator, not an unauthenticated DoS surface.
const RESTORE_UPLOAD_MAX_BYTES: usize = bbs_core::restore_stage::WEB_RESTORE_MAX_BYTES as usize;

/// How much of an upload is written between free-space checks.
const SPACE_RECHECK_BYTES: u64 = bbs_core::disk_space::RECHECK_INTERVAL_BYTES;

/// `POST /api/v1/backups/restore` — accepts a multipart file upload,
/// validates it as a restorable database WITHOUT touching the live one, and
/// stages it for restore on next startup. Does NOT restart the process —
/// call `api_apply_restore` (`POST /api/v1/backups/restore/apply`)
/// separately once the sysop has confirmed (issue #195: upload and the
/// destructive restart are deliberately two separate steps).
///
/// Accepts either a raw `.db` file or the `.zip` bundle `api_trigger_backup`
/// produces (single `.db` entry, optional `config.toml`) — `api_trigger_backup`
/// never offers a raw `.db` for download, only the zip, so a zip-only
/// validator would reject every backup this same page ever produces.
/// Zip detection and extraction live in `Database::stage_restore` (bbs-core)
/// rather than here, so the CLI `restore` subcommand shares the same logic
/// without depending on bbs-web.
async fn api_upload_restore(
    State(state): State<Arc<AppState>>,
    Extension(caller): Extension<CurrentUser>,
    mut multipart: Multipart,
) -> Response {
    if caller.permission_level < 100 {
        return (StatusCode::FORBIDDEN, Json(json_error("sysop required"))).into_response();
    }
    let data_dir = match state.data_dir() {
        Some(d) => d,
        None => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json_error("data_dir not configured")),
            )
                .into_response()
        }
    };
    // A cheap early answer. The lock that keeps uploads and confirms from
    // interleaving on the shared pending_restore.staged.db path is taken only
    // once the body has arrived (below): holding it while a slow or stalled
    // client trickles a multi-GiB body would block every other restore request
    // for as long as that client cares to take.
    if state.restore_confirmed.load(Ordering::SeqCst) {
        return restore_already_confirmed();
    }
    // The size isn't known up front (multipart), so at least refuse to start
    // on a disk that is already short of room.
    if let Err(msg) = bbs_core::disk_space::ensure_free_space(std::path::Path::new(&data_dir), 0) {
        return (StatusCode::INSUFFICIENT_STORAGE, Json(json_error(&msg))).into_response();
    }

    let field = match multipart.next_field().await {
        Ok(Some(f)) => f,
        Ok(None) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json_error("no file in upload")),
            )
                .into_response()
        }
        Err(e) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json_error(&format!("reading upload: {e}"))),
            )
                .into_response()
        }
    };
    // Streamed to a private file in data_dir (not the system temp dir) so the
    // rename stage_restore performs on success lands on the same filesystem
    // and is a fast, atomic move rather than a copy, and so a large upload is
    // never held in memory. stage_restore itself detects and extracts a zip
    // upload, so the bytes are written as they arrive regardless of format.
    // `temp` removes the file on every path where stage_restore doesn't move
    // it: a rejected upload, a failed or cut-off write, a dropped request.
    let (temp, mut file) = match bbs_core::restore_stage::new_private_temp(
        std::path::Path::new(&data_dir),
        "restore_upload_",
    )
    .await
    {
        Ok(t) => t,
        Err(e) => return server_error(&format!("saving upload: {e}")),
    };
    let mut written: u64 = 0;
    let mut next_space_check: u64 = SPACE_RECHECK_BYTES;
    let mut field = field;
    loop {
        let chunk = match field.chunk().await {
            Ok(Some(c)) => c,
            Ok(None) => break,
            Err(e) => {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json_error(&format!("reading upload: {e}"))),
                )
                    .into_response()
            }
        };
        written += chunk.len() as u64;
        if written > bbs_core::restore_stage::WEB_RESTORE_MAX_BYTES {
            return (
                StatusCode::PAYLOAD_TOO_LARGE,
                Json(json_error(
                    "upload is larger than the web UI restores (2 GiB); use \
                     `supply-drop-bbs restore stage <file>` instead",
                )),
            )
                .into_response();
        }
        if let Err(e) = tokio::io::AsyncWriteExt::write_all(&mut file, &chunk).await {
            return server_error(&format!("saving upload: {e}"));
        }
        // The size isn't known up front, so make sure the disk still has room
        // as the data arrives rather than only finding out when a write fails.
        if written >= next_space_check {
            next_space_check = written + SPACE_RECHECK_BYTES;
            if let Err(msg) =
                bbs_core::disk_space::ensure_free_space(std::path::Path::new(&data_dir), 0)
            {
                return (StatusCode::INSUFFICIENT_STORAGE, Json(json_error(&msg))).into_response();
            }
        }
    }
    if let Err(e) = tokio::io::AsyncWriteExt::flush(&mut file).await {
        return server_error(&format!("saving upload: {e}"));
    }
    // On disk before it is validated and renamed into place.
    if let Err(e) = file.sync_all().await {
        return server_error(&format!("saving upload: {e}"));
    }
    drop(file);

    // Now serialise with other uploads and confirms; see the note above.
    let _restore_guard = state.restore_lock.lock().await;
    if state.restore_confirmed.load(Ordering::SeqCst) {
        return restore_already_confirmed();
    }

    let result = state
        .host
        .admin_stage_restore(&temp.path().to_string_lossy(), &data_dir)
        .await;

    match result {
        Ok(()) => {
            let _ = state
                .host
                .admin_write_audit(
                    &format!("web:{}", caller.username),
                    "restore_staged",
                    None,
                    None,
                )
                .await;
            Json(serde_json::json!({
                "message": "upload validated and staged — call restore to apply it"
            }))
            .into_response()
        }
        Err(e) => (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json_error(&e.to_string())),
        )
            .into_response(),
    }
}

/// `POST /api/v1/backups/restore/apply` — confirms a previously-staged
/// restore (see `api_upload_restore` and `api_stage_backup_restore`) by
/// promoting it from its inert staged name to the name `main.rs`'s startup
/// check actually looks for (`admin_apply_staged_restore`), then exits the
/// process so systemd's `Restart=always` brings up a fresh instance that
/// performs the swap. Outside systemd nothing would restart the process, so
/// it confirms and leaves the restart to the operator (see
/// `confirm_staged_restore`). Under systemd it uses `api_restart`'s
/// delayed-exit pattern, since the safe way to apply a restore and the safe way
/// to restart the service are the same mechanism (issue #195). Before this
/// change it refused with a 400 outside systemd without confirming anything,
/// so a manual restart applied nothing.
///
/// Confirming and staging are deliberately two different filesystem states:
/// an earlier version of this feature staged directly under the name
/// `main.rs` watches for, which meant ANY unrelated restart between upload
/// and confirmation — a crash, an operator restarting the service for an
/// unrelated reason, systemd firing `Restart=always` after any exit —
/// silently applied a restore nobody had confirmed yet.
async fn api_apply_restore(
    State(state): State<Arc<AppState>>,
    Extension(caller): Extension<CurrentUser>,
    Query(query): Query<ApplyRestoreQuery>,
) -> Response {
    if caller.permission_level < 100 {
        return (StatusCode::FORBIDDEN, Json(json_error("sysop required"))).into_response();
    }
    let data_dir = match state.data_dir() {
        Some(d) => d,
        None => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json_error("data_dir not configured")),
            )
                .into_response()
        }
    };
    // Same lock api_upload_restore holds, so a confirm can't run while an
    // upload is still mid-validate/rename against the same staged path.
    let restore_guard = state.restore_lock.lock().await;
    if state.restore_confirmed.load(Ordering::SeqCst) {
        return restore_already_confirmed();
    }

    confirm_staged_restore(&state, &caller, &data_dir, query.config, &restore_guard).await
}

// ── Domain event formatting ───────────────────────────────────────────────────

fn format_domain_event(event: &DomainEvent) -> String {
    match event {
        DomainEvent::SessionCreated { session, transport } => {
            format!("[session] #{} created via {transport}", session.as_u64())
        }
        DomainEvent::SessionAuthenticated { session, user } => {
            format!("[auth] #{} authenticated as {user}", session.as_u64())
        }
        DomainEvent::SessionEnded { session, reason } => {
            format!("[session] #{} ended: {reason}", session.as_u64())
        }
        DomainEvent::MessagePosted {
            sender,
            recipient,
            message_id,
        } => {
            let dest = match recipient {
                MessageRecipient::Room(r) => format!("#{r}"),
                MessageRecipient::Direct(u) => format!("@{u}"),
                _ => "?".to_owned(),
            };
            format!("[msg] #{message_id} from {sender} to {dest}")
        }
        DomainEvent::UserCreated { user } => format!("[user] {user} registered"),
        DomainEvent::UserValidated { user } => format!("[user] {user} validated"),
        DomainEvent::CommandExecuted {
            session,
            command,
            user,
        } => {
            let who = user
                .as_ref()
                .map(|u| u.as_str().to_owned())
                .unwrap_or_else(|| format!("#{}", session.as_u64()));
            format!("[cmd] {who} → {command}")
        }
        _ => format!("[event] {event:?}"),
    }
}

// ── SPA fallback ──────────────────────────────────────────────────────────────

async fn spa_handler(uri: axum::http::Uri) -> Response {
    let path = uri.path().trim_start_matches('/');

    if let Some(asset) = StaticFiles::get(path) {
        let mime = mime_guess::from_path(path)
            .first_or_octet_stream()
            .to_string();
        return ([(header::CONTENT_TYPE, mime)], asset.data).into_response();
    }

    match StaticFiles::get("index.html") {
        Some(index) => (
            [(header::CONTENT_TYPE, "text/html; charset=utf-8")],
            index.data,
        )
            .into_response(),
        None => (
            StatusCode::NOT_FOUND,
            "web admin not built — run `npm run build` in crates/bbs-web/web/",
        )
            .into_response(),
    }
}

// ── Serde helpers ─────────────────────────────────────────────────────────────

/// Deserializer for a PATCH field that must distinguish "omitted" from
/// "explicitly null" — e.g. `Option<Option<T>>` fields where `null` means
/// "clear this value" and an absent key means "leave it unchanged" (issue
/// #194). A plain `Option<T>` field cannot make this distinction: serde_json
/// maps both an absent key and an explicit JSON `null` to Rust `None`. Paired
/// with `#[serde(default, deserialize_with = "deserialize_some")]`, this
/// produces `None` when the key is absent (via `#[serde(default)]`) and
/// `Some(inner)` — where `inner` is itself `None` for JSON `null` or
/// `Some(value)` for a present value — whenever the key is present at all.
fn deserialize_some<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    T: Deserialize<'de>,
    D: Deserializer<'de>,
{
    Deserialize::deserialize(deserializer).map(Some)
}

// ── Error helpers ─────────────────────────────────────────────────────────────

fn json_error(msg: &str) -> serde_json::Value {
    serde_json::json!({ "error": { "message": msg } })
}

fn server_error(internal_msg: &str) -> Response {
    warn!("admin API internal error: {internal_msg}");
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(json_error("internal server error")),
    )
        .into_response()
}

// ── Plugin registry helpers ───────────────────────────────────────────────────

fn registry_unavailable() -> Response {
    (
        StatusCode::NOT_IMPLEMENTED,
        Json(json_error("process plugin registry not available")),
    )
        .into_response()
}

fn registry_err(e: RegistryError) -> Response {
    let status = match &e {
        RegistryError::NotFound(_) => StatusCode::NOT_FOUND,
        RegistryError::AlreadyExists(_) => StatusCode::CONFLICT,
        RegistryError::NotRunning(_) => StatusCode::CONFLICT,
        RegistryError::InvalidConfig(_) => StatusCode::BAD_REQUEST,
        _ => StatusCode::INTERNAL_SERVER_ERROR,
    };
    (status, Json(json_error(&e.to_string()))).into_response()
}

// ── Plugin handlers ───────────────────────────────────────────────────────────

async fn api_list_plugins(
    State(state): State<Arc<AppState>>,
    Extension(user): Extension<CurrentUser>,
) -> Response {
    if user.permission_level < 100 {
        return (StatusCode::FORBIDDEN, Json(json_error("sysop required"))).into_response();
    }
    let registry = { state.plugin_registry.lock().expect("poisoned").clone() };
    let Some(registry) = registry else {
        return registry_unavailable();
    };
    Json(registry.list_plugins().await).into_response()
}

#[derive(Deserialize)]
struct AddPluginBody {
    name: String,
    command: String,
    #[serde(default)]
    args: Vec<String>,
    #[serde(default = "default_true")]
    enabled: bool,
    #[serde(default = "default_true")]
    restart_on_crash: bool,
    #[serde(default = "default_restart_delay")]
    restart_delay_secs: u64,
}

fn default_true() -> bool {
    true
}
fn default_restart_delay() -> u64 {
    5
}

async fn api_add_plugin(
    State(state): State<Arc<AppState>>,
    Extension(user): Extension<CurrentUser>,
    Json(body): Json<AddPluginBody>,
) -> Response {
    if user.permission_level < 100 {
        return (StatusCode::FORBIDDEN, Json(json_error("sysop required"))).into_response();
    }
    let registry = { state.plugin_registry.lock().expect("poisoned").clone() };
    let Some(registry) = registry else {
        return registry_unavailable();
    };
    let cfg = ProcessPluginConfig {
        name: body.name,
        command: body.command,
        args: body.args,
        enabled: body.enabled,
        restart_on_crash: body.restart_on_crash,
        restart_delay_secs: body.restart_delay_secs,
    };
    match registry.add_plugin(cfg).await {
        Ok(()) => {
            let _ = state
                .host
                .admin_write_audit(
                    &format!("web:{}", user.username),
                    "add_plugin",
                    Some(
                        &registry
                            .list_plugins()
                            .await
                            .last()
                            .map(|p| p.name.clone())
                            .unwrap_or_default(),
                    ),
                    None,
                )
                .await;
            (StatusCode::CREATED, Json(serde_json::json!({ "ok": true }))).into_response()
        }
        Err(e) => registry_err(e),
    }
}

async fn api_remove_plugin(
    State(state): State<Arc<AppState>>,
    Extension(user): Extension<CurrentUser>,
    Path(name): Path<String>,
) -> Response {
    if user.permission_level < 100 {
        return (StatusCode::FORBIDDEN, Json(json_error("sysop required"))).into_response();
    }
    let registry = { state.plugin_registry.lock().expect("poisoned").clone() };
    let Some(registry) = registry else {
        return registry_unavailable();
    };
    match registry.remove_plugin(&name).await {
        Ok(()) => {
            let _ = state
                .host
                .admin_write_audit(
                    &format!("web:{}", user.username),
                    "remove_plugin",
                    Some(&name),
                    None,
                )
                .await;
            Json(serde_json::json!({ "ok": true })).into_response()
        }
        Err(e) => registry_err(e),
    }
}

#[derive(Deserialize)]
struct UpdatePluginBody {
    enabled: Option<bool>,
}

async fn api_update_plugin(
    State(state): State<Arc<AppState>>,
    Extension(user): Extension<CurrentUser>,
    Path(name): Path<String>,
    Json(body): Json<UpdatePluginBody>,
) -> Response {
    if user.permission_level < 100 {
        return (StatusCode::FORBIDDEN, Json(json_error("sysop required"))).into_response();
    }
    let registry = { state.plugin_registry.lock().expect("poisoned").clone() };
    let Some(registry) = registry else {
        return registry_unavailable();
    };
    if let Some(enabled) = body.enabled {
        if let Err(e) = registry.set_enabled(&name, enabled).await {
            return registry_err(e);
        }
        let _ = state
            .host
            .admin_write_audit(
                &format!("web:{}", user.username),
                if enabled {
                    "enable_plugin"
                } else {
                    "disable_plugin"
                },
                Some(&name),
                None,
            )
            .await;
    }
    Json(serde_json::json!({ "ok": true })).into_response()
}

async fn api_restart_plugin(
    State(state): State<Arc<AppState>>,
    Extension(user): Extension<CurrentUser>,
    Path(name): Path<String>,
) -> Response {
    if user.permission_level < 100 {
        return (StatusCode::FORBIDDEN, Json(json_error("sysop required"))).into_response();
    }
    let registry = { state.plugin_registry.lock().expect("poisoned").clone() };
    let Some(registry) = registry else {
        return registry_unavailable();
    };
    match registry.restart_plugin(&name).await {
        Ok(()) => {
            let _ = state
                .host
                .admin_write_audit(
                    &format!("web:{}", user.username),
                    "restart_plugin",
                    Some(&name),
                    None,
                )
                .await;
            Json(serde_json::json!({ "ok": true })).into_response()
        }
        Err(e) => registry_err(e),
    }
}

#[derive(Deserialize)]
struct PluginLogsQuery {
    #[serde(default = "default_log_lines")]
    lines: usize,
}

fn default_log_lines() -> usize {
    50
}

async fn api_plugin_logs(
    State(state): State<Arc<AppState>>,
    Extension(user): Extension<CurrentUser>,
    Path(name): Path<String>,
    Query(q): Query<PluginLogsQuery>,
) -> Response {
    if user.permission_level < 100 {
        return (StatusCode::FORBIDDEN, Json(json_error("sysop required"))).into_response();
    }
    let registry = { state.plugin_registry.lock().expect("poisoned").clone() };
    let Some(registry) = registry else {
        return registry_unavailable();
    };
    match registry.get_logs(&name, q.lines.min(500)).await {
        Ok(lines) => Json(serde_json::json!({ "lines": lines })).into_response(),
        Err(e) => registry_err(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bbs_plugin_api::testing::{MockHost, MockMeshtasticCall};

    fn test_state() -> (Arc<AppState>, Arc<MockHost>) {
        let mock = Arc::new(MockHost::new());
        let host: Arc<dyn Host> = mock.clone();
        let state = Arc::new(AppState::new(host, WebConfig::default()));
        (state, mock)
    }

    fn sysop() -> CurrentUser {
        CurrentUser {
            username: "sysop".into(),
            permission_level: 100,
        }
    }

    fn regular_user() -> CurrentUser {
        CurrentUser {
            username: "alice".into(),
            permission_level: 10,
        }
    }

    async fn body_json(response: Response) -> serde_json::Value {
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("reading response body");
        serde_json::from_slice(&bytes).expect("response body is valid JSON")
    }

    fn dummy_key(n: u8) -> [u8; 32] {
        let mut k = [0u8; 32];
        k[0] = n;
        k
    }

    /// Web state over a real host and database, with two sysops, so an
    /// account can be changed behind the web layer's back the way the CLI or
    /// the BBS's own commands change it. (#380)
    async fn real_host_state() -> (Arc<AppState>, tempfile::NamedTempFile) {
        let (state, _db, file) = real_host_state_with_db().await;
        (state, file)
    }

    /// As [`real_host_state`], keeping a handle on the database for a test
    /// that has to write what the host's own admin methods won't.
    async fn real_host_state_with_db(
    ) -> (Arc<AppState>, bbs_core::Database, tempfile::NamedTempFile) {
        let db_file = tempfile::NamedTempFile::new().unwrap();
        let db = bbs_core::Database::open(&db_file.path().to_string_lossy())
            .await
            .expect("open database");
        let host: Arc<dyn Host> = Arc::new(bbs_core::BbsHost::new(db.clone()));
        let state = Arc::new(AppState::new(host, WebConfig::default()));
        for name in ["root", "other"] {
            state
                .host
                .admin_create_user(name, "pass1234", 100)
                .await
                .unwrap();
        }
        (state, db, db_file)
    }

    /// #420: PATCH accepts `read_order`, the list returns it, the change is
    /// audited, bad values and the Mail room are rejected.
    #[tokio::test]
    async fn room_read_order_is_settable_listed_and_audited() {
        let (state, _file) = real_host_state().await;
        let patch = |id: i64, json: &str| {
            let state = state.clone();
            let body: UpdateRoomBody = serde_json::from_str(json).unwrap();
            async move { api_update_room(State(state), Extension(sysop()), Path(id), Json(body)).await }
        };

        // Default is oldest_first.
        let listed = body_json(api_list_rooms(State(state.clone())).await).await;
        assert!(listed
            .as_array()
            .unwrap()
            .iter()
            .all(|r| r["read_order"] == "oldest_first"));

        let resp = patch(1, r#"{"read_order":"newest_first"}"#).await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(body_json(resp).await["read_order"], "newest_first");
        let listed = body_json(api_list_rooms(State(state.clone())).await).await;
        let lobby = &listed.as_array().unwrap()[0];
        assert_eq!(lobby["id"], 1);
        assert_eq!(lobby["read_order"], "newest_first");

        let log = state
            .host
            .admin_audit_log(10, 0, Some("edit_room"))
            .await
            .unwrap();
        assert!(log.iter().any(|e| e.target.as_deref() == Some("Lobby")
            && e.detail.as_deref() == Some("read_order=newest_first")));

        // Combined with another field.
        let resp = patch(1, r#"{"read_only":false,"read_order":"oldest_first"}"#).await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(body_json(resp).await["read_order"], "oldest_first");
        // The audit detail lists every field the PATCH changed.
        let log = state
            .host
            .admin_audit_log(10, 0, Some("edit_room"))
            .await
            .unwrap();
        assert!(
            log.iter()
                .any(|e| e.detail.as_deref() == Some("read_only=false, read_order=oldest_first")),
            "{log:?}"
        );
        // An edit that leaves read_order alone does not mention it.
        let resp = patch(1, r#"{"min_permission_level":0}"#).await;
        assert_eq!(resp.status(), StatusCode::OK);
        let log = state
            .host
            .admin_audit_log(10, 0, Some("edit_room"))
            .await
            .unwrap();
        assert!(
            log.iter()
                .any(|e| e.detail.as_deref() == Some("min_permission_level=0")),
            "{log:?}"
        );

        // Bad value, Mail room, unknown room.
        assert_eq!(
            patch(1, r#"{"read_order":"sideways"}"#).await.status(),
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            patch(2, r#"{"read_order":"newest_first"}"#).await.status(),
            StatusCode::UNPROCESSABLE_ENTITY
        );
        // A non-sysop may not.
        let denied = api_update_room(
            State(state.clone()),
            Extension(regular_user()),
            Path(1),
            Json(serde_json::from_str(r#"{"read_order":"newest_first"}"#).unwrap()),
        )
        .await;
        assert_eq!(denied.status(), StatusCode::FORBIDDEN);
    }

    async fn level_of(state: &AppState, token: &str) -> Option<u8> {
        match state.authorize(token).await {
            Authorized::Yes(u) => Some(u.permission_level),
            Authorized::No => None,
            Authorized::Unavailable => panic!("the host should have answered"),
        }
    }

    /// A ban applied through the host directly, as the CLI does, ends the web
    /// session on its next request. It used to last out the 12-hour TTL.
    #[tokio::test]
    async fn a_ban_made_elsewhere_ends_the_web_session() {
        let (state, _db) = real_host_state().await;
        let token = state.create_session("root".into(), 100);
        assert_eq!(level_of(&state, &token).await, Some(100));

        state
            .host
            .admin_update_user("root", Some(1), None)
            .await
            .unwrap();

        assert_eq!(level_of(&state, &token).await, None);
        assert!(
            state.cached_session(&token).is_none(),
            "the session should be gone, not just refused once"
        );
    }

    #[tokio::test]
    async fn a_suspension_made_elsewhere_ends_the_web_session() {
        let (state, _db) = real_host_state().await;
        let token = state.create_session("root".into(), 100);
        state.host.admin_suspend_user("root", 2).await.unwrap();
        assert_eq!(level_of(&state, &token).await, None);
    }

    #[tokio::test]
    async fn a_deletion_made_elsewhere_ends_the_web_session() {
        let (state, _db) = real_host_state().await;
        let token = state.create_session("root".into(), 100);
        state
            .host
            .admin_update_user("root", Some(2), None)
            .await
            .unwrap();
        assert_eq!(level_of(&state, &token).await, None);
    }

    /// A demotion made elsewhere is picked up on the next request: to Aide it
    /// narrows the session, below Aide (which web login requires) it ends it.
    #[tokio::test]
    async fn a_demotion_made_elsewhere_reaches_the_web_session() {
        let (state, _db) = real_host_state().await;
        let token = state.create_session("root".into(), 100);

        state
            .host
            .admin_update_user("root", None, Some(50))
            .await
            .unwrap();
        assert_eq!(level_of(&state, &token).await, Some(50));
        assert_eq!(
            state.cached_session(&token).map(|u| u.permission_level),
            Some(50),
            "the cached level should be corrected, not just the answer"
        );

        state
            .host
            .admin_update_user("root", None, Some(10))
            .await
            .unwrap();
        assert_eq!(level_of(&state, &token).await, None);
    }

    /// An elapsed suspension is lifted by the re-check and by web login alike,
    /// so an account can't be let through on one and refused on the other.
    #[tokio::test]
    async fn an_elapsed_suspension_is_lifted_for_web_login_and_re_check_alike() {
        let (state, db, _file) = real_host_state_with_db().await;
        let token = state.create_session("root".into(), 100);
        let id = bbs_core::db::UserStore::get_by_username(
            &db,
            &bbs_plugin_api::Username::new("root").unwrap(),
        )
        .await
        .unwrap()
        .unwrap()
        .id;
        let past = bbs_core::timestamp::Timestamp::from_utc(
            bbs_core::timestamp::Timestamp::now().as_offset_datetime() - time::Duration::hours(1),
        );
        bbs_core::db::UserStore::suspend(&db, id, past)
            .await
            .unwrap();

        assert_eq!(level_of(&state, &token).await, Some(100));
        assert_eq!(
            state
                .host
                .admin_verify_credentials("root", "pass1234")
                .await
                .unwrap(),
            PermissionLevel::Sysop
        );
    }

    /// Only the changed account's sessions go.
    #[tokio::test]
    async fn banning_one_account_leaves_other_web_sessions_alone() {
        let (state, _db) = real_host_state().await;
        let root = state.create_session("root".into(), 100);
        let other = state.create_session("other".into(), 100);
        state
            .host
            .admin_update_user("root", Some(1), None)
            .await
            .unwrap();
        assert_eq!(level_of(&state, &root).await, None);
        assert_eq!(level_of(&state, &other).await, Some(100));
    }

    /// The cached level is never the answer on its own: an account the host
    /// doesn't vouch for is refused, and one it does is served at the level
    /// the host gives, not the cached one.
    #[tokio::test]
    async fn the_host_answer_decides_not_the_cache() {
        let (state, mock) = test_state();
        let token = state.create_session("sysop".into(), 100);
        assert_eq!(level_of(&state, &token).await, None);

        let token = state.create_session("sysop".into(), 100);
        mock.set_account_level("sysop", Some(PermissionLevel::Aide));
        assert_eq!(level_of(&state, &token).await, Some(50));
    }

    /// A host that can't answer refuses the request but keeps the session,
    /// so a transient storage error neither serves a revoked session nor
    /// signs a sysop out.
    #[tokio::test]
    async fn an_unavailable_host_refuses_without_signing_out() {
        struct Silent(MockHost);
        #[async_trait]
        impl Host for Silent {
            async fn create_session(
                &self,
                t: &'static str,
            ) -> Result<bbs_plugin_api::SessionId, HostError> {
                self.0.create_session(t).await
            }
            async fn end_session(&self, s: bbs_plugin_api::SessionId) -> Result<(), HostError> {
                self.0.end_session(s).await
            }
            async fn permission_ctx(
                &self,
                s: bbs_plugin_api::SessionId,
            ) -> Result<bbs_plugin_api::PermissionCtx, HostError> {
                self.0.permission_ctx(s).await
            }
            async fn process_command(
                &self,
                s: bbs_plugin_api::SessionId,
                c: bbs_plugin_api::Command,
            ) -> Result<bbs_plugin_api::Response, HostError> {
                self.0.process_command(s, c).await
            }
            fn events(&self) -> broadcast::Receiver<DomainEvent> {
                self.0.events()
            }
            fn advert_bus(&self) -> Arc<bbs_plugin_api::advert::AdvertBus> {
                self.0.advert_bus()
            }
            fn node_location(&self) -> Option<(f64, f64)> {
                self.0.node_location()
            }
            async fn admin_account_level(
                &self,
                _: &str,
            ) -> Result<Option<PermissionLevel>, HostError> {
                Err(HostError::Storage("database is locked".into()))
            }
        }
        let host: Arc<dyn Host> = Arc::new(Silent(MockHost::new()));
        let state = Arc::new(AppState::new(host, WebConfig::default()));
        let token = state.create_session("sysop".into(), 100);
        assert!(matches!(
            state.authorize(&token).await,
            Authorized::Unavailable
        ));
        assert!(
            state.cached_session(&token).is_some(),
            "the session should survive a failed check"
        );
    }

    /// An open SSE stream passes events through while its session is good and
    /// ends once the session is revoked. Before, it stayed open indefinitely.
    #[tokio::test]
    async fn an_sse_stream_ends_when_its_session_is_revoked() {
        let (state, _db) = real_host_state().await;
        let token = state.create_session("root".into(), 100);
        let events = tokio_stream::iter([Ok::<_, Infallible>(Event::default().data("hello"))])
            .chain(tokio_stream::pending());
        let stream = end_when_revoked_every(
            Arc::clone(&state),
            SessionToken(token.clone()),
            events,
            std::time::Duration::from_millis(20),
        );
        tokio::pin!(stream);

        assert!(
            stream.next().await.is_some(),
            "an event should pass through"
        );
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(200), stream.next())
                .await
                .is_err(),
            "the stream should stay open while the session is good"
        );

        state
            .host
            .admin_update_user("root", Some(1), None)
            .await
            .unwrap();
        let end = tokio::time::timeout(std::time::Duration::from_secs(5), stream.next())
            .await
            .expect("the stream should end once the session is revoked");
        assert!(end.is_none());
    }

    // Issue #194: PATCH bodies that need to distinguish "field omitted" from
    // "field explicitly null" must actually make that distinction through
    // real JSON deserialization — a bug here lives at the serde boundary, so
    // these tests go through `serde_json::from_str`, not a hand-built struct.
    #[test]
    fn access_policy_patch_distinguishes_absent_null_and_present_guest_room() {
        let absent: AccessPolicyPatch = serde_json::from_str(r#"{"require_verify":true}"#)
            .expect("omitting guest_room must still parse");
        assert_eq!(
            absent.guest_room, None,
            "an omitted guest_room must leave the setting unchanged"
        );

        let explicit_null: AccessPolicyPatch =
            serde_json::from_str(r#"{"guest_room":null}"#).expect("explicit null must parse");
        assert_eq!(
            explicit_null.guest_room,
            Some(None),
            "an explicit JSON null must be distinguishable from an omitted \
             key, so the disable-guest-room request actually reaches \
             admin_set_guest_room instead of being silently dropped"
        );

        let set: AccessPolicyPatch = serde_json::from_str(r#"{"guest_room":"Lobby Overflow"}"#)
            .expect("a string value must parse");
        assert_eq!(set.guest_room, Some(Some("Lobby Overflow".to_owned())));
    }

    // Same latent bug, same fix, applied to room descriptions (issue #194's
    // twin case, found during the same investigation).
    #[test]
    fn update_room_body_distinguishes_absent_null_and_present_description() {
        let absent: UpdateRoomBody =
            serde_json::from_str(r#"{"read_only":true}"#).expect("omitting description must parse");
        assert_eq!(absent.description, None);

        let explicit_null: UpdateRoomBody =
            serde_json::from_str(r#"{"description":null}"#).expect("explicit null must parse");
        assert_eq!(
            explicit_null.description,
            Some(None),
            "clearing a room's description must reach admin_update_room as \
             Some(None), not be indistinguishable from an omitted field"
        );

        let set: UpdateRoomBody = serde_json::from_str(r#"{"description":"Ops channel"}"#)
            .expect("a string value must parse");
        assert_eq!(set.description, Some(Some("Ops channel".to_owned())));
    }

    // Same bug, same fix, applied to the two GPS location fields in
    // PATCH /api/v1/config (issue #194's other twin).
    #[test]
    fn config_patch_distinguishes_absent_null_and_present_location() {
        let absent: ConfigPatch =
            serde_json::from_str(r#"{"bbs_name":"Node"}"#).expect("omitting location must parse");
        assert_eq!(absent.location_latitude, None);
        assert_eq!(absent.location_longitude, None);

        let explicit_null: ConfigPatch =
            serde_json::from_str(r#"{"location_latitude":null,"location_longitude":null}"#)
                .expect("explicit null must parse");
        assert_eq!(
            explicit_null.location_latitude,
            Some(None),
            "unchecking \"use my location\" must reach the handler as Some(None), \
             not be indistinguishable from an omitted field"
        );
        assert_eq!(explicit_null.location_longitude, Some(None));

        let set: ConfigPatch =
            serde_json::from_str(r#"{"location_latitude":45.5,"location_longitude":-122.6}"#)
                .expect("numeric values must parse");
        assert_eq!(set.location_latitude, Some(Some(45.5)));
        assert_eq!(set.location_longitude, Some(Some(-122.6)));
    }

    // supply-drop-bbs#225: a name that fits without location can silently
    // stop advertising the instant location-sharing turns on, with no error
    // anywhere in the sending stack. These tests cover the four ways a PATCH
    // request can produce that combination — changing the name alone,
    // changing the sharing toggle alone, changing the coordinates alone, and
    // touching nothing (so it's purely what's already on disk) — since each
    // must be caught from whichever field the request actually touches, by
    // falling back to what's already on disk for the rest.
    mod effective_advert_name_sharing_tests {
        use super::*;

        fn empty_patch() -> ConfigPatch {
            serde_json::from_str("{}").expect("an empty body must parse")
        }

        fn doc_with(toml: &str) -> toml_edit::DocumentMut {
            toml.parse().expect("test fixture TOML must parse")
        }

        #[test]
        fn falls_back_entirely_to_disk_when_patch_touches_nothing() {
            let doc = doc_with(
                "[bbs]\nname = \"Mesh America BBS\"\n\
                 [location]\nlatitude = 1.0\nlongitude = 2.0\nshare_in_advert = true\n",
            );
            let (name, sharing) = effective_advert_name_sharing(&empty_patch(), &doc);
            assert_eq!(name, "Mesh America BBS");
            assert!(sharing);
        }

        // An empty (or [bbs]/[location]-less) config.toml is a first-class
        // supported shape — config::load()'s own doc comment says so — not a
        // corrupted-file edge case. doc["bbs"]["name"] bracket indexing
        // panics on a missing key; a `.get()` chain doesn't. This must not
        // regress back to the panicking form, since a request as ordinary as
        // `PATCH {}` or a single-field patch would reach this exact path.
        #[test]
        fn missing_bbs_and_location_sections_does_not_panic() {
            let doc = doc_with("logging_level = \"INFO\"\n");
            let (name, sharing) = effective_advert_name_sharing(&empty_patch(), &doc);
            // Matches config::default_bbs_name() — never "", which
            // validate_mesh_node_name rejects as Empty.
            assert_eq!(name, "Supply Drop BBS");
            assert!(!sharing);
        }

        #[test]
        fn unrelated_field_patch_against_missing_sections_does_not_panic() {
            // The exact shape of a real caller: a patch that only touches an
            // unrelated field (logging_level), against a config that has
            // never had [bbs]/[location] written to it.
            let doc = doc_with("logging_level = \"INFO\"\n");
            let patch: ConfigPatch = serde_json::from_str(r#"{"logging_level":"DEBUG"}"#).unwrap();
            let (name, sharing) = effective_advert_name_sharing(&patch, &doc);
            assert_eq!(name, "Supply Drop BBS");
            assert!(!sharing);
            // And the fallback name must itself be a name validate_mesh_node_name
            // accepts, or every such patch would be permanently rejected.
            assert!(bbs_core::mesh_name::validate_mesh_node_name(&name, sharing).is_ok());
        }

        #[test]
        fn patched_name_alone_is_checked_against_disk_sharing_state() {
            // The request only changes the name; share_in_advert=true and a
            // location are already on disk, so the *new* name must be
            // checked against the tighter 23-byte with-location budget, even
            // though this request never touches location at all.
            let doc = doc_with(
                "[bbs]\nname = \"short\"\n\
                 [location]\nlatitude = 1.0\nlongitude = 2.0\nshare_in_advert = true\n",
            );
            let patch: ConfigPatch =
                serde_json::from_str(r#"{"bbs_name":"🇺🇸 Mesh America BBS"}"#).unwrap();
            let (name, sharing) = effective_advert_name_sharing(&patch, &doc);
            assert_eq!(name, "🇺🇸 Mesh America BBS");
            assert!(sharing);
            assert!(bbs_core::mesh_name::validate_mesh_node_name(&name, sharing).is_err());
        }

        #[test]
        fn patched_sharing_toggle_alone_is_checked_against_disk_name() {
            // The request only flips share_in_advert on; the name and
            // coordinates are already on disk. This is the exact scenario
            // `supply-drop-bbs config share-position on` and the web UI
            // checkbox both need to catch.
            let doc = doc_with(
                "[bbs]\nname = \"🇺🇸 Mesh America BBS\"\n\
                 [location]\nlatitude = 1.0\nlongitude = 2.0\nshare_in_advert = false\n",
            );
            let patch: ConfigPatch =
                serde_json::from_str(r#"{"location_share_in_advert":true}"#).unwrap();
            let (name, sharing) = effective_advert_name_sharing(&patch, &doc);
            assert_eq!(name, "🇺🇸 Mesh America BBS");
            assert!(sharing);
            assert!(bbs_core::mesh_name::validate_mesh_node_name(&name, sharing).is_err());
        }

        #[test]
        fn clearing_location_relaxes_the_budget_even_if_sharing_stays_on() {
            // share_in_advert=true on disk, but this request clears the
            // coordinates — an advert can't carry lat/lon it doesn't have,
            // so the name must fall back to the looser no-location budget.
            let doc = doc_with(
                "[bbs]\nname = \"🇺🇸 Mesh America BBS\"\n\
                 [location]\nlatitude = 1.0\nlongitude = 2.0\nshare_in_advert = true\n",
            );
            let patch: ConfigPatch =
                serde_json::from_str(r#"{"location_latitude":null,"location_longitude":null}"#)
                    .unwrap();
            let (name, sharing) = effective_advert_name_sharing(&patch, &doc);
            assert_eq!(name, "🇺🇸 Mesh America BBS");
            assert!(!sharing);
            assert!(bbs_core::mesh_name::validate_mesh_node_name(&name, sharing).is_ok());
        }
    }

    // Same bug, same fix, applied to all seven fields of PATCH
    // /api/v1/radio-config (issue #194's other twin).
    #[test]
    fn radio_config_patch_distinguishes_absent_null_and_present_fields() {
        let absent: RadioConfigPatch =
            serde_json::from_str(r#"{}"#).expect("an empty body must parse");
        assert_eq!(absent.preset, None);
        assert_eq!(absent.frequency_hz, None);
        assert_eq!(absent.bandwidth_hz, None);
        assert_eq!(absent.spreading_factor, None);
        assert_eq!(absent.coding_rate, None);
        assert_eq!(absent.tx_power_dbm, None);
        assert_eq!(absent.path_bytes, None);

        let explicit_null: RadioConfigPatch = serde_json::from_str(
            r#"{"preset":null,"frequency_hz":null,"bandwidth_hz":null,
                "spreading_factor":null,"coding_rate":null,"tx_power_dbm":null,
                "path_bytes":null}"#,
        )
        .expect("explicit null must parse for every field");
        assert_eq!(
            explicit_null.preset,
            Some(None),
            "clearing a radio-config field must reach the handler as Some(None), \
             not be indistinguishable from an omitted field"
        );
        assert_eq!(explicit_null.frequency_hz, Some(None));
        assert_eq!(explicit_null.bandwidth_hz, Some(None));
        assert_eq!(explicit_null.spreading_factor, Some(None));
        assert_eq!(explicit_null.coding_rate, Some(None));
        assert_eq!(explicit_null.tx_power_dbm, Some(None));
        assert_eq!(explicit_null.path_bytes, Some(None));

        let set: RadioConfigPatch = serde_json::from_str(
            r#"{"preset":"LongFast","frequency_hz":915000000,"bandwidth_hz":125000,
                "spreading_factor":9,"coding_rate":5,"tx_power_dbm":20,"path_bytes":2}"#,
        )
        .expect("concrete values must parse");
        assert_eq!(set.preset, Some(Some("LongFast".to_owned())));
        assert_eq!(set.frequency_hz, Some(Some(915_000_000)));
        assert_eq!(set.bandwidth_hz, Some(Some(125_000)));
        assert_eq!(set.spreading_factor, Some(Some(9)));
        assert_eq!(set.coding_rate, Some(Some(5)));
        assert_eq!(set.tx_power_dbm, Some(Some(20)));
        assert_eq!(set.path_bytes, Some(Some(2)));
    }

    async fn radio_patch(config_text: &str, body: &str) -> (StatusCode, serde_json::Value, String) {
        let dir = tempfile::tempdir().unwrap();
        let config_path = dir.path().join("config.toml");
        std::fs::write(&config_path, config_text).unwrap();
        let host: Arc<dyn Host> = Arc::new(MockHost::new());
        let config = WebConfig {
            config_path: Some(config_path.to_str().unwrap().to_owned()),
            ..WebConfig::default()
        };
        let state = Arc::new(AppState::new(host, config));
        let patch: RadioConfigPatch = serde_json::from_str(body).unwrap();
        let resp = api_patch_radio_config(State(state), Extension(sysop()), Json(patch))
            .await
            .into_response();
        let status = resp.status();
        let json = body_json(resp).await;
        (status, json, std::fs::read_to_string(&config_path).unwrap())
    }

    #[tokio::test]
    async fn the_advert_scope_can_be_set_changed_and_cleared_from_the_web() {
        // Set: a leading `#` is dropped, the value is stored as the radio holds it.
        let (status, json, file) =
            radio_patch("[bbs]\nname = \"x\"\n", r##"{"advert_scope":"#usa"}"##).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(json["advert_scope"], "usa");
        assert!(file.contains("advert_scope = \"usa\""), "{file}");

        // Changed, with the response reflecting the file.
        let (_, json, file) = radio_patch(
            "[plugins.mesh]\nadvert_scope = \"usa\"\n",
            r#"{"advert_scope":"west"}"#,
        )
        .await;
        assert_eq!(json["advert_scope"], "west");
        assert!(file.contains("advert_scope = \"west\""), "{file}");

        // Cleared by null or an empty string.
        for body in [r#"{"advert_scope":null}"#, r#"{"advert_scope":"  "}"#] {
            let (status, json, file) =
                radio_patch("[plugins.mesh]\nadvert_scope = \"usa\"\n", body).await;
            assert_eq!(status, StatusCode::OK, "{body}");
            assert!(json["advert_scope"].is_null(), "{body}");
            assert!(!file.contains("advert_scope"), "{body}: {file}");
        }

        // Omitted: left alone.
        let (_, json, file) = radio_patch(
            "[plugins.mesh]\nadvert_scope = \"usa\"\n",
            r#"{"path_bytes":2}"#,
        )
        .await;
        assert_eq!(json["advert_scope"], "usa");
        assert!(file.contains("advert_scope = \"usa\""), "{file}");
    }

    #[tokio::test]
    async fn saving_leaves_the_layout_and_comments_around_advert_scope_alone() {
        // No empty `[plugins]` header is written for a table that only holds
        // `[plugins.mesh]`.
        let (_, _, file) = radio_patch("[bbs]\nname = \"x\"\n", r#"{"advert_scope":"usa"}"#).await;
        assert!(!file.contains("[plugins]\n"), "{file}");
        assert!(
            file.contains("[plugins.mesh]\nadvert_scope = \"usa\""),
            "{file}"
        );

        // A hand-written comment survives a change of value...
        let original = "[plugins.mesh]\n# region for adverts\nadvert_scope = \"usa\" # by hand\n";
        let (_, _, file) = radio_patch(original, r#"{"advert_scope":"west"}"#).await;
        assert_eq!(
            file,
            "[plugins.mesh]\n# region for adverts\nadvert_scope = \"west\" # by hand\n"
        );
        // ...and a save of the same region (however written) touches nothing.
        let original = "[plugins.mesh]\nadvert_scope = \"#usa\" # keep\n";
        let (_, _, file) = radio_patch(original, r#"{"advert_scope":"usa"}"#).await;
        assert_eq!(file, original);
    }

    #[tokio::test]
    async fn a_region_written_as_a_bare_number_is_shown_and_survives_a_save() {
        let (status, json, file) = radio_patch(
            "[plugins.mesh]\nadvert_scope = 2024\n",
            r#"{"path_bytes":2}"#,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(json["advert_scope"], "2024", "shown, not reported as unset");
        assert!(file.contains("advert_scope = 2024"), "{file}");

        // The form sends back what it was shown; that is kept as the same region.
        let (_, json, _) = radio_patch(
            "[plugins.mesh]\nadvert_scope = 2024\n",
            r#"{"advert_scope":"2024"}"#,
        )
        .await;
        assert_eq!(json["advert_scope"], "2024");
    }

    #[tokio::test]
    async fn a_region_name_the_radio_cannot_hold_is_a_400_and_writes_nothing() {
        let original = "[bbs]\nname = \"x\"\n";
        let too_long = format!(r#"{{"advert_scope":"{}"}}"#, "x".repeat(31));
        let with_control = serde_json::json!({ "advert_scope": "a\u{1}b" }).to_string();
        for body in [
            too_long.as_str(),
            r##"{"advert_scope":"#"}"##,
            with_control.as_str(),
        ] {
            let (status, json, file) = radio_patch(original, body).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
            assert!(
                json["error"]["message"]
                    .as_str()
                    .unwrap_or("")
                    .contains("advert_scope"),
                "{json}"
            );
            assert_eq!(file, original, "{body}");
        }
    }

    // The frontend looks up a preset by name (Vec::find) and uses name as a
    // Vue :key. A duplicate name would make the second entry unreachable and
    // collide as a key, both silently.
    #[test]
    fn radio_presets_have_unique_names() {
        let mut names: Vec<&str> = RADIO_PRESETS.iter().map(|p| p.name).collect();
        names.sort_unstable();
        let mut deduped = names.clone();
        deduped.dedup();
        assert_eq!(names, deduped, "RADIO_PRESETS has a duplicate name");
    }

    // T039b: api_adverts's `protected` field reflects AdvertRecord.flags bit 0.
    #[tokio::test]
    async fn api_adverts_reports_protected_field() {
        let (state, mock) = test_state();
        let bus = mock.advert_bus();
        let protected_key = dummy_key(1);
        let unprotected_key = dummy_key(2);
        bus.upsert_contact(
            protected_key,
            "Protected".into(),
            1,
            0,
            0,
            0,
            0,
            0,
            0,
            Vec::new(),
            -1,
            "meshcore",
        );
        bus.upsert(unprotected_key, "Unprotected".into(), 1, 0, 0, "meshcore");
        assert!(matches!(
            bus.mark_favourite_if_eligible(protected_key, |_| true, 350, &[]),
            bbs_plugin_api::FavouriteOutcome::Protected(_)
        ));

        let resp = api_adverts(State(state)).await.into_response();
        let body = body_json(resp).await;
        let entries = body.as_array().expect("array response");
        assert_eq!(entries.len(), 2);

        let by_name: std::collections::HashMap<&str, bool> = entries
            .iter()
            .map(|e| {
                (
                    e["name"].as_str().unwrap(),
                    e["protected"].as_bool().unwrap(),
                )
            })
            .collect();
        assert_eq!(by_name.get("Protected"), Some(&true));
        assert_eq!(by_name.get("Unprotected"), Some(&false));
    }

    // supply-drop-bbs#228: a remote mesh node's self-reported advert name is
    // stored verbatim by AdvertBus (bbs-plugin-api has no dependency on
    // bbs-core, so it can't sanitize on ingestion) -- any node can broadcast
    // Unicode display-spoofing codepoints, and GET /api/v1/adverts is what
    // the web admin's Discovered Contacts panel renders directly.
    #[tokio::test]
    async fn api_adverts_strips_display_spoofing_codepoints_from_remote_names() {
        let (state, mock) = test_state();
        let bus = mock.advert_bus();
        bus.upsert(
            dummy_key(1),
            "\u{202E}Admin BBS".into(),
            1,
            0,
            0,
            "meshcore",
        );

        let resp = api_adverts(State(state)).await.into_response();
        let body = body_json(resp).await;
        let entries = body.as_array().expect("array response");
        assert_eq!(entries.len(), 1);
        let name = entries[0]["name"].as_str().unwrap();
        assert_eq!(name, "Admin BBS");
        assert!(!name.contains('\u{202E}'));
    }

    // supply-drop-bbs-bn3 / #276: a malformed config.toml (a scalar where a
    // table is expected) must produce a clean 4xx response, not a panic
    // that aborts the whole process under the release-min profile's
    // `panic = "abort"`.
    #[tokio::test]
    async fn api_patch_config_against_non_table_section_returns_400_not_panic() {
        let dir = tempfile::tempdir().unwrap();
        let config_path = dir.path().join("config.toml");
        // `bbs` is a scalar here, not a table -- exactly the shape
        // `doc["bbs"]["name"] = ...` used to panic on.
        std::fs::write(&config_path, "bbs = 1\n").unwrap();

        let host: Arc<dyn Host> = Arc::new(MockHost::new());
        let config = WebConfig {
            config_path: Some(config_path.to_str().unwrap().to_owned()),
            ..WebConfig::default()
        };
        let state = Arc::new(AppState::new(host, config));

        let patch: ConfigPatch = serde_json::from_str(r#"{"bbs_name":"New Name"}"#).unwrap();
        let resp = api_patch_config(State(state), Extension(sysop()), Json(patch))
            .await
            .into_response();
        assert_eq!(
            resp.status(),
            StatusCode::BAD_REQUEST,
            "a non-table [bbs] section must produce a 400, not a panic or a 500"
        );

        // The malformed file must be untouched -- a failed write must never
        // reach atomic_write_file's rename step.
        assert_eq!(std::fs::read_to_string(&config_path).unwrap(), "bbs = 1\n");
    }

    // supply-drop-bbs-wrh / #293: GET /config flags a bbs.name that
    // validate_mesh_node_name accepts (it deliberately allows Format
    // codepoints) but truncate_mesh_node_name would strip before actually
    // broadcasting it -- the stored and broadcast values have diverged.
    #[tokio::test]
    async fn api_get_config_flags_bbs_name_with_hidden_codepoints() {
        let dir = tempfile::tempdir().unwrap();
        let config_path = dir.path().join("config.toml");
        std::fs::write(&config_path, "[bbs]\nname = \"\u{202E}Admin BBS\"\n").unwrap();

        let host: Arc<dyn Host> = Arc::new(MockHost::new());
        let config = WebConfig {
            config_path: Some(config_path.to_str().unwrap().to_owned()),
            ..WebConfig::default()
        };
        let state = Arc::new(AppState::new(host, config));

        let resp = api_get_config(State(state), Extension(sysop()))
            .await
            .into_response();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = body_json(resp).await;
        assert_eq!(body["bbs_name"].as_str(), Some("\u{202E}Admin BBS"));
        assert_eq!(body["bbs_name_has_hidden_codepoints"].as_bool(), Some(true));
    }

    #[tokio::test]
    async fn api_get_config_does_not_flag_a_clean_bbs_name() {
        let dir = tempfile::tempdir().unwrap();
        let config_path = dir.path().join("config.toml");
        std::fs::write(&config_path, "[bbs]\nname = \"Admin BBS\"\n").unwrap();

        let host: Arc<dyn Host> = Arc::new(MockHost::new());
        let config = WebConfig {
            config_path: Some(config_path.to_str().unwrap().to_owned()),
            ..WebConfig::default()
        };
        let state = Arc::new(AppState::new(host, config));

        let resp = api_get_config(State(state), Extension(sysop()))
            .await
            .into_response();
        let body = body_json(resp).await;
        assert_eq!(
            body["bbs_name_has_hidden_codepoints"].as_bool(),
            Some(false)
        );
    }

    // T039b: GET /api/v1/contacts returns only protected records.
    #[tokio::test]
    async fn api_contacts_returns_only_protected_records() {
        let (state, mock) = test_state();
        let bus = mock.advert_bus();
        let protected_key = dummy_key(3);
        let unprotected_key = dummy_key(4);
        bus.upsert_contact(
            protected_key,
            "Protected".into(),
            1,
            0,
            0,
            0,
            0,
            0,
            0,
            Vec::new(),
            -1,
            "meshcore",
        );
        bus.upsert(unprotected_key, "Unprotected".into(), 1, 0, 0, "meshcore");
        assert!(matches!(
            bus.mark_favourite_if_eligible(protected_key, |_| true, 350, &[]),
            bbs_plugin_api::FavouriteOutcome::Protected(_)
        ));

        let resp = api_contacts(State(state)).await.into_response();
        let body = body_json(resp).await;
        let entries = body.as_array().expect("array response");
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0]["name"].as_str(), Some("Protected"));
        assert_eq!(entries[0]["protected"].as_bool(), Some(true));
    }

    // T039b: DELETE /api/v1/adverts rejects a non-Sysop caller.
    #[tokio::test]
    async fn api_adverts_clear_rejects_non_sysop() {
        let (state, _mock) = test_state();
        let resp = api_adverts_clear(State(state), Extension(regular_user()))
            .await
            .into_response();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    }

    // T039b (round-19 addition): DELETE /api/v1/adverts removes an
    // unprotected record but leaves a protected one in place — it still
    // appears in GET /api/v1/contacts afterward.
    #[tokio::test]
    async fn api_adverts_clear_preserves_protected_contacts() {
        let (state, mock) = test_state();
        let bus = mock.advert_bus();
        let protected_key = dummy_key(5);
        let unprotected_key = dummy_key(6);
        bus.upsert_contact(
            protected_key,
            "Protected".into(),
            1,
            0,
            0,
            0,
            0,
            0,
            0,
            Vec::new(),
            -1,
            "meshcore",
        );
        bus.upsert(unprotected_key, "Unprotected".into(), 1, 0, 0, "meshcore");
        assert!(matches!(
            bus.mark_favourite_if_eligible(protected_key, |_| true, 350, &[]),
            bbs_plugin_api::FavouriteOutcome::Protected(_)
        ));

        let resp = api_adverts_clear(State(Arc::clone(&state)), Extension(sysop()))
            .await
            .into_response();
        assert_eq!(resp.status(), StatusCode::NO_CONTENT);

        let adverts = body_json(api_adverts(State(Arc::clone(&state))).await.into_response()).await;
        assert_eq!(
            adverts.as_array().unwrap().len(),
            1,
            "the unprotected record must be gone"
        );

        let contacts = body_json(api_contacts(State(state)).await.into_response()).await;
        let contacts = contacts.as_array().unwrap();
        assert_eq!(contacts.len(), 1);
        assert_eq!(
            contacts[0]["name"].as_str(),
            Some("Protected"),
            "the protected record must survive and still appear in Contacts"
        );
    }

    fn aide() -> CurrentUser {
        CurrentUser {
            username: "aide".into(),
            permission_level: 50,
        }
    }

    async fn seed_protected_contact(state: &Arc<AppState>) -> String {
        let bus = state.host.advert_bus();
        let key = dummy_key(7);
        bus.upsert_contact(
            key,
            "Protected".into(),
            1,
            0,
            0,
            0,
            0,
            0,
            0,
            Vec::new(),
            -1,
            "meshcore",
        );
        assert!(matches!(
            bus.mark_favourite_if_eligible(key, |_| true, 350, &[]),
            bbs_plugin_api::FavouriteOutcome::Protected(_)
        ));
        bus.list_protected()[0].pubkey_hex.clone()
    }

    // T048: refuses a User-tier caller. Constructed as a direct handler call
    // with a synthetic CurrentUser rather than through the real login flow —
    // bbs-web's own login already rejects anything below Aide before a
    // session can exist, so there is no way to obtain a User-tier session to
    // present to this endpoint through the live API. This is defense-in-depth
    // coverage of the in-handler check, not evidence the boundary is
    // reachable via a real request.
    #[tokio::test]
    async fn api_delete_contact_rejects_below_aide() {
        let (state, _mock) = test_state();
        let resp = api_delete_contact(
            State(state),
            Extension(regular_user()),
            Path("0".repeat(64)),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    }

    // T048: succeeds for Aide/Sysop; a successful delete clears the
    // protected flag and removes the entry from GET /api/v1/contacts.
    #[tokio::test]
    async fn api_delete_contact_succeeds_for_aide() {
        let (state, mock) = test_state();
        let pubkey_hex = seed_protected_contact(&state).await;

        let resp = api_delete_contact(
            State(Arc::clone(&state)),
            Extension(aide()),
            Path(pubkey_hex),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::NO_CONTENT);

        let contacts = body_json(api_contacts(State(state)).await.into_response()).await;
        assert_eq!(
            contacts.as_array().unwrap().len(),
            0,
            "the deleted contact must no longer appear in Contacts"
        );
        // Phase 6 hostile-audit regression (Hostile QA persona): the
        // default MockHost previously discarded this argument and always
        // returned NotSupported, so a 204 alone didn't prove the CORRECT
        // pubkey was ever actually passed to the native removal call.
        assert_eq!(
            mock.removed_meshcore_contacts(),
            vec![dummy_key(7)],
            "the native removal must be called with the deleted contact's own pubkey"
        );
    }

    // T048: deleting an unknown/unprotected pubkey returns 404.
    #[tokio::test]
    async fn api_delete_contact_returns_404_for_unknown_pubkey() {
        let (state, _mock) = test_state();
        let resp =
            api_delete_contact(State(state), Extension(sysop()), Path("ab".repeat(32))).await;
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    }

    // T048: an invalid (wrong-length/non-hex) pubkey path param is rejected
    // as a client error, not a panic or a 500.
    #[tokio::test]
    async fn api_delete_contact_rejects_malformed_pubkey() {
        let (state, _mock) = test_state();
        let resp =
            api_delete_contact(State(state), Extension(sysop()), Path("not-hex".into())).await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    }

    // Phase 6 hostile-audit regression (Security persona): `u8::from_str_radix`
    // accepts a leading `+` for unsigned types (e.g. "+1" parses as 1), which
    // isn't a hex digit — decode_pubkey_hex must not silently accept a
    // 64-character string built from `+`-prefixed chunks as valid hex.
    #[tokio::test]
    async fn api_delete_contact_rejects_plus_prefixed_non_hex() {
        let (state, _mock) = test_state();
        let resp =
            api_delete_contact(State(state), Extension(sysop()), Path("+1".repeat(32))).await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    }

    // T048a (round-13 regression): after a delete, a stale full-sync report
    // still showing the device's old favourited state must not resurrect
    // the contact — covered at the AdvertBus level by
    // `lost_removal_write_lets_stale_favorited_resync_re_adopt_after_grace_window`
    // in crates/bbs-plugin-api/src/advert.rs (this handler calls
    // AdvertBus::unprotect directly, so that test's coverage of the
    // grace-window merge applies unchanged here). This test confirms the
    // HTTP-layer half: immediately after a delete, the contact is gone from
    // GET /api/v1/contacts (already covered above); no separate coverage
    // needed at this layer for the grace-window mechanics themselves.
    #[tokio::test]
    async fn api_delete_contact_removal_is_immediate_at_the_http_layer() {
        let (state, _mock) = test_state();
        let pubkey_hex = seed_protected_contact(&state).await;
        let resp = api_delete_contact(
            State(Arc::clone(&state)),
            Extension(sysop()),
            Path(pubkey_hex),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::NO_CONTENT);
        assert!(
            !state
                .host
                .advert_bus()
                .is_currently_favourited(&dummy_key(7)),
            "the contact must be unprotected immediately, not deferred"
        );
    }

    // Phase 6 hostile-audit regression (Hostile QA persona): deleting the
    // same pubkey twice must 404 the second time, not panic or
    // double-decrement anything.
    #[tokio::test]
    async fn api_delete_contact_is_not_idempotent_second_call_404s() {
        let (state, _mock) = test_state();
        let pubkey_hex = seed_protected_contact(&state).await;

        let first = api_delete_contact(
            State(Arc::clone(&state)),
            Extension(sysop()),
            Path(pubkey_hex.clone()),
        )
        .await;
        assert_eq!(first.status(), StatusCode::NO_CONTENT);

        let second = api_delete_contact(State(state), Extension(sysop()), Path(pubkey_hex)).await;
        assert_eq!(second.status(), StatusCode::NOT_FOUND);
    }

    // Phase 6 hostile-audit regression (Hostile QA persona): a record whose
    // transport is "meshtastic" but whose node_num is None (a malformed/
    // incomplete record — not reachable via the normal upsert_meshtastic_node
    // ingest path, but not ruled out by the type system either) must be
    // handled gracefully, not panic.
    #[tokio::test]
    async fn api_delete_contact_handles_meshtastic_record_with_no_node_num() {
        let (state, mock) = test_state();
        let bus = state.host.advert_bus();
        let key = dummy_key(9);
        // Deliberately go through upsert_contact (which sets has_full_record,
        // required for mark_favourite_if_eligible to proceed past
        // NoRecordYet) with transport = "meshtastic" rather than
        // upsert_meshtastic_node, which always sets node_num — this is the
        // only way to construct the malformed shape this test targets.
        bus.upsert_contact(
            key,
            "Malformed".into(),
            1,
            0,
            0,
            0,
            0,
            0,
            0,
            Vec::new(),
            -1,
            "meshtastic",
        );
        assert!(matches!(
            bus.mark_favourite_if_eligible(key, |_| true, 350, &[]),
            bbs_plugin_api::FavouriteOutcome::Protected(_)
        ));
        let pubkey_hex = bus.list_protected()[0].pubkey_hex.clone();

        let resp = api_delete_contact(State(state), Extension(sysop()), Path(pubkey_hex)).await;
        assert_eq!(
            resp.status(),
            StatusCode::NO_CONTENT,
            "local unprotect must still succeed even though the native removal can't be attempted"
        );
        assert!(
            mock.removed_meshtastic_favorites().is_empty(),
            "no removal call should be attempted without a node_num to target"
        );
    }

    // Issue #309: restoring a backup that is already on the server, straight
    // from the Backups page. These run against a real BbsHost and real backup
    // files so the validation and staging are the production code paths.
    mod stage_backup_restore_tests {
        use super::*;

        struct Fixture {
            state: Arc<AppState>,
            backup_dir: tempfile::TempDir,
            data_dir: tempfile::TempDir,
            _live_db: tempfile::NamedTempFile,
        }

        async fn fixture() -> Fixture {
            let live_db = tempfile::NamedTempFile::new().unwrap();
            let db = bbs_core::Database::open(&live_db.path().to_string_lossy())
                .await
                .expect("open database");
            let host: Arc<dyn Host> = Arc::new(bbs_core::BbsHost::new(db));
            let state = Arc::new(AppState::new(host, WebConfig::default()));
            let backup_dir = tempfile::tempdir().unwrap();
            let data_dir = tempfile::tempdir().unwrap();
            *state.backup_dir.lock().unwrap() = Some(backup_dir.path().to_string_lossy().into());
            *state.data_dir.lock().unwrap() = Some(data_dir.path().to_string_lossy().into());
            Fixture {
                state,
                backup_dir,
                data_dir,
                _live_db: live_db,
            }
        }

        /// A genuine `.db` backup, produced by the host's own backup routine
        /// (the Backups page zips this and deletes the `.db`).
        async fn make_db_backup(f: &Fixture) -> String {
            f.state
                .host
                .admin_trigger_backup(&f.backup_dir.path().to_string_lossy())
                .await
                .expect("create backup")
                .filename
        }

        async fn stage(f: &Fixture, caller: CurrentUser, name: &str) -> Response {
            stage_with(f, caller, name, false).await
        }

        async fn stage_with_config(f: &Fixture, name: &str, apply: bool, config: bool) -> Response {
            api_stage_backup_restore(
                State(Arc::clone(&f.state)),
                Extension(sysop()),
                Path(name.to_owned()),
                Query(StageBackupQuery { apply, config }),
            )
            .await
        }

        async fn stage_with(f: &Fixture, caller: CurrentUser, name: &str, apply: bool) -> Response {
            api_stage_backup_restore(
                State(Arc::clone(&f.state)),
                Extension(caller),
                Path(name.to_owned()),
                Query(StageBackupQuery {
                    apply,
                    config: true,
                }),
            )
            .await
        }

        /// Under systemd a confirm exits the process 500 ms later, which would
        /// kill the test binary, so the tests that confirm skip themselves there.
        fn running_under_systemd() -> bool {
            let under = std::env::var("INVOCATION_ID").is_ok();
            if under {
                eprintln!("skipped: INVOCATION_ID is set (running under systemd)");
            }
            under
        }

        /// Files in data_dir, so a test can prove nothing was left behind.
        fn data_dir_files(f: &Fixture) -> Vec<String> {
            let mut names: Vec<String> = std::fs::read_dir(f.data_dir.path())
                .unwrap()
                .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                .collect();
            names.sort();
            names
        }

        #[tokio::test]
        async fn stages_a_db_backup_and_leaves_the_original_untouched() {
            let f = fixture().await;
            let name = make_db_backup(&f).await;
            let original = f.backup_dir.path().join(&name);
            let before = std::fs::read(&original).unwrap();

            let resp = stage(&f, sysop(), &name).await;
            assert_eq!(resp.status(), StatusCode::OK);

            assert_eq!(
                data_dir_files(&f),
                vec!["pending_restore.staged.db".to_owned()],
                "only the inert staged file may be left; staging alone must not \
                 create pending_restore.db, which is what triggers the swap"
            );
            assert_eq!(
                std::fs::read(&original).unwrap(),
                before,
                "the backup in the backup directory must be unchanged"
            );
        }

        #[tokio::test]
        async fn stages_a_zip_bundle() {
            use std::io::Write as _;
            let f = fixture().await;
            let db_name = make_db_backup(&f).await;
            let db_path = f.backup_dir.path().join(&db_name);
            // The shape api_trigger_backup produces: the .db inside a .zip.
            let zip_name = db_name.trim_end_matches(".db").to_owned() + ".zip";
            let mut zip = zip::ZipWriter::new(
                std::fs::File::create(f.backup_dir.path().join(&zip_name)).unwrap(),
            );
            zip.start_file(&db_name, zip::write::SimpleFileOptions::default())
                .unwrap();
            zip.write_all(&std::fs::read(&db_path).unwrap()).unwrap();
            // The real bundle also carries the config, which is staged with it.
            zip.start_file("config.toml", zip::write::SimpleFileOptions::default())
                .unwrap();
            zip.write_all(b"[bbs]\nname = \"Restored\"\n").unwrap();
            zip.finish().unwrap();
            std::fs::remove_file(&db_path).unwrap();

            let resp = stage(&f, sysop(), &zip_name).await;
            assert_eq!(resp.status(), StatusCode::OK);
            assert_eq!(
                data_dir_files(&f),
                vec![
                    "pending_restore.staged.config.toml".to_owned(),
                    "pending_restore.staged.db".to_owned()
                ]
            );
            assert!(
                f.backup_dir.path().join(&zip_name).exists(),
                "the zip must stay in the backup directory"
            );
        }

        #[tokio::test]
        async fn records_an_audit_entry_naming_the_backup() {
            let f = fixture().await;
            let name = make_db_backup(&f).await;
            assert_eq!(stage(&f, sysop(), &name).await.status(), StatusCode::OK);

            let entries = f
                .state
                .host
                .admin_audit_log(10, 0, Some("restore_staged"))
                .await
                .unwrap();
            assert_eq!(entries.len(), 1);
            assert_eq!(entries[0].actor, "web:sysop");
            assert_eq!(entries[0].target.as_deref(), Some(name.as_str()));
        }

        #[tokio::test]
        async fn non_sysop_is_forbidden_and_nothing_is_staged() {
            let f = fixture().await;
            let name = make_db_backup(&f).await;
            let resp = stage(&f, regular_user(), &name).await;
            assert_eq!(resp.status(), StatusCode::FORBIDDEN);
            assert!(data_dir_files(&f).is_empty());
        }

        #[tokio::test]
        async fn rejects_path_traversal_and_bad_names() {
            let f = fixture().await;
            for bad in [
                "../backup.db",
                "..\\backup.db",
                "sub/backup.db",
                "sub\\backup.db",
                "a..b.db",
                "nul\0.db",
            ] {
                let resp = stage(&f, sysop(), bad).await;
                assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "name {bad:?}");
            }
            assert!(data_dir_files(&f).is_empty());
        }

        #[tokio::test]
        async fn only_db_and_zip_backups_can_be_restored() {
            let f = fixture().await;
            for name in [
                "config.toml",
                "notes.txt",
                "backup_20260101_000000",
                "x.db.tmp",
            ] {
                std::fs::write(f.backup_dir.path().join(name), b"x").unwrap();
                let resp = stage(&f, sysop(), name).await;
                assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "name {name:?}");
            }
            assert!(data_dir_files(&f).is_empty());
        }

        #[tokio::test]
        async fn missing_backup_is_not_found() {
            let f = fixture().await;
            let resp = stage(&f, sysop(), "backup_19990101_000000.db").await;
            assert_eq!(resp.status(), StatusCode::NOT_FOUND);
            assert!(data_dir_files(&f).is_empty());
        }

        #[tokio::test]
        async fn a_directory_named_like_a_backup_is_rejected() {
            let f = fixture().await;
            std::fs::create_dir(f.backup_dir.path().join("looks_like.db")).unwrap();
            let resp = stage(&f, sysop(), "looks_like.db").await;
            assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
            assert!(data_dir_files(&f).is_empty());
        }

        #[tokio::test]
        async fn an_invalid_database_is_rejected_and_leaves_nothing_behind() {
            let f = fixture().await;
            let bogus = f.backup_dir.path().join("backup_bogus.db");
            std::fs::write(&bogus, b"this is not a sqlite database").unwrap();

            let resp = stage(&f, sysop(), "backup_bogus.db").await;
            assert_eq!(resp.status(), StatusCode::UNPROCESSABLE_ENTITY);
            assert!(
                data_dir_files(&f).is_empty(),
                "a rejected backup must not leave a temp copy or a staged file"
            );
            assert!(bogus.exists(), "the rejected file itself is not deleted");
        }

        #[tokio::test]
        async fn unconfigured_directories_are_bad_requests() {
            let f = fixture().await;
            let name = make_db_backup(&f).await;

            *f.state.backup_dir.lock().unwrap() = None;
            assert_eq!(
                stage(&f, sysop(), &name).await.status(),
                StatusCode::BAD_REQUEST
            );

            *f.state.backup_dir.lock().unwrap() =
                Some(f.backup_dir.path().to_string_lossy().into());
            *f.state.data_dir.lock().unwrap() = None;
            assert_eq!(
                stage(&f, sysop(), &name).await.status(),
                StatusCode::BAD_REQUEST
            );
        }

        // ── settings travel with the backup ───────────────────────────────────

        async fn make_bundle_with_settings(f: &mut Fixture) -> String {
            let cfg = f.backup_dir.path().join("source-config.toml");
            std::fs::write(&cfg, "[bbs]\nname = \"Restored Name\"\n").unwrap();
            Arc::get_mut(&mut f.state)
                .expect("the fixture holds the only reference")
                .config
                .config_path = Some(cfg.to_string_lossy().into());
            let resp = api_trigger_backup(State(Arc::clone(&f.state)), Extension(sysop())).await;
            assert_eq!(resp.status(), StatusCode::CREATED);
            let body = body_json(resp).await;
            assert!(
                body["filename"].as_str().unwrap().ends_with(".zip"),
                "{body}"
            );
            assert_eq!(body["config_filename"], "config.toml", "{body}");
            body["filename"].as_str().unwrap().to_owned()
        }

        #[tokio::test]
        async fn create_backup_bundles_the_settings_and_a_restore_stages_them() {
            let mut f = fixture().await;
            let name = make_bundle_with_settings(&mut f).await;

            let resp = stage_with_config(&f, &name, false, true).await;
            assert_eq!(resp.status(), StatusCode::OK);
            assert_eq!(
                data_dir_files(&f),
                vec![
                    "pending_restore.staged.config.toml".to_owned(),
                    "pending_restore.staged.db".to_owned()
                ]
            );
        }

        #[tokio::test]
        async fn apply_confirms_the_settings_with_the_database_by_default() {
            if running_under_systemd() {
                return;
            }
            let mut f = fixture().await;
            let name = make_bundle_with_settings(&mut f).await;
            assert_eq!(
                stage_with_config(&f, &name, true, true).await.status(),
                StatusCode::OK
            );
            assert_eq!(
                data_dir_files(&f),
                vec![
                    "pending_restore.config.toml".to_owned(),
                    "pending_restore.db".to_owned()
                ]
            );
        }

        #[tokio::test]
        async fn config_false_restores_the_database_only() {
            if running_under_systemd() {
                return;
            }
            let mut f = fixture().await;
            let name = make_bundle_with_settings(&mut f).await;
            assert_eq!(
                stage_with_config(&f, &name, true, false).await.status(),
                StatusCode::OK
            );
            assert_eq!(data_dir_files(&f), vec!["pending_restore.db".to_owned()]);
        }

        // The upload flow confirms through the apply endpoint, which takes the
        // same choice.
        #[tokio::test]
        async fn the_apply_endpoint_honours_config_false() {
            if running_under_systemd() {
                return;
            }
            let mut f = fixture().await;
            let name = make_bundle_with_settings(&mut f).await;
            assert_eq!(
                stage_with_config(&f, &name, false, true).await.status(),
                StatusCode::OK
            );
            let resp = api_apply_restore(
                State(Arc::clone(&f.state)),
                Extension(sysop()),
                Query(ApplyRestoreQuery { config: false }),
            )
            .await;
            assert_eq!(resp.status(), StatusCode::OK);
            assert_eq!(data_dir_files(&f), vec!["pending_restore.db".to_owned()]);
        }

        #[tokio::test]
        async fn apply_query_confirms_the_restore_in_the_same_request() {
            if running_under_systemd() {
                return;
            }
            let f = fixture().await;
            let name = make_db_backup(&f).await;

            let resp = stage_with(&f, sysop(), &name, true).await;
            // Outside systemd nothing restarts the process, so the restore is
            // confirmed and the operator is told to restart.
            assert_eq!(resp.status(), StatusCode::OK);
            let body = body_json(resp).await;
            assert_eq!(
                body["restart_required"], true,
                "clients must not have to parse the message to learn this: {body}"
            );
            assert!(
                body["message"].as_str().unwrap().contains("restart"),
                "message must tell the operator to restart: {body}"
            );
            assert_eq!(
                data_dir_files(&f),
                vec!["pending_restore.db".to_owned()],
                "the staged file is promoted to the name startup acts on"
            );

            let entries = f
                .state
                .host
                .admin_audit_log(10, 0, None)
                .await
                .unwrap()
                .into_iter()
                .map(|e| e.action)
                .collect::<Vec<_>>();
            assert!(entries.contains(&"restore_staged".to_owned()));
            assert!(entries.contains(&"restore_applied".to_owned()));
        }

        // Between a systemd confirm scheduling the exit and the exit itself,
        // a queued restore request must not overwrite the confirmed file.
        #[tokio::test]
        async fn a_confirmed_restore_refuses_further_restore_requests() {
            let f = fixture().await;
            let name = make_db_backup(&f).await;
            f.state.restore_confirmed.store(true, Ordering::SeqCst);

            assert_eq!(
                stage(&f, sysop(), &name).await.status(),
                StatusCode::CONFLICT
            );
            let apply = api_apply_restore(
                State(Arc::clone(&f.state)),
                Extension(sysop()),
                Query(ApplyRestoreQuery { config: true }),
            )
            .await;
            assert_eq!(apply.status(), StatusCode::CONFLICT);
            assert!(data_dir_files(&f).is_empty());
        }

        #[tokio::test]
        async fn without_the_apply_query_nothing_is_confirmed() {
            let f = fixture().await;
            let name = make_db_backup(&f).await;
            let resp = stage_with(&f, sysop(), &name, false).await;
            assert_eq!(resp.status(), StatusCode::OK);
            assert!(!data_dir_files(&f).contains(&"pending_restore.db".to_owned()));
        }

        // The confirm endpoint must promote the staged file and only then care
        // about systemd: refusing before promoting left a staged restore that
        // a manual restart would not apply.
        #[tokio::test]
        async fn confirm_promotes_the_staged_file_even_without_systemd() {
            if running_under_systemd() {
                return;
            }
            let f = fixture().await;
            let name = make_db_backup(&f).await;
            assert_eq!(stage(&f, sysop(), &name).await.status(), StatusCode::OK);

            let resp = api_apply_restore(
                State(Arc::clone(&f.state)),
                Extension(sysop()),
                Query(ApplyRestoreQuery { config: true }),
            )
            .await;
            assert_eq!(resp.status(), StatusCode::OK);
            assert_eq!(data_dir_files(&f), vec!["pending_restore.db".to_owned()]);
        }

        #[tokio::test]
        async fn confirm_with_nothing_staged_is_a_bad_request() {
            if running_under_systemd() {
                return;
            }
            let f = fixture().await;
            let resp = api_apply_restore(
                State(Arc::clone(&f.state)),
                Extension(sysop()),
                Query(ApplyRestoreQuery { config: true }),
            )
            .await;
            assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
            assert!(data_dir_files(&f).is_empty());
        }

        #[tokio::test]
        async fn oversized_backup_is_refused_before_any_copy() {
            let f = fixture().await;
            let big = f.backup_dir.path().join("backup_huge.db");
            // Sparse: sets the length without writing the bytes.
            std::fs::File::create(&big)
                .unwrap()
                .set_len(RESTORE_UPLOAD_MAX_BYTES as u64 + 1)
                .unwrap();
            let resp = stage(&f, sysop(), "backup_huge.db").await;
            assert_eq!(resp.status(), StatusCode::UNPROCESSABLE_ENTITY);
            assert!(data_dir_files(&f).is_empty(), "nothing may be copied");
        }

        #[cfg(unix)]
        #[tokio::test]
        async fn a_symlink_in_the_backup_directory_is_not_followed() {
            let f = fixture().await;
            let real = make_db_backup(&f).await;
            let link = f.backup_dir.path().join("backup_link.db");
            std::os::unix::fs::symlink(f.backup_dir.path().join(&real), &link).unwrap();
            let resp = stage(&f, sysop(), "backup_link.db").await;
            assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
            assert!(data_dir_files(&f).is_empty());
        }

        // fs::copy keeps the source's mode; a read-only backup must still stage
        // (the migration check writes to the copy) and the copy must not stay
        // group- or world-readable.
        #[cfg(unix)]
        #[tokio::test]
        async fn a_read_only_backup_stages_and_the_copy_is_private() {
            use std::os::unix::fs::PermissionsExt as _;
            let f = fixture().await;
            let name = make_db_backup(&f).await;
            let original = f.backup_dir.path().join(&name);
            std::fs::set_permissions(&original, std::fs::Permissions::from_mode(0o444)).unwrap();

            let resp = stage(&f, sysop(), &name).await;
            assert_eq!(resp.status(), StatusCode::OK);
            let staged = f.data_dir.path().join("pending_restore.staged.db");
            let mode = std::fs::metadata(&staged).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "the staged copy must be owner-only");
            let original_mode = std::fs::metadata(&original).unwrap().permissions().mode() & 0o777;
            assert_eq!(original_mode, 0o444, "the backup's own mode is untouched");
        }

        // ── upload ────────────────────────────────────────────────────────────

        fn multipart_body(file_bytes: &[u8]) -> (String, Vec<u8>) {
            let boundary = "----restoretestboundary";
            let mut body = Vec::new();
            body.extend_from_slice(
                format!(
                    "--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; \
                     filename=\"backup.db\"\r\nContent-Type: application/octet-stream\r\n\r\n"
                )
                .as_bytes(),
            );
            body.extend_from_slice(file_bytes);
            body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
            (format!("multipart/form-data; boundary={boundary}"), body)
        }

        async fn upload(f: &Fixture, caller: CurrentUser, file_bytes: &[u8]) -> Response {
            use axum::extract::FromRequest as _;
            let (content_type, body) = multipart_body(file_bytes);
            // Delivered in small pieces, so the handler's chunk loop runs many
            // times (a single `Body::from` would arrive as one chunk).
            let pieces: Vec<Result<axum::body::Bytes, std::convert::Infallible>> = body
                .chunks(1024)
                .map(|c| Ok(axum::body::Bytes::copy_from_slice(c)))
                .collect();
            let req = Request::builder()
                .method("POST")
                .header(header::CONTENT_TYPE, content_type)
                .body(axum::body::Body::from_stream(tokio_stream::iter(pieces)))
                .unwrap();
            let multipart = Multipart::from_request(req, &()).await.unwrap();
            api_upload_restore(State(Arc::clone(&f.state)), Extension(caller), multipart).await
        }

        #[tokio::test]
        async fn an_uploaded_backup_is_streamed_validated_and_staged() {
            let f = fixture().await;
            let name = make_db_backup(&f).await;
            let bytes = std::fs::read(f.backup_dir.path().join(&name)).unwrap();

            let resp = upload(&f, sysop(), &bytes).await;
            assert_eq!(resp.status(), StatusCode::OK);
            assert_eq!(
                data_dir_files(&f),
                vec!["pending_restore.staged.db".to_owned()],
                "only the staged file may remain, no temp copy"
            );
            let staged =
                std::fs::read(f.data_dir.path().join("pending_restore.staged.db")).unwrap();
            assert!(!staged.is_empty());
        }

        #[tokio::test]
        async fn a_rejected_upload_leaves_nothing_behind() {
            let f = fixture().await;
            let resp = upload(&f, sysop(), b"this is not a sqlite database").await;
            assert_eq!(resp.status(), StatusCode::UNPROCESSABLE_ENTITY);
            assert!(data_dir_files(&f).is_empty(), "{:?}", data_dir_files(&f));
        }

        // A client that sends part of the body and then stalls must not hold the
        // restore lock: that would block every other restore request (and the
        // confirm) for as long as the client cares to sit there.
        #[tokio::test]
        async fn a_stalled_upload_does_not_hold_the_restore_lock() {
            use axum::extract::FromRequest as _;
            let f = fixture().await;
            let (content_type, body) = multipart_body(b"SQLite format 3\0only the start");
            // Drop the closing boundary so the field never ends.
            let closing = "\r\n------restoretestboundary--\r\n".len();
            let head = axum::body::Bytes::copy_from_slice(&body[..body.len() - closing]);
            let stream = tokio_stream::iter([Ok::<_, std::convert::Infallible>(head)])
                .chain(tokio_stream::pending());
            let req = Request::builder()
                .method("POST")
                .header(header::CONTENT_TYPE, content_type)
                .body(axum::body::Body::from_stream(stream))
                .unwrap();
            let multipart = Multipart::from_request(req, &()).await.unwrap();

            let state = Arc::clone(&f.state);
            let task = tokio::spawn(async move {
                api_upload_restore(State(state), Extension(sysop()), multipart).await
            });
            tokio::time::sleep(std::time::Duration::from_millis(300)).await;

            assert!(!task.is_finished(), "the upload is still waiting for data");
            // The handler is past the multipart headers and streaming into its
            // temp file, i.e. it is stalled where the lock would have been held.
            assert!(
                data_dir_files(&f)
                    .iter()
                    .any(|n| n.starts_with("restore_upload_")),
                "{:?}",
                data_dir_files(&f)
            );
            assert!(
                f.state.restore_lock.try_lock().is_ok(),
                "a stalled upload must not hold the restore lock"
            );

            task.abort();
            let _ = task.await;
            // The half-written temp file goes with the dropped request.
            assert!(data_dir_files(&f).is_empty(), "{:?}", data_dir_files(&f));
        }

        #[tokio::test]
        async fn a_non_sysop_cannot_upload_and_nothing_is_written() {
            let f = fixture().await;
            let resp = upload(&f, regular_user(), b"whatever").await;
            assert_eq!(resp.status(), StatusCode::FORBIDDEN);
            assert!(data_dir_files(&f).is_empty());
        }

        #[cfg(unix)]
        #[tokio::test]
        async fn the_staged_upload_is_owner_only() {
            use std::os::unix::fs::PermissionsExt as _;
            let f = fixture().await;
            let name = make_db_backup(&f).await;
            let bytes = std::fs::read(f.backup_dir.path().join(&name)).unwrap();
            assert_eq!(upload(&f, sysop(), &bytes).await.status(), StatusCode::OK);
            let staged = f.data_dir.path().join("pending_restore.staged.db");
            let mode = std::fs::metadata(&staged).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }

        // The Backups page waits for a restore's restart by watching this id
        // change, so it must stay the same for the life of a process and
        // differ between processes.
        #[tokio::test]
        async fn health_reports_a_boot_id_that_is_stable_per_process() {
            let f = fixture().await;
            let first = body_json(api_health(State(Arc::clone(&f.state))).await).await;
            let second = body_json(api_health(State(Arc::clone(&f.state))).await).await;
            assert_eq!(first["status"], "ok");
            let id = first["boot_id"].as_str().expect("boot_id is a string");
            assert!(!id.is_empty());
            assert_eq!(first["boot_id"], second["boot_id"]);

            let (other_state, _mock) = test_state();
            let other = body_json(api_health(State(other_state)).await).await;
            assert_ne!(first["boot_id"], other["boot_id"]);
        }

        // The new `/backups/:filename/restore` route sits next to the static
        // `/backups/restore` and `/backups/restore/apply` routes. axum panics
        // at router build time on a route conflict, so building it is the test.
        #[tokio::test]
        async fn router_builds_with_the_new_route() {
            let f = fixture().await;
            let _router = build_router(Arc::clone(&f.state));
        }
    }

    // Issue #362: the audit archive endpoints, against a real BbsHost and
    // real archive files, so the gating and the file handling are the
    // production paths.
    mod audit_archive_tests {
        use super::*;

        struct Fixture {
            state: Arc<AppState>,
            archive_dir: tempfile::TempDir,
            _live_db: tempfile::NamedTempFile,
        }

        async fn fixture() -> Fixture {
            let live_db = tempfile::NamedTempFile::new().unwrap();
            let db = bbs_core::Database::open(&live_db.path().to_string_lossy())
                .await
                .expect("open database");
            let host: Arc<dyn Host> = Arc::new(bbs_core::BbsHost::new(db));
            let state = Arc::new(AppState::new(host, WebConfig::default()));
            let archive_dir = tempfile::tempdir().unwrap();
            *state.audit_archive_dir.lock().unwrap() =
                Some(archive_dir.path().to_string_lossy().into());
            Fixture {
                state,
                archive_dir,
                _live_db: live_db,
            }
        }

        /// Put a real archive in place, the way the scheduler would.
        async fn make_archive(f: &Fixture) -> String {
            f.state
                .host
                .admin_write_audit("sysop", "ban", Some("bob"), None)
                .await
                .expect("write an audit entry");
            // The entry is stamped with the real clock, so archive the month
            // it landed in rather than a fixed one.
            let now = time::OffsetDateTime::now_utc();
            f.state
                .host
                .admin_archive_audit_log(
                    &f.archive_dir.path().to_string_lossy(),
                    now.year(),
                    u32::from(u8::from(now.month())),
                )
                .await
                .expect("archive")
                .expect("something to archive")
                .filename
        }

        #[tokio::test]
        async fn listing_needs_a_sysop() {
            let f = fixture().await;
            for caller in [aide(), regular_user()] {
                let name = caller.username.clone();
                let resp =
                    api_list_audit_archives(State(Arc::clone(&f.state)), Extension(caller)).await;
                assert_eq!(
                    resp.status(),
                    StatusCode::FORBIDDEN,
                    "{name} should not list audit archives"
                );
            }
        }

        #[tokio::test]
        async fn a_sysop_sees_the_archives() {
            let f = fixture().await;
            let name = make_archive(&f).await;

            let resp =
                api_list_audit_archives(State(Arc::clone(&f.state)), Extension(sysop())).await;
            assert_eq!(resp.status(), StatusCode::OK);
            let body = body_json(resp).await;
            let list = body.as_array().expect("an array of archives");
            assert_eq!(list.len(), 1, "expected one archive: {body}");
            assert_eq!(list[0]["filename"], name);
        }

        #[tokio::test]
        async fn downloading_needs_a_sysop_and_serves_the_zip() {
            let f = fixture().await;
            let name = make_archive(&f).await;

            let denied = api_download_audit_archive(
                State(Arc::clone(&f.state)),
                Extension(aide()),
                Path(name.clone()),
            )
            .await;
            assert_eq!(denied.status(), StatusCode::FORBIDDEN);

            let resp = api_download_audit_archive(
                State(Arc::clone(&f.state)),
                Extension(sysop()),
                Path(name.clone()),
            )
            .await;
            assert_eq!(resp.status(), StatusCode::OK);
            assert_eq!(
                resp.headers().get(header::CONTENT_TYPE).unwrap(),
                "application/zip"
            );
            let disposition = resp
                .headers()
                .get(header::CONTENT_DISPOSITION)
                .unwrap()
                .to_str()
                .unwrap()
                .to_owned();
            assert!(
                disposition.contains(&name),
                "the download should be named after the archive: {disposition}"
            );
            let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
                .await
                .unwrap();
            assert_eq!(&bytes[..2], b"PK", "the body should be a zip");
        }

        #[tokio::test]
        async fn only_archives_can_be_downloaded() {
            let f = fixture().await;
            // A database backup sharing the directory, and traversals.
            std::fs::write(f.archive_dir.path().join("backup_2026-09-01.zip"), b"x").unwrap();
            for name in [
                "backup_2026-09-01.zip",
                "../../etc/passwd",
                "audit-2026-09.zip/../secret",
            ] {
                let resp = api_download_audit_archive(
                    State(Arc::clone(&f.state)),
                    Extension(sysop()),
                    Path(name.to_owned()),
                )
                .await;
                assert_eq!(
                    resp.status(),
                    StatusCode::BAD_REQUEST,
                    "{name} should not be downloadable"
                );
            }
        }

        #[tokio::test]
        async fn a_missing_archive_is_a_404_not_a_500() {
            let f = fixture().await;
            let resp = api_download_audit_archive(
                State(Arc::clone(&f.state)),
                Extension(sysop()),
                Path("audit-1999-01.zip".to_owned()),
            )
            .await;
            assert_eq!(resp.status(), StatusCode::NOT_FOUND);
        }

        #[tokio::test]
        async fn deleting_needs_a_sysop_and_records_itself() {
            let f = fixture().await;
            let name = make_archive(&f).await;

            let denied = api_delete_audit_archive(
                State(Arc::clone(&f.state)),
                Extension(aide()),
                Path(name.clone()),
            )
            .await;
            assert_eq!(denied.status(), StatusCode::FORBIDDEN);
            assert!(
                f.archive_dir.path().join(&name).exists(),
                "a refused delete must leave the archive alone"
            );

            let resp = api_delete_audit_archive(
                State(Arc::clone(&f.state)),
                Extension(sysop()),
                Path(name.clone()),
            )
            .await;
            assert_eq!(resp.status(), StatusCode::NO_CONTENT);
            assert!(!f.archive_dir.path().join(&name).exists());

            // Removing a month of history is itself a privileged action.
            let log = f.state.host.admin_audit_log(50, 0, None).await.unwrap();
            assert!(
                log.iter().any(|e| e.action == "delete_audit_archive"
                    && e.target.as_deref() == Some(name.as_str())),
                "the deletion should be in the audit log: {log:?}"
            );
        }

        #[tokio::test]
        async fn only_archives_can_be_deleted() {
            let f = fixture().await;
            let backup = f.archive_dir.path().join("backup_2026-09-01.zip");
            std::fs::write(&backup, b"x").unwrap();

            let resp = api_delete_audit_archive(
                State(Arc::clone(&f.state)),
                Extension(sysop()),
                Path("backup_2026-09-01.zip".to_owned()),
            )
            .await;
            assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
            assert!(backup.exists(), "a database backup must survive this");
        }

        #[tokio::test]
        async fn the_endpoints_say_so_when_no_directory_is_configured() {
            let f = fixture().await;
            *f.state.audit_archive_dir.lock().unwrap() = None;

            let listed =
                api_list_audit_archives(State(Arc::clone(&f.state)), Extension(sysop())).await;
            assert_eq!(listed.status(), StatusCode::BAD_REQUEST);

            let downloaded = api_download_audit_archive(
                State(Arc::clone(&f.state)),
                Extension(sysop()),
                Path("audit-2026-09.zip".to_owned()),
            )
            .await;
            assert_eq!(downloaded.status(), StatusCode::BAD_REQUEST);

            let deleted = api_delete_audit_archive(
                State(Arc::clone(&f.state)),
                Extension(sysop()),
                Path("audit-2026-09.zip".to_owned()),
            )
            .await;
            assert_eq!(deleted.status(), StatusCode::BAD_REQUEST);
        }

        /// An archive is a regular file. A link wearing the name is not
        /// served, even though the name itself is a valid archive name —
        /// the writer opens with O_NOFOLLOW and reading has to match.
        #[tokio::test]
        async fn a_link_wearing_an_archive_name_is_not_served() {
            let f = fixture().await;
            let secret = f.archive_dir.path().join("secret.txt");
            std::fs::write(&secret, b"not for serving").unwrap();
            let link = f.archive_dir.path().join("audit-2026-09.zip");
            std::os::unix::fs::symlink(&secret, &link).unwrap();

            let resp = api_download_audit_archive(
                State(Arc::clone(&f.state)),
                Extension(sysop()),
                Path("audit-2026-09.zip".to_owned()),
            )
            .await;
            assert_eq!(
                resp.status(),
                StatusCode::BAD_REQUEST,
                "a symlink must not be served as an archive"
            );

            // Nor listed as one.
            let listed =
                api_list_audit_archives(State(Arc::clone(&f.state)), Extension(sysop())).await;
            let body = body_json(listed).await;
            assert_eq!(
                body.as_array().map(Vec::len),
                Some(0),
                "a symlink must not be listed as an archive: {body}"
            );
        }

        /// The archive routes sit beside `/audit-log`; axum panics at router
        /// build time on a conflict, so building the router is the test.
        #[tokio::test]
        async fn router_builds_with_the_archive_routes() {
            let f = fixture().await;
            let _router = build_router(Arc::clone(&f.state));
        }
    }

    // ── #418 / wat8: Meshtastic radio save ─────────────────────────────────

    fn radio_save(region_int: i32, preset_int: Option<i32>) -> MeshtasticRadioSave {
        MeshtasticRadioSave {
            region_int,
            preset: preset_int.map_or(PresetSave::Unpin, PresetSave::Pin),
            hops: 3,
            rx_boosted_gain: true,
            ignore_mqtt: true,
            tx_enabled: true,
        }
    }

    async fn save_radio_and_read_back(initial: &str, preset: Option<i32>) -> toml::Value {
        // A temp dir, not a temp file: the config lock and atomic write leave
        // sidecar files next to the config.
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("config.toml");
        std::fs::write(&file, initial).unwrap();
        let path = Some(file.to_string_lossy().into_owned());
        let saved = save_meshtastic_radio_to_config(&path, radio_save(3, preset))
            .await
            .unwrap();
        assert!(saved.is_some());
        let text = std::fs::read_to_string(&file).unwrap();
        toml::from_str(&text).unwrap()
    }

    #[tokio::test]
    async fn meshtastic_radio_save_in_custom_mode_removes_modem_preset() {
        let doc = save_radio_and_read_back(
            "[plugins.meshtastic.radio]\nmodem_preset = \"LONG_FAST\"\nhops = 3\n",
            None,
        )
        .await;
        let radio = &doc["plugins"]["meshtastic"]["radio"];
        assert!(
            radio.get("modem_preset").is_none(),
            "custom mode must drop modem_preset so connect doesn't force a preset (#418)"
        );
        assert_eq!(radio["region"].as_str(), Some("EU_868"));
        assert_eq!(radio["hops"].as_integer(), Some(3));
    }

    #[tokio::test]
    async fn meshtastic_radio_save_in_preset_mode_writes_modem_preset() {
        let doc = save_radio_and_read_back("", Some(3)).await;
        assert_eq!(
            doc["plugins"]["meshtastic"]["radio"]["modem_preset"].as_str(),
            Some("MEDIUM_SLOW")
        );
    }

    /// wat8.4: newer region codes are saved by name, and an unknown one leaves
    /// the saved region alone instead of writing "UNSET". The returned section
    /// is what the file now holds.
    #[tokio::test]
    async fn meshtastic_radio_save_handles_newer_and_unknown_regions() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("config.toml");
        std::fs::write(&file, "[plugins.meshtastic.radio]\nregion = \"US\"\n").unwrap();
        let path = Some(file.to_string_lossy().into_owned());
        let saved = save_meshtastic_radio_to_config(&path, radio_save(26, None))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(saved.region.as_deref(), Some("BR_902"));
        let saved = save_meshtastic_radio_to_config(&path, radio_save(99, None))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            saved.region.as_deref(),
            Some("BR_902"),
            "unknown code keeps it"
        );
    }

    #[tokio::test]
    async fn meshtastic_radio_save_with_unknown_preset_does_not_pin_long_fast() {
        let doc = save_radio_and_read_back(
            "[plugins.meshtastic.radio]\nmodem_preset = \"LONG_FAST\"\n",
            Some(99),
        )
        .await;
        assert!(doc["plugins"]["meshtastic"]["radio"]
            .get("modem_preset")
            .is_none());
    }

    /// A radio on custom settings, as the transport's snapshot reports it.
    fn custom_radio() -> bbs_plugin_api::MeshtasticLoRaConfig {
        bbs_plugin_api::MeshtasticLoRaConfig {
            use_preset: false,
            modem_preset: 0,
            bandwidth: 125,
            spread_factor: 12,
            coding_rate: 8,
            frequency_offset: 0.0,
            region: 3,
            hop_limit: 3,
            tx_enabled: true,
            tx_power: 27,
            channel_num: 0,
            override_frequency: 869.525,
            sx126x_rx_boosted_gain: true,
            ignore_mqtt: true,
        }
    }

    /// Web state with a config file holding `initial` and a mock Meshtastic
    /// transport whose radio reports `radio`.
    fn meshtastic_state(
        initial: &str,
        radio: Option<bbs_plugin_api::MeshtasticLoRaConfig>,
    ) -> (
        Arc<AppState>,
        Arc<MockHost>,
        tempfile::TempDir,
        std::path::PathBuf,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("config.toml");
        std::fs::write(&file, initial).unwrap();
        let mock = Arc::new(MockHost::new());
        mock.script_meshtastic(radio);
        let host: Arc<dyn Host> = mock.clone();
        let state = Arc::new(AppState::new(
            host,
            WebConfig {
                config_path: Some(file.to_string_lossy().into_owned()),
                ..WebConfig::default()
            },
        ));
        (state, mock, dir, file)
    }

    async fn patch_radio(state: Arc<AppState>, json: &str) -> Response {
        let body: PatchMeshtasticRadioBody = serde_json::from_str(json).unwrap();
        api_patch_meshtastic_radio_config(State(state), Extension(sysop()), Json(body)).await
    }

    fn radio_section(file: &std::path::Path) -> toml::Value {
        let doc: toml::Value = toml::from_str(&std::fs::read_to_string(file).unwrap()).unwrap();
        doc["plugins"]["meshtastic"]["radio"].clone()
    }

    /// A custom-mode PATCH with the zeros a preset-mode radio reports is
    /// refused before anything is saved or sent to the radio (#418).
    #[tokio::test]
    async fn meshtastic_radio_patch_rejects_custom_mode_with_zero_modem_values() {
        let original = "[plugins.meshtastic.radio]\nmodem_preset = \"LONG_FAST\"\n";
        let on_preset = bbs_plugin_api::MeshtasticLoRaConfig {
            use_preset: true,
            bandwidth: 0,
            spread_factor: 0,
            coding_rate: 0,
            ..custom_radio()
        };
        let (state, mock, _dir, file) = meshtastic_state(original, Some(on_preset));
        let resp = patch_radio(state, r#"{"use_preset": false, "manage_preset": false}"#).await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        assert_eq!(std::fs::read_to_string(&file).unwrap(), original);
        assert!(
            mock.meshtastic_calls().is_empty(),
            "nothing reaches the transport"
        );
    }

    /// e3et: a save that would write region 0 is refused with a 400, not
    /// reported as success.
    #[tokio::test]
    async fn meshtastic_radio_patch_refuses_region_unset() {
        let unset_radio = bbs_plugin_api::MeshtasticLoRaConfig {
            region: 0,
            ..custom_radio()
        };
        let (state, mock, _dir, file) = meshtastic_state("", Some(unset_radio));
        let resp = patch_radio(state, r#"{"region": 0, "hop_limit": 4}"#).await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "");
        assert!(mock.meshtastic_calls().is_empty());
    }

    /// wat8.2 / wat8.7: "don't manage" sends no modem fields; the radio keeps
    /// its custom settings, the pin is removed, and the running transport is
    /// told before the LoRa write.
    #[tokio::test]
    async fn meshtastic_radio_patch_dont_manage_keeps_custom_settings() {
        let (state, mock, _dir, file) = meshtastic_state(
            "[plugins.meshtastic.radio]\nmodem_preset = \"LONG_FAST\"\n",
            Some(custom_radio()),
        );
        let resp = patch_radio(state, r#"{"manage_preset": false, "hop_limit": 5}"#).await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert!(radio_section(&file).get("modem_preset").is_none());
        let calls = mock.meshtastic_calls();
        assert_eq!(calls.len(), 2);
        let MockMeshtasticCall::SetAutoApply(section) = &calls[0] else {
            panic!("the running transport is updated first: {calls:?}");
        };
        assert_eq!(section.modem_preset, None);
        assert_eq!(section.hops, 5);
        let MockMeshtasticCall::SetLora(lora) = &calls[1] else {
            panic!("then the radio write: {calls:?}");
        };
        assert!(!lora.use_preset, "custom settings kept");
        assert_eq!(lora.bandwidth, 125);
        assert_eq!(lora.override_frequency, 869.525);
        assert_eq!(lora.hop_limit, 5);
        assert_eq!(lora.tx_power, 27, "fields left out keep the radio's value");
    }

    /// wat8.7: stop pinning a preset while the radio is on it. The radio stays
    /// on the preset now, but config.toml and the running transport no longer
    /// pin it, so a later switch to custom settings isn't undone.
    #[tokio::test]
    async fn meshtastic_radio_patch_unpins_a_preset_the_radio_is_on() {
        let on_long_fast = bbs_plugin_api::MeshtasticLoRaConfig {
            use_preset: true,
            modem_preset: 0,
            ..custom_radio()
        };
        let (state, mock, _dir, file) = meshtastic_state(
            "[plugins.meshtastic.radio]\nmodem_preset = \"LONG_FAST\"\n",
            Some(on_long_fast),
        );
        let resp = patch_radio(state, r#"{"manage_preset": false}"#).await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert!(radio_section(&file).get("modem_preset").is_none());
        let calls = mock.meshtastic_calls();
        assert!(
            matches!(&calls[0], MockMeshtasticCall::SetAutoApply(s) if s.modem_preset.is_none())
        );
        assert!(
            matches!(&calls[1], MockMeshtasticCall::SetLora(l) if l.use_preset && l.modem_preset == 0)
        );
    }

    #[tokio::test]
    async fn meshtastic_radio_patch_pins_a_chosen_preset() {
        let (state, mock, _dir, file) = meshtastic_state("", Some(custom_radio()));
        let resp = patch_radio(
            state,
            r#"{"manage_preset": true, "use_preset": true, "modem_preset": 3}"#,
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            radio_section(&file)["modem_preset"].as_str(),
            Some("MEDIUM_SLOW")
        );
        let calls = mock.meshtastic_calls();
        assert!(
            matches!(&calls[0], MockMeshtasticCall::SetAutoApply(s) if s.modem_preset.as_deref() == Some("MEDIUM_SLOW"))
        );
        assert!(
            matches!(&calls[1], MockMeshtasticCall::SetLora(l) if l.use_preset && l.modem_preset == 3)
        );
    }

    /// e3et / wat8.3: when config.toml can't be written, nothing is sent to
    /// the radio or the running transport.
    #[tokio::test]
    async fn meshtastic_radio_patch_sends_nothing_when_the_save_fails() {
        let (state, mock, dir, _file) = meshtastic_state("", Some(custom_radio()));
        let missing = dir.path().join("missing").join("config.toml");
        let state = Arc::new(AppState::new(
            state.host.clone(),
            WebConfig {
                config_path: Some(missing.to_string_lossy().into_owned()),
                ..WebConfig::default()
            },
        ));
        let resp = patch_radio(state, r#"{"hop_limit": 4}"#).await;
        assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR);
        assert!(mock.meshtastic_calls().is_empty());
    }

    /// wat8.2: before the radio reports its settings, a save goes to
    /// config.toml and the running transport, and nothing to the radio.
    #[tokio::test]
    async fn meshtastic_radio_patch_before_sync_saves_without_writing_the_radio() {
        let (state, mock, _dir, file) = meshtastic_state("", None);
        let resp = patch_radio(
            state,
            r#"{"manage_preset": false, "region": 1, "hop_limit": 4, "tx_enabled": true,
                "sx126x_rx_boosted_gain": true, "ignore_mqtt": true}"#,
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        let body = body_json(resp).await;
        assert_eq!(body["applied"], false);
        assert_eq!(body["saved"], true);
        assert_eq!(radio_section(&file)["region"].as_str(), Some("US"));
        let calls = mock.meshtastic_calls();
        assert_eq!(calls.len(), 1);
        assert!(matches!(&calls[0], MockMeshtasticCall::SetAutoApply(_)));
    }

    #[tokio::test]
    async fn meshtastic_device_snapshot_reports_the_pinned_preset() {
        let (state, _mock, _dir, _file) = meshtastic_state(
            "[plugins.meshtastic.radio]\nmodem_preset = \"MEDIUM_TURBO\"\n",
            Some(custom_radio()),
        );
        let resp = api_get_meshtastic_device(State(state), Extension(sysop())).await;
        let body = body_json(resp).await;
        assert_eq!(body["pinned_modem_preset"], 16);
        assert_eq!(body["lora"]["bandwidth"], 125);
    }

    /// wat8.7: a body that says nothing about the modem leaves the pin alone,
    /// whatever mode the radio is in.
    #[tokio::test]
    async fn meshtastic_radio_patch_without_modem_fields_keeps_the_pin() {
        let (state, mock, _dir, file) = meshtastic_state(
            "[plugins.meshtastic.radio]\nmodem_preset = \"LONG_FAST\"\n",
            Some(custom_radio()),
        );
        let resp = patch_radio(state, r#"{"hop_limit": 5}"#).await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            radio_section(&file)["modem_preset"].as_str(),
            Some("LONG_FAST")
        );
        let calls = mock.meshtastic_calls();
        assert!(
            matches!(&calls[0], MockMeshtasticCall::SetAutoApply(s) if s.modem_preset.as_deref() == Some("LONG_FAST"))
        );
        // And the reverse: no pin stays no pin on a radio that is on a preset.
        let on_preset = bbs_plugin_api::MeshtasticLoRaConfig {
            use_preset: true,
            ..custom_radio()
        };
        let (state, _mock, _dir, file) = meshtastic_state("", Some(on_preset));
        let resp = patch_radio(state, r#"{"hop_limit": 5}"#).await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert!(radio_section(&file).get("modem_preset").is_none());
    }

    #[tokio::test]
    async fn meshtastic_radio_patch_refuses_an_unknown_preset() {
        let (state, mock, _dir, file) = meshtastic_state("", Some(custom_radio()));
        let resp = patch_radio(
            state,
            r#"{"manage_preset": true, "use_preset": true, "modem_preset": 99}"#,
        )
        .await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "");
        assert!(mock.meshtastic_calls().is_empty());
    }

    #[tokio::test]
    async fn meshtastic_radio_patch_refuses_manage_without_a_preset() {
        let (state, mock, _dir, _file) = meshtastic_state("", Some(custom_radio()));
        let resp = patch_radio(state, r#"{"manage_preset": true}"#).await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        assert!(mock.meshtastic_calls().is_empty());
    }

    /// e3et: with no config file, the running transport isn't changed (the
    /// file it mirrors didn't change either).
    #[tokio::test]
    async fn meshtastic_radio_patch_without_a_config_file_leaves_the_running_copy() {
        let mock = Arc::new(MockHost::new());
        mock.script_meshtastic(Some(custom_radio()));
        let host: Arc<dyn Host> = mock.clone();
        let state = Arc::new(AppState::new(
            host,
            WebConfig {
                config_path: Some(String::new()),
                ..WebConfig::default()
            },
        ));
        let resp = patch_radio(state, r#"{"hop_limit": 5}"#).await;
        assert_eq!(resp.status(), StatusCode::OK);
        let body = body_json(resp).await;
        assert_eq!(body["saved"], false);
        let calls = mock.meshtastic_calls();
        assert_eq!(calls.len(), 1, "only the radio write: {calls:?}");
        assert!(matches!(&calls[0], MockMeshtasticCall::SetLora(_)));
    }

    /// wat8.5: an unknown preset is refused by validation itself (not only by
    /// the manage_preset rule), but the radio's own unknown preset passes.
    #[tokio::test]
    async fn meshtastic_radio_patch_validates_presets_without_manage_preset() {
        let (state, mock, _dir, _file) = meshtastic_state("", Some(custom_radio()));
        let resp = patch_radio(state, r#"{"use_preset": true, "modem_preset": 99}"#).await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        assert!(mock.meshtastic_calls().is_empty());

        let newer = bbs_plugin_api::MeshtasticLoRaConfig {
            use_preset: true,
            modem_preset: 17,
            ..custom_radio()
        };
        let (state, mock, _dir, file) = meshtastic_state("", Some(newer));
        let resp = patch_radio(state, r#"{"manage_preset": false, "hop_limit": 4}"#).await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert!(radio_section(&file).get("modem_preset").is_none());
        let calls = mock.meshtastic_calls();
        assert!(
            matches!(&calls[1], MockMeshtasticCall::SetLora(l) if l.use_preset && l.modem_preset == 17)
        );
    }
}
