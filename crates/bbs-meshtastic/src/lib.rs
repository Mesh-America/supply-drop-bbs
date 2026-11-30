//! Meshtastic transport plugin for Supply Drop BBS.
//!
//! Supports both USB serial radios and TCP connections to `meshtasticd`.

mod command;
mod proto;
mod session;
mod stream;

use std::{
    net::SocketAddr,
    sync::{
        atomic::{AtomicU32, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};

use async_trait::async_trait;
use bbs_plugin_api::{
    error::{HostError, PluginError, TransportError},
    event::{DomainEvent, Notification, NotifyOutcome},
    identity::SessionId,
    transport::TransportEngine,
    FavouriteOutcome, Host, PermissionLevel, Plugin, Response,
};
use prost::Message as _;
use serde::{Deserialize, Serialize};
use tokio::sync::{mpsc, watch};
// tokio's Instant (not std's) so the ~30s session-key timeout respects
// `tokio::time::pause`/`advance` under `#[tokio::test(start_paused = true)]`
// — see the session_key_request_abandoned_after_30s_permits_a_fresh_request test.
use tokio::time::Instant;
use tracing::{debug, info, warn};

use bbs_plugin_api::MeshtasticAdminRequest;

use crate::{
    command::{format_response, parse_command, render_notification, truncate_utf8},
    proto::{
        admin_get_lora_config, admin_get_owner, admin_get_security_config, admin_get_session_key,
        admin_message, admin_reboot, admin_remove_favorite_node, admin_remove_fixed_position,
        admin_set_device_config, admin_set_favorite_node, admin_set_fixed_position,
        admin_set_lora_config, admin_set_owner, admin_set_time, direct_text_packet, from_radio,
        mesh_packet, mt_config, synthetic_pubkey, AdminMessage, Data, MeshPacket, MtConfig,
        NodeInfo, User, BROADCAST_ADDR, PORT_ADMIN_APP, PORT_NODEINFO_APP, PORT_TEXT_MESSAGE_APP,
    },
    session::SessionState,
    stream::{ClientEvent, MeshtasticClient, SerialConfig, TcpConfig},
};

const TRANSPORT_NAME: &str = "meshtastic";

// ── Connection type ───────────────────────────────────────────────────────────

/// How the Meshtastic transport connects to the radio device.
#[derive(Debug, Clone, Copy, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum MeshtasticConnectionType {
    /// Connect directly to a USB radio running Meshtastic firmware.
    #[default]
    Serial,
    /// Connect via TCP to `meshtasticd` or another Meshtastic TCP stream.
    Tcp,
    /// Connect to a Meshtastic-firmware Pi HAT via GPIO UART (`/dev/ttyAMA0`).
    Hat,
}

// ── Config ────────────────────────────────────────────────────────────────────

/// Radio parameter configuration stored in `[plugins.meshtastic.radio]`.
///
/// These values are pushed to the device automatically once config sync
/// completes after the transport connects (see `apply_config_on_connect`), so
/// changes made in setup or the web admin UI take effect the next time the BBS
/// connects.  The device persists the settings in its own flash.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct MeshtasticRadioConfig {
    /// Meshtastic region code (e.g. `"US"`, `"EU_868"`, `"ANZ"`).
    ///
    /// Sets the legal frequency range for the device.  See the Meshtastic
    /// documentation for the full list of region codes.
    #[serde(default)]
    pub region: Option<String>,

    /// Meshtastic modem preset (e.g. `"LONG_FAST"`, `"MEDIUM_SLOW"`).
    ///
    /// Predefined LoRa parameter profiles.  `"LONG_FAST"` is the Meshtastic
    /// default and works well for most outdoor deployments.
    ///
    /// When set, the device is put in preset mode with this preset.  When
    /// unset, the device keeps its current modem settings, including custom
    /// LoRa settings (`use_preset = false`) — see GitHub issue #418.
    #[serde(default)]
    pub modem_preset: Option<String>,

    /// Enable SX126x RX boosted gain — improves receive sensitivity. Default on.
    #[serde(default = "default_true")]
    pub rx_boosted_gain: bool,

    /// Maximum number of hops for packets originated by this node. Default 3.
    #[serde(default = "default_radio_hops")]
    pub hops: u32,

    /// Ignore packets that arrived over MQTT. Default on.
    #[serde(default = "default_true")]
    pub ignore_mqtt: bool,

    /// Whether the radio transmitter is enabled. Default on.
    #[serde(default = "default_true")]
    pub tx_enabled: bool,
}

impl Default for MeshtasticRadioConfig {
    fn default() -> Self {
        Self {
            region: None,
            modem_preset: None,
            rx_boosted_gain: true,
            hops: default_radio_hops(),
            ignore_mqtt: true,
            tx_enabled: true,
        }
    }
}

/// Configuration for the Meshtastic transport (`[plugins.meshtastic]`).
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct MeshtasticConfig {
    /// Set to `false` to disable this transport without removing the section.
    #[serde(default = "default_enabled")]
    pub enabled: bool,

    /// How to connect to the radio.
    #[serde(default)]
    pub connection_type: MeshtasticConnectionType,

    /// OS path to the USB serial device.
    #[serde(default)]
    pub serial_port: Option<String>,

    /// Baud rate for the serial connection.
    #[serde(default = "default_baud_rate")]
    pub baud_rate: u32,

    /// Address of a `meshtasticd` TCP listener.
    #[serde(default = "default_addr")]
    pub addr: SocketAddr,

    /// Optional single-character prefix that marks a message as a BBS command.
    #[serde(default)]
    pub command_prefix: Option<char>,

    /// Greeting sent to a node the first time it contacts the BBS.
    #[serde(default = "default_welcome_message")]
    pub welcome_message: String,

    /// Maximum bytes sent in one Meshtastic text payload.
    #[serde(default = "default_max_payload_bytes")]
    pub max_payload_bytes: usize,

    /// Days a radio-node credential remains valid. `0` disables auto-login.
    #[serde(default = "default_node_credential_ttl_days")]
    pub node_credential_ttl_days: u32,

    /// Hop limit for outbound direct-message replies.
    #[serde(default = "default_hop_limit")]
    pub hop_limit: u32,

    /// Request radio-layer acknowledgements for replies and notifications.
    #[serde(default = "default_want_ack")]
    pub want_ack: bool,

    /// Initial reconnect delay after a serial/TCP disconnect.
    #[serde(default = "default_reconnect_delay_initial_ms")]
    pub reconnect_delay_initial_ms: u64,

    /// Maximum reconnect delay after repeated failures.
    #[serde(default = "default_reconnect_delay_max_ms")]
    pub reconnect_delay_max_ms: u64,

    /// Radio parameter configuration.
    ///
    /// Applied to the device automatically when the BBS connects.
    ///
    /// Example:
    /// ```toml
    /// [plugins.meshtastic.radio]
    /// region       = "US"
    /// modem_preset = "LONG_FAST"
    /// ```
    #[serde(default)]
    pub radio: Option<MeshtasticRadioConfig>,

    /// Short node name shown on OLED maps and mesh UIs (≤ 4 chars).
    ///
    /// Applied to the device automatically when the BBS connects.
    #[serde(default)]
    pub short_name: Option<String>,

    /// Full node display name shown in Meshtastic apps.
    ///
    /// Applied to the device automatically when the BBS connects.
    #[serde(default)]
    pub long_name: Option<String>,

    /// Maximum number of nodes that may be protected (favorited) at once —
    /// see the "Persist Mesh Contacts" feature
    /// (`specs/001-persist-mesh-contacts/research.md` Decision 5b).
    ///
    /// Once this many nodes are protected, a newly-eligible sender's first
    /// DM evicts the oldest-protected, currently session-inactive node to
    /// make room, rather than growing the protected set further. Set this
    /// to your device's real `MAX_NUM_NODES` (firmware/hardware-dependent —
    /// check your device). Defaults to `100`. `0` disables protection
    /// entirely on this transport (no new node is ever protected).
    ///
    /// Enforced in `try_protect_node`'s call to
    /// `AdvertBus::mark_favourite_if_eligible_by_node_num`. (MeshCore's
    /// equivalent default is `350`, not `100` — the two are intentionally
    /// different, not drifted; real device capacity varies by transport and
    /// hardware.)
    #[serde(default = "default_protected_contact_cap")]
    pub protected_contact_cap: usize,
}

impl Default for MeshtasticConfig {
    fn default() -> Self {
        Self {
            enabled: default_enabled(),
            connection_type: MeshtasticConnectionType::default(),
            serial_port: None,
            baud_rate: default_baud_rate(),
            addr: default_addr(),
            command_prefix: None,
            welcome_message: default_welcome_message(),
            max_payload_bytes: default_max_payload_bytes(),
            node_credential_ttl_days: default_node_credential_ttl_days(),
            hop_limit: default_hop_limit(),
            want_ack: default_want_ack(),
            reconnect_delay_initial_ms: default_reconnect_delay_initial_ms(),
            reconnect_delay_max_ms: default_reconnect_delay_max_ms(),
            radio: None,
            short_name: None,
            long_name: None,
            protected_contact_cap: default_protected_contact_cap(),
        }
    }
}

impl MeshtasticConfig {
    fn reconnect_delay_initial(&self) -> Duration {
        Duration::from_millis(self.reconnect_delay_initial_ms.max(1))
    }

    fn reconnect_delay_max(&self) -> Duration {
        Duration::from_millis(
            self.reconnect_delay_max_ms
                .max(self.reconnect_delay_initial_ms.max(1)),
        )
    }
}

fn default_enabled() -> bool {
    false
}
fn default_true() -> bool {
    true
}
fn default_radio_hops() -> u32 {
    3
}
fn default_baud_rate() -> u32 {
    115_200
}
fn default_addr() -> SocketAddr {
    "127.0.0.1:4403"
        .parse()
        .expect("hard-coded address is valid")
}
fn default_welcome_message() -> String {
    "Welcome to Supply Drop BBS. LOGIN <user>, REGISTER <user>, or H for help.".to_owned()
}
fn default_max_payload_bytes() -> usize {
    220
}
fn default_node_credential_ttl_days() -> u32 {
    14
}
fn default_hop_limit() -> u32 {
    3
}
fn default_want_ack() -> bool {
    true
}
fn default_reconnect_delay_initial_ms() -> u64 {
    1_000
}
fn default_reconnect_delay_max_ms() -> u64 {
    60_000
}
fn default_protected_contact_cap() -> usize {
    100
}

// ── Transport ─────────────────────────────────────────────────────────────────

/// Meshtastic transport plugin handle.
pub struct MeshtasticTransport {
    host: Arc<dyn Host>,
    cmd_tx: mpsc::Sender<proto::ToRadio>,
    state: Arc<Mutex<SessionState>>,
    client_slot: Mutex<Option<MeshtasticClient>>,
    shutdown_tx: watch::Sender<bool>,
    command_prefix: Option<char>,
    welcome_message: String,
    max_payload_bytes: usize,
    node_credential_ttl_days: u32,
    hop_limit: u32,
    want_ack: bool,
    packet_counter: Arc<AtomicU32>,
    /// Maximum simultaneously-protected contacts on this transport (Persist
    /// Mesh Contacts feature) — see `MeshtasticConfig::protected_contact_cap`.
    protected_contact_cap: usize,
    /// Admin channel sender — stored so `start()` can register it with the host.
    admin_tx: mpsc::Sender<MeshtasticAdminRequest>,
    /// Admin channel receiver — taken by `start()` into the event loop.
    admin_rx: Mutex<Option<mpsc::Receiver<MeshtasticAdminRequest>>>,
    /// Radio config from `[plugins.meshtastic.radio]`, applied to the device
    /// automatically once config sync completes after connecting.
    radio_config: Option<MeshtasticRadioConfig>,
    /// Short node name from `[plugins.meshtastic]`, applied on connect.
    short_name: Option<String>,
    /// Long node name from `[plugins.meshtastic]`, applied on connect.
    long_name: Option<String>,
}

#[async_trait]
impl Plugin for MeshtasticTransport {
    type Config = MeshtasticConfig;

    fn name(&self) -> &'static str {
        TRANSPORT_NAME
    }

    fn version(&self) -> &'static str {
        env!("CARGO_PKG_VERSION")
    }

    async fn init(config: Self::Config, host: Arc<dyn Host>) -> Result<Self, PluginError> {
        let client = match config.connection_type {
            MeshtasticConnectionType::Tcp => {
                info!(addr = %config.addr, "meshtastic transport: connecting via TCP");
                MeshtasticClient::connect_tcp(TcpConfig {
                    addr: config.addr,
                    reconnect_delay_initial: config.reconnect_delay_initial(),
                    reconnect_delay_max: config.reconnect_delay_max(),
                })
            }
            MeshtasticConnectionType::Serial | MeshtasticConnectionType::Hat => {
                let port = config.serial_port.clone().ok_or_else(|| {
                    PluginError::InvalidConfig(
                        "connection_type 'serial'/'hat' requires serial_port to be set".into(),
                    )
                })?;
                let conn_label = if config.connection_type == MeshtasticConnectionType::Hat {
                    "via GPIO UART HAT"
                } else {
                    "via USB serial"
                };
                if let Some(alias) = bbs_serial_path::stable_alias_suggestion(&port) {
                    warn!(
                        port = %port,
                        stable_alias = %alias,
                        "meshtastic transport: {}",
                        bbs_serial_path::NUMBERED_PATH_ADVICE
                    );
                }
                info!(port = %port, baud = config.baud_rate, "meshtastic transport: connecting {conn_label}");
                MeshtasticClient::connect_serial(SerialConfig {
                    port,
                    baud_rate: config.baud_rate,
                    reconnect_delay_initial: config.reconnect_delay_initial(),
                    reconnect_delay_max: config.reconnect_delay_max(),
                })
            }
        };

        let cmd_tx = client.sender();
        let (shutdown_tx, _) = watch::channel(false);
        let (admin_tx, admin_rx) = mpsc::channel::<MeshtasticAdminRequest>(4);

        Ok(Self {
            host,
            cmd_tx,
            state: Arc::new(Mutex::new(SessionState::default())),
            client_slot: Mutex::new(Some(client)),
            shutdown_tx,
            command_prefix: config.command_prefix,
            welcome_message: config.welcome_message,
            max_payload_bytes: config.max_payload_bytes,
            node_credential_ttl_days: config.node_credential_ttl_days,
            hop_limit: config.hop_limit,
            want_ack: config.want_ack,
            packet_counter: Arc::new(AtomicU32::new(1)),
            protected_contact_cap: config.protected_contact_cap,
            admin_tx,
            admin_rx: Mutex::new(Some(admin_rx)),
            radio_config: config.radio,
            short_name: config.short_name,
            long_name: config.long_name,
        })
    }

    async fn start(&self) -> Result<(), PluginError> {
        let client = self
            .client_slot
            .lock()
            .expect("client_slot mutex poisoned")
            .take()
            .ok_or_else(|| {
                PluginError::StartFailed("meshtastic transport already started".into())
            })?;

        let admin_rx = self
            .admin_rx
            .lock()
            .expect("admin_rx mutex poisoned")
            .take()
            .ok_or_else(|| {
                PluginError::StartFailed("meshtastic admin channel already taken".into())
            })?;

        // Register admin channel with the host before spawning the event loop.
        self.host
            .register_meshtastic_admin_ops(self.admin_tx.clone());

        let host = Arc::clone(&self.host);
        let cmd_tx = self.cmd_tx.clone();
        let state = Arc::clone(&self.state);
        let shutdown_rx = self.shutdown_tx.subscribe();
        let prefix = self.command_prefix;
        let welcome = self.welcome_message.clone();
        let ttl_days = self.node_credential_ttl_days;
        let max_payload = self.max_payload_bytes;
        let hop_limit = self.hop_limit;
        let want_ack = self.want_ack;
        let packet_counter = Arc::clone(&self.packet_counter);
        let protected_contact_cap = self.protected_contact_cap;
        let auto_apply = AutoApplyConfig {
            radio: self.radio_config.clone(),
            short_name: self.short_name.clone(),
            long_name: self.long_name.clone(),
        };

        tokio::spawn(event_loop(
            client,
            host,
            cmd_tx,
            state,
            shutdown_rx,
            prefix,
            welcome,
            ttl_days,
            max_payload,
            hop_limit,
            want_ack,
            packet_counter,
            protected_contact_cap,
            admin_rx,
            auto_apply,
        ));

        // Subscribe to advisory domain events, mirroring the MeshCore transport.
        let mut domain_rx = self.host.events();
        let notif_host = Arc::clone(&self.host);
        let notif_cmd_tx = self.cmd_tx.clone();
        let notif_state = Arc::clone(&self.state);
        let notif_max_payload = self.max_payload_bytes;
        let notif_hop_limit = self.hop_limit;
        let notif_want_ack = self.want_ack;
        let notif_counter = Arc::clone(&self.packet_counter);
        let mut notif_shutdown_rx = self.shutdown_tx.subscribe();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    result = domain_rx.recv() => match result {
                        Ok(event) => {
                            push_domain_notification(
                                event,
                                &notif_host,
                                &notif_cmd_tx,
                                &notif_state,
                                notif_max_payload,
                                notif_hop_limit,
                                notif_want_ack,
                                &notif_counter,
                            ).await;
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
                            warn!("meshtastic: domain event stream lagged by {n}");
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                    },
                    _ = notif_shutdown_rx.changed() => break,
                }
            }
        });

        // NB: the meshtastic transport intentionally does NOT subscribe to the
        // advert-send bus. Meshtastic NodeInfo is only ever *originated* by the
        // device firmware (on boot, on a periodic timer, on hearing an unknown
        // node, or when answering a NodeInfo request) — a client-injected
        // NODEINFO_APP packet is not retransmitted by the firmware, so a manual
        // "send advert" can't make us appear. Discoverability is handled by
        // lowering `node_info_broadcast_secs` on connect (see enqueue_auto_apply).

        info!("meshtastic transport started");
        Ok(())
    }

    async fn stop(&self) -> Result<(), PluginError> {
        let _ = self.shutdown_tx.send(true);
        let sessions = self.state.lock().expect("state mutex poisoned").sessions();
        for session in sessions {
            let _ = self.host.end_session(session).await;
        }
        info!("meshtastic transport stop requested");
        Ok(())
    }
}

#[async_trait]
impl TransportEngine for MeshtasticTransport {
    async fn notify(
        &self,
        session: SessionId,
        payload: Notification,
    ) -> Result<NotifyOutcome, TransportError> {
        let node_num = {
            self.state
                .lock()
                .expect("state mutex poisoned")
                .node_for_session(session)
        };
        let Some(node_num) = node_num else {
            return Ok(NotifyOutcome::Dropped);
        };

        let text = truncate_utf8(&render_notification(&payload), self.max_payload_bytes);
        let packet_id = self.packet_counter.fetch_add(1, Ordering::Relaxed);
        self.cmd_tx
            .send(direct_text_packet(
                node_num,
                text,
                packet_id,
                self.hop_limit,
                self.want_ack,
            ))
            .await
            .map_err(|_| TransportError::ConnectionLost("meshtastic client closed".into()))?;
        Ok(NotifyOutcome::Queued)
    }
}

// ── Event loop ────────────────────────────────────────────────────────────────

/// Settings from config.toml that are pushed to the device automatically once
/// config sync completes after each (re)connection.  This is what makes
/// "configure in setup or web UI → it just works" true: the operator never has
/// to run a CLI command to apply settings.
#[derive(Clone, Default)]
struct AutoApplyConfig {
    radio: Option<MeshtasticRadioConfig>,
    short_name: Option<String>,
    long_name: Option<String>,
}

/// Pending admin request in the Meshtastic event loop.
///
/// Only GET operations are tracked here — they wait for the device's response.
/// SET operations (LoRa config, owner) are fire-and-forget: Meshtastic does not
/// send a reliable admin response for config writes — it applies them silently
/// (and reboots only when a LoRa parameter actually changes). Waiting for an ACK
/// would always time out, so SET requests reply success as soon as the command
/// is sent to the device.
#[allow(clippy::enum_variant_names)] // all are Get* by design; Set* are fire-and-forget
enum PendingMeshtasticAdmin {
    GetLora {
        request_id: u32,
        reply: tokio::sync::oneshot::Sender<Result<bbs_plugin_api::MeshtasticLoRaConfig, String>>,
    },
    GetOwner {
        request_id: u32,
        reply: tokio::sync::oneshot::Sender<Result<bbs_plugin_api::MeshtasticOwnerInfo, String>>,
    },
    GetSecurity {
        request_id: u32,
        reply: tokio::sync::oneshot::Sender<Result<bbs_plugin_api::MeshtasticSecurityInfo, String>>,
    },
}

/// True when the caller waiting on a pending GET has dropped its receiver
/// (i.e. timed out and given up), so the pending op can be safely discarded.
fn pending_reply_abandoned(op: &PendingMeshtasticAdmin) -> bool {
    match op {
        PendingMeshtasticAdmin::GetLora { reply, .. } => reply.is_closed(),
        PendingMeshtasticAdmin::GetOwner { reply, .. } => reply.is_closed(),
        PendingMeshtasticAdmin::GetSecurity { reply, .. } => reply.is_closed(),
    }
}

