//! Admin-layer data transfer types.
//!
//! These are flat DTOs returned by the admin methods on [`Host`](crate::Host)
//! and serialised by the web admin plugin. Keeping them here (rather than in
//! `bbs-core`) lets any plugin call admin methods via `Arc<dyn Host>` without
//! taking a dependency on `bbs-core`'s internal types.

use serde::{Deserialize, Serialize};

/// One point in a transport's delivery history: cumulative counters stamped with
/// a wall-clock time. Persisted by the host and consumed to draw reliability
/// trends. Field names match the mesh transport's in-memory sample so the same
/// shape serves the `/history` endpoint whether read from memory or the DB.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeliverySampleRecord {
    /// Unix timestamp (seconds) the sample was taken.
    pub ts: u64,
    /// Cumulative frames sent at this point (first sends + retransmissions).
    pub sends_total: u64,
    /// Cumulative retransmissions. `sends_total − retransmits` gives first sends,
    /// the per-reply confirm-rate denominator a trend consumer should use.
    pub retransmits: u64,
    /// Cumulative device-accepted sends.
    pub accepted: u64,
    /// Cumulative no-route failures.
    pub failed_no_route: u64,
    /// Cumulative end-to-end confirmations.
    pub confirmed: u64,
    /// Cumulative latency sample count (for deriving interval average latency).
    pub latency_count: u64,
    /// Cumulative latency sum in milliseconds.
    pub latency_sum_ms: u64,
}

/// A live BBS session as seen by the admin.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AdminSessionInfo {
    /// The session's numeric ID.
    pub session_id: u64,
    /// The transport that created this session (e.g. `"mesh"`, `"cli"`).
    pub transport: String,
    /// The BBS username bound to this session, or `None` for pre-auth.
    pub username: Option<String>,
    /// The caller's current permission level as the raw `u8` discriminant.
    pub permission_level: u8,
}

/// A BBS user account as seen by the admin.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AdminUserInfo {
    /// Stable row ID.
    pub id: i64,
    /// Login username.
    pub username: String,
    /// Optional display name.
    pub display_name: Option<String>,
    /// Lifecycle status: `"active"`, `"banned"`, or `"deleted"`.
    pub status: String,
    /// Permission level as `u8` discriminant (0/10/50/100).
    pub permission_level: u8,
    /// RFC 3339 creation timestamp.
    pub created_at: String,
    /// RFC 3339 last login timestamp, or `None` if never logged in.
    pub last_login_at: Option<String>,
    /// RFC 3339 timestamp a time-limited suspension ("timeout") lifts, or
    /// `None` for an active account or a permanent ban. Only meaningful
    /// when `status == "banned"` (supply-drop-bbs-ax3 / #280).
    pub suspended_until: Option<String>,
}

/// A BBS room with message count, as seen by the admin.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AdminRoomSummary {
    /// Stable row ID.
    pub id: i64,
    /// Short room name.
    pub name: String,
    /// Optional description.
    pub description: Option<String>,
    /// Whether the room is read-only for non-sysops.
    pub read_only: bool,
    /// Minimum permission level to access this room (`u8` discriminant).
    pub min_permission_level: u8,
    /// Total number of messages posted to this room.
    pub message_count: i64,
    /// RFC 3339 creation timestamp.
    pub created_at: String,
    /// Whether this room can be deleted. False for the five built-in system
    /// rooms (Lobby, Mail, Aides, Sysop, System).
    pub deletable: bool,
    /// Whether name, min_permission_level, and read_only are locked and cannot
    /// be changed. True for Mail (2), Aides (3), and Sysop (4).
    pub locked: bool,
    /// How `N` (read new) orders this room's unread messages:
    /// `"oldest_first"` (default) or `"newest_first"`. The Mail room ignores it.
    #[serde(default = "default_read_order")]
    pub read_order: String,
}

fn default_read_order() -> String {
    "oldest_first".to_owned()
}

/// A message as seen by the admin.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AdminMessageRecord {
    /// Stable message ID.
    pub id: i64,
    /// Username of the sender.
    pub sender: String,
    /// DM recipient username, or `None` for room posts.
    pub recipient: Option<String>,
    /// Message content (may be truncated in list views).
    pub content: String,
    /// RFC 3339 post timestamp.
    pub timestamp: String,
}

/// Aggregate BBS statistics.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AdminStats {
    /// Users with `status = Active` and `permission_level > 0`.
    pub active_users: i64,
    /// Users with `status = Active` and `permission_level = 0` (pending validation).
    pub pending_users: i64,
    /// Users with `status = Banned`.
    pub banned_users: i64,
    /// Total message rows (room + DM combined).
    pub total_messages: i64,
    /// Total room rows.
    pub total_rooms: i64,
    /// Count of currently live BBS sessions.
    pub active_sessions: usize,
    /// Total mesh advert-bus records ever seen, protected or not — "Discovered
    /// Contacts" in the web UI. `0` when no mesh transport is running.
    pub discovered_contacts: usize,
    /// Currently-protected advert-bus records — "Contacts" in the web UI.
    /// `0` when no mesh transport is running.
    pub protected_contacts: usize,
}