/// An admin WRITE waiting for a fresh session passkey before it can be sent.
///
/// Meshtastic gates admin writes on an 8-byte `session_passkey` that the device
/// only hands out in a get-response. So a write is deferred: we send a
/// session-key request, and once the passkey arrives we build and send the
/// write with it echoed in.
enum DeferredWrite {
    Lora {
        lora: proto::LoRaConfig,
        reply: Option<tokio::sync::oneshot::Sender<Result<(), String>>>,
    },
    Owner {
        user: proto::User,
        reply: Option<tokio::sync::oneshot::Sender<Result<(), String>>>,
    },
    /// Write the merged DeviceConfig (e.g. node_info_broadcast_secs). Reboots.
    Device { device: proto::DeviceConfig },
    /// Reboot the radio after `secs` (forces a boot-time NodeInfo broadcast).
    Reboot {
        secs: i32,
        reply: Option<tokio::sync::oneshot::Sender<Result<(), String>>>,
    },
    /// Sync the device clock to the host's current time. No reply, no reboot.
    Time,
    /// Set a fixed GPS position (decimal degrees). No reply, no reboot.
    SetFixedPosition { lat: f64, lon: f64 },
    /// Clear any fixed GPS position. No reply, no reboot.
    RemoveFixedPosition,
    /// Favorite a node — the native protect half of the "Persist Mesh
    /// Contacts" feature. No reply-bearing wire response. Unlike
    /// `SetOwner`/`SetConfig`/`Reboot`, nothing in the vendored
    /// `admin.proto` or this codebase's own testing asserts whether this
    /// command reboots the device — treated as reply-less rather than as
    /// verified reboot-free (audit finding, needs citation).
    /// `expected_generation` (from `FavouriteSnapshot.generation`) guards
    /// `flush_deferred_writes`'s and the disconnect handler's own
    /// revert-on-failure calls against clobbering a different, later protect
    /// on the same `node_num` (specs/001-persist-mesh-contacts/research.md
    /// Decision 8d).
    SetFavoriteNode {
        node_num: u32,
        expected_generation: u64,
    },
    /// Un-favorite a node — the native removal half of the "Persist Mesh
    /// Contacts" delete/eviction flow. No reply-bearing wire response, no
    /// reboot, and deliberately no `expected_generation`-style revert-on-
    /// failure field (unlike `SetFavoriteNode`), matching the delete
    /// direction's existing best-effort framing (specs/001-persist-mesh-
    /// contacts/research.md Decision 12, Decision 8c's "Scope note").
    /// **Not consequence-free**: if this write is lost (channel full, or
    /// the connection drops before it flushes) *and* the device's own
    /// periodic sync still reports the node as favorited when the next
    /// full sync arrives, `AdvertBus`'s grace-window merge
    /// (`PROTECT_GRACE_SECS`, `merge_protected_bit`) will re-adopt that
    /// reported state once the caller's `unprotect()` grace window has
    /// elapsed — silently reversing the local unprotect. This is the same,
    /// disclosed, time-bounded tradeoff Decision 12a already accepts for
    /// the identical reason on the protect side (a permanent latch would
    /// block legitimate external re-favoriting); it is not "no
    /// consequence," just a bounded and already-tested one (see
    /// `lost_removal_write_lets_stale_favorited_resync_re_adopt_after_grace_window`
    /// in `crates/bbs-plugin-api/src/advert.rs`).
    RemoveFavoriteNode { node_num: u32 },
}

/// Extract the `session_passkey` (AdminMessage field 101) from an inbound admin
/// packet, if present. Every Meshtastic admin get-response carries a fresh
/// 8-byte passkey; harvesting it lets us authorize subsequent writes.
fn harvest_session_passkey(msg: &proto::FromRadio) -> Option<Vec<u8>> {
    use prost::Message as _;
    let Some(from_radio::PayloadVariant::Packet(p)) = &msg.payload_variant else {
        return None;
    };
    let Some(mesh_packet::PayloadVariant::Decoded(d)) = &p.payload_variant else {
        return None;
    };
    if d.portnum != PORT_ADMIN_APP {
        return None;
    }
    let admin = AdminMessage::decode(d.payload.as_slice()).ok()?;
    (!admin.session_passkey.is_empty()).then_some(admin.session_passkey)
}

/// Send all deferred writes now that a session passkey is available.
#[allow(clippy::too_many_arguments)]
async fn flush_deferred_writes(
    cmd_tx: &mpsc::Sender<proto::ToRadio>,
    node: u32,
    passkey: &[u8],
    deferred: &mut Vec<DeferredWrite>,
    host: &Arc<dyn Host>,
    state: &Arc<Mutex<SessionState>>,
) {
    // Writes whose `try_send` failed (channel momentarily full) and that get
    // requeued for a future flush attempt rather than silently dropped.
    let mut retry: Vec<DeferredWrite> = Vec::new();
    for w in deferred.drain(..) {
        let rid = random_packet_id();
        match w {
            DeferredWrite::Lora { lora, reply } => {
                let sent = lora.clone();
                let ok = cmd_tx
                    .send(admin_set_lora_config(node, rid, lora, passkey.to_vec()))
                    .await
                    .is_ok();
                if ok {
                    // Every LoRa write the BBS sends (connect-time apply or web
                    // save) updates the cached device config. A reboot doesn't
                    // always drop the link (HAT UART, USB-serial bridges), so
                    // there may be no re-sync to refresh it otherwise.
                    state.lock().expect("state mutex poisoned").device_lora = Some(sent);
                }
                if let Some(r) = reply {
                    let _ = r.send(if ok {
                        Ok(())
                    } else {
                        Err("meshtastic client disconnected".into())
                    });
                }
                if ok {
                    info!("meshtastic: applied LoRa config to device");
                }
            }
            DeferredWrite::Owner { user, reply } => {
                let ok = cmd_tx
                    .send(admin_set_owner(node, rid, user, passkey.to_vec()))
                    .await
                    .is_ok();
                if let Some(r) = reply {
                    let _ = r.send(if ok {
                        Ok(())
                    } else {
                        Err("meshtastic client disconnected".into())
                    });
                }
                if ok {
                    info!("meshtastic: applied node owner info to device");
                }
            }
            DeferredWrite::Device { device } => {
                if cmd_tx
                    .try_send(admin_set_device_config(node, rid, device, passkey.to_vec()))
                    .is_ok()
                {
                    info!("meshtastic: applied device config (node_info_broadcast_secs) to device");
                }
            }
            DeferredWrite::Reboot { secs, reply } => {
                let ok = cmd_tx
                    .send(admin_reboot(node, rid, secs, passkey.to_vec()))
                    .await
                    .is_ok();
                if let Some(r) = reply {
                    let _ = r.send(if ok {
                        Ok(())
                    } else {
                        Err("meshtastic client disconnected".into())
                    });
                }
                if ok {
                    info!(secs, "meshtastic: requested radio reboot");
                }
            }
            DeferredWrite::Time => {
                let secs = unix_now_secs();
                if cmd_tx
                    .try_send(admin_set_time(node, rid, secs, passkey.to_vec()))
                    .is_ok()
                {
                    info!(unix_secs = secs, "meshtastic: synced device time");
                }
            }
            DeferredWrite::SetFixedPosition { lat, lon } => {
                // Requeue on a full channel rather than silently dropping: this
                // write encodes the sysop's current share/location preference,
                // and there is no other resync path for it short of a full
                // device reconnect (which re-derives it from
                // `host.node_location()` at the next ConfigCompleteId anyway).
                match cmd_tx.try_send(admin_set_fixed_position(
                    node,
                    rid,
                    lat,
                    lon,
                    passkey.to_vec(),
                )) {
                    Ok(()) => info!(lat, lon, "meshtastic: set fixed position on device"),
                    Err(e) => {
                        warn!(
                            lat,
                            lon,
                            error = %e,
                            "meshtastic: fixed-position write dropped; will retry"
                        );
                        retry.push(DeferredWrite::SetFixedPosition { lat, lon });
                    }
                }
            }
            DeferredWrite::RemoveFixedPosition => {
                // Same requeue-on-failure discipline as `SetFixedPosition` above
                // — a dropped clear would otherwise leave a stale position
                // broadcasting from the device indefinitely with no indication
                // anything failed.
                match cmd_tx.try_send(admin_remove_fixed_position(node, rid, passkey.to_vec())) {
                    Ok(()) => info!("meshtastic: cleared fixed position on device"),
                    Err(e) => {
                        warn!(
                            error = %e,
                            "meshtastic: fixed-position removal dropped; will retry"
                        );
                        retry.push(DeferredWrite::RemoveFixedPosition);
                    }
                }
            }
            DeferredWrite::SetFavoriteNode {
                node_num,
                expected_generation,
            } => {
                // try_send, not an awaited send (specs/001-persist-mesh-contacts/
                // research.md Decision 8): this write must never delay this
                // drain loop's other entries or event_loop's own message
                // processing. Round-21 fix, Decision 8d: on failure (plausible
                // specifically under the node-database-flood traffic this
                // feature targets), revert the local commit and re-arm the
                // pending-protect mark so a future message/advert retries —
                // without this, AdvertBus would permanently believe the
                // contact protected while the radio was never told.
                match cmd_tx.try_send(admin_set_favorite_node(
                    node,
                    rid,
                    node_num,
                    passkey.to_vec(),
                )) {
                    Ok(()) => info!(node_num, "meshtastic: set favorite flag on device"),
                    Err(e) => {
                        warn!(
                            node_num,
                            error = %e,
                            "meshtastic: favorite-set write dropped; reverting local protect"
                        );
                        host.advert_bus()
                            .revert_protect_by_node_num(node_num, expected_generation);
                        state
                            .lock()
                            .expect("state mutex poisoned")
                            .mark_pending_protect(node_num);
                    }
                }
            }
            DeferredWrite::RemoveFavoriteNode { node_num } => {
                // Decision 12c: re-validate immediately before sending — a
                // fresher protect for the same node may have landed after
                // the caller's own `unprotect()` call (e.g. this same drain
                // loop also carrying a newer SetFavoriteNode for node_num);
                // sending a stale removal in that case would silently undo
                // it.
                if host
                    .advert_bus()
                    .is_currently_favourited_by_node_num(node_num)
                {
                    debug!(
                        node_num,
                        "meshtastic: skipping favorite removal — a fresher protect landed since this write was queued"
                    );
                    continue;
                }
                // try_send, not an awaited send (specs/001-persist-mesh-contacts/
                // research.md Decision 8): this write must never delay this
                // drain loop's other entries or event_loop's own message
                // processing. Best-effort: if the channel is momentarily
                // full, this write is silently dropped (see
                // DeferredWrite::RemoveFavoriteNode's own doc comment for the
                // accepted, bounded residual risk) — logged here so it's at
                // least visible, not retried.
                match cmd_tx.try_send(admin_remove_favorite_node(
                    node,
                    rid,
                    node_num,
                    passkey.to_vec(),
                )) {
                    Ok(()) => info!(node_num, "meshtastic: cleared favorite flag on device"),
                    Err(e) => warn!(
                        node_num,
                        error = %e,
                        "meshtastic: favorite-removal write dropped"
                    ),
                }
            }
        }
    }
    deferred.extend(retry);
}

/// Fail/discard all deferred writes on a radio disconnect — called from
/// `event_loop`'s `ClientEvent::Disconnected` handling before any of these
/// writes ever reached `flush_deferred_writes`.
///
/// **BLOCKING fix, round 20, [research.md](research.md) Decision 8c**: a
/// connection drop between a protect commit and its deferred
/// `SetFavoriteNode` write actually flushing would otherwise silently and
/// permanently lose that protect for the life of the reconnect —
/// `decide_favourite` already committed local "Protected" state
/// synchronously, so the sender's next DM would see the terminal
/// `AlreadyProtected` outcome and nothing would ever retry. Reverts the
/// local commit and re-arms pending-protect, mirroring
/// `flush_deferred_writes`'s own channel-saturation revert (Decision 8d) for
/// the other way this write can fail to reach the radio.
/// `DeferredWrite::RemoveFavoriteNode` is deliberately left out — a dropped
/// delete write needs no revert-and-retry here the way `SetFavoriteNode`
/// does, matching Decision 12's best-effort framing for that direction (see
/// that variant's own doc comment for the bounded, disclosed residual risk
/// this framing accepts — it is not consequence-free, just not something
/// this function needs to actively correct).
fn discard_deferred_writes_on_disconnect(
    deferred_writes: &mut Vec<DeferredWrite>,
    host: &Arc<dyn Host>,
    state: &Arc<Mutex<SessionState>>,
) {
    for w in deferred_writes.drain(..) {
        let r = match w {
            DeferredWrite::Lora { reply, .. } => reply,
            DeferredWrite::Owner { reply, .. } => reply,
            DeferredWrite::Reboot { reply, .. } => reply,
            DeferredWrite::SetFavoriteNode {
                node_num,
                expected_generation,
            } => {
                host.advert_bus()
                    .revert_protect_by_node_num(node_num, expected_generation);
                state
                    .lock()
                    .expect("state mutex poisoned")
                    .mark_pending_protect(node_num);
                None
            }
            DeferredWrite::Device { .. }
            | DeferredWrite::Time
            | DeferredWrite::SetFixedPosition { .. }
            | DeferredWrite::RemoveFixedPosition
            | DeferredWrite::RemoveFavoriteNode { .. } => None,
        };
        if let Some(r) = r {
            let _ = r.send(Err("device disconnected".into()));
        }
    }
}

/// Current Unix time in seconds (truncated to u32, the wire field width).
fn unix_now_secs() -> u32 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as u32)
        .unwrap_or(0)
}

#[allow(clippy::too_many_arguments)]
async fn event_loop(
    mut client: MeshtasticClient,
    host: Arc<dyn Host>,
    cmd_tx: mpsc::Sender<proto::ToRadio>,
    state: Arc<Mutex<SessionState>>,
    mut shutdown_rx: watch::Receiver<bool>,
    command_prefix: Option<char>,
    welcome_message: String,
    node_credential_ttl_days: u32,
    max_payload_bytes: usize,
    hop_limit: u32,
    want_ack: bool,
    packet_counter: Arc<AtomicU32>,
    protected_contact_cap: usize,
    mut admin_rx: mpsc::Receiver<MeshtasticAdminRequest>,
    mut auto_apply: AutoApplyConfig,
) {
    let mut pending_admin: Option<PendingMeshtasticAdmin> = None;
    // Session passkey received from the last admin get-response; required to
    // authorize admin writes (Meshtastic AdminMessage field 101).
    let mut last_session_passkey: Vec<u8> = Vec::new();
    // Admin writes waiting for a fresh session passkey before they can be sent.
    let mut deferred_writes: Vec<DeferredWrite> = Vec::new();
    // True once we've sent a session-key request and are awaiting the passkey.
    let mut session_requested = false;
    // When the outstanding session-key request was sent, so `reap.tick()` can
    // abandon it if the response never arrives (round-16 fix, [research.md]
    // Decision 8b) — without this, a dropped first response latches
    // `session_requested` true forever for the connection, silently stalling
    // every later SetFavoriteNode/RemoveFavoriteNode write behind a request
    // that will never be retried.
    let mut session_requested_at: Option<Instant> = None;
    // Whether we've queued the config.toml auto-apply on this connection.
    // Reset on disconnect so settings re-apply after a reconnect.
    let mut auto_applied = false;
    // Periodically reap a pending GET whose caller has given up (its oneshot
    // receiver was dropped after the caller's own timeout). Without this, a GET
    // that never gets a device response would leave `pending_admin` set forever
    // and block every later admin operation with "another operation in progress".
    let mut reap = tokio::time::interval(Duration::from_secs(2));
    reap.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    loop {
        tokio::select! {
            _ = reap.tick() => {
                if pending_admin.as_ref().is_some_and(pending_reply_abandoned) {
                    warn!("meshtastic: clearing abandoned pending admin GET (no device response)");
                    pending_admin = None;
                }
                if session_requested && session_key_request_abandoned(session_requested_at) {
                    warn!("meshtastic: session-key request abandoned (no device response) — will retry on next write");
                    session_requested = false;
                    session_requested_at = None;
                }
            }
            event = client.recv() => match event {
                Some(ClientEvent::Connected) => {
                    info!("meshtastic: connected to radio");
                    auto_applied = false;
                    // The radio on this connection may not be the one the cache
                    // came from (or may have been changed while we were away), so
                    // web LoRa writes wait for this session's config sync.
                    state.lock().expect("state mutex poisoned").device_lora = None;
                }
                Some(ClientEvent::Disconnected { will_retry }) => {
                    // Fail any in-flight admin request.
                    if let Some(op) = pending_admin.take() {
                        let err = "device disconnected".to_owned();
                        match op {
                            PendingMeshtasticAdmin::GetLora { reply, .. } => { let _ = reply.send(Err(err)); }
                            PendingMeshtasticAdmin::GetOwner { reply, .. } => { let _ = reply.send(Err(err)); }
                            PendingMeshtasticAdmin::GetSecurity { reply, .. } => { let _ = reply.send(Err(err)); }
                        }
                    }
                    // Fail any deferred writes whose caller is waiting.
                    //
                    // BLOCKING fix, [research.md](research.md) Decision 8c: a
                    // connection drop between a protect commit and its
                    // deferred SetFavoriteNode write actually flushing would
                    // otherwise silently and permanently lose that protect
                    // for the life of the reconnect — decide_favourite
                    // already committed local "Protected" state synchronously,
                    // so the sender's next DM would see the terminal
                    // AlreadyProtected outcome and nothing would ever retry.
                    // Revert the local commit and re-arm pending-protect here,
                    // mirroring flush_deferred_writes's own channel-saturation
                    // revert (Decision 8d) for the other way this write can
                    // fail to reach the radio. RemoveFavoriteNode is
                    // deliberately left out — a dropped delete write has no
                    // correctness consequence (Decision 12's best-effort
                    // framing for that direction).
                    discard_deferred_writes_on_disconnect(&mut deferred_writes, &host, &state);
                    session_requested = false;
                    session_requested_at = None;
                    last_session_passkey.clear();
                    auto_applied = false;
                    if will_retry {
                        info!("meshtastic: radio disconnected, will retry");
                    } else {
                        info!("meshtastic: radio client shut down");
                        break;
                    }
                }
                Some(ClientEvent::FromRadio(msg)) => {
                    // Auto-apply config.toml settings once config sync completes.
                    // ConfigCompleteId marks the end of the initial sync, by which
                    // point MyInfo (node number) has already been received. We
                    // enqueue the writes and request a session key; the writes are
                    // sent once the passkey arrives (below).
                    if !auto_applied
                        && matches!(
                            msg.payload_variant,
                            Some(from_radio::PayloadVariant::ConfigCompleteId(_))
                        )
                    {
                        let (node, device_lora, device_owner, device_config) = {
                            let s = state.lock().expect("state poisoned");
                            (
                                s.my_node_num,
                                s.device_lora.clone(),
                                s.device_owner.clone(),
                                s.device_config.clone(),
                            )
                        };
                        if let Some(node) = node {
                            // Always sync the device clock to system time on connect.
                            deferred_writes.push(DeferredWrite::Time);
                            // Manage fixed position from the host's configured GPS:
                            // set it when a location is configured AND sharing is
                            // enabled (`[location].share_in_advert` — the same
                            // preference the MeshCore transport reads to decide
                            // whether to advertise position), clear it otherwise.
                            // Meshtastic has no separate device-side "share" bit like
                            // MeshCore's advert_loc_policy — a fixed position is
                            // broadcast via the node's own Position app port as soon
                            // as it's set, so gating the write itself is this
                            // transport's equivalent of the "Share Position in
                            // Advert" checkbox.
                            //
                            // Uses advert_location_state() (one snapshot), not
                            // node_location()/share_location_in_advert() read
                            // independently: even with no .await between them, a
                            // concurrent web-admin config write can land between two
                            // separate lock acquisitions on another thread under
                            // tokio's multi-threaded runtime — the same class of race
                            // as supply-drop-bbs / #226 (found in bbs-mesh; this
                            // call site has the narrower but structurally identical
                            // gap).
                            match host.advert_location_state() {
                                Some((lat, lon, true)) => {
                                    deferred_writes.push(DeferredWrite::SetFixedPosition { lat, lon })
                                }
                                _ => deferred_writes.push(DeferredWrite::RemoveFixedPosition),
                            }
                            // Push configured radio params, node name, and the
                            // node-info broadcast interval (all skip-if-unchanged).
                            enqueue_auto_apply(
                                &auto_apply,
                                device_lora.as_ref(),
                                device_owner.as_ref(),
                                device_config.as_ref(),
                                &mut deferred_writes,
                            );
                            request_session_key(
                                &cmd_tx,
                                node,
                                &mut session_requested,
                                &mut session_requested_at,
                                &deferred_writes,
                            );
                            auto_applied = true;
                        }
                    }

                    // Harvest a session passkey from any admin response and, once
                    // we have one, flush queued writes.
                    if let Some(pk) = harvest_session_passkey(&msg) {
                        last_session_passkey = pk;
                    }
                    if !deferred_writes.is_empty() && !last_session_passkey.is_empty() {
                        let node = state.lock().expect("state poisoned").my_node_num;
                        if let Some(node) = node {
                            flush_deferred_writes(
                                &cmd_tx,
                                node,
                                &last_session_passkey,
                                &mut deferred_writes,
                                &host,
                                &state,
                            )
                            .await;
                            session_requested = false;
                            session_requested_at = None;
                        }
                    }

                    // Check if this is an admin response packet before general dispatch.
                    let consumed = try_handle_admin_response(
                        &msg,
                        &mut pending_admin,
                        &mut last_session_passkey,
                        &state,
                    );
                    if !consumed {
                        handle_from_radio(
                            msg,
                            &host,
                            &cmd_tx,
                            &state,
                            command_prefix,
                            &welcome_message,
                            node_credential_ttl_days,
                            max_payload_bytes,
                            hop_limit,
                            want_ack,
                            &packet_counter,
                            protected_contact_cap,
                            &mut deferred_writes,
                            &mut session_requested,
                            &mut session_requested_at,
                        )
                        .await;
                    }
                }
                None => break,
            },
            Some(req) = admin_rx.recv() => {
                // Not a radio operation: update the running auto-apply copy
                // even while the radio is disconnected or still syncing.
                let Some(req) = take_auto_apply_request(&mut auto_apply, req) else {
                    continue;
                };
                let my_node_num = state.lock().expect("state mutex poisoned").my_node_num;
                let Some(my_node_num) = my_node_num else {
                    // Node number not yet received — reject all admin requests.
                    fn reject_no_num(req: MeshtasticAdminRequest) {
                        let e = "node num not yet received from radio".to_owned();
                        match req {
                            MeshtasticAdminRequest::GetLoRaConfig { reply } => { let _ = reply.send(Err(e)); }
                            MeshtasticAdminRequest::SetLoRaConfig { reply, .. } => { let _ = reply.send(Err(e)); }
                            MeshtasticAdminRequest::GetOwner { reply } => { let _ = reply.send(Err(e)); }
                            MeshtasticAdminRequest::SetOwner { reply, .. } => { let _ = reply.send(Err(e)); }
                            MeshtasticAdminRequest::GetSecurity { reply } => { let _ = reply.send(Err(e)); }
                            // Not connected yet → empty snapshot rather than an error.
                            MeshtasticAdminRequest::GetSnapshot { reply } => { let _ = reply.send(Ok(Default::default())); }
                            MeshtasticAdminRequest::Reboot { reply, .. } => { let _ = reply.send(Err(e)); }
                            MeshtasticAdminRequest::RemoveFavoriteNode { reply, .. } => { let _ = reply.send(Err(e)); }
                            // Consumed by take_auto_apply_request before this point.
                            MeshtasticAdminRequest::SetAutoApplyRadio { reply, .. } => { let _ = reply.send(Err("internal: auto-apply update not handled".into())); }
                        }
                    }
                    reject_no_num(req);
                    continue;
                };
                // Only GET operations use `pending_admin` (one in flight at a
                // time). SET operations are queued as deferred writes, so they
                // are not blocked by a pending GET.
                if pending_admin.is_some()
                    && matches!(
                        req,
                        MeshtasticAdminRequest::GetLoRaConfig { .. }
                            | MeshtasticAdminRequest::GetOwner { .. }
                            | MeshtasticAdminRequest::GetSecurity { .. }
                    )
                {
                    let e = "another admin operation is already in progress".to_owned();
                    match req {
                        MeshtasticAdminRequest::GetLoRaConfig { reply } => { let _ = reply.send(Err(e)); }
                        MeshtasticAdminRequest::GetOwner { reply } => { let _ = reply.send(Err(e)); }
                        MeshtasticAdminRequest::GetSecurity { reply } => { let _ = reply.send(Err(e)); }
                        _ => unreachable!(),
                    }
                    continue;
                }
                match req {
                    MeshtasticAdminRequest::GetLoRaConfig { reply } => {
                        // Use a varied packet id, not the sequential counter: the
                        // device dedups by (from, id) and silently drops admin
                        // requests whose id it has seen before, so a low/repeating
                        // id yields no response (the GET then reaps as abandoned).
                        let rid = random_packet_id();
                        if cmd_tx.send(admin_get_lora_config(my_node_num, rid)).await.is_err() {
                            let _ = reply.send(Err("meshtastic client disconnected".into()));
                        } else {
                            pending_admin = Some(PendingMeshtasticAdmin::GetLora { request_id: rid, reply });
                        }
                    }
                    MeshtasticAdminRequest::SetLoRaConfig { config, reply } => {
                        // The web admin keeps the running auto-apply copy in step
                        // with config.toml through SetAutoApplyRadio, sent before
                        // this write (#418, supply-drop-bbs-wat8.7).
                        let cached = state.lock().expect("state mutex poisoned").device_lora.clone();
                        let lora = match lora_for_web_write(cached, &config) {
                            Ok(lora) => lora,
                            Err(e) => {
                                let _ = reply.send(Err(e));
                                continue;
                            }
                        };
                        // Queue the write and request a session key. The write is
                        // sent (and `reply` completed) once the passkey arrives.
                        deferred_writes.push(DeferredWrite::Lora { lora, reply: Some(reply) });
                        request_session_key(&cmd_tx, my_node_num, &mut session_requested, &mut session_requested_at, &deferred_writes);
                    }
                    MeshtasticAdminRequest::GetOwner { reply } => {
                        let rid = random_packet_id();
                        if cmd_tx.send(admin_get_owner(my_node_num, rid)).await.is_err() {
                            let _ = reply.send(Err("meshtastic client disconnected".into()));
                        } else {
                            pending_admin = Some(PendingMeshtasticAdmin::GetOwner { request_id: rid, reply });
                        }
                    }
                    MeshtasticAdminRequest::SetOwner { long_name, short_name, reply } => {
                        let user = owner_user(long_name.as_deref(), short_name.as_deref());
                        deferred_writes.push(DeferredWrite::Owner { user, reply: Some(reply) });
                        request_session_key(&cmd_tx, my_node_num, &mut session_requested, &mut session_requested_at, &deferred_writes);
                    }
                    MeshtasticAdminRequest::GetSecurity { reply } => {
                        let rid = random_packet_id();
                        if cmd_tx.send(admin_get_security_config(my_node_num, rid)).await.is_err() {
                            let _ = reply.send(Err("meshtastic client disconnected".into()));
                        } else {
                            pending_admin = Some(PendingMeshtasticAdmin::GetSecurity { request_id: rid, reply });
                        }
                    }
                    MeshtasticAdminRequest::GetSnapshot { reply } => {
                        // Served instantly from the sync cache — no device round-trip.
                        let snapshot = {
                            let st = state.lock().expect("state mutex poisoned");
                            device_snapshot(
                                st.device_lora.as_ref(),
                                st.device_owner.as_ref(),
                                st.device_security.as_ref(),
                            )
                        };
                        let _ = reply.send(Ok(snapshot));
                    }
                    MeshtasticAdminRequest::Reboot { seconds, reply } => {
                        // Admin write → needs a session passkey; queue it and
                        // request the key (sent once the passkey arrives).
                        deferred_writes.push(DeferredWrite::Reboot {
                            secs: seconds,
                            reply: Some(reply),
                        });
                        request_session_key(&cmd_tx, my_node_num, &mut session_requested, &mut session_requested_at, &deferred_writes);
                    }
                    MeshtasticAdminRequest::RemoveFavoriteNode { node_num, reply } => {
                        // Fire-and-forget, no correlated wire response (Decision
                        // 8c's "Scope note") — `reply` confirms the write was
                        // queued, not that the device applied it.
                        deferred_writes.push(DeferredWrite::RemoveFavoriteNode { node_num });
                        request_session_key(&cmd_tx, my_node_num, &mut session_requested, &mut session_requested_at, &deferred_writes);
                        let _ = reply.send(Ok(()));
                    }
                    // Normally consumed by take_auto_apply_request; apply it
                    // here too so the request can never succeed without effect.
                    MeshtasticAdminRequest::SetAutoApplyRadio { radio, reply } => {
                        apply_auto_apply_update(&mut auto_apply.radio, &radio);
                        let _ = reply.send(Ok(()));
                    }
                }
            },
            _ = shutdown_rx.changed() => {
                info!("meshtastic: shutdown signal received");
                break;
            }
        }
    }
}

/// Overlay the operator's `[plugins.meshtastic.radio]` settings onto the
/// device's current LoRa config and return the config to write.
///
/// Always starts from the device's config, never from a zeroed default: a bare
/// `LoRaConfig { .. ..Default::default() }` would set `tx_enabled = false` and
/// `hop_limit = 0`, and would wipe any custom modem parameters.
///
/// Region and modem preset are only touched when they are set in the config.
/// In particular, preset mode (`use_preset = true`) is forced only when
/// `modem_preset` is set. When it is unset the device keeps its current modem
/// settings, including custom ones (`use_preset = false` with its own
/// bandwidth, spreading factor, coding rate and frequency) — GitHub issue #418.
fn merge_radio_config(
    current: &proto::LoRaConfig,
    radio: &MeshtasticRadioConfig,
) -> proto::LoRaConfig {
    let mut desired = current.clone();
    // An unrecognised preset name leaves the modem settings alone, like an
    // unrecognised region: it used to become LONG_FAST and be forced onto the
    // radio (supply-drop-bbs-wat8.5).
    if let Some(code) = radio.modem_preset.as_deref().and_then(preset_code) {
        desired.use_preset = true;
        desired.modem_preset = code;
    }
    // An UNSET or unrecognised region leaves the device's region alone: writing
    // region 0 would stop the radio transmitting (see `config_warnings`).
    if let Some(code) = radio.region.as_deref().and_then(region_code) {
        desired.region = code;
    }
    desired.hop_limit = radio.hops;
    desired.tx_enabled = radio.tx_enabled;
    desired.sx126x_rx_boosted_gain = radio.rx_boosted_gain;
    desired.ignore_mqtt = radio.ignore_mqtt;
    desired
}

/// Replace the running transport's copy of `[plugins.meshtastic.radio]` with
/// the section the web admin just saved to `config.toml`.
///
/// The transport reads the radio section once at startup and applies it on
/// every connect. The web admin sends this after a save (before the LoRa
/// write), so the reconnect that follows the write's reboot applies exactly
/// what was saved instead of the startup copy (GitHub issue #418). It replaces
/// the earlier approach of guessing the saved section from the LoRa write,
/// which couldn't tell "stop pinning a preset" from "pin the preset the radio
/// is on" (supply-drop-bbs-wat8.7).
fn apply_auto_apply_update(
    radio: &mut Option<MeshtasticRadioConfig>,
    update: &bbs_plugin_api::MeshtasticAutoApplyRadio,
) {
    *radio = Some(MeshtasticRadioConfig {
        region: update.region.clone(),
        modem_preset: update.modem_preset.clone(),
        rx_boosted_gain: update.rx_boosted_gain,
        hops: update.hops,
        ignore_mqtt: update.ignore_mqtt,
        tx_enabled: update.tx_enabled,
    });
}

/// Build the LoRa config a web Settings save writes to the radio.
///
/// - Refuses until the radio has reported its LoRa config this session
///   (`cached` is `None`): without it, every field the web form doesn't carry
///   would be reset to zero (supply-drop-bbs-wat8.1). Connect-time apply and
///   the CLI refuse in the same situation.
/// - Never writes region 0 (UNSET), which stops the radio transmitting
///   (supply-drop-bbs-wat8.4): 0 from the form keeps the radio's region, and
///   if that is 0 too the write is refused. An unknown code is refused unless
///   it is the radio's own.
/// - Refuses custom mode without modem values (`invalid_custom_lora`).
fn lora_for_web_write(
    cached: Option<proto::LoRaConfig>,
    config: &bbs_plugin_api::MeshtasticLoRaConfig,
) -> Result<proto::LoRaConfig, String> {
    let base = cached.ok_or_else(|| {
        "the radio hasn't reported its LoRa settings yet; try again in a few seconds".to_owned()
    })?;
    let current_region = base.region;
    let mut lora = lora_onto(base, config);
    if lora.region == 0 {
        lora.region = current_region;
    }
    if lora.region == 0 {
        return Err("the radio has no region set; choose your region before saving".to_owned());
    }
    // A code this build doesn't know is only passed through when it is the
    // radio's own (newer firmware); anything else could be UNSET to the radio.
    if region_int_to_str(lora.region).is_none() && lora.region != current_region {
        return Err(format!("unknown region code {}", lora.region));
    }
    if let Some(e) = invalid_custom_lora(&lora) {
        return Err(e);
    }
    Ok(lora)
}

/// Refuse a custom-mode LoRa write without a bandwidth, spreading factor and
/// coding rate. A radio on a preset reports those as 0, and writing them in
/// custom mode would leave it on an invalid modem config, off the mesh (#418).
fn invalid_custom_lora(lora: &proto::LoRaConfig) -> Option<String> {
    (!lora.use_preset && (lora.bandwidth == 0 || lora.spread_factor == 0 || lora.coding_rate == 0))
        .then(|| {
            "custom modem settings need a bandwidth, spreading factor and coding rate".to_owned()
        })
}

/// Overlay the web/host LoRa DTO onto `base` and return the wire `LoRaConfig`.
///
/// `base` is the device's last-reported LoRa config when there is one, so the
/// fields the DTO doesn't carry (duty-cycle override, ignore list, OK-to-MQTT,
/// and so on) keep the device's values instead of being reset to zero by a
/// web save (supply-drop-bbs-wat8.1).
fn lora_onto(
    base: proto::LoRaConfig,
    config: &bbs_plugin_api::MeshtasticLoRaConfig,
) -> proto::LoRaConfig {
    proto::LoRaConfig {
        use_preset: config.use_preset,
        modem_preset: config.modem_preset,
        bandwidth: config.bandwidth,
        spread_factor: config.spread_factor,
        coding_rate: config.coding_rate,
        frequency_offset: config.frequency_offset,
        region: config.region,
        hop_limit: config.hop_limit,
        tx_enabled: config.tx_enabled,
        tx_power: config.tx_power,
        channel_num: config.channel_num,
        override_frequency: config.override_frequency,
        sx126x_rx_boosted_gain: config.sx126x_rx_boosted_gain,
        ignore_mqtt: config.ignore_mqtt,
        ..base
    }
}

/// Handle a `SetAutoApplyRadio` admin request: replace the running copy of
/// the radio section and reply. It isn't a radio operation, so it works
/// while the radio is disconnected or still syncing. Returns any other
/// request unchanged for the caller to handle.
fn take_auto_apply_request(
    auto_apply: &mut AutoApplyConfig,
    req: MeshtasticAdminRequest,
) -> Option<MeshtasticAdminRequest> {
    match req {
        MeshtasticAdminRequest::SetAutoApplyRadio { radio, reply } => {
            apply_auto_apply_update(&mut auto_apply.radio, &radio);
            info!(
                region = ?radio.region,
                modem_preset = ?radio.modem_preset,
                "meshtastic: radio settings updated from the web admin"
            );
            let _ = reply.send(Ok(()));
            None
        }
        other => Some(other),
    }
}

/// Warnings about `[plugins.meshtastic.radio]` against the device's current
/// LoRa config, logged on connect and printed by `node set-meshtastic-radio`.
///
/// - The radio is on custom LoRa settings but `modem_preset` is set, so it is
///   being switched to that preset. Most installs upgraded past #418 hit this:
///   earlier versions saved a `modem_preset` whenever the web page saved.
/// - `region` or `modem_preset` is "UNSET" or a name this build doesn't know,
///   so it is ignored and the device keeps its setting
///   (supply-drop-bbs-wat8.4, wat8.5).
/// - `region` or `modem_preset` is deprecated upstream.
fn config_warnings(current: &proto::LoRaConfig, radio: &MeshtasticRadioConfig) -> Vec<String> {
    let mut warnings = Vec::new();
    if let Some(preset) = radio.modem_preset.as_deref() {
        match bbs_plugin_api::meshtastic::preset_by_name(preset) {
            None => warnings.push(format!(
                "[plugins.meshtastic.radio] sets modem_preset = \"{preset}\", which is not a \
                 Meshtastic preset this version knows, so it is ignored and the radio keeps \
                 its current modem settings. Use one of Meshtastic's preset names, in upper \
                 case (for example \"LONG_FAST\" or \"MEDIUM_SLOW\"), or remove the line."
            )),
            Some(code) => {
                if !current.use_preset {
                    warnings.push(format!(
                        "the radio uses custom LoRa settings, but [plugins.meshtastic.radio] \
                         sets modem_preset = \"{preset}\", so the radio is being switched to \
                         that preset. To keep the custom settings, remove modem_preset from \
                         config.toml, then restart the BBS (or re-run node \
                         set-meshtastic-radio)."
                    ));
                }
                if code.deprecated {
                    warnings.push(format!(
                        "[plugins.meshtastic.radio] sets modem_preset = \"{preset}\", which \
                         Meshtastic has deprecated. Check your radio still accepts it."
                    ));
                }
            }
        }
    }
    if let Some(region) = radio.region.as_deref() {
        if region == "UNSET" {
            warnings.push(
                "[plugins.meshtastic.radio] sets region = \"UNSET\", which the BBS never \
                 writes because it would stop the radio transmitting; the radio keeps its \
                 current region. Set your region code, or remove the line."
                    .to_owned(),
            );
        } else if bbs_plugin_api::meshtastic::region_by_name(region).is_some_and(|c| c.deprecated) {
            warnings.push(format!(
                "[plugins.meshtastic.radio] sets region = \"{region}\", which Meshtastic has \
                 deprecated. Check your radio still accepts it."
            ));
        } else if region_code(region).is_none() {
            warnings.push(format!(
                "[plugins.meshtastic.radio] sets region = \"{region}\", which is not a \
                 Meshtastic region this version knows, so it is ignored and the radio keeps \
                 its current region. Set an upper-case region code such as \"US\" or \
                 \"EU_868\", or remove the line."
            ));
        }
    }
    warnings
}

/// Target NodeInfo broadcast interval pushed to the device so it re-announces
/// itself periodically (firmware minimum is 3600s / 1h — lower values are
/// clamped by the firmware). This is the only firmware-supported way to keep a
/// node discoverable; client-injected NodeInfo packets are not retransmitted.
const NODE_INFO_BROADCAST_SECS: u32 = 3600;

/// Queue the operator's configured radio and node-name settings as deferred
/// writes, to be sent once a session passkey is obtained. Called once per
/// connection after config sync completes — this is what makes settings from
/// setup or the web UI take effect automatically on connect.
fn enqueue_auto_apply(
    cfg: &AutoApplyConfig,
    device_lora: Option<&proto::LoRaConfig>,
    device_owner: Option<&proto::User>,
    device_config: Option<&proto::DeviceConfig>,
    deferred: &mut Vec<DeferredWrite>,
) {
    // Device config: lower node_info_broadcast_secs so the firmware re-announces
    // the node hourly. Merge onto the captured DeviceConfig so role and every
    // other field are preserved; skip the write (and its reboot) when unchanged.
    if let Some(current) = device_config {
        if current.node_info_broadcast_secs != NODE_INFO_BROADCAST_SECS {
            let mut desired = current.clone();
            desired.node_info_broadcast_secs = NODE_INFO_BROADCAST_SECS;
            info!(
                from = current.node_info_broadcast_secs,
                to = NODE_INFO_BROADCAST_SECS,
                "meshtastic: queuing device config — node_info_broadcast_secs change"
            );
            deferred.push(DeferredWrite::Device { device: desired });
        } else {
            info!("meshtastic: node_info_broadcast_secs already matches, skipping (no reboot)");
        }
    }
    if let Some(radio) = &cfg.radio {
        // Build the desired config by *overlaying* our settings onto the
        // device's current LoRa config (see `merge_radio_config`).
        //
        // Writing LoRa config reboots the radio even when unchanged, so we skip
        // the write entirely when the merged result equals what's on the device.
        if let Some(current) = device_lora {
            for msg in config_warnings(current, radio) {
                warn!("meshtastic: {msg}");
            }
            let desired = merge_radio_config(current, radio);
            if desired == *current {
                info!(
                    "meshtastic: radio config already matches device, skipping write (no reboot)"
                );
            } else {
                // Log exactly which fields differ so a spurious reboot-on-every-
                // connect can be diagnosed (the device may not report a field we
                // force, making the compare always fail).
                info!(
                    use_preset = ?(current.use_preset, desired.use_preset),
                    region = ?(current.region, desired.region),
                    modem_preset = ?(current.modem_preset, desired.modem_preset),
                    hop_limit = ?(current.hop_limit, desired.hop_limit),
                    tx_enabled = ?(current.tx_enabled, desired.tx_enabled),
                    rx_boosted_gain = ?(current.sx126x_rx_boosted_gain, desired.sx126x_rx_boosted_gain),
                    ignore_mqtt = ?(current.ignore_mqtt, desired.ignore_mqtt),
                    "meshtastic: queuing radio config — fields differ (current, desired)"
                );
                deferred.push(DeferredWrite::Lora {
                    lora: desired,
                    reply: None,
                });
            }
        } else {
            warn!(
                "meshtastic: device LoRa config not captured during sync; \
                 skipping radio apply to avoid clobbering device settings"
            );
        }
    }
    if cfg.short_name.is_some() || cfg.long_name.is_some() {
        let user = owner_user(cfg.long_name.as_deref(), cfg.short_name.as_deref());
        // SetOwner also reboots the radio on current firmware. Skip the write
        // when the device already carries this exact (clamped) name — otherwise
        // every connect reboots the device and resets its periodic NodeInfo
        // broadcast timer, so neighbours never learn about us.
        let already_set = device_owner
            .is_some_and(|u| u.long_name == user.long_name && u.short_name == user.short_name);
        if already_set {
            info!(
                long_name = %user.long_name,
                short_name = %user.short_name,
                "meshtastic: node name already matches device, skipping write (no reboot)"
            );
        } else {
            info!(
                captured = device_owner.is_some(),
                device_long = device_owner.map(|u| u.long_name.as_str()).unwrap_or("<not captured>"),
                device_short = device_owner.map(|u| u.short_name.as_str()).unwrap_or("<not captured>"),
                config_long = %user.long_name,
                config_short = %user.short_name,
                "meshtastic: queuing node name — differs from device (or device owner not captured)"
            );
            deferred.push(DeferredWrite::Owner { user, reply: None });
        }
    }
}

/// True once an outstanding session-key request has gone unanswered for more
/// than 30s — the device is presumed gone (or the response was lost), so
/// `event_loop`'s reap tick clears the flag and lets the next write attempt
/// issue a fresh request rather than waiting forever.
fn session_key_request_abandoned(session_requested_at: Option<Instant>) -> bool {
    session_requested_at.is_some_and(|at| at.elapsed() > Duration::from_secs(30))
}

/// Request a session key from the device (to authorize queued writes), unless a
/// request is already outstanding or there is nothing to write.
///
/// Uses `try_send`, not an awaited send (specs/001-persist-mesh-contacts/
/// research.md Decision 8's round-3 correction): this closes a blocking-send
/// gap this feature's new callers hit on a hot path, and also benefits the
/// existing `SetOwner`/`Reboot` callers.
fn request_session_key(
    cmd_tx: &mpsc::Sender<proto::ToRadio>,
    node: u32,
    session_requested: &mut bool,
    session_requested_at: &mut Option<Instant>,
    deferred: &[DeferredWrite],
) {
    if *session_requested || deferred.is_empty() {
        return;
    }
    if cmd_tx
        .try_send(admin_get_session_key(node, random_packet_id()))
        .is_ok()
    {
        *session_requested = true;
        *session_requested_at = Some(Instant::now());
    }
}