/// One entry in the top-senders report.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AdminTopSender {
    /// BBS username of the sender.
    pub username: String,
    /// Total messages sent by this user.
    pub message_count: i64,
}

/// One entry in the top-rooms report.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AdminTopRoom {
    /// Stable room row ID.
    pub room_id: i64,
    /// Room name.
    pub room_name: String,
    /// Total messages posted to this room.
    pub message_count: i64,
}

/// Message count for a single calendar day (YYYY-MM-DD).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AdminDailyVolume {
    /// Calendar day in `YYYY-MM-DD` format.
    pub day: String,
    /// Number of messages posted on this day.
    pub count: i64,
}

/// A room that has had no messages recently (or ever).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AdminStaleRoom {
    /// Stable room row ID.
    pub room_id: i64,
    /// Room name.
    pub room_name: String,
    /// RFC 3339 timestamp of the last message, or `None` if the room is empty.
    pub last_message_at: Option<String>,
}

/// Message count for a single hour of the day (0–23, UTC).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AdminHourlyActivity {
    /// Hour of day in UTC (0–23).
    pub hour: u8,
    /// Total messages sent during this hour, across all time.
    pub count: i64,
}

/// New user registrations for a single calendar week.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AdminWeeklySignups {
    /// Week identifier in `"YYYY-Www"` format (`strftime('%Y-W%W')`).
    pub week: String,
    /// Number of new user accounts created during this week.
    pub count: i64,
}

/// Bundled analytics returned by [`crate::host::Host::admin_reports`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AdminReports {
    /// Top 10 users by total message count.
    pub top_senders: Vec<AdminTopSender>,
    /// Top 10 rooms by total message count.
    pub top_rooms: Vec<AdminTopRoom>,
    /// Daily message counts for the last 30 days (ascending).
    pub daily_volume: Vec<AdminDailyVolume>,
    /// Rooms with no messages in the last 30 days (or ever), oldest-first.
    pub stale_rooms: Vec<AdminStaleRoom>,
    /// Message count per hour of day (0–23 UTC), all-time.
    pub hourly_activity: Vec<AdminHourlyActivity>,
    /// New user registrations per week for the last 8 weeks (ascending).
    pub new_users_by_week: Vec<AdminWeeklySignups>,
    /// Messages posted in the last 24 hours.
    pub msgs_last_24h: i64,
    /// Messages posted in the last 7 days.
    pub msgs_last_7d: i64,
    /// Messages posted in the last 30 days.
    pub msgs_last_30d: i64,
}

/// A database backup file record.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AdminBackupRecord {
    /// File name only (not a full path).
    pub filename: String,
    /// File size in bytes.
    pub size_bytes: u64,
    /// RFC 3339 file modification timestamp.
    pub created_at: String,
    /// Config file saved alongside this database backup, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config_filename: Option<String>,
    /// Size of the config file in bytes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config_size_bytes: Option<u64>,
}

/// An archived month of the audit log: a zip holding the entries as text.
///
/// Archives are never removed automatically — the audit log is a record of
/// every privileged action, so deleting one is a sysop's decision.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AdminAuditArchive {
    /// File name only (not a full path), e.g. `audit-2026-09.zip`.
    pub filename: String,
    /// File size in bytes.
    pub size_bytes: u64,
    /// RFC 3339 file modification timestamp.
    pub created_at: String,
    /// How many audit entries the archive holds, when it could be read from
    /// the archive itself. `None` if the count isn't available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub entry_count: Option<u64>,
}

/// The current access policy for the BBS.
///
/// Returned by [`crate::host::Host::admin_get_access_policy`] and consumed by
/// the web admin UI and in-BBS `OPENACCESS` / `CLOSEACCESS` / `GUESTROOM`
/// commands.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AdminAccessPolicy {
    /// When `false`, accounts are treated as `User` immediately after
    /// registration — no sysop verification is required.
    pub require_verify: bool,
    /// Name of the guest room, or `None` when the feature is disabled.
    pub guest_room: Option<String>,
    /// Database row ID of the guest room, or `None` when not configured.
    pub guest_room_id: Option<i64>,
}

/// Radio parameters applied to a MeshCore companion device.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MeshRadioParams {
    /// Centre frequency in Hz (e.g. 910_525_000 for 910.525 MHz).
    pub frequency_hz: u32,
    /// Channel bandwidth in Hz (e.g. 62_500 for 62.5 kHz).
    pub bandwidth_hz: u32,
    /// LoRa spreading factor (7–12).
    pub spreading_factor: u8,
    /// Coding rate denominator (5–8, meaning 4/5 through 4/8).
    pub coding_rate: u8,
    /// Transmit power in dBm.
    pub tx_power_dbm: i8,
}