/// Try to handle an admin-channel response packet.
///
/// Returns `true` if the message was consumed (caller should skip general dispatch).
/// Updates `session_passkey` with any passkey found in the decoded `AdminMessage`.
fn try_handle_admin_response(
    msg: &proto::FromRadio,
    pending_admin: &mut Option<PendingMeshtasticAdmin>,
    session_passkey: &mut Vec<u8>,
    state: &Mutex<SessionState>,
) -> bool {
    use prost::Message as _;

    let Some(from_radio::PayloadVariant::Packet(packet)) = &msg.payload_variant else {
        return false;
    };
    let Some(mesh_packet::PayloadVariant::Decoded(data)) = &packet.payload_variant else {
        return false;
    };
    if data.portnum != PORT_ADMIN_APP {
        return false;
    }

    match pending_admin.take() {
        Some(PendingMeshtasticAdmin::GetLora { request_id, reply }) => {
            if data.reply_id != request_id && data.request_id != request_id {
                *pending_admin = Some(PendingMeshtasticAdmin::GetLora { request_id, reply });
                return false;
            }
            match AdminMessage::decode(data.payload.as_slice()) {
                Ok(msg) => {
                    // Capture session passkey for subsequent SET commands.
                    if !msg.session_passkey.is_empty() {
                        *session_passkey = msg.session_passkey.clone();
                    }
                    match msg.payload_variant {
                        Some(admin_message::PayloadVariant::GetConfigResponse(MtConfig {
                            payload_variant: Some(mt_config::PayloadVariant::Lora(lora)),
                        })) => {
                            // A live read is the freshest view of the radio; keep
                            // it so later web writes preserve what's there now.
                            state.lock().expect("state mutex poisoned").device_lora =
                                Some(lora.clone());
                            let config = bbs_plugin_api::MeshtasticLoRaConfig {
                                use_preset: lora.use_preset,
                                modem_preset: lora.modem_preset,
                                bandwidth: lora.bandwidth,
                                spread_factor: lora.spread_factor,
                                coding_rate: lora.coding_rate,
                                frequency_offset: lora.frequency_offset,
                                region: lora.region,
                                hop_limit: lora.hop_limit,
                                tx_enabled: lora.tx_enabled,
                                tx_power: lora.tx_power,
                                channel_num: lora.channel_num,
                                override_frequency: lora.override_frequency,
                                sx126x_rx_boosted_gain: lora.sx126x_rx_boosted_gain,
                                ignore_mqtt: lora.ignore_mqtt,
                            };
                            let _ = reply.send(Ok(config));
                        }
                        _ => {
                            let _ = reply.send(Err(
                                "unexpected admin response (expected LoRa config)".into(),
                            ));
                        }
                    }
                }
                Err(e) => {
                    let _ = reply.send(Err(format!("failed to decode admin response: {e}")));
                }
            }
            true
        }
        Some(PendingMeshtasticAdmin::GetOwner { request_id, reply }) => {
            if data.reply_id != request_id && data.request_id != request_id {
                *pending_admin = Some(PendingMeshtasticAdmin::GetOwner { request_id, reply });
                return false;
            }
            match AdminMessage::decode(data.payload.as_slice()) {
                Ok(msg) => {
                    if !msg.session_passkey.is_empty() {
                        *session_passkey = msg.session_passkey.clone();
                    }
                    match msg.payload_variant {
                        Some(admin_message::PayloadVariant::GetOwnerResponse(user)) => {
                            let info = bbs_plugin_api::MeshtasticOwnerInfo {
                                id: user.id,
                                long_name: user.long_name,
                                short_name: user.short_name,
                                public_key_hex: hex_encode(&user.public_key),
                            };
                            let _ = reply.send(Ok(info));
                        }
                        _ => {
                            let _ = reply.send(Err(
                                "unexpected admin response (expected owner info)".into(),
                            ));
                        }
                    }
                }
                Err(e) => {
                    let _ = reply.send(Err(format!("failed to decode admin response: {e}")));
                }
            }
            true
        }
        Some(PendingMeshtasticAdmin::GetSecurity { request_id, reply }) => {
            if data.reply_id != request_id && data.request_id != request_id {
                *pending_admin = Some(PendingMeshtasticAdmin::GetSecurity { request_id, reply });
                return false;
            }
            match AdminMessage::decode(data.payload.as_slice()) {
                Ok(msg) => {
                    if !msg.session_passkey.is_empty() {
                        *session_passkey = msg.session_passkey.clone();
                    }
                    match msg.payload_variant {
                        Some(admin_message::PayloadVariant::GetConfigResponse(MtConfig {
                            payload_variant: Some(mt_config::PayloadVariant::Security(sec)),
                        })) => {
                            let info = bbs_plugin_api::MeshtasticSecurityInfo {
                                public_key_hex: hex_encode(&sec.public_key),
                                admin_channel_enabled: sec.admin_channel_enabled,
                            };
                            let _ = reply.send(Ok(info));
                        }
                        _ => {
                            let _ = reply.send(Err(
                                "unexpected admin response (expected security config)".into(),
                            ));
                        }
                    }
                }
                Err(e) => {
                    let _ = reply.send(Err(format!("failed to decode admin response: {e}")));
                }
            }
            true
        }
        None => false,
    }
}

/// Hex-encode a byte slice (lowercase, no prefix).
fn hex_encode(bytes: &[u8]) -> String {
    bytes
        .iter()
        .fold(String::with_capacity(bytes.len() * 2), |mut s, b| {
            use std::fmt::Write as _;
            write!(s, "{b:02x}").unwrap();
            s
        })
}

// ── CLI helpers — direct device config push ───────────────────────────────────

// Region and preset names come from the shared tables in
// `bbs_plugin_api::meshtastic`, which the web admin and setup also use.

/// `RegionCode` value for a known region name. `None` for "UNSET" and for
/// names this build doesn't know.
fn region_code(name: &str) -> Option<i32> {
    bbs_plugin_api::meshtastic::region_by_name(name).map(|c| c.value)
}

/// Region name for a known, non-UNSET region code.
fn region_int_to_str(code: i32) -> Option<&'static str> {
    bbs_plugin_api::meshtastic::region_by_value(code).map(|c| c.name)
}

/// `ModemPreset` value for a known preset name, or `None`.
fn preset_code(name: &str) -> Option<i32> {
    bbs_plugin_api::meshtastic::preset_by_name(name).map(|c| c.value)
}

/// Result of [`apply_radio_from_config`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RadioApplyOutcome {
    /// The merged config differed from the device's, and it was written.
    Written,
    /// The device already had these settings, so nothing was written and the
    /// radio was not rebooted.
    AlreadyMatches,
}

/// Connect to the Meshtastic device and push the LoRa radio config stored in
/// `config`.
///
/// The config is overlaid onto the device's current LoRa config with the same
/// rules the BBS uses on connect (see `merge_radio_config`): an unset `region`
/// or `modem_preset` keeps the device's current value, so a device on custom
/// modem settings stays on them unless `modem_preset` is set. `hops`,
/// `tx_enabled`, `rx_boosted_gain` and `ignore_mqtt` are always applied
/// (their defaults are 3, true, true and true). Other modelled LoRa fields
/// are carried over from the device. Fails rather than guessing if the device does not report its LoRa
/// config during sync.
///
/// Resolves the connection parameters in order: flag overrides → config values.
/// The BBS must **not** be running on the same port when this is called.
pub async fn apply_radio_from_config(
    config: &MeshtasticConfig,
    port_override: Option<String>,
    baud_override: Option<u32>,
    addr_override: Option<String>,
) -> Result<RadioApplyOutcome, String> {
    use proto::admin_set_lora_config;

    let radio_cfg = config.radio.clone().ok_or_else(|| {
        "no [plugins.meshtastic.radio] in config.toml — \
             run 'supply-drop-bbs setup' to configure"
            .to_owned()
    })?;

    let mut client = make_client(config, port_override, baud_override, addr_override)?;
    let plan = move |_node: u32, synced: &SyncedConfig| {
        let plan = plan_radio_apply(synced.lora.as_ref(), &radio_cfg)?;
        for msg in &plan.warnings {
            eprintln!("warning: {msg}");
        }
        let Some((current, desired)) = plan.change else {
            return Ok(None);
        };
        eprintln!(
            "Radio config to write (device -> new): use_preset {} -> {}, \
             modem_preset {} -> {}, region {} -> {}, hops {} -> {}, \
             tx_enabled {} -> {}, rx_boosted_gain {} -> {}, ignore_mqtt {} -> {}",
            current.use_preset,
            desired.use_preset,
            current.modem_preset,
            desired.modem_preset,
            current.region,
            desired.region,
            current.hop_limit,
            desired.hop_limit,
            current.tx_enabled,
            desired.tx_enabled,
            current.sx126x_rx_boosted_gain,
            desired.sx126x_rx_boosted_gain,
            current.ignore_mqtt,
            desired.ignore_mqtt,
        );
        Ok(Some(desired))
    };
    let sent = run_admin_write(&mut client, plan, |node, passkey, desired| {
        admin_set_lora_config(node, random_packet_id(), desired, passkey)
    })
    .await?;
    Ok(if sent {
        RadioApplyOutcome::Written
    } else {
        RadioApplyOutcome::AlreadyMatches
    })
}

/// Connect to the Meshtastic device and push the node name stored in `config`.
///
/// Fetches the existing owner first to preserve the PKC public key, then
/// merges in `long_name` and `short_name` from config and sends `SetOwner`.
pub async fn apply_owner_from_config(
    config: &MeshtasticConfig,
    port_override: Option<String>,
    baud_override: Option<u32>,
    addr_override: Option<String>,
) -> Result<(), String> {
    use proto::admin_set_owner;

    if config.long_name.is_none() && config.short_name.is_none() {
        return Err(
            "neither long_name nor short_name is set in [plugins.meshtastic] — \
             run 'supply-drop-bbs setup' or add them manually to config.toml"
                .to_owned(),
        );
    }

    let mut client = make_client(config, port_override, baud_override, addr_override)?;
    let user = owner_user(config.long_name.as_deref(), config.short_name.as_deref());
    eprintln!(
        "Pushing owner: long_name={:?}, short_name={:?}",
        user.long_name, user.short_name
    );
    run_admin_write(
        &mut client,
        move |_node, _synced| Ok(Some(user)),
        |node, passkey, user| admin_set_owner(node, random_packet_id(), user, passkey),
    )
    .await
    .map(|_| ())
}

/// What `node set-meshtastic-radio` will do, decided from the LoRa config the
/// radio reported during sync.
#[derive(Debug)]
struct RadioPlan {
    /// Warnings about the config to print first (see `config_warnings`).
    warnings: Vec<String>,
    /// `(current, desired)` when something changes, `None` when the radio
    /// already matches and nothing is written.
    change: Option<(proto::LoRaConfig, proto::LoRaConfig)>,
}

/// Decide the CLI radio write. Refuses when the radio didn't report its LoRa
/// config, rather than guessing and overwriting its settings.
fn plan_radio_apply(
    synced: Option<&proto::LoRaConfig>,
    radio_cfg: &MeshtasticRadioConfig,
) -> Result<RadioPlan, String> {
    let current = synced.ok_or_else(|| {
        "the device did not report its LoRa config during sync; \
         not writing, to avoid overwriting its radio settings"
            .to_owned()
    })?;
    let desired = merge_radio_config(current, radio_cfg);
    Ok(RadioPlan {
        warnings: config_warnings(current, radio_cfg),
        change: (desired != *current).then(|| (current.clone(), desired)),
    })
}

/// Device config captured from the `want_config` sync stream by
/// [`run_admin_write`], handed to its `plan` callback.
#[derive(Debug, Default)]
struct SyncedConfig {
    /// The device's current LoRa config, if it reported one.
    lora: Option<proto::LoRaConfig>,
}

/// Drive a Meshtastic admin WRITE against a freshly-connected device, handling
/// the full handshake the firmware requires:
///
/// 1. `want_config` and wait for `ConfigCompleteId` (the device ignores admin
///    packets received mid-sync).
/// 2. Send `get_config_request: SESSIONKEY_CONFIG` and harvest the 8-byte
///    `session_passkey` the device returns (AdminMessage field 101).
/// 3. Build the write with that passkey echoed in and send it.
///
/// The passkey is what authorizes the write; without it the firmware drops the
/// admin message. The passkey is valid for ~300 s and must come from a recent
/// get-response.
///
/// `plan` runs as soon as sync completes, with the node number and the config
/// captured during sync. It returns `Ok(None)` when there is nothing to write:
/// nothing more is sent (not even the session-key request, so a no-op run
/// doesn't wait on the radio) and this returns `Ok(false)`. Otherwise its
/// value is handed to `build` with the passkey, the write is sent, and this
/// returns `Ok(true)` (supply-drop-bbs-wat8.6).
async fn run_admin_write<T, P, B>(
    client: &mut stream::MeshtasticClient,
    plan: P,
    build: B,
) -> Result<bool, String>
where
    P: FnOnce(u32, &SyncedConfig) -> Result<Option<T>, String>,
    B: FnOnce(u32, Vec<u8>, T) -> proto::ToRadio,
{
    use prost::Message as _;
    use proto::{
        admin_get_session_key, admin_message, from_radio, mesh_packet, mt_config, want_config,
        AdminMessage, PORT_ADMIN_APP,
    };
    use std::time::Duration;
    use stream::ClientEvent;
    use tokio::time::timeout;

    timeout(Duration::from_secs(20), async move {
        let cmd_tx = client.sender();
        let mut my_node_num: Option<u32> = None;
        let mut synced = SyncedConfig::default();
        let mut requested_key = false;
        let mut plan = Some(plan);
        let mut build = Some(build);
        let mut planned: Option<T> = None;
        let sess_req_id = random_packet_id();

        cmd_tx
            .send(want_config(42))
            .await
            .map_err(|_| "send failed".to_owned())?;

        while let Some(event) = client.recv().await {
            match event {
                ClientEvent::Disconnected { .. } => return Err("device disconnected".to_owned()),
                ClientEvent::Connected => {}
                ClientEvent::FromRadio(msg) => {
                    match &msg.payload_variant {
                        Some(from_radio::PayloadVariant::MyInfo(info)) => {
                            my_node_num = Some(info.my_node_num);
                        }
                        Some(from_radio::PayloadVariant::Config(cfg)) if !requested_key => {
                            if let Some(mt_config::PayloadVariant::Lora(lora)) =
                                &cfg.payload_variant
                            {
                                synced.lora = Some(lora.clone());
                            }
                        }
                        Some(from_radio::PayloadVariant::ConfigCompleteId(_)) if !requested_key => {
                            let Some(node) = my_node_num else {
                                return Err("config sync completed without a node number".into());
                            };
                            // Decide now, before asking the radio for anything.
                            let Some(plan) = plan.take() else {
                                return Err("admin write already planned".into());
                            };
                            let Some(value) = plan(node, &synced)? else {
                                return Ok(false);
                            };
                            planned = Some(value);
                            // Step 2: request a session key to authorize the write.
                            cmd_tx
                                .send(admin_get_session_key(node, sess_req_id))
                                .await
                                .map_err(|_| "send failed".to_owned())?;
                            requested_key = true;
                        }
                        Some(from_radio::PayloadVariant::Packet(packet)) if requested_key => {
                            // Look for the admin response carrying the session passkey.
                            if let Some(mesh_packet::PayloadVariant::Decoded(d)) =
                                &packet.payload_variant
                            {
                                if d.portnum == PORT_ADMIN_APP {
                                    if let Ok(adm) = AdminMessage::decode(d.payload.as_slice()) {
                                        // Only act on a get-response (it carries the
                                        // passkey); ignore our own echoed requests.
                                        let is_resp = matches!(
                                            adm.payload_variant,
                                            Some(admin_message::PayloadVariant::GetConfigResponse(
                                                _
                                            ))
                                        );
                                        if is_resp || !adm.session_passkey.is_empty() {
                                            let node = my_node_num.unwrap();
                                            let (Some(build), Some(value)) =
                                                (build.take(), planned.take())
                                            else {
                                                return Err("admin write already sent".into());
                                            };
                                            let pkt = build(node, adm.session_passkey, value);
                                            cmd_tx
                                                .send(pkt)
                                                .await
                                                .map_err(|_| "send failed".to_owned())?;
                                            // Flush before dropping the connection.
                                            tokio::time::sleep(Duration::from_millis(2000)).await;
                                            return Ok(true);
                                        }
                                    }
                                }
                            }
                        }
                        _ => {}
                    }
                }
            }
        }
        Err("connection closed unexpectedly".to_owned())
    })
    .await
    .map_err(|_| "timed out (20s) — is the device connected and not in use?".to_owned())?
}

/// Build a combined device snapshot DTO from the cached sync config.
fn device_snapshot(
    lora: Option<&proto::LoRaConfig>,
    owner: Option<&proto::User>,
    security: Option<&proto::SecurityConfig>,
) -> bbs_plugin_api::MeshtasticDeviceSnapshot {
    bbs_plugin_api::MeshtasticDeviceSnapshot {
        lora: lora.map(|l| bbs_plugin_api::MeshtasticLoRaConfig {
            use_preset: l.use_preset,
            modem_preset: l.modem_preset,
            bandwidth: l.bandwidth,
            spread_factor: l.spread_factor,
            coding_rate: l.coding_rate,
            frequency_offset: l.frequency_offset,
            region: l.region,
            hop_limit: l.hop_limit,
            tx_enabled: l.tx_enabled,
            tx_power: l.tx_power,
            channel_num: l.channel_num,
            override_frequency: l.override_frequency,
            sx126x_rx_boosted_gain: l.sx126x_rx_boosted_gain,
            ignore_mqtt: l.ignore_mqtt,
        }),
        owner: owner.map(|u| bbs_plugin_api::MeshtasticOwnerInfo {
            id: u.id.clone(),
            long_name: u.long_name.clone(),
            short_name: u.short_name.clone(),
            public_key_hex: hex_encode(&u.public_key),
        }),
        security: security.map(|s| bbs_plugin_api::MeshtasticSecurityInfo {
            public_key_hex: hex_encode(&s.public_key),
            admin_channel_enabled: s.admin_channel_enabled,
        }),
    }
}

/// Build a Meshtastic owner `User` with firmware-safe field lengths.
///
/// The firmware decodes these into fixed buffers — `short_name` is `char[5]`
/// (max **4** chars + null) and `long_name` is `char[40]` (max **39**). A value
/// that overflows makes the device reject the *entire* admin message with
/// `Can't decode protobuf reason='string overflow'`, so we clamp here. `id` and
/// `public_key` are left empty: firmware ignores them on SetOwner and never
/// overwrites the node's PKC key from one.
fn owner_user(long_name: Option<&str>, short_name: Option<&str>) -> proto::User {
    fn clamp(s: &str, max_chars: usize) -> String {
        s.chars().take(max_chars).collect()
    }
    proto::User {
        id: String::new(),
        long_name: long_name.map(|s| clamp(s, 39)).unwrap_or_default(),
        short_name: short_name.map(|s| clamp(s, 4)).unwrap_or_default(),
        // Left 0 (CLIENT): prost omits default-value int32 from the wire, so
        // SetOwner never sends a role and can't clobber the device's real role.
        role: 0,
        public_key: Vec::new(),
    }
}

/// Generate an unpredictable, non-zero 32-bit packet id.
///
/// Meshtastic deduplicates received packets by `(from, id)`. Reusing fixed or
/// process-restart-repeating ids causes the device to silently discard our
/// admin packets as duplicates, so each packet needs a fresh, varied id —
/// exactly what the Meshtastic app does (it uses random ids).
fn random_packet_id() -> u32 {
    use std::time::{SystemTime, UNIX_EPOCH};
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.subsec_nanos() ^ (d.as_secs() as u32))
        .unwrap_or(0);
    // Mix and ensure non-zero.
    let id = nanos.wrapping_mul(2_654_435_761).rotate_left(13) ^ 0x9E37_79B9;
    id | 1
}

/// Build a [`MeshtasticClient`] from config + optional CLI overrides.
fn make_client(
    config: &MeshtasticConfig,
    port_override: Option<String>,
    baud_override: Option<u32>,
    addr_override: Option<String>,
) -> Result<stream::MeshtasticClient, String> {
    use std::time::Duration;
    use stream::{SerialConfig, TcpConfig};

    match config.connection_type {
        MeshtasticConnectionType::Serial | MeshtasticConnectionType::Hat => {
            let port = port_override
                .or_else(|| config.serial_port.clone())
                .ok_or_else(|| {
                    "no serial port — use --port or set serial_port in \
                     [plugins.meshtastic] in config.toml"
                        .to_owned()
                })?;
            let baud = baud_override.unwrap_or(config.baud_rate);
            eprintln!("Connecting to {port} at {baud} baud…");
            Ok(stream::MeshtasticClient::connect_serial(SerialConfig {
                port,
                baud_rate: baud,
                reconnect_delay_initial: Duration::from_secs(1),
                reconnect_delay_max: Duration::from_secs(1),
            }))
        }
        MeshtasticConnectionType::Tcp => {
            let addr_str = addr_override.unwrap_or_else(|| config.addr.to_string());
            let addr: std::net::SocketAddr = addr_str
                .parse()
                .map_err(|e| format!("invalid TCP address '{addr_str}': {e}"))?;
            eprintln!("Connecting to {addr}…");
            Ok(stream::MeshtasticClient::connect_tcp(TcpConfig {
                addr,
                reconnect_delay_initial: Duration::from_secs(1),
                reconnect_delay_max: Duration::from_secs(1),
            }))
        }
    }
}

// ── Contact protection ("Persist Mesh Contacts" feature) ───────────────────

/// Eligibility gate for protection: an allow-list of person-device roles
/// (specs/001-persist-mesh-contacts/data-model.md) — CLIENT (0), CLIENT_MUTE
/// (1), CLIENT_HIDDEN (8), CLIENT_BASE (12) — never ROUTER (2),
/// ROUTER_CLIENT (3), REPEATER (4), or ROUTER_LATE (11), per FR-003.
fn is_meshtastic_person_role(role: u8) -> bool {
    matches!(role, 0 | 1 | 8 | 12)
}

/// Build the eviction-exclusion prefix list for `try_protect_node`: every
/// `node_num` with an active session right now (plus our own node, if
/// known), resolved to its currently-known pubkey (real or synthetic) via
/// `AdvertBus::pubkey_by_node_num`. Mirrors MeshCore's `try_protect_contact`
/// building its own exclude list from active session prefixes plus
/// `self_prefix` — adapted here because Meshtastic sessions are keyed purely
/// by `node_num` and cache no pubkey locally the way MeshCore's do.
fn eviction_exclude_prefixes(
    host: &Arc<dyn Host>,
    state: &Arc<Mutex<SessionState>>,
    my_node_num: Option<u32>,
) -> Vec<[u8; 6]> {
    let active: Vec<u32> = {
        let st = state.lock().expect("state mutex poisoned");
        let mut nums: Vec<u32> = st.by_node.keys().copied().collect();
        if let Some(n) = my_node_num {
            if !nums.contains(&n) {
                nums.push(n);
            }
        }
        nums
    };
    active
        .into_iter()
        .filter_map(|n| host.advert_bus().pubkey_by_node_num(n))
        .map(|pk| pk[..6].try_into().expect("pubkey is 32 bytes"))
        .collect()
}