/// Meshtastic LoRa radio configuration.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MeshtasticLoRaConfig {
    /// Whether to use a built-in modem preset instead of custom parameters.
    pub use_preset: bool,
    /// Meshtastic modem preset enum value (used when `use_preset` is true).
    pub modem_preset: i32,
    /// Channel bandwidth (device-specific units).
    pub bandwidth: u32,
    /// LoRa spreading factor (7–12).
    pub spread_factor: u32,
    /// Coding rate denominator (5–8).
    pub coding_rate: u32,
    /// Frequency offset in MHz.
    pub frequency_offset: f32,
    /// Meshtastic region enum value.
    pub region: i32,
    /// Maximum number of hops for mesh routing.
    pub hop_limit: u32,
    /// Whether the transmitter is enabled.
    pub tx_enabled: bool,
    /// Transmit power in dBm.
    pub tx_power: i32,
    /// LoRa channel number (0 = use frequency directly).
    pub channel_num: u32,
    /// Override frequency in MHz (0 = use region default).
    pub override_frequency: f32,
    /// SX126x RX boosted gain — improves receive sensitivity.
    #[serde(default)]
    pub sx126x_rx_boosted_gain: bool,
    /// Ignore packets that arrived over MQTT.
    #[serde(default)]
    pub ignore_mqtt: bool,
}

/// Meshtastic node owner / identity info.
///
/// Returned by [`crate::host::Host::admin_get_meshtastic_owner`].
/// The public key is hex-encoded (64 lower-case hex chars for 32 bytes).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MeshtasticOwnerInfo {
    /// Unique node ID string, e.g. `"!aabbccdd"`.
    pub id: String,
    /// Full display name.
    pub long_name: String,
    /// Short display name (≤ 4 chars on hardware).
    pub short_name: String,
    /// Curve25519 public key, hex-encoded (64 chars = 32 bytes).
    pub public_key_hex: String,
}

/// Meshtastic security / PKC configuration.
///
/// Returned by [`crate::host::Host::admin_get_meshtastic_security`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MeshtasticSecurityInfo {
    /// Node's Curve25519 public key, hex-encoded (64 chars).
    pub public_key_hex: String,
    /// Whether the legacy insecure admin channel is enabled.
    pub admin_channel_enabled: bool,
}

/// The Meshtastic transport's running copy of `[plugins.meshtastic.radio]`,
/// which it applies to the radio each time it connects.
///
/// The web admin sends this after it saves the section to `config.toml`, so
/// the running BBS applies exactly what was saved without a restart.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MeshtasticAutoApplyRadio {
    /// Region name (see [`crate::meshtastic::REGIONS`]), or `None` to leave
    /// the radio's region alone.
    pub region: Option<String>,
    /// Modem preset name (see [`crate::meshtastic::MODEM_PRESETS`]) to put
    /// the radio in preset mode with, or `None` to leave its modem settings
    /// (preset or custom) alone.
    pub modem_preset: Option<String>,
    /// Hop limit for packets this node originates.
    pub hops: u32,
    /// Whether the transmitter is enabled.
    pub tx_enabled: bool,
    /// SX126x RX boosted gain.
    pub rx_boosted_gain: bool,
    /// Ignore packets that arrived over MQTT.
    pub ignore_mqtt: bool,
}

/// A combined snapshot of the connected Meshtastic device's settings, served
/// from the config captured during the last connect-time sync (no live admin
/// round-trip). Any field is `None` if the device hasn't reported it yet.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct MeshtasticDeviceSnapshot {
    /// LoRa radio configuration.
    pub lora: Option<MeshtasticLoRaConfig>,
    /// Node owner / identity info.
    pub owner: Option<MeshtasticOwnerInfo>,
    /// Security / PKC configuration.
    pub security: Option<MeshtasticSecurityInfo>,
}

/// One entry in the durable audit log.
///
/// Written whenever a privileged action is performed: ban, unban, validate,
/// delete message, create/delete room, or change a user's permission level.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AdminAuditEntry {
    /// Stable auto-increment row ID.
    pub id: i64,
    /// Who performed the action.
    ///
    /// - BBS username for actions taken via a mesh/CLI session.
    /// - `"web:<username>"` for actions taken through the admin web UI.
    /// - `"system"` for host-initiated events.
    pub actor: String,
    /// Short action label.
    ///
    /// One of: `ban`, `unban`, `validate`, `delete_message`,
    /// `create_room`, `delete_room`, `set_permission`.
    pub action: String,
    /// What was acted on: a username, `"#<id>"` for a message, or a room
    /// name. `None` when the action has no single target.
    pub target: Option<String>,
    /// Optional free-form context (e.g. `"level 10 -> 100"`).
    pub detail: Option<String>,
    /// ISO-8601 UTC timestamp when the action was recorded.
    pub created_at: String,
}