/// Attempt to protect `node_num`, gated by [`is_meshtastic_person_role`]. On
/// success, queues the native `SetFavoriteNode` admin write (sent once a
/// session passkey is available — see `flush_deferred_writes`) and requests
/// a session key if one isn't already outstanding. Never blocks on the
/// radio: the actual send is decoupled into `flush_deferred_writes`, so this
/// function has no *radio* send of its own to revert on failure (unlike
/// MeshCore's `try_protect_contact`, which sends immediately and so must
/// revert inline) — see `crates/bbs-mesh/src/transport.rs`'s
/// `try_protect_contact` for the MeshCore sibling this otherwise mirrors.
#[allow(clippy::too_many_arguments)]
fn try_protect_node(
    host: &Arc<dyn Host>,
    node_num: u32,
    cmd_tx: &mpsc::Sender<proto::ToRadio>,
    my_node_num: Option<u32>,
    state: &Arc<Mutex<SessionState>>,
    protected_contact_cap: usize,
    deferred_writes: &mut Vec<DeferredWrite>,
    session_requested: &mut bool,
    session_requested_at: &mut Option<Instant>,
) -> FavouriteOutcome {
    // Round-25 handling, moved to run BEFORE any local commit is attempted
    // (Phase 4 audit's Skeptic pass, round 2): my_node_num is not observed
    // missing in practice (the connect-time MyInfo sync always precedes
    // live text-packet traffic) but isn't structurally impossible. Without
    // it there is no way to queue the deferred write, request a session
    // key, or — for a ProtectedWithEviction outcome — send the evicted
    // contact's radio-side removal at all. A prior version of this function
    // called `mark_favourite_if_eligible_by_node_num` unconditionally and
    // only reverted the *new* protect afterward on this branch: for a
    // ProtectedWithEviction outcome that left the evicted victim's local
    // unprotect committed with no way back and no radio removal ever sent
    // — silently losing a real contact's protection for no gain (found by
    // the audit's Skeptic pass). Checking first and never calling
    // `decide_favourite` at all when `my_node_num` is unknown avoids the
    // problem structurally instead of trying to partially undo it:
    // `pending_protect` stays armed for a natural retry once my_node_num is
    // presumably known, and nothing in AdvertBus is touched in the meantime.
    let Some(my_node_num) = my_node_num else {
        return FavouriteOutcome::NoRecordYet;
    };

    let exclude = eviction_exclude_prefixes(host, state, Some(my_node_num));
    let outcome = host.advert_bus().mark_favourite_if_eligible_by_node_num(
        node_num,
        is_meshtastic_person_role,
        protected_contact_cap,
        &exclude,
    );

    match &outcome {
        FavouriteOutcome::Protected(snapshot) => {
            deferred_writes.push(DeferredWrite::SetFavoriteNode {
                node_num,
                expected_generation: snapshot.generation,
            });
            request_session_key(
                cmd_tx,
                my_node_num,
                session_requested,
                session_requested_at,
                deferred_writes,
            );
        }
        FavouriteOutcome::ProtectedWithEviction(snapshot, _evicted_pubkey, evicted_record) => {
            deferred_writes.push(DeferredWrite::SetFavoriteNode {
                node_num,
                expected_generation: snapshot.generation,
            });
            request_session_key(
                cmd_tx,
                my_node_num,
                session_requested,
                session_requested_at,
                deferred_writes,
            );
            // Radio-side removal for the evicted contact reuses the same
            // Host method User Story 4's manual delete uses (research.md
            // Decision 5b's "Radio-side removal... reuses Decision 12/12b's
            // existing mechanism exactly" note). Detached, fire-and-forget —
            // must never delay this function or its caller.
            if let Some(evicted_node_num) = evicted_record.node_num {
                let host = Arc::clone(host);
                tokio::spawn(async move {
                    if let Err(e) = host
                        .admin_remove_meshtastic_favorite(evicted_node_num)
                        .await
                    {
                        warn!(
                            node_num = evicted_node_num,
                            error = %e,
                            "meshtastic: failed to clear favorite flag on evicted contact"
                        );
                    }
                });
            }
        }
        FavouriteOutcome::CapReached => {
            warn!(
                node_num,
                "meshtastic: protected-contact cap reached — new sender not protected this message"
            );
        }
        FavouriteOutcome::AlreadyProtected
        | FavouriteOutcome::Ineligible
        | FavouriteOutcome::NoRecordYet => {}
    }

    outcome
}

/// Attempt protection for `node_num` and update its pending-protect mark
/// accordingly — shared by `dispatch_message`'s own first attempt and
/// `handle_from_radio`'s/`handle_packet`'s `record_node_advert` retry hooks.
#[allow(clippy::too_many_arguments)]
fn attempt_protect_and_update_pending(
    host: &Arc<dyn Host>,
    node_num: u32,
    cmd_tx: &mpsc::Sender<proto::ToRadio>,
    my_node_num: Option<u32>,
    state: &Arc<Mutex<SessionState>>,
    protected_contact_cap: usize,
    deferred_writes: &mut Vec<DeferredWrite>,
    session_requested: &mut bool,
    session_requested_at: &mut Option<Instant>,
) {
    let outcome = try_protect_node(
        host,
        node_num,
        cmd_tx,
        my_node_num,
        state,
        protected_contact_cap,
        deferred_writes,
        session_requested,
        session_requested_at,
    );
    let mut st = state.lock().expect("state mutex poisoned");
    if matches!(outcome, FavouriteOutcome::NoRecordYet) {
        st.mark_pending_protect(node_num);
    } else {
        st.clear_pending_protect(node_num);
    }
}

#[allow(clippy::too_many_arguments)]
async fn handle_from_radio(
    msg: proto::FromRadio,
    host: &Arc<dyn Host>,
    cmd_tx: &mpsc::Sender<proto::ToRadio>,
    state: &Arc<Mutex<SessionState>>,
    command_prefix: Option<char>,
    welcome_message: &str,
    node_credential_ttl_days: u32,
    max_payload_bytes: usize,
    hop_limit: u32,
    want_ack: bool,
    packet_counter: &AtomicU32,
    protected_contact_cap: usize,
    deferred_writes: &mut Vec<DeferredWrite>,
    session_requested: &mut bool,
    session_requested_at: &mut Option<Instant>,
) {
    match msg.payload_variant {
        Some(from_radio::PayloadVariant::MyInfo(my_info)) => {
            state.lock().expect("state mutex poisoned").my_node_num = Some(my_info.my_node_num);
            info!(
                node = format_node_id(my_info.my_node_num),
                "meshtastic: local node info received"
            );
        }
        Some(from_radio::PayloadVariant::NodeInfo(node)) => {
            // If this is our own node, capture the current owner name so
            // apply-on-connect can skip a redundant (reboot-inducing) SetOwner.
            let my_node_num = {
                let mut st = state.lock().expect("state mutex poisoned");
                if Some(node.num) == st.my_node_num {
                    if let Some(u) = &node.user {
                        st.device_owner = Some(u.clone());
                    }
                }
                st.my_node_num
            };
            let node_num = node.num;
            // Genuine connect-time NodeDB sync — node.is_favorite carries a
            // real device-reported bit (unlike the live self-announce path
            // in handle_packet).
            let identity_changed = record_node_advert(host, node, true);
            // Round-10 fix (research.md Decision 2): node_num_index just
            // corrected a stale mapping to a different pubkey (e.g. a
            // re-flashed device) — re-arm pending-protect for the corrected
            // identity so it isn't left unprotected until a second message
            // arrives.
            if identity_changed {
                state
                    .lock()
                    .expect("state mutex poisoned")
                    .mark_pending_protect(node_num);
            }
            let pending = state
                .lock()
                .expect("state mutex poisoned")
                .is_pending_protect(node_num);
            if pending {
                attempt_protect_and_update_pending(
                    host,
                    node_num,
                    cmd_tx,
                    my_node_num,
                    state,
                    protected_contact_cap,
                    deferred_writes,
                    session_requested,
                    session_requested_at,
                );
            }
        }
        Some(from_radio::PayloadVariant::Config(cfg)) => {
            // Capture the device's current config from the sync stream so
            // apply-on-connect can skip redundant (reboot-inducing) writes and
            // the web can serve a snapshot without a live admin round-trip.
            match cfg.payload_variant {
                Some(proto::mt_config::PayloadVariant::Lora(lora)) => {
                    debug!(
                        region = lora.region,
                        modem_preset = lora.modem_preset,
                        use_preset = lora.use_preset,
                        "meshtastic: captured device LoRa config from sync"
                    );
                    state.lock().expect("state mutex poisoned").device_lora = Some(lora);
                }
                Some(proto::mt_config::PayloadVariant::Security(sec)) => {
                    debug!("meshtastic: captured device security config from sync");
                    state.lock().expect("state mutex poisoned").device_security = Some(sec);
                }
                Some(proto::mt_config::PayloadVariant::Device(dev)) => {
                    debug!(
                        node_info_broadcast_secs = dev.node_info_broadcast_secs,
                        role = dev.role,
                        "meshtastic: captured device config from sync"
                    );
                    state.lock().expect("state mutex poisoned").device_config = Some(dev);
                }
                None => {}
            }
        }
        Some(from_radio::PayloadVariant::Packet(packet)) => {
            handle_packet(
                packet,
                host,
                cmd_tx,
                state,
                command_prefix,
                welcome_message,
                node_credential_ttl_days,
                max_payload_bytes,
                hop_limit,
                want_ack,
                packet_counter,
                protected_contact_cap,
                deferred_writes,
                session_requested,
                session_requested_at,
            )
            .await;
        }
        Some(from_radio::PayloadVariant::ConfigCompleteId(id)) => {
            debug!(id, "meshtastic: config sync complete");
        }
        Some(from_radio::PayloadVariant::Rebooted(true)) => {
            info!("meshtastic: radio rebooted");
        }
        _ => {}
    }
}

/// Record a Meshtastic node sighting as an `AdvertBus` advert.
///
/// `is_full_sync` distinguishes a genuine connect-time NodeDB sync (`true`,
/// `node.is_favorite` carries a real device-reported bit) from an ordinary
/// live `PORT_NODEINFO_APP` self-announce (`false`, no such bit exists on
/// that path — see [`NodeInfo::is_favorite`]'s doc comment). Passing `false`
/// here is only safe because the `is_favorite: Option<bool>` this computes
/// gates whether `upsert_meshtastic_node` ever reads it at all: without this
/// distinction, a protected node's own next routine self-announce would
/// silently overwrite `flags` back to unprotected — deterministic behavior
/// on ordinary background traffic every Meshtastic node generates on its own
/// interval, not a rare race (specs/001-persist-mesh-contacts/research.md
/// Decision 7's round-13 correction).
///
/// Returns `true` only if `node.num` already mapped to a *different* pubkey
/// (a real identity change, e.g. a re-flashed device) — callers use this to
/// know whether a pending-protect retry needs to be re-armed for the
/// corrected identity (see [`AdvertBus::upsert_meshtastic_node`]). Returns
/// `false`, and records nothing, if `node.user` is absent — never default an
/// absent role to a false "confirmed CLIENT" role.
fn record_node_advert(host: &Arc<dyn Host>, node: NodeInfo, is_full_sync: bool) -> bool {
    let Some(user) = node.user.as_ref() else {
        return false;
    };

    // Reject spoofed pubkeys — both the synthetic-namespace case (this
    // repo's own pre-existing audit finding `meshtastic-44`, specs/001-
    // persist-mesh-contacts/research.md Decision 2c: a peer broadcasting a
    // crafted `public_key` equal to `synthetic_pubkey(victim_node_num)`)
    // AND real-key replay (found by the Phase 4 hostile audit's Security
    // persona: the synthetic-only check left a peer free to broadcast a
    // VICTIM'S OWN genuine public_key under the attacker's node_num,
    // silently overwriting `AdvertRecord.node_num` on the victim's real
    // record and misdirecting any later eviction/removal command sent to
    // "the owner of this pubkey" at the attacker's node instead of the
    // victim's). A reported pubkey is only trusted if it is not
    // synthetic-namespace AND (nobody currently owns it, or `node.num`
    // itself already does) — any other already-claimed pubkey falls back to
    // this node's own synthetic identity instead of adopting someone
    // else's.
    let pubkey = <[u8; 32]>::try_from(user.public_key.as_slice())
        .ok()
        .filter(|pk| pk[0..2] != *b"MT")
        .filter(|pk| {
            host.advert_bus()
                .node_num_owning_pubkey(pk)
                .is_none_or(|owner| owner == node.num)
        })
        .unwrap_or_else(|| synthetic_pubkey(node.num));

    let name = if user.long_name.is_empty() {
        user.id.clone()
    } else {
        user.long_name.clone()
    };
    let name = if name.is_empty() {
        format_node_id(node.num)
    } else {
        name
    };

    let (lat_1e6, lon_1e6) = node
        .position
        .as_ref()
        .map(|p| {
            (
                p.latitude_i.unwrap_or(0) / 10,
                p.longitude_i.unwrap_or(0) / 10,
            )
        })
        .unwrap_or((0, 0));

    // Record the device role (Config.DeviceConfig.Role) as the advert "type".
    // The web interprets this per-transport (a Meshtastic role, not a MeshCore
    // advert type). Fail-closed, not fail-open: a malformed/adversarial role
    // outside the known 0..=12 range must land outside the protection
    // allow-list (255), not fold down to 0 (CLIENT, eligible) the way a plain
    // `.clamp(0, u8::MAX as i32)` would — defeating the allow-list's
    // fail-closed design for exactly the untrusted-broadcast-traffic threat
    // model it exists for (round-9 fix).
    let role = if (0..=12).contains(&user.role) {
        user.role as u8
    } else {
        255
    };

    host.advert_bus().upsert_meshtastic_node(
        pubkey,
        node.num,
        name,
        role,
        lat_1e6,
        lon_1e6,
        is_full_sync.then_some(node.is_favorite),
        TRANSPORT_NAME,
    )
}

#[allow(clippy::too_many_arguments)]
async fn handle_packet(
    packet: MeshPacket,
    host: &Arc<dyn Host>,
    cmd_tx: &mpsc::Sender<proto::ToRadio>,
    state: &Arc<Mutex<SessionState>>,
    command_prefix: Option<char>,
    welcome_message: &str,
    node_credential_ttl_days: u32,
    max_payload_bytes: usize,
    hop_limit: u32,
    want_ack: bool,
    packet_counter: &AtomicU32,
    protected_contact_cap: usize,
    deferred_writes: &mut Vec<DeferredWrite>,
    session_requested: &mut bool,
    session_requested_at: &mut Option<Instant>,
) {
    if let Some(mesh_packet::PayloadVariant::Decoded(data)) = &packet.payload_variant {
        if data.portnum == PORT_NODEINFO_APP {
            // NodeInfo packets arrive over the air with the User protobuf as
            // their payload.  Decode it and record the sender as an advert so
            // the web UI stays current even after the radio's nodedb is cleared.
            match User::decode(data.payload.as_slice()) {
                Ok(user) => {
                    debug!(
                        from = format_node_id(packet.from),
                        name = %user.long_name,
                        "meshtastic: nodeinfo packet observed"
                    );
                    let node = NodeInfo {
                        num: packet.from,
                        user: Some(user),
                        position: None,
                        snr: packet.rx_snr,
                        last_heard: packet.rx_time,
                        is_favorite: false,
                    };
                    let node_num = node.num;
                    let my_node_num = state.lock().expect("state mutex poisoned").my_node_num;
                    // Ordinary live self-announce, not a connect-time NodeDB
                    // sync — carries no real is_favorite bit (see
                    // NodeInfo::is_favorite's doc comment).
                    let identity_changed = record_node_advert(host, node, false);
                    if identity_changed {
                        state
                            .lock()
                            .expect("state mutex poisoned")
                            .mark_pending_protect(node_num);
                    }
                    let pending = state
                        .lock()
                        .expect("state mutex poisoned")
                        .is_pending_protect(node_num);
                    if pending {
                        attempt_protect_and_update_pending(
                            host,
                            node_num,
                            cmd_tx,
                            my_node_num,
                            state,
                            protected_contact_cap,
                            deferred_writes,
                            session_requested,
                            session_requested_at,
                        );
                    }
                }
                Err(e) => {
                    debug!(
                        from = format_node_id(packet.from),
                        error = %e,
                        "meshtastic: nodeinfo packet decode failed"
                    );
                }
            }
            return;
        }
        if data.portnum == PORT_ADMIN_APP {
            // Admin packets are handled by try_handle_admin_response in the event loop.
            return;
        }
    }

    if !is_direct_to_us(&packet, state) {
        debug!(
            from = format_node_id(packet.from),
            to = packet.to,
            "meshtastic: ignoring non-DM packet"
        );
        return;
    }

    let Some(text) = text_payload(&packet) else {
        debug!("meshtastic: ignoring non-text packet");
        return;
    };

    dispatch_message(
        packet.from,
        &text,
        host,
        cmd_tx,
        state,
        command_prefix,
        welcome_message,
        node_credential_ttl_days,
        max_payload_bytes,
        hop_limit,
        want_ack,
        packet_counter,
        protected_contact_cap,
        deferred_writes,
        session_requested,
        session_requested_at,
    )
    .await;
}

fn is_direct_to_us(packet: &MeshPacket, state: &Arc<Mutex<SessionState>>) -> bool {
    if packet.to == BROADCAST_ADDR {
        return false;
    }
    let my_node = state.lock().expect("state mutex poisoned").my_node_num;
    my_node.is_none_or(|mine| packet.to == mine)
}

fn text_payload(packet: &MeshPacket) -> Option<String> {
    let Some(mesh_packet::PayloadVariant::Decoded(Data {
        portnum, payload, ..
    })) = &packet.payload_variant
    else {
        return None;
    };

    if *portnum != PORT_TEXT_MESSAGE_APP {
        return None;
    }

    std::str::from_utf8(payload).ok().map(str::to_owned)
}

#[allow(clippy::too_many_arguments)]
async fn dispatch_message(
    node_num: u32,
    text: &str,
    host: &Arc<dyn Host>,
    cmd_tx: &mpsc::Sender<proto::ToRadio>,
    state: &Arc<Mutex<SessionState>>,
    command_prefix: Option<char>,
    welcome_message: &str,
    node_credential_ttl_days: u32,
    max_payload_bytes: usize,
    hop_limit: u32,
    want_ack: bool,
    packet_counter: &AtomicU32,
    protected_contact_cap: usize,
    deferred_writes: &mut Vec<DeferredWrite>,
    session_requested: &mut bool,
    session_requested_at: &mut Option<Instant>,
) {
    // Persist Mesh Contacts (research.md Decision 3): unconditionally mark
    // pending first, then attempt protection immediately — unlike MeshCore,
    // Meshtastic's node_num *is* the identity directly (no prefix-to-pubkey
    // resolution gap to wait on), and dispatch_message/record_node_advert
    // are serialized on this one task, so there is no cross-task race the
    // way MeshCore's command_worker/event_loop split has (Decision 3's
    // round-16 note) — the identical unconditional-mark-first wording is
    // kept anyway for consistency between both transports' pending-tracking
    // logic, and to avoid depending on that serialization guarantee holding
    // forever.
    let my_node_num = {
        let mut st = state.lock().expect("state mutex poisoned");
        st.mark_pending_protect(node_num);
        st.my_node_num
    };
    attempt_protect_and_update_pending(
        host,
        node_num,
        cmd_tx,
        my_node_num,
        state,
        protected_contact_cap,
        deferred_writes,
        session_requested,
        session_requested_at,
    );

    let (session, is_new) = get_or_create_session(node_num, host, state).await;

    if is_new {
        let auto_username = if node_credential_ttl_days > 0 {
            match host
                .mesh_node_restore(
                    session,
                    synthetic_pubkey(node_num),
                    node_credential_ttl_days,
                )
                .await
            {
                Ok(username) => username,
                Err(e) => {
                    warn!(
                        ?session,
                        node = format_node_id(node_num),
                        "meshtastic: node_restore error: {e}"
                    );
                    None
                }
            }
        } else {
            None
        };

        let greeting = if let Some(ref username) = auto_username {
            format!("Welcome back, {username}! Type 'H' for commands.")
        } else {
            welcome_message.to_owned()
        };
        send_text(
            cmd_tx,
            node_num,
            greeting,
            max_payload_bytes,
            hop_limit,
            want_ack,
            packet_counter,
        )
        .await;
    }

    let awaiting_reply = state
        .lock()
        .expect("state mutex poisoned")
        .is_awaiting_reply(node_num);

    if state
        .lock()
        .expect("state mutex poisoned")
        .dedup_message(node_num, text)
    {
        debug!("meshtastic: dropping retransmitted message");
        return;
    }

    if !awaiting_reply
        && state
            .lock()
            .expect("state mutex poisoned")
            .is_recent_workflow_reply(node_num, text)
    {
        debug!("meshtastic: dropping retransmitted workflow reply");
        return;
    }

    let Some(cmd) = parse_command(text, command_prefix, awaiting_reply) else {
        debug!("meshtastic: message ignored (no prefix match, no active workflow)");
        return;
    };

    if awaiting_reply {
        state
            .lock()
            .expect("state mutex poisoned")
            .set_last_workflow_reply(node_num, text.to_owned());
    }

    let response = match host.process_command(session, cmd.clone()).await {
        Ok(r) => r,
        Err(HostError::UnknownSession(stale)) => {
            info!(?stale, "meshtastic: stale session — refreshing");
            state
                .lock()
                .expect("state mutex poisoned")
                .remove_by_node(node_num);
            let fresh = match host.create_session(TRANSPORT_NAME).await {
                Ok(id) => id,
                Err(e) => {
                    warn!("meshtastic: session refresh failed: {e}");
                    return;
                }
            };
            state
                .lock()
                .expect("state mutex poisoned")
                .get_or_insert(node_num, fresh);
            if node_credential_ttl_days > 0 {
                let _ = host
                    .mesh_node_restore(fresh, synthetic_pubkey(node_num), node_credential_ttl_days)
                    .await;
            }
            match host.process_command(fresh, cmd).await {
                Ok(r) => r,
                Err(e) => Response::Error(format!("{e}")),
            }
        }
        Err(e) => Response::Error(format!("{e}")),
    };

    if node_credential_ttl_days > 0 {
        match &response {
            Response::LoggedIn { .. } => {
                if let Err(e) = host
                    .mesh_node_bind(session, synthetic_pubkey(node_num))
                    .await
                {
                    warn!(?session, "meshtastic: node_bind error: {e}");
                }
            }
            Response::LoggedOut => {
                if let Err(e) = host.mesh_node_unbind(synthetic_pubkey(node_num)).await {
                    warn!("meshtastic: node_unbind error: {e}");
                }
            }
            _ => {}
        }
    }

    let is_prompt = matches!(response, Response::Prompt { .. });
    state
        .lock()
        .expect("state mutex poisoned")
        .set_awaiting_reply(node_num, is_prompt);

    let frames: Vec<String> = if let Response::MultiText(parts) = &response {
        parts.clone()
    } else {
        match format_response(&response) {
            Some(t) => vec![t],
            None => return,
        }
    };

    for frame in frames {
        send_text(
            cmd_tx,
            node_num,
            frame,
            max_payload_bytes,
            hop_limit,
            want_ack,
            packet_counter,
        )
        .await;
    }

    if matches!(response, Response::LoggedOut) {
        let removed_session = {
            state
                .lock()
                .expect("state mutex poisoned")
                .remove_by_node(node_num)
        };
        if let Some(sid) = removed_session {
            let _ = host.end_session(sid).await;
        }
    }
}

async fn get_or_create_session(
    node_num: u32,
    host: &Arc<dyn Host>,
    state: &Arc<Mutex<SessionState>>,
) -> (SessionId, bool) {
    if let Some(sid) = state.lock().expect("state mutex poisoned").lookup(node_num) {
        return (sid, false);
    }

    let new_id = match host.create_session(TRANSPORT_NAME).await {
        Ok(id) => id,
        Err(e) => {
            warn!("meshtastic: host.create_session failed: {e}");
            if let Some(sid) = state.lock().expect("state mutex poisoned").lookup(node_num) {
                return (sid, false);
            }
            panic!("meshtastic: host.create_session failed and no fallback: {e}");
        }
    };

    state
        .lock()
        .expect("state mutex poisoned")
        .get_or_insert(node_num, new_id)
}

async fn send_text(
    cmd_tx: &mpsc::Sender<proto::ToRadio>,
    node_num: u32,
    text: String,
    max_payload_bytes: usize,
    hop_limit: u32,
    want_ack: bool,
    packet_counter: &AtomicU32,
) {
    if text.is_empty() {
        return;
    }
    let text = truncate_utf8(&text, max_payload_bytes);
    let packet_id = packet_counter.fetch_add(1, Ordering::Relaxed);
    if cmd_tx
        .send(direct_text_packet(
            node_num, text, packet_id, hop_limit, want_ack,
        ))
        .await
        .is_err()
    {
        warn!(
            node = format_node_id(node_num),
            "meshtastic: could not enqueue outbound text"
        );
    }
}

#[allow(clippy::too_many_arguments)]
async fn push_domain_notification(
    event: DomainEvent,
    host: &Arc<dyn Host>,
    cmd_tx: &mpsc::Sender<proto::ToRadio>,
    state: &Arc<Mutex<SessionState>>,
    max_payload_bytes: usize,
    hop_limit: u32,
    want_ack: bool,
    packet_counter: &AtomicU32,
) {
    let sessions: Vec<(SessionId, u32)> = {
        let state = state.lock().expect("state mutex poisoned");
        state
            .by_session
            .iter()
            .map(|(sid, node)| (*sid, *node))
            .collect()
    };

    match event {
        DomainEvent::UserValidated { user } => {
            for (sid, node_num) in sessions {
                let Ok(ctx) = host.permission_ctx(sid).await else {
                    continue;
                };
                if ctx.username() == Some(&user) {
                    send_text(
                        cmd_tx,
                        node_num,
                        "Your account has been validated. Type 'H'.".to_owned(),
                        max_payload_bytes,
                        hop_limit,
                        want_ack,
                        packet_counter,
                    )
                    .await;
                }
            }
        }
        DomainEvent::UserCreated { user } => {
            for (sid, node_num) in sessions {
                let Ok(ctx) = host.permission_ctx(sid).await else {
                    continue;
                };
                if ctx.level() >= PermissionLevel::Aide {
                    send_text(
                        cmd_tx,
                        node_num,
                        format!("New registration: {} - type PENDING.", user.as_str()),
                        max_payload_bytes,
                        hop_limit,
                        want_ack,
                        packet_counter,
                    )
                    .await;
                }
            }
        }
        _ => {}
    }
}

fn format_node_id(node_num: u32) -> String {
    format!("!{node_num:08x}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proto::CONFIG_TYPE_SESSIONKEY;

    #[test]
    fn default_config_is_disabled_but_serial_ready() {
        let cfg = MeshtasticConfig::default();
        assert!(!cfg.enabled);
        assert_eq!(cfg.connection_type, MeshtasticConnectionType::Serial);
        assert_eq!(cfg.baud_rate, 115_200);
    }

    #[test]
    fn hat_connection_type_round_trips_serde() {
        let toml = r#"
enabled = true
connection_type = "hat"
serial_port = "/dev/ttyAMA0"
"#;
        let cfg: MeshtasticConfig = toml::from_str(toml).unwrap();
        assert_eq!(cfg.connection_type, MeshtasticConnectionType::Hat);
        assert_eq!(cfg.serial_port.as_deref(), Some("/dev/ttyAMA0"));
    }

    #[test]
    fn text_payload_accepts_only_text_port() {
        let packet = MeshPacket {
            from: 1,
            to: 2,
            channel: 0,
            payload_variant: Some(mesh_packet::PayloadVariant::Decoded(Data {
                portnum: PORT_TEXT_MESSAGE_APP,
                payload: b"hello".to_vec(),
                want_response: false,
                dest: 0,
                source: 0,
                request_id: 0,
                reply_id: 0,
            })),
            id: 0,
            rx_time: 0,
            rx_snr: 0.0,
            hop_limit: 0,
            want_ack: false,
            priority: 0,
            rx_rssi: 0,
            via_mqtt: false,
            hop_start: 0,
            public_key: Vec::new(),
            pki_encrypted: false,
        };
        assert_eq!(text_payload(&packet), Some("hello".to_owned()));
    }

    // ── Persist Mesh Contacts: User Story 2 (Meshtastic) ───────────────────
    //
    // Per research.md Decision 9, this crate has no wire-level fake-radio
    // harness — these tests call dispatch_message/record_node_advert/
    // handle_packet/try_protect_node directly with hand-built MeshPacket/
    // NodeInfo values and bbs_plugin_api::testing::MockHost, observing
    // cmd_tx's output and AdvertBus's state.

    use bbs_plugin_api::testing::MockHost;

    fn test_user(role: i32, public_key: Vec<u8>) -> User {
        User {
            id: "!test".into(),
            long_name: "Test Node".into(),
            short_name: "TN".into(),
            role,
            public_key,
        }
    }

    fn nodeinfo_packet(from: u32, to: u32, user: User) -> MeshPacket {
        use prost::Message as _;
        MeshPacket {
            from,
            to,
            channel: 0,
            payload_variant: Some(mesh_packet::PayloadVariant::Decoded(Data {
                portnum: PORT_NODEINFO_APP,
                payload: user.encode_to_vec(),
                want_response: false,
                dest: 0,
                source: 0,
                request_id: 0,
                reply_id: 0,
            })),
            id: 0,
            rx_time: 0,
            rx_snr: 0.0,
            hop_limit: 0,
            want_ack: false,
            priority: 0,
            rx_rssi: 0,
            via_mqtt: false,
            hop_start: 0,
            public_key: Vec::new(),
            pki_encrypted: false,
        }
    }

    fn text_packet(from: u32, to: u32, text: &str) -> MeshPacket {
        MeshPacket {
            from,
            to,
            channel: 0,
            payload_variant: Some(mesh_packet::PayloadVariant::Decoded(Data {
                portnum: PORT_TEXT_MESSAGE_APP,
                payload: text.as_bytes().to_vec(),
                want_response: false,
                dest: 0,
                source: 0,
                request_id: 0,
                reply_id: 0,
            })),
            id: 0,
            rx_time: 0,
            rx_snr: 0.0,
            hop_limit: 0,
            want_ack: false,
            priority: 0,
            rx_rssi: 0,
            via_mqtt: false,
            hop_start: 0,
            public_key: Vec::new(),
            pki_encrypted: false,
        }
    }

    /// Decode a `ToRadio` built by an admin wire-builder back into
    /// `(to_node, AdminMessage)`, mirroring `proto::tests`' own decode
    /// pattern.
    fn decode_admin(msg: &proto::ToRadio) -> Option<(u32, AdminMessage)> {
        use prost::Message as _;
        let proto::to_radio::PayloadVariant::Packet(packet) = msg.payload_variant.clone()? else {
            return None;
        };
        let mesh_packet::PayloadVariant::Decoded(data) = packet.payload_variant? else {
            return None;
        };
        if data.portnum != PORT_ADMIN_APP {
            return None;
        }
        AdminMessage::decode(data.payload.as_slice())
            .ok()
            .map(|a| (packet.to, a))
    }

    /// Bundles the plumbing every protection test needs: a `MockHost`, an
    /// outbound channel, per-connection `SessionState`, and the
    /// `event_loop`-local protection bookkeeping (`deferred_writes`,
    /// `session_requested`, `session_requested_at`) that would otherwise
    /// live inline in `event_loop`.
    struct TestCtx {
        host: Arc<dyn Host>,
        cmd_tx: mpsc::Sender<proto::ToRadio>,
        cmd_rx: mpsc::Receiver<proto::ToRadio>,
        state: Arc<Mutex<SessionState>>,
        deferred_writes: Vec<DeferredWrite>,
        session_requested: bool,
        session_requested_at: Option<Instant>,
        packet_counter: AtomicU32,
    }

    impl TestCtx {
        fn new() -> Self {
            let mock = Arc::new(MockHost::new());
            let host: Arc<dyn Host> = mock;
            let (cmd_tx, cmd_rx) = mpsc::channel(16);
            Self {
                host,
                cmd_tx,
                cmd_rx,
                state: Arc::new(Mutex::new(SessionState::default())),
                deferred_writes: Vec::new(),
                session_requested: false,
                session_requested_at: None,
                packet_counter: AtomicU32::new(1),
            }
        }

        fn set_my_node_num(&self, n: u32) {
            self.state.lock().expect("state mutex poisoned").my_node_num = Some(n);
        }

        async fn dispatch(&mut self, node_num: u32, text: &str, cap: usize) {
            dispatch_message(
                node_num,
                text,
                &self.host,
                &self.cmd_tx,
                &self.state,
                None,
                "welcome",
                0,
                200,
                3,
                false,
                &self.packet_counter,
                cap,
                &mut self.deferred_writes,
                &mut self.session_requested,
                &mut self.session_requested_at,
            )
            .await;
        }

        async fn handle_packet(&mut self, packet: MeshPacket, cap: usize) {
            handle_packet(
                packet,
                &self.host,
                &self.cmd_tx,
                &self.state,
                None,
                "welcome",
                0,
                200,
                3,
                false,
                &self.packet_counter,
                cap,
                &mut self.deferred_writes,
                &mut self.session_requested,
                &mut self.session_requested_at,
            )
            .await;
        }

        fn try_protect(&mut self, node_num: u32, cap: usize) -> FavouriteOutcome {
            let my_node_num = self.state.lock().expect("state mutex poisoned").my_node_num;
            try_protect_node(
                &self.host,
                node_num,
                &self.cmd_tx,
                my_node_num,
                &self.state,
                cap,
                &mut self.deferred_writes,
                &mut self.session_requested,
                &mut self.session_requested_at,
            )
        }

        async fn flush(&mut self, node: u32, passkey: &[u8]) {
            flush_deferred_writes(
                &self.cmd_tx,
                node,
                passkey,
                &mut self.deferred_writes,
                &self.host,
                &self.state,
            )
            .await;
        }

        fn drain_admin(&mut self) -> Vec<(u32, AdminMessage)> {
            let mut out = Vec::new();
            while let Ok(msg) = self.cmd_rx.try_recv() {
                if let Some(decoded) = decode_admin(&msg) {
                    out.push(decoded);
                }
            }
            out
        }
    }

    const CAP: usize = 100;

    // T035a: a session-key request that never gets a device response must
    // not permanently wedge future writes — event_loop's reap tick clears it
    // after ~30s so the next write attempt issues a fresh request. Uses
    // `#[tokio::test(start_paused = true)]` + `tokio::time::advance` rather
    // than a real 30s sleep, which `session_key_request_abandoned`'s use of
    // `tokio::time::Instant` (not `std::time::Instant`) makes possible.
    //
    // IMPORTANT SCOPE NOTE: this test does NOT drive `event_loop`'s real
    // `reap.tick()` select arm (event_loop is only ever spawned from
    // `start()`, which needs a live connection — no test harness drives it
    // directly). It calls `session_key_request_abandoned` — the real
    // extracted predicate, so the 30s threshold itself IS shared/tested —
    // but then manually reproduces the reap arm's own two-line state reset
    // (`session_requested = false; session_requested_at = None;`) rather
    // than exercising that reset through the real code path. If a future
    // edit changes what the real reap arm does on abandonment (e.g. also
    // reverting a deferred write, the way the disconnect handler already
    // does), this test can keep passing while providing zero coverage of
    // that change. Closing this gap for real needs the same wire-level
    // fake-radio harness this crate deliberately doesn't have (research.md
    // Decision 9) — see T035b.
    #[tokio::test(start_paused = true)]
    async fn session_key_request_abandoned_after_30s_permits_a_fresh_request() {
        let mut ctx = TestCtx::new();
        ctx.deferred_writes.push(DeferredWrite::SetFavoriteNode {
            node_num: 42,
            expected_generation: 1,
        });

        request_session_key(
            &ctx.cmd_tx,
            42,
            &mut ctx.session_requested,
            &mut ctx.session_requested_at,
            &ctx.deferred_writes,
        );
        assert!(ctx.session_requested);
        assert!(ctx.session_requested_at.is_some());
        assert!(!session_key_request_abandoned(ctx.session_requested_at));
        let first = ctx.drain_admin();
        assert_eq!(first.len(), 1);
        assert!(matches!(
            first[0].1.payload_variant,
            Some(admin_message::PayloadVariant::GetConfigRequest(v)) if v == CONFIG_TYPE_SESSIONKEY
        ));

        // While the first request is still outstanding, a second attempt is
        // a no-op — request_session_key's own `if *session_requested { return }`
        // guard, unrelated to the timeout this test targets.
        request_session_key(
            &ctx.cmd_tx,
            42,
            &mut ctx.session_requested,
            &mut ctx.session_requested_at,
            &ctx.deferred_writes,
        );
        assert!(ctx.drain_admin().is_empty());

        // No response ever arrives. Advance past the ~30s abandonment
        // threshold used by event_loop's reap.tick() arm.
        tokio::time::advance(Duration::from_secs(31)).await;
        assert!(session_key_request_abandoned(ctx.session_requested_at));

        // Reproduce exactly what the reap.tick() arm does on abandonment.
        ctx.session_requested = false;
        ctx.session_requested_at = None;

        // A subsequent protect/delete attempt (any caller of
        // request_session_key) now issues a genuinely fresh request rather
        // than silently declining forever.
        request_session_key(
            &ctx.cmd_tx,
            42,
            &mut ctx.session_requested,
            &mut ctx.session_requested_at,
            &ctx.deferred_writes,
        );
        assert!(ctx.session_requested);
        let second = ctx.drain_admin();
        assert_eq!(
            second.len(),
            1,
            "timeout must not permanently wedge session-key requests"
        );
        assert!(matches!(
            second[0].1.payload_variant,
            Some(admin_message::PayloadVariant::GetConfigRequest(v)) if v == CONFIG_TYPE_SESSIONKEY
        ));
    }

    #[test]
    fn session_key_request_abandoned_is_false_when_nothing_was_ever_requested() {
        assert!(!session_key_request_abandoned(None));
    }

    #[tokio::test(start_paused = true)]
    async fn session_key_request_abandoned_boundary_is_strictly_greater_than_30s() {
        let requested_at = Some(Instant::now());
        tokio::time::advance(Duration::from_secs(30)).await;
        assert!(
            !session_key_request_abandoned(requested_at),
            "exactly 30s elapsed must not yet count as abandoned — the real check is `>`, not `>=`"
        );
        tokio::time::advance(Duration::from_millis(1)).await;
        assert!(
            session_key_request_abandoned(requested_at),
            "one tick past 30s must count as abandoned"
        );
    }

    // T023: a set_favorite_node admin write is queued the first time a
    // TextMessage from a CLIENT-role node is dispatched.
    #[tokio::test]
    async fn set_favorite_node_queued_on_first_dispatch_from_eligible_node() {
        let mut ctx = TestCtx::new();
        ctx.set_my_node_num(1);
        let sender = 42;
        ctx.handle_packet(nodeinfo_packet(sender, 1, test_user(0, Vec::new())), CAP)
            .await;

        // Route through handle_packet (the real wire-level entry point) with
        // a hand-built text packet, rather than calling dispatch_message
        // directly, exercising the full PORT_TEXT_MESSAGE_APP path.
        ctx.handle_packet(text_packet(sender, 1, "hello"), CAP)
            .await;

        assert!(ctx
            .host
            .advert_bus()
            .is_currently_favourited_by_node_num(sender));
        assert!(matches!(
            ctx.deferred_writes.as_slice(),
            [DeferredWrite::SetFavoriteNode { node_num, .. }] if *node_num == sender
        ));
        assert!(ctx.session_requested);

        // The GetSessionKey request was sent immediately (try_send).
        let admin = ctx.drain_admin();
        assert!(admin.iter().any(|(_, m)| matches!(
            m.payload_variant,
            Some(admin_message::PayloadVariant::GetConfigRequest(_))
        )));

        // Once a passkey is available, the deferred write actually flushes
        // as a SetFavoriteNode(sender) admin command.
        ctx.flush(1, b"passkey").await;
        let admin = ctx.drain_admin();
        assert!(admin.iter().any(|(to, m)| *to == 1
            && matches!(
                m.payload_variant,
                Some(admin_message::PayloadVariant::SetFavoriteNode(n)) if n == sender
            )));
    }

    // T024: a second message from an already-protected node_num does not
    // queue a duplicate write.
    #[tokio::test]
    async fn second_message_from_protected_node_does_not_requeue() {
        let mut ctx = TestCtx::new();
        ctx.set_my_node_num(1);
        let sender = 42;
        ctx.handle_packet(nodeinfo_packet(sender, 1, test_user(0, Vec::new())), CAP)
            .await;
        ctx.dispatch(sender, "hello", CAP).await;
        assert_eq!(ctx.deferred_writes.len(), 1);
        ctx.deferred_writes.clear();

        ctx.dispatch(sender, "hello again", CAP).await;
        assert!(
            ctx.deferred_writes.is_empty(),
            "already-protected sender must not queue a duplicate write"
        );
    }

    // T025: ROUTER/REPEATER/ROUTER_LATE never protected; CLIENT_MUTE/
    // CLIENT_HIDDEN/CLIENT_BASE are eligible.
    #[tokio::test]
    async fn role_allow_list_matches_data_model() {
        const INELIGIBLE: [i32; 3] = [2, 4, 11]; // ROUTER, REPEATER, ROUTER_LATE
        const ELIGIBLE: [i32; 3] = [1, 8, 12]; // CLIENT_MUTE, CLIENT_HIDDEN, CLIENT_BASE

        for (i, role) in INELIGIBLE.into_iter().enumerate() {
            let mut ctx = TestCtx::new();
            ctx.set_my_node_num(1);
            let sender = 100 + i as u32;
            ctx.handle_packet(nodeinfo_packet(sender, 1, test_user(role, Vec::new())), CAP)
                .await;
            ctx.dispatch(sender, "hello", CAP).await;
            assert!(
                !ctx.host
                    .advert_bus()
                    .is_currently_favourited_by_node_num(sender),
                "role {role} must never be protected"
            );
        }

        for (i, role) in ELIGIBLE.into_iter().enumerate() {
            let mut ctx = TestCtx::new();
            ctx.set_my_node_num(1);
            let sender = 200 + i as u32;
            ctx.handle_packet(nodeinfo_packet(sender, 1, test_user(role, Vec::new())), CAP)
                .await;
            ctx.dispatch(sender, "hello", CAP).await;
            assert!(
                ctx.host
                    .advert_bus()
                    .is_currently_favourited_by_node_num(sender),
                "role {role} must be eligible"
            );
        }
    }

    // T026: a text message before any NodeInfo defers protection
    // (NoRecordYet, pending_protect stays marked); a subsequent eligible
    // NodeInfo then protects without a second message. A NodeInfo with
    // user: None must not fabricate a false CLIENT record.
    #[tokio::test]
    async fn protection_deferred_until_role_known() {
        let mut ctx = TestCtx::new();
        ctx.set_my_node_num(1);
        let sender = 42;

        ctx.dispatch(sender, "hello", CAP).await;
        assert!(!ctx
            .host
            .advert_bus()
            .is_currently_favourited_by_node_num(sender));
        assert!(ctx.state.lock().unwrap().is_pending_protect(sender));
        assert!(ctx.deferred_writes.is_empty());

        // A NodeInfo with no user must not fabricate a false CLIENT record.
        let host = Arc::clone(&ctx.host);
        let no_user = NodeInfo {
            num: sender,
            user: None,
            position: None,
            snr: 0.0,
            last_heard: 0,
            is_favorite: false,
        };
        assert!(!record_node_advert(&host, no_user, false));
        assert!(host.advert_bus().pubkey_by_node_num(sender).is_none());

        // The subsequent eligible NodeInfo protects without a second message.
        ctx.handle_packet(nodeinfo_packet(sender, 1, test_user(0, Vec::new())), CAP)
            .await;
        assert!(ctx
            .host
            .advert_bus()
            .is_currently_favourited_by_node_num(sender));
        assert!(!ctx.state.lock().unwrap().is_pending_protect(sender));
    }

    // T027: try_protect_node (dispatch_message's first, synchronous step)
    // commits and queues its write even with the outbound channel
    // saturated — it must never block on the radio.
    #[tokio::test]
    async fn protect_commit_does_not_block_on_saturated_channel() {
        let mut ctx = TestCtx::new();
        ctx.set_my_node_num(1);
        let sender = 42;
        ctx.handle_packet(nodeinfo_packet(sender, 1, test_user(0, Vec::new())), CAP)
            .await;
        ctx.drain_admin(); // clear the NodeInfo path's own traffic, if any

        // Saturate the channel (capacity 16, already holds nothing after the
        // drain above — fill it completely).
        for _ in 0..16 {
            ctx.cmd_tx
                .try_send(proto::admin_get_session_key(1, 0))
                .expect("channel should have room");
        }

        let outcome = tokio::time::timeout(std::time::Duration::from_secs(2), async {
            ctx.try_protect(sender, CAP)
        })
        .await
        .expect("try_protect_node must not block on a saturated channel");

        assert!(matches!(outcome, FavouriteOutcome::Protected(_)));
        assert_eq!(ctx.deferred_writes.len(), 1);
        // The session-key try_send failed (channel full) — session_requested
        // correctly stays false rather than lying about an unsent request.
        assert!(!ctx.session_requested);
    }

    // T028: a NodeInfo reporting is_favorite = true rehydrates the record as
    // already-protected without the BBS ever sending set_favorite_node, and
    // stalest_pubkey_excluding then excludes it.
    #[tokio::test]
    async fn protection_rehydrated_from_device_is_favorite() {
        let host: Arc<dyn Host> = Arc::new(MockHost::new());
        let favorited_num = 42;
        let other_num = 43;

        let favorited = NodeInfo {
            num: favorited_num,
            user: Some(test_user(0, Vec::new())),
            position: None,
            snr: 0.0,
            last_heard: 0,
            is_favorite: true,
        };
        assert!(!record_node_advert(&host, favorited, true));
        assert!(host
            .advert_bus()
            .is_currently_favourited_by_node_num(favorited_num));

        let other = NodeInfo {
            num: other_num,
            user: Some(test_user(0, Vec::new())),
            position: None,
            snr: 0.0,
            last_heard: 0,
            is_favorite: false,
        };
        assert!(!record_node_advert(&host, other, true));

        // The favorited node must never be selected as an eviction victim.
        let stalest = host
            .advert_bus()
            .stalest_pubkey_excluding(&[], "meshtastic");
        assert_eq!(
            stalest,
            host.advert_bus().pubkey_by_node_num(other_num),
            "the device-favorited node must be excluded from eviction"
        );
    }

    // T028a (round-10 regression): a node_num reassigned to a different
    // pubkey (e.g. a re-flashed device) is retried against the new identity
    // without requiring a second message.
    #[tokio::test]
    async fn protection_recovers_after_node_num_reassignment() {
        let mut ctx = TestCtx::new();
        ctx.set_my_node_num(1);
        let node_num = 42;

        // First identity: ineligible role reaches a terminal (Ineligible)
        // outcome, clearing pending_protect.
        ctx.dispatch(node_num, "hello", CAP).await;
        assert!(ctx.state.lock().unwrap().is_pending_protect(node_num));
        ctx.handle_packet(
            nodeinfo_packet(node_num, 1, test_user(2 /* ROUTER */, Vec::new())),
            CAP,
        )
        .await;
        assert!(!ctx.state.lock().unwrap().is_pending_protect(node_num));
        assert!(!ctx
            .host
            .advert_bus()
            .is_currently_favourited_by_node_num(node_num));

        // Same node_num, a different (real, non-synthetic) pubkey, eligible
        // role — record_node_advert must report identity_changed and
        // re-arm pending-protect, protecting it without a second dispatch.
        let new_pubkey = vec![7u8; 32];
        ctx.handle_packet(
            nodeinfo_packet(node_num, 1, test_user(0 /* CLIENT */, new_pubkey)),
            CAP,
        )
        .await;
        assert!(
            ctx.host
                .advert_bus()
                .is_currently_favourited_by_node_num(node_num),
            "the corrected identity must be protected without a second message"
        );
    }

    // T028c (round-13 BLOCKING regression): an already-protected node's own
    // ordinary live self-announce must not clobber its protected bit.
    #[tokio::test]
    async fn ordinary_self_announce_does_not_clear_protection() {
        let mut ctx = TestCtx::new();
        ctx.set_my_node_num(1);
        let sender = 42;
        ctx.handle_packet(nodeinfo_packet(sender, 1, test_user(0, Vec::new())), CAP)
            .await;
        ctx.dispatch(sender, "hello", CAP).await;
        assert!(ctx
            .host
            .advert_bus()
            .is_currently_favourited_by_node_num(sender));

        // The same node's own ordinary live self-announce — is_full_sync is
        // false on this path, so it must not read (or clobber with) a false
        // is_favorite bit.
        ctx.handle_packet(nodeinfo_packet(sender, 1, test_user(0, Vec::new())), CAP)
            .await;
        assert!(
            ctx.host
                .advert_bus()
                .is_currently_favourited_by_node_num(sender),
            "an ordinary self-announce must not clear the protected bit"
        );
    }

    // T028d (round-15 regression, security-relevant): a NodeInfo whose
    // public_key equals synthetic_pubkey(some_other_node_num) must not
    // hijack that other node's record.
    #[tokio::test]
    async fn spoofed_synthetic_namespace_pubkey_is_rejected() {
        let host: Arc<dyn Host> = Arc::new(MockHost::new());
        let victim_num = 100;
        let attacker_num = 200;

        // The victim has a real record.
        let victim = NodeInfo {
            num: victim_num,
            user: Some(test_user(0, Vec::new())),
            position: None,
            snr: 0.0,
            last_heard: 0,
            is_favorite: false,
        };
        record_node_advert(&host, victim, true);
        let victim_key = host
            .advert_bus()
            .pubkey_by_node_num(victim_num)
            .expect("victim record exists");

        // The attacker broadcasts a public_key equal to the victim's own
        // synthetic pubkey.
        let attacker = NodeInfo {
            num: attacker_num,
            user: Some(test_user(0, victim_key.to_vec())),
            position: None,
            snr: 0.0,
            last_heard: 0,
            is_favorite: false,
        };
        record_node_advert(&host, attacker, true);

        // The attacker must fall back to its own synthetic pubkey, never
        // hijacking the victim's.
        let attacker_key = host
            .advert_bus()
            .pubkey_by_node_num(attacker_num)
            .expect("attacker record exists");
        assert_ne!(attacker_key, victim_key);
        assert_eq!(
            host.advert_bus().pubkey_by_node_num(victim_num),
            Some(victim_key),
            "the victim's own mapping must be untouched"
        );
    }

    // Phase 4 hostile-audit regression (Security persona): the
    // synthetic-namespace check alone left real-key replay unguarded — an
    // attacker broadcasting a VICTIM'S OWN genuine (non-synthetic)
    // public_key under the attacker's node_num must not hijack the
    // victim's record either.
    #[tokio::test]
    async fn spoofed_real_pubkey_replay_is_rejected() {
        let host: Arc<dyn Host> = Arc::new(MockHost::new());
        let victim_num = 100;
        let attacker_num = 200;
        let victim_real_key = vec![7u8; 32]; // not "MT"-prefixed

        let victim = NodeInfo {
            num: victim_num,
            user: Some(test_user(0, victim_real_key.clone())),
            position: None,
            snr: 0.0,
            last_heard: 0,
            is_favorite: false,
        };
        record_node_advert(&host, victim, true);
        let victim_key = host
            .advert_bus()
            .pubkey_by_node_num(victim_num)
            .expect("victim record exists");
        assert_eq!(victim_key.to_vec(), victim_real_key);

        // The attacker broadcasts the victim's own real public_key under a
        // different node_num.
        let attacker = NodeInfo {
            num: attacker_num,
            user: Some(test_user(0, victim_real_key.clone())),
            position: None,
            snr: 0.0,
            last_heard: 0,
            is_favorite: false,
        };
        record_node_advert(&host, attacker, true);

        // The attacker must fall back to its own synthetic pubkey, never
        // hijacking the victim's real key or its record's node_num.
        let attacker_key = host
            .advert_bus()
            .pubkey_by_node_num(attacker_num)
            .expect("attacker record exists");
        assert_ne!(attacker_key, victim_key);
        assert_eq!(
            host.advert_bus().pubkey_by_node_num(victim_num),
            Some(victim_key),
            "the victim's own mapping must be untouched"
        );
        assert_eq!(
            host.advert_bus().node_num_owning_pubkey(&victim_key),
            Some(victim_num),
            "the victim's record must still point back at the victim's own node_num"
        );
    }

    // Phase 4 hostile-audit regression (Hostile QA persona, round-25 leak;
    // reordering per the Skeptic pass's round-2 finding): when my_node_num
    // is unknown, try_protect_node must never attempt a local AdvertBus
    // commit in the first place — checking my_node_num before calling
    // decide_favourite avoids ever needing to partially undo a commit
    // (a prior "commit then revert" version of this fix left a
    // ProtectedWithEviction outcome's evicted victim permanently
    // unprotected with no radio removal ever sent, since the revert path
    // only undid the new protect — see the eviction-specific test below).
    #[tokio::test]
    async fn unknown_my_node_num_never_commits_a_local_protect() {
        let mut ctx = TestCtx::new();
        // Deliberately do NOT set my_node_num.
        let sender = 42;
        ctx.handle_packet(nodeinfo_packet(sender, 1, test_user(0, Vec::new())), CAP)
            .await;

        let outcome = ctx.try_protect(sender, CAP);
        assert!(
            matches!(outcome, FavouriteOutcome::NoRecordYet),
            "unknown my_node_num must downgrade to NoRecordYet, not leak Protected"
        );
        assert!(
            !ctx.host
                .advert_bus()
                .is_currently_favourited_by_node_num(sender),
            "no local commit should have happened at all with my_node_num unknown"
        );
        assert!(ctx.deferred_writes.is_empty());

        // A later retry, once my_node_num becomes known, must actually
        // protect — not silently see AlreadyProtected forever.
        ctx.set_my_node_num(1);
        let outcome = ctx.try_protect(sender, CAP);
        assert!(matches!(outcome, FavouriteOutcome::Protected(_)));
        assert!(ctx
            .host
            .advert_bus()
            .is_currently_favourited_by_node_num(sender));
    }

    // Phase 4 hostile-audit regression (Skeptic pass, round 2): with
    // my_node_num unknown, a would-be ProtectedWithEviction outcome must
    // leave the WOULD-BE-EVICTED victim's protection completely untouched —
    // not evicted with no way back. try_protect_node must never even call
    // decide_favourite (and therefore never commit anything, for either the
    // new sender or the victim) until my_node_num is known.
    #[tokio::test]
    async fn unknown_my_node_num_does_not_evict_anyone_either() {
        let mut ctx = TestCtx::new();
        // Deliberately do NOT set my_node_num.
        let victim = 42;
        let newcomer = 43;

        // Fill the cap of 1 with a legitimately protected victim, using a
        // separate context where my_node_num IS known so the initial
        // protect actually commits and queues.
        ctx.set_my_node_num(1);
        ctx.handle_packet(nodeinfo_packet(victim, 1, test_user(0, Vec::new())), 1)
            .await;
        assert!(matches!(
            ctx.try_protect(victim, 1),
            FavouriteOutcome::Protected(_)
        ));
        assert!(ctx
            .host
            .advert_bus()
            .is_currently_favourited_by_node_num(victim));

        // Now my_node_num becomes unknown again (e.g. a stale/racy call
        // before a fresh MyInfo sync after reconnecting) and a new sender
        // arrives that would otherwise trigger a cap-eviction of `victim`.
        ctx.state.lock().unwrap().my_node_num = None;
        ctx.handle_packet(nodeinfo_packet(newcomer, 1, test_user(0, Vec::new())), 1)
            .await;
        let outcome = ctx.try_protect(newcomer, 1);
        assert!(matches!(outcome, FavouriteOutcome::NoRecordYet));

        // Neither party's protection state changed: the newcomer isn't
        // protected (expected), but critically the victim is STILL
        // protected too — no eviction was attempted at all.
        assert!(
            !ctx.host
                .advert_bus()
                .is_currently_favourited_by_node_num(newcomer),
            "the newcomer must not be protected"
        );
        assert!(
            ctx.host
                .advert_bus()
                .is_currently_favourited_by_node_num(victim),
            "the would-be-evicted victim must remain protected — no eviction may be \
             attempted while my_node_num is unknown, since there would be no way to \
             send its radio-side removal command"
        );
    }

    // T031a (round-22 regression, Decision 8d): a channel-saturated
    // SetFavoriteNode write reverts the local commit and re-arms
    // pending-protect so a future message/advert retries.
    #[tokio::test]
    async fn channel_saturated_flush_reverts_protect_and_rearms_pending() {
        let mut ctx = TestCtx::new();
        ctx.set_my_node_num(1);
        let sender = 42;
        ctx.handle_packet(nodeinfo_packet(sender, 1, test_user(0, Vec::new())), CAP)
            .await;

        let outcome = ctx.try_protect(sender, CAP);
        assert!(matches!(outcome, FavouriteOutcome::Protected(_)));
        assert!(ctx
            .host
            .advert_bus()
            .is_currently_favourited_by_node_num(sender));
        assert_eq!(ctx.deferred_writes.len(), 1);

        // Close the receiver so flush_deferred_writes's try_send fails.
        ctx.cmd_rx.close();
        ctx.flush(1, b"passkey").await;

        assert!(
            !ctx.host
                .advert_bus()
                .is_currently_favourited_by_node_num(sender),
            "a failed flush must revert the local protect commit"
        );
        assert!(
            ctx.state.lock().unwrap().is_pending_protect(sender),
            "a failed flush must re-arm pending-protect for a future retry"
        );
    }

    // Hostile-audit regression: a channel-saturated SetFixedPosition write
    // must not be silently dropped — it is requeued so a later flush (the
    // very next FromRadio message, once the passkey is still held) retries
    // it, rather than leaving the sysop's location preference unapplied
    // until the next full device reconnect with zero indication of failure.
    #[tokio::test]
    async fn channel_saturated_set_fixed_position_is_requeued_not_dropped() {
        let mut ctx = TestCtx::new();
        ctx.deferred_writes.push(DeferredWrite::SetFixedPosition {
            lat: 12.5,
            lon: -45.25,
        });

        // Close the receiver so flush_deferred_writes's try_send fails.
        ctx.cmd_rx.close();
        ctx.flush(1, b"passkey").await;

        assert!(
            matches!(
                ctx.deferred_writes.as_slice(),
                [DeferredWrite::SetFixedPosition { lat, lon }]
                    if (*lat - 12.5).abs() < f64::EPSILON && (*lon - (-45.25)).abs() < f64::EPSILON
            ),
            "a dropped SetFixedPosition write must be requeued for retry, not discarded"
        );
    }

    // Same requeue-on-failure discipline as the SetFixedPosition test above,
    // for the clear-position direction (exercised more often now that
    // `[location].share_in_advert` can toggle sharing off).
    #[tokio::test]
    async fn channel_saturated_remove_fixed_position_is_requeued_not_dropped() {
        let mut ctx = TestCtx::new();
        ctx.deferred_writes.push(DeferredWrite::RemoveFixedPosition);

        ctx.cmd_rx.close();
        ctx.flush(1, b"passkey").await;

        assert!(
            matches!(
                ctx.deferred_writes.as_slice(),
                [DeferredWrite::RemoveFixedPosition]
            ),
            "a dropped RemoveFixedPosition write must be requeued for retry, not discarded"
        );
    }

    // Proves the requeue is a genuine retry, not a permanent wedge: once the
    // channel actually has room again, a later flush sends the previously
    // dropped write and clears it from `deferred_writes`. Uses a genuinely
    // full (not closed) channel, since a closed `Sender` never recovers and
    // would not distinguish "requeued" from "stuck forever".
    #[tokio::test]
    async fn requeued_fixed_position_write_sends_once_channel_drains() {
        let mut ctx = TestCtx::new();
        ctx.deferred_writes.push(DeferredWrite::SetFixedPosition {
            lat: 12.5,
            lon: -45.25,
        });

        // Saturate the channel (capacity 16) with filler traffic so the
        // first flush's try_send fails on a full, not closed, channel.
        for _ in 0..16 {
            ctx.cmd_tx
                .try_send(proto::ToRadio {
                    payload_variant: None,
                })
                .expect("channel has room for filler traffic");
        }
        ctx.flush(1, b"passkey").await;
        assert_eq!(
            ctx.deferred_writes.len(),
            1,
            "first flush must fail and requeue while the channel is full"
        );

        // Free exactly one slot and flush again.
        ctx.cmd_rx
            .try_recv()
            .expect("a filler message must be present to drain");
        ctx.flush(1, b"passkey").await;

        assert!(
            ctx.deferred_writes.is_empty(),
            "a later flush must actually send the requeued write once the channel has room"
        );
        // `decode_admin` can't distinguish *which* admin command this is:
        // `SetFixedPosition`'s wire tag (41) isn't in `AdminMessage`'s own
        // oneof `tags` list (see that field's doc comment), so prost skips
        // it as an unrecognized field and `payload_variant` decodes back as
        // `None` — a real, pre-existing decode gap, not something this test
        // can work around. What it CAN prove: exactly one of the drained
        // messages is admin-portnum-shaped at all (every filler message is a
        // bare `ToRadio { payload_variant: None }`, which `decode_admin`
        // rejects outright) — and since the only write ever queued in this
        // test is the requeued `SetFixedPosition`, that one packet must be
        // its retry actually reaching the wire.
        let admin = ctx.drain_admin();
        assert_eq!(
            admin.len(),
            1,
            "the requeued SetFixedPosition must have actually reached the wire on retry"
        );
    }

    // T048b (round-23 regression, Decision 12c): a queued RemoveFavoriteNode
    // write must be skipped, not sent, if a fresh re-protect for the same
    // node lands before the write actually flushes — sending it anyway
    // would silently undo the fresh protect, uncorrected until the next
    // full resync.
    //
    // Phase 6 hostile-audit correction (Verifier pass): this proves the
    // real, reachable scenario for Meshtastic's single-task event_loop —
    // both decisions settle synchronously *before* flush() is ever called,
    // since try_protect_node has no .await point and nothing else can run
    // on this task concurrently. It does NOT prove the re-check re-reads
    // live state on every loop iteration (vs. once before the whole drain)
    // — that distinction is unreachable to test here because true mid-loop
    // interleaving is structurally impossible on this architecture, unlike
    // MeshCore's analogous check in crates/bbs-mesh/src/transport.rs, whose
    // removal-processing and DM-processing genuinely run on separate tasks.
    #[tokio::test]
    async fn stale_removal_is_skipped_when_a_fresher_protect_landed() {
        let mut ctx = TestCtx::new();
        ctx.set_my_node_num(1);
        let sender = 42;
        ctx.handle_packet(nodeinfo_packet(sender, 1, test_user(0, Vec::new())), CAP)
            .await;
        assert!(matches!(
            ctx.try_protect(sender, CAP),
            FavouriteOutcome::Protected(_)
        ));
        ctx.deferred_writes.clear();
        ctx.drain_admin();

        // Simulate a manual delete (T046's handler): unprotect, then queue
        // the native removal exactly as try_protect_node/T045 would.
        let pubkey = ctx
            .host
            .advert_bus()
            .pubkey_by_node_num(sender)
            .expect("record exists");
        assert!(ctx.host.advert_bus().unprotect(&pubkey).is_some());
        ctx.deferred_writes
            .push(DeferredWrite::RemoveFavoriteNode { node_num: sender });

        // Before that removal write gets its turn in the drain loop, a
        // fresh re-DM from the same node re-protects it.
        assert!(matches!(
            ctx.try_protect(sender, CAP),
            FavouriteOutcome::Protected(_)
        ));
        assert!(ctx
            .host
            .advert_bus()
            .is_currently_favourited_by_node_num(sender));

        // The drain now carries both the stale RemoveFavoriteNode and the
        // fresh SetFavoriteNode.
        assert_eq!(ctx.deferred_writes.len(), 2);
        ctx.flush(1, b"passkey").await;

        assert!(
            ctx.host
                .advert_bus()
                .is_currently_favourited_by_node_num(sender),
            "the fresh protect must not be silently undone by the stale removal"
        );
        let admin = ctx.drain_admin();
        assert!(
            admin.iter().any(|(_, m)| matches!(
                m.payload_variant,
                Some(admin_message::PayloadVariant::SetFavoriteNode(n)) if n == sender
            )),
            "the fresh SetFavoriteNode must still have been sent"
        );
        assert!(
            !admin.iter().any(|(_, m)| matches!(
                m.payload_variant,
                Some(admin_message::PayloadVariant::RemoveFavoriteNode(n)) if n == sender
            )),
            "the stale RemoveFavoriteNode must have been skipped, not sent"
        );
    }

    // T036b (round-22 regression, Decision 8c): a disconnect before
    // flush_deferred_writes ever runs reverts the local commit and re-arms
    // pending-protect the same way a channel-saturated flush does.
    #[tokio::test]
    async fn disconnect_before_flush_reverts_protect_and_rearms_pending() {
        let mut ctx = TestCtx::new();
        ctx.set_my_node_num(1);
        let sender = 42;
        ctx.handle_packet(nodeinfo_packet(sender, 1, test_user(0, Vec::new())), CAP)
            .await;

        let outcome = ctx.try_protect(sender, CAP);
        assert!(matches!(outcome, FavouriteOutcome::Protected(_)));
        assert_eq!(ctx.deferred_writes.len(), 1);

        discard_deferred_writes_on_disconnect(&mut ctx.deferred_writes, &ctx.host, &ctx.state);

        assert!(
            !ctx.host
                .advert_bus()
                .is_currently_favourited_by_node_num(sender),
            "a disconnect before flush must revert the local protect commit"
        );
        assert!(
            ctx.state.lock().unwrap().is_pending_protect(sender),
            "a disconnect before flush must re-arm pending-protect for a future retry"
        );
        assert!(ctx.deferred_writes.is_empty());
    }

    // ── #418: custom LoRa settings must survive the radio-config merge ──────

    /// A device on custom modem settings (no preset), as a Meshtastic user
    /// matching a local mesh would have it.
    fn custom_device_lora() -> proto::LoRaConfig {
        proto::LoRaConfig {
            use_preset: false,
            modem_preset: 0,
            bandwidth: 125,
            spread_factor: 12,
            coding_rate: 8,
            frequency_offset: 0.0,
            region: 3, // EU_868
            hop_limit: 3,
            tx_enabled: true,
            tx_power: 27,
            channel_num: 0,
            sx126x_rx_boosted_gain: true,
            override_frequency: 869.525,
            ignore_mqtt: true,
            // Fields the BBS doesn't manage; every write must keep them
            // (supply-drop-bbs-wat8.1).
            override_duty_cycle: true,
            pa_fan_disabled: true,
            ignore_incoming: vec![0x1234_5678, 42],
            config_ok_to_mqtt: true,
            fem_lna_mode: 1,
            serial_hal_only: false,
            transparent_mode: false,
        }
    }

    /// The radio section the setup wizard writes when the operator skips the
    /// preset question: recommended defaults, no region, no preset.
    fn wizard_defaults_without_preset() -> MeshtasticRadioConfig {
        MeshtasticRadioConfig::default()
    }

    #[test]
    fn merge_keeps_custom_lora_when_no_preset_configured() {
        let current = custom_device_lora();
        let desired = merge_radio_config(&current, &wizard_defaults_without_preset());
        assert!(!desired.use_preset, "must not force preset mode (#418)");
        assert_eq!(desired.bandwidth, 125);
        assert_eq!(desired.spread_factor, 12);
        assert_eq!(desired.coding_rate, 8);
        assert_eq!(desired.override_frequency, 869.525);
        assert_eq!(desired.region, 3);
        // Nothing differs, so the connect-time sync writes nothing (no reboot).
        assert_eq!(desired, current);
    }

    #[test]
    fn merge_with_region_only_keeps_custom_modem_settings() {
        let current = custom_device_lora();
        let radio = MeshtasticRadioConfig {
            region: Some("EU_868".into()),
            ..MeshtasticRadioConfig::default()
        };
        assert_eq!(merge_radio_config(&current, &radio), current);
    }

    #[test]
    fn merge_switches_to_preset_only_when_one_is_configured() {
        let current = custom_device_lora();
        let radio = MeshtasticRadioConfig {
            modem_preset: Some("MEDIUM_SLOW".into()),
            ..MeshtasticRadioConfig::default()
        };
        let desired = merge_radio_config(&current, &radio);
        assert!(desired.use_preset);
        assert_eq!(desired.modem_preset, 3);
        // Other device fields are carried over, never zeroed.
        assert_eq!(desired.region, 3);
        assert_eq!(desired.tx_power, 27);
    }

    #[test]
    fn merge_applies_the_non_modem_settings() {
        let current = custom_device_lora();
        let radio = MeshtasticRadioConfig {
            hops: 5,
            tx_enabled: false,
            rx_boosted_gain: false,
            ignore_mqtt: false,
            ..MeshtasticRadioConfig::default()
        };
        let desired = merge_radio_config(&current, &radio);
        assert_eq!(desired.hop_limit, 5);
        assert!(!desired.tx_enabled);
        assert!(!desired.sx126x_rx_boosted_gain);
        assert!(!desired.ignore_mqtt);
        assert!(!desired.use_preset, "modem mode is untouched");
        assert_eq!(desired.bandwidth, 125);
    }

    #[test]
    fn auto_apply_skips_lora_write_for_custom_device_without_preset() {
        let cfg = AutoApplyConfig {
            radio: Some(wizard_defaults_without_preset()),
            short_name: None,
            long_name: None,
        };
        let current = custom_device_lora();
        let mut deferred = Vec::new();
        enqueue_auto_apply(&cfg, Some(&current), None, None, &mut deferred);
        assert!(
            !deferred
                .iter()
                .any(|w| matches!(w, DeferredWrite::Lora { .. })),
            "a custom-LoRa device must not get a LoRa write on connect (#418)"
        );
    }

    #[test]
    fn auto_apply_writes_preset_when_configured() {
        let cfg = AutoApplyConfig {
            radio: Some(MeshtasticRadioConfig {
                modem_preset: Some("MEDIUM_SLOW".into()),
                ..MeshtasticRadioConfig::default()
            }),
            short_name: None,
            long_name: None,
        };
        let current = custom_device_lora();
        let mut deferred = Vec::new();
        enqueue_auto_apply(&cfg, Some(&current), None, None, &mut deferred);
        let lora = deferred
            .iter()
            .find_map(|w| match w {
                DeferredWrite::Lora { lora, .. } => Some(lora),
                _ => None,
            })
            .expect("a configured preset must be written");
        assert!(lora.use_preset);
        assert_eq!(lora.modem_preset, 3);
    }

    fn update(
        region: Option<&str>,
        preset: Option<&str>,
    ) -> bbs_plugin_api::MeshtasticAutoApplyRadio {
        bbs_plugin_api::MeshtasticAutoApplyRadio {
            region: region.map(str::to_owned),
            modem_preset: preset.map(str::to_owned),
            hops: 4,
            tx_enabled: true,
            rx_boosted_gain: false,
            ignore_mqtt: false,
        }
    }

    #[test]
    fn auto_apply_update_replaces_the_running_radio_section() {
        let mut radio = Some(MeshtasticRadioConfig {
            modem_preset: Some("LONG_FAST".into()),
            region: Some("US".into()),
            ..MeshtasticRadioConfig::default()
        });
        apply_auto_apply_update(&mut radio, &update(Some("EU_868"), None));
        let radio = radio.unwrap();
        assert_eq!(radio.modem_preset, None, "an unpinned save clears the pin");
        assert_eq!(radio.region.as_deref(), Some("EU_868"));
        assert_eq!(radio.hops, 4);
        assert!(!radio.rx_boosted_gain);
        assert!(!radio.ignore_mqtt);
    }

    #[test]
    fn auto_apply_update_creates_the_section_and_pins_a_preset() {
        let mut radio = None;
        apply_auto_apply_update(&mut radio, &update(None, Some("MEDIUM_SLOW")));
        let radio = radio.expect("a web save creates the radio section");
        assert_eq!(radio.modem_preset.as_deref(), Some("MEDIUM_SLOW"));
        assert_eq!(radio.region, None);
    }

    /// wat8.7: the operator stops pinning a preset while the radio is ON that
    /// preset, then changes the radio to custom settings with the Meshtastic
    /// app. The reconnect must not force the preset back.
    #[test]
    fn auto_apply_update_replaces_rather_than_merges_the_pin() {
        let mut cfg = AutoApplyConfig {
            radio: Some(MeshtasticRadioConfig {
                modem_preset: Some("LONG_FAST".into()),
                ..MeshtasticRadioConfig::default()
            }),
            short_name: None,
            long_name: None,
        };
        apply_auto_apply_update(&mut cfg.radio, &update(Some("EU_868"), None));
        let mut deferred = Vec::new();
        enqueue_auto_apply(&cfg, Some(&custom_device_lora()), None, None, &mut deferred);
        // The update's hops/gain/MQTT differ from the radio's, so a write is
        // queued, and it must keep the custom modem settings.
        let lora = deferred
            .iter()
            .find_map(|w| match w {
                DeferredWrite::Lora { lora, .. } => Some(lora),
                _ => None,
            })
            .expect("hops differ, so a write is queued");
        assert!(!lora.use_preset, "LONG_FAST must not be forced back");
        assert_eq!(lora.bandwidth, 125);
        assert_eq!(lora.hop_limit, 4);
    }

    /// The reconnect after a web "custom" save: the startup config pinned
    /// LONG_FAST, the operator saved custom settings, the write rebooted the
    /// radio. The reconnect must not force the preset back (#418).
    #[test]
    fn reconnect_after_custom_web_save_does_not_reapply_old_preset() {
        let mut cfg = AutoApplyConfig {
            radio: Some(MeshtasticRadioConfig {
                modem_preset: Some("LONG_FAST".into()),
                ..MeshtasticRadioConfig::default()
            }),
            short_name: None,
            long_name: None,
        };
        let device = custom_device_lora();
        // What the web sends after saving "don't manage the modem settings".
        let saved = bbs_plugin_api::MeshtasticAutoApplyRadio {
            region: Some("EU_868".into()),
            modem_preset: None,
            hops: 3,
            tx_enabled: true,
            rx_boosted_gain: true,
            ignore_mqtt: true,
        };
        apply_auto_apply_update(&mut cfg.radio, &saved);
        let mut deferred = Vec::new();
        enqueue_auto_apply(&cfg, Some(&device), None, None, &mut deferred);
        assert!(!deferred
            .iter()
            .any(|w| matches!(w, DeferredWrite::Lora { .. })));
    }

    #[test]
    fn override_warning_only_for_custom_radio_with_pinned_preset() {
        let custom = custom_device_lora();
        let pinned = MeshtasticRadioConfig {
            modem_preset: Some("LONG_FAST".into()),
            ..MeshtasticRadioConfig::default()
        };
        assert_eq!(config_warnings(&custom, &pinned).len(), 1);
        assert!(config_warnings(&custom, &MeshtasticRadioConfig::default()).is_empty());
        let on_preset = proto::LoRaConfig {
            use_preset: true,
            ..custom_device_lora()
        };
        assert!(config_warnings(&on_preset, &pinned).is_empty());
    }

    // ── wat8.4: an UNSET or unknown region must never reach the radio ───────

    #[test]
    fn merge_ignores_unset_and_unknown_regions() {
        let current = custom_device_lora();
        for bad in ["UNSET", "MARS_433", ""] {
            let radio = MeshtasticRadioConfig {
                region: Some(bad.into()),
                ..MeshtasticRadioConfig::default()
            };
            let desired = merge_radio_config(&current, &radio);
            assert_eq!(desired.region, 3, "region {bad:?} must not be written");
            assert_eq!(desired, current, "nothing else changes either");
            let warnings = config_warnings(&current, &radio);
            assert_eq!(warnings.len(), 1, "region {bad:?} is reported");
            assert!(warnings[0].contains("keeps its current region"));
        }
    }

    #[test]
    fn merge_applies_a_newer_region_code() {
        let current = custom_device_lora();
        let radio = MeshtasticRadioConfig {
            region: Some("BR_902".into()),
            ..MeshtasticRadioConfig::default()
        };
        assert_eq!(merge_radio_config(&current, &radio).region, 26);
        assert!(config_warnings(&current, &radio).is_empty());
    }

    #[test]
    fn auto_apply_with_unset_region_writes_nothing() {
        let cfg = AutoApplyConfig {
            radio: Some(MeshtasticRadioConfig {
                region: Some("UNSET".into()),
                ..MeshtasticRadioConfig::default()
            }),
            short_name: None,
            long_name: None,
        };
        let current = custom_device_lora();
        let mut deferred = Vec::new();
        enqueue_auto_apply(&cfg, Some(&current), None, None, &mut deferred);
        assert!(!deferred
            .iter()
            .any(|w| matches!(w, DeferredWrite::Lora { .. })));
    }

    // ── wat8.1: LoRa fields the BBS doesn't manage survive every write ──────

    /// Decode bytes built by hand with the upstream `config.proto` tags, so a
    /// wrong tag in `proto::LoRaConfig` fails here (a same-struct round trip
    /// would not notice).
    #[test]
    fn unmanaged_lora_fields_decode_from_upstream_wire_tags() {
        use prost::Message as _;
        let bytes: Vec<u8> = vec![
            0x60, 0x01, // 12 override_duty_cycle = true
            0x78, 0x01, // 15 pa_fan_disabled = true
            0xBA, 0x06, 0x02, 0x05, 0x07, // 103 ignore_incoming, packed [5, 7]
            0xB8, 0x06, 0x09, // 103 ignore_incoming, unpacked 9
            0xC8, 0x06, 0x01, // 105 config_ok_to_mqtt = true
            0xD0, 0x06, 0x03, // 106 fem_lna_mode = AUTO
            0xD8, 0x06, 0x01, // 107 serial_hal_only = true
            0xE0, 0x06, 0x01, // 108 transparent_mode = true
            0xC0, 0x06, 0x01, // 104 ignore_mqtt = true
        ];
        let lora = proto::LoRaConfig::decode(bytes.as_slice()).unwrap();
        assert!(lora.override_duty_cycle);
        assert!(lora.pa_fan_disabled);
        assert_eq!(lora.ignore_incoming, vec![5, 7, 9]);
        assert!(lora.config_ok_to_mqtt);
        assert_eq!(lora.fem_lna_mode, 3);
        assert!(lora.serial_hal_only);
        assert!(lora.transparent_mode);
        assert!(lora.ignore_mqtt);
        assert!(!lora.sx126x_rx_boosted_gain, "tag 13 untouched");
        // And they are written back.
        let again = proto::LoRaConfig::decode(lora.encode_to_vec().as_slice()).unwrap();
        assert_eq!(again, lora);

        // Each bool tag on its own sets exactly its own field, so swapped tags
        // (say 12 and 15) fail.
        type Get = fn(&proto::LoRaConfig) -> bool;
        let bools: [(&[u8], Get); 6] = [
            (&[0x60, 0x01], |l| l.override_duty_cycle),
            (&[0x78, 0x01], |l| l.pa_fan_disabled),
            (&[0xC0, 0x06, 0x01], |l| l.ignore_mqtt),
            (&[0xC8, 0x06, 0x01], |l| l.config_ok_to_mqtt),
            (&[0xD8, 0x06, 0x01], |l| l.serial_hal_only),
            (&[0xE0, 0x06, 0x01], |l| l.transparent_mode),
        ];
        for (i, (bytes, _)) in bools.iter().enumerate() {
            let lora = proto::LoRaConfig::decode(*bytes).unwrap();
            for (j, (_, get)) in bools.iter().enumerate() {
                assert_eq!(get(&lora), i == j, "tag bytes {bytes:02X?}, field {j}");
            }
        }
    }

    #[test]
    fn web_write_keeps_unmanaged_fields_from_the_device() {
        let device = custom_device_lora();
        let dto = bbs_plugin_api::MeshtasticLoRaConfig {
            use_preset: true,
            modem_preset: 3,
            bandwidth: 0,
            spread_factor: 0,
            coding_rate: 0,
            frequency_offset: 0.0,
            region: 1,
            hop_limit: 4,
            tx_enabled: true,
            tx_power: 20,
            channel_num: 0,
            override_frequency: 0.0,
            sx126x_rx_boosted_gain: true,
            ignore_mqtt: false,
        };
        let written = lora_for_web_write(Some(device), &dto).unwrap();
        // Managed fields come from the web form...
        assert!(written.use_preset);
        assert_eq!(written.modem_preset, 3);
        assert_eq!(written.region, 1);
        assert_eq!(written.hop_limit, 4);
        assert!(!written.ignore_mqtt);
        // ...the rest keep the device's values.
        assert!(written.override_duty_cycle);
        assert!(written.pa_fan_disabled);
        assert_eq!(written.ignore_incoming, vec![0x1234_5678, 42]);
        assert!(written.config_ok_to_mqtt);
        assert_eq!(written.fem_lna_mode, 1);
    }

    fn web_dto(region: i32) -> bbs_plugin_api::MeshtasticLoRaConfig {
        bbs_plugin_api::MeshtasticLoRaConfig {
            use_preset: true,
            modem_preset: 0,
            bandwidth: 0,
            spread_factor: 0,
            coding_rate: 0,
            frequency_offset: 0.0,
            region,
            hop_limit: 3,
            tx_enabled: true,
            tx_power: 0,
            channel_num: 0,
            override_frequency: 0.0,
            sx126x_rx_boosted_gain: true,
            ignore_mqtt: true,
        }
    }

    #[test]
    fn web_write_is_refused_before_the_radio_reports_its_lora_config() {
        let err = lora_for_web_write(None, &web_dto(1)).unwrap_err();
        assert!(err.contains("hasn't reported"));
    }

    #[test]
    fn web_write_refuses_when_neither_form_nor_radio_has_a_region() {
        let unset_radio = proto::LoRaConfig {
            region: 0,
            ..custom_device_lora()
        };
        let err = lora_for_web_write(Some(unset_radio.clone()), &web_dto(0)).unwrap_err();
        assert!(err.contains("choose your region"));
        // Choosing one works.
        assert_eq!(
            lora_for_web_write(Some(unset_radio), &web_dto(1))
                .unwrap()
                .region,
            1
        );
    }

    #[test]
    fn web_write_refuses_unknown_region_unless_it_is_the_radios_own() {
        assert!(lora_for_web_write(Some(custom_device_lora()), &web_dto(99)).is_err());
        let newer_radio = proto::LoRaConfig {
            region: 99,
            ..custom_device_lora()
        };
        assert_eq!(
            lora_for_web_write(Some(newer_radio), &web_dto(99))
                .unwrap()
                .region,
            99
        );
    }

    #[test]
    fn web_write_never_sends_region_zero() {
        let written = lora_for_web_write(Some(custom_device_lora()), &web_dto(0)).unwrap();
        assert_eq!(
            written.region, 3,
            "UNSET from the form keeps the radio's region"
        );
        let written = lora_for_web_write(Some(custom_device_lora()), &web_dto(26)).unwrap();
        assert_eq!(written.region, 26);
    }

    #[test]
    fn web_write_refuses_custom_mode_without_modem_values() {
        let dto = bbs_plugin_api::MeshtasticLoRaConfig {
            use_preset: false,
            ..web_dto(1)
        };
        assert!(lora_for_web_write(Some(custom_device_lora()), &dto).is_err());
    }

    #[test]
    fn unset_and_deprecated_regions_get_their_own_warnings() {
        let current = custom_device_lora();
        let with = |r: &str| MeshtasticRadioConfig {
            region: Some(r.into()),
            ..MeshtasticRadioConfig::default()
        };
        let unset = config_warnings(&current, &with("UNSET"));
        assert!(unset[0].contains("never writes"));
        let ua = config_warnings(&current, &with("UA_868"));
        assert!(ua[0].contains("deprecated"));
        assert_eq!(merge_radio_config(&current, &with("UA_868")).region, 15);
        let lower = config_warnings(&current, &with("us"));
        assert!(lower[0].contains("upper-case"));
    }

    #[test]
    fn custom_write_without_modem_values_is_refused() {
        let zeros = proto::LoRaConfig {
            use_preset: false,
            bandwidth: 0,
            spread_factor: 0,
            coding_rate: 0,
            ..custom_device_lora()
        };
        assert!(invalid_custom_lora(&zeros).is_some());
        assert!(invalid_custom_lora(&custom_device_lora()).is_none());
        let preset = proto::LoRaConfig {
            use_preset: true,
            ..zeros
        };
        assert!(
            invalid_custom_lora(&preset).is_none(),
            "presets need no BW/SF/CR"
        );
    }

    // ── wat8.6: the CLI decides before asking the radio for a session key ───

    #[test]
    fn cli_plan_refuses_without_a_synced_lora_config() {
        let err = plan_radio_apply(None, &MeshtasticRadioConfig::default()).unwrap_err();
        assert!(err.contains("did not report its LoRa config"));
    }

    #[test]
    fn cli_plan_is_a_no_op_when_the_radio_already_matches() {
        let plan = plan_radio_apply(
            Some(&custom_device_lora()),
            &MeshtasticRadioConfig::default(),
        )
        .unwrap();
        assert!(plan.change.is_none());
        assert!(plan.warnings.is_empty());
    }

    #[test]
    fn cli_plan_reports_the_change_and_warnings() {
        let radio = MeshtasticRadioConfig {
            modem_preset: Some("LONG_FAST".into()),
            ..MeshtasticRadioConfig::default()
        };
        let plan = plan_radio_apply(Some(&custom_device_lora()), &radio).unwrap();
        let (current, desired) = plan.change.expect("switching to a preset is a change");
        assert!(!current.use_preset);
        assert!(desired.use_preset);
        assert_eq!(plan.warnings.len(), 1, "the custom-to-preset warning");
    }

    #[test]
    fn transport_lookups_use_the_shared_tables() {
        for c in bbs_plugin_api::meshtastic::REGIONS {
            assert_eq!(region_code(c.name), Some(c.value));
            assert_eq!(region_int_to_str(c.value), Some(c.name));
        }
        for c in bbs_plugin_api::meshtastic::MODEM_PRESETS {
            assert_eq!(preset_code(c.name), Some(c.value));
        }
        assert_eq!(region_code("UNSET"), None);
        assert_eq!(region_int_to_str(0), None);
        assert_eq!(preset_code("MAX_RANGE"), None);
    }

    // ── wat8.5: an unknown preset must never become LONG_FAST ───────────────

    #[test]
    fn merge_ignores_an_unknown_preset_and_warns() {
        let current = custom_device_lora();
        let radio = MeshtasticRadioConfig {
            modem_preset: Some("MAX_RANGE".into()),
            ..MeshtasticRadioConfig::default()
        };
        assert_eq!(
            merge_radio_config(&current, &radio),
            current,
            "custom settings stay, nothing is forced"
        );
        let warnings = config_warnings(&current, &radio);
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].contains("not a Meshtastic preset"));
    }

    #[test]
    fn newer_presets_apply_and_deprecated_ones_warn() {
        let on_preset = proto::LoRaConfig {
            use_preset: true,
            ..custom_device_lora()
        };
        let with = |p: &str| MeshtasticRadioConfig {
            modem_preset: Some(p.into()),
            ..MeshtasticRadioConfig::default()
        };
        assert_eq!(
            merge_radio_config(&on_preset, &with("MEDIUM_TURBO")).modem_preset,
            16
        );
        assert!(config_warnings(&on_preset, &with("MEDIUM_TURBO")).is_empty());
        let warnings = config_warnings(&on_preset, &with("LONG_SLOW"));
        assert!(warnings.iter().any(|w| w.contains("deprecated")));
    }

    /// wat8.8: the event loop's handling of SetAutoApplyRadio — applied and
    /// answered without touching the radio; anything else passes through.
    #[test]
    fn auto_apply_requests_are_taken_and_others_pass_through() {
        let mut cfg = AutoApplyConfig {
            radio: Some(MeshtasticRadioConfig {
                modem_preset: Some("LONG_FAST".into()),
                ..MeshtasticRadioConfig::default()
            }),
            short_name: None,
            long_name: None,
        };
        let (tx, mut rx) = tokio::sync::oneshot::channel();
        let req = MeshtasticAdminRequest::SetAutoApplyRadio {
            radio: update(Some("EU_868"), None),
            reply: tx,
        };
        assert!(take_auto_apply_request(&mut cfg, req).is_none());
        assert_eq!(rx.try_recv().unwrap(), Ok(()));
        let radio = cfg.radio.as_ref().unwrap();
        assert_eq!(radio.modem_preset, None);
        assert_eq!(radio.region.as_deref(), Some("EU_868"));

        let (tx, _rx) = tokio::sync::oneshot::channel();
        let other = MeshtasticAdminRequest::GetLoRaConfig { reply: tx };
        assert!(matches!(
            take_auto_apply_request(&mut cfg, other),
            Some(MeshtasticAdminRequest::GetLoRaConfig { .. })
        ));
    }
}
