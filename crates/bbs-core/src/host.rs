//! Concrete [`Host`] implementation backed by the bbs-core [`Database`].
//!
//! ## Session lifecycle
//!
//! Sessions are held in memory (not persisted across restarts). The session map
//! uses `RwLock<HashMap<SessionId, SessionRecord>>` so concurrent reads from
//! multiple transports don't contend. Write lock taken only on mutations.
//!
//! ## Auth workflow
//!
//! Registration and login are multi-step workflows tracked per-session in the
//! `Workflow` enum. The mesh transport's `awaiting_reply` flag follows naturally
//! from `Response::Prompt` returns.
//!
//! ## Room system
//!
//! After login, each session is placed in the Lobby (room ID 1). Room navigation
//! (C, G, M, K) and message operations (N, E, D, F, R, S) are gated on auth.
//! Per-user read state is persisted in `user_room_state` via `MessageStore`.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Instant;

use async_trait::async_trait;
use bbs_plugin_api::advert::AdvertBus;
use bbs_plugin_api::host::Host;
use bbs_plugin_api::{
    AdminAccessPolicy, AdminAuditArchive, AdminBackupRecord, AdminMessageRecord, AdminRoomSummary,
    AdminSessionInfo, AdminStats, AdminUserInfo, Command, DomainEvent, HostError, MessageRecipient,
    PermissionCtx, PermissionLevel, Response, Secret, SessionId, Username,
};
use tokio::sync::{broadcast, RwLock};
use tracing::{debug, info, warn};

use crate::db::{Database, MessageStore, RoomStore, UserStore};
use crate::ids::{MessageId, RoomId, UserId};
use crate::message::Message;
use crate::timestamp::Timestamp;
use crate::user::UserStatus;

// ── System room constants ─────────────────────────────────────────────────────

const LOBBY_ROOM_ID: RoomId = RoomId::new(1);
const MAIL_ROOM_ID: RoomId = RoomId::new(2);

/// Messages shown per page for mesh radio (keep short for LoRa).
const MESH_PAGE: u32 = 5;

/// How many of the newest raw messages a newest-first `N` looks at (#420).
const NEWEST_FIRST_WINDOW: u32 = 200;

/// Most consecutive blocked messages one `F` or `R` step will skip over.
const MAX_BLOCKED_SKIP: usize = 200;

/// What one `F` or `R` step found (see `neighbour_step`).
enum ReadStep {
    /// The next message the reader has not blocked.
    Found(Message),
    /// Nothing more in that direction; `last_skipped` is the last blocked
    /// message stepped over on the way, if any.
    End { last_skipped: Option<MessageId> },
    /// A run of blocked messages longer than one step skips; the reader is now
    /// at this id and the next keypress carries on.
    Skipped(MessageId),
}

// ── Workflow state ────────────────────────────────────────────────────────────

#[derive(Clone, Debug, Default)]
enum Workflow {
    #[default]
    None,
    Register {
        username: Username,
        stage: RegisterStage,
    },
    Login {
        username: Username,
        attempts: u32,
    },
    /// Composing a message (E command).
    Compose {
        room_id: RoomId,
        stage: ComposeStage,
    },
    /// Editing the user's own display name (PROFILE command).
    EditProfile,
    /// Changing the user's password (PASSWD command).
    ChangePassword {
        stage: ChangePwdStage,
    },
    /// Forcing a new password at login after a sysop `.PW` reset to a temporary
    /// password. The login is held until the user chooses a new password. (#134)
    ForceChangePassword {
        username: Username,
        user_id: UserId,
        stage: ForcePwdStage,
    },
    /// Browsing messages one-at-a-time with F/R navigation.
    /// E replies to the current message; any other input exits.
    Reading,
    /// Choosing a room from the numbered list produced by K.
    /// Stores the ordered room IDs so the user can type a number to jump in
    /// (any id K has ever shown this session remains selectable, regardless
    /// of which page is currently displayed). `next_page_start` is the index
    /// into the (unpaginated) numbered-line list where the next page should
    /// begin if the user presses K again — `None` once the last page has
    /// been shown (issue #193: a long room list would silently truncate
    /// mid-mesh-frame past ~12 rooms; K now pages instead).
    Rooms {
        room_ids: Vec<RoomId>,
        next_page_start: Option<usize>,
    },
    /// Stepping through unvalidated accounts one-at-a-time (LP queue).
    /// `pending` is the list of usernames still to review; `index` is the
    /// next one to show. Aide+ only.
    ReviewPending {
        pending: Vec<Username>,
        index: usize,
    },
}

#[derive(Clone, Debug)]
enum ChangePwdStage {
    /// Waiting for the user to enter their current password.
    VerifyOld { attempts: u32 },
    /// Current password verified; waiting for the new password.
    EnterNew,
    /// New password entered; waiting for confirmation.
    ConfirmNew { new_password: String },
}

#[derive(Clone, Debug)]
enum ForcePwdStage {
    /// Waiting for the new password.
    EnterNew,
    /// New password entered; waiting for confirmation.
    ConfirmNew { new_password: String },
}

#[derive(Clone, Debug)]
enum RegisterStage {
    /// Waiting for the password. (The display name is no longer collected during
    /// registration — it defaults to the username and is set later via PROFILE.
    /// Dropping the prompt removes a lossy round-trip on mesh and the failure
    /// mode where a re-sent `REGISTER <x>` was captured as the display name.)
    Password,
    /// Password entered; waiting for confirmation.
    Confirm { password: String },
}

/// A REGISTER/LOGIN command recognised inside an active pre-auth workflow, so
/// it can restart that flow instead of being captured as a field value.
#[derive(Debug, PartialEq, Eq)]
enum AuthEscape {
    Register {
        username: String,
        /// One-shot password if the user typed `REGISTER <user> <password>`.
        password: Option<String>,
    },
    Login {
        username: Username,
        password: Option<String>,
    },
}

/// Split a workflow reply (reading mode, or the register/login escape) into an
/// upper-cased keyword and its argument.
///
/// One `trim()` plus one Unicode-whitespace split, matching the command
/// parser, so NBSP and tab separators work. Only the keyword is ASCII
/// upper-cased; the remainder is trimmed and keeps its case. There is no byte
/// slicing, so multi-byte input cannot panic.
fn split_reply_keyword(reply: &str) -> (String, &str) {
    let trimmed = reply.trim();
    match trimmed.split_once(char::is_whitespace) {
        Some((keyword, rest)) => (keyword.to_ascii_uppercase(), rest.trim()),
        None => (trimmed.to_ascii_uppercase(), ""),
    }
}

/// Detect a REGISTER/LOGIN command in raw workflow-reply text.
///
/// Only these two commands escape an active register/login workflow: a lost
/// prompt on a lossy mesh link leads users to retype the command, and capturing
/// that as a password (or, previously, a display name) silently corrupts the
/// account. Other words are intentionally NOT treated as commands here, because
/// they may be a legitimate password. A keyword with no argument is left to the
/// workflow (e.g. a bare "register" is too short to be a password and simply
/// re-prompts). A trailing word after the username is taken as a one-shot
/// password. Matching is case-insensitive.
fn auth_escape(reply: &str) -> Option<AuthEscape> {
    let (word, rest) = split_reply_keyword(reply);
    if rest.is_empty() {
        return None;
    }
    // Split the remainder into the username and an optional one-shot password.
    let (name, password) = match rest.split_once(char::is_whitespace) {
        Some((n, p)) => {
            let p = p.trim();
            (n, (!p.is_empty()).then(|| p.to_owned()))
        }
        None => (rest, None),
    };
    match word.as_str() {
        "REGISTER" => Some(AuthEscape::Register {
            username: name.to_owned(),
            password,
        }),
        "LOGIN" => Username::new(name).ok().map(|u| AuthEscape::Login {
            username: u,
            password,
        }),
        _ => None,
    }
}

/// Outcome of [`BbsHost::resolve_suspension`] — see its doc comment.
enum LoginSuspensionCheck {
    /// A timeout that just auto-lifted. `User` reflects the now-reactivated
    /// status.
    Allowed(crate::user::User),
    /// Still within an active timeout.
    Suspended { days_remaining: i64 },
    /// `status == Banned` with no `suspended_until` — a permanent ban, not
    /// a timeout. Callers should reject with the same generic message a
    /// permanent ban already got before this feature existed.
    PermanentlyBanned,
}

/// The tail of every forced-logout message.
const LOGGED_OUT: &str = "You have been logged out.";

/// An account that may not hold a session: the reason recorded on the
/// [`DomainEvent::SessionEnded`] and the text shown to the user.
struct Barred {
    reason: &'static str,
    text: String,
}

impl Barred {
    fn gone() -> Self {
        Barred {
            reason: "user deleted",
            text: format!("Your account no longer exists. {LOGGED_OUT}"),
        }
    }
}

/// Whole days left in a suspension ending at `until`, as seen at `now`, rounded
/// up so a suspension ending in a few hours still reads as "1 more day": "0 more
/// days" would be a confusing thing to tell someone who is still, in fact,
/// blocked. `until` must be after `now`; the result is never below 1.
fn suspension_days_remaining(until: Timestamp, now: Timestamp) -> i64 {
    let remaining_secs = (until.as_offset_datetime() - now.as_offset_datetime()).whole_seconds();
    // Manual ceiling division: `i64::div_ceil` isn't stable on this toolchain (1.96).
    ((remaining_secs + 86_400 - 1) / 86_400).max(1)
}

#[allow(clippy::enum_variant_names)]
#[derive(Clone, Debug)]
enum ComposeStage {
    /// Mail room only: waiting for the recipient username.
    AwaitingRecipient,
    /// Waiting for the message body.
    AwaitingBody { recipient: Option<Username> },
    /// Body is staged; waiting for a lone "." to confirm the send.
    ///
    /// Used by the inline `E <text>` path. The separate confirmation
    /// step makes sends idempotent on lossy links: if "Message posted."
    /// is not received, the user sends "." again and gets the same
    /// confirmation without a duplicate post.
    AwaitingConfirmation {
        recipient: Option<Username>,
        body: String,
    },
}

// ── Session record ────────────────────────────────────────────────────────────

struct SessionRecord {
    #[allow(dead_code)]
    transport: String,
    username: Option<Username>,
    user_id: Option<UserId>,
    level: PermissionLevel,
    workflow: Workflow,
    /// Current room. Starts at Lobby on login; updated by C/G/M.
    current_room: RoomId,
    /// Position within the current room for one-at-a-time F/R navigation.
    /// `None` means "not yet started"; F starts at the first message, R at the last.
    /// Reset to `None` when the room changes.
    current_message_id: Option<MessageId>,
    /// The outcome shown for the most recent post or cancelled draft, kept
    /// until the next command. Lets a re-sent bare `.` (e.g. when the reply was
    /// lost on a lossy radio link) re-emit the *same* confirmation idempotently
    /// instead of returning "Unknown command.", and, on a radio, a re-sent bare
    /// `C` repeat the cancel. See issues #107, #121 and #312.
    last_post_confirmation: Option<String>,
}

// ── Access policy ─────────────────────────────────────────────────────────────

/// Runtime access policy — controls verification and guest-room behaviour.
///
/// Constructed from config on startup and held inside a `RwLock` so
/// in-BBS sysop commands (`OPENACCESS`, `CLOSEACCESS`, `GUESTROOM`) can
/// update it without a restart.
#[derive(Debug, Clone)]
pub struct AccessPolicy {
    /// When `false`, Unvalidated users are treated as `User` immediately after
    /// registration — no aide/sysop verification step is required.
    pub require_verify: bool,
    /// Name of the room that unverified users are allowed into.
    /// `None` keeps the strict "no access until verified" behaviour.
    pub guest_room_name: Option<String>,
}

impl Default for AccessPolicy {
    fn default() -> Self {
        Self {
            require_verify: true,
            guest_room_name: None,
        }
    }
}

// ── BbsHost ───────────────────────────────────────────────────────────────────

/// [`BbsHost::location_state`]'s payload: GPS location and whether it should
/// be broadcast in mesh self-adverts, combined behind one lock so
/// [`Host::advert_location_state`] can hand callers a genuinely atomic
/// snapshot of both instead of two independent reads that a concurrent
/// writer could interleave between — see that method's doc comment (and
/// supply-drop-bbs / #226) for the advert-corruption bug this closes.
///
/// This closes the *reader* side: a caller taking one
/// `advert_location_state()` snapshot always sees both fields as of the
/// same instant. The *writer* side (`set_node_location` /
/// `set_share_location_in_advert`, called independently by the web admin's
/// `PATCH /api/config` handler when a request changes both) is not
/// atomic with respect to each other — a reader's snapshot can still land
/// between those two writes. That's a real, narrower residual gap
/// (tracked separately), not the #226 bug: every value such a snapshot
/// can observe is a value the struct genuinely held at some instant, never
/// a combination from two arbitrarily-separated points in time the way the
/// original two-separate-trait-method-calls pattern allowed.
///
/// One consequence of combining these into one lock: a panic while holding
/// it (none currently exists — no fallible code runs under this lock)
/// would now poison access to both fields together, where it previously
/// would have poisoned only `location` (the old `share_location_in_advert`
/// was a plain `AtomicBool`, which cannot be poisoned at all).
// No #[derive(Default)]: the trait-documented default for share_in_advert
// is `true` (existing `[location]` configs keep behaving as documented),
// but a derived Default would silently give `false` — a real trap for a
// future construction site (e.g. `..Default::default()` in a test) even
// though nothing uses it today (the only constructor, BbsHost::with_config,
// always sets both fields explicitly). Add an explicit `impl Default` if a
// real need for one shows up, so the `true` default is a deliberate choice
// visible in a diff, not a side effect of `#[derive]`.
#[derive(Clone, Copy)]
struct LocationState {
    /// Optional GPS coordinates from `[location]` config section.
    location: Option<(f64, f64)>,
    /// Whether `location` (if set) should be broadcast in mesh self-adverts
    /// — `[location].share_in_advert`. Independent of `location` itself:
    /// an operator may want the BBS to know its own coordinates without
    /// publishing them mesh-wide.
    share_in_advert: bool,
}

/// Concrete [`Host`] implementation backed by the bbs-core [`Database`].
pub struct BbsHost {
    db: Database,
    events_tx: broadcast::Sender<DomainEvent>,
    sessions: RwLock<HashMap<SessionId, SessionRecord>>,
    next_id: AtomicU64,
    advert_bus: Arc<AdvertBus>,
    /// Per-username login failure counts (failures, last_attempt).
    /// Shared across all sessions so parallel sessions can't bypass rate limiting.
    login_failures: tokio::sync::Mutex<HashMap<String, (u32, Instant)>>,
    /// GPS location + advert-sharing preference, wrapped in one `RwLock` so
    /// the web admin can update either without a restart AND a reader can
    /// snapshot both together atomically. See [`LocationState`].
    location_state: std::sync::RwLock<LocationState>,
    /// MeshCore advert node name (the BBS name), pre-truncated to an
    /// advert-safe length. Set at startup from `bbs.name`; read by the mesh
    /// transport on connect to push `SetAdvertName` to the radio so the node
    /// advertises with a human name rather than its key-derived fallback.
    node_name: std::sync::RwLock<Option<String>>,
    /// Access policy — controls verification and guest-room behaviour.
    /// Wrapped in a `RwLock` so in-BBS sysop commands can update it live.
    access_policy: RwLock<AccessPolicy>,
    /// Resolved guest room ID — populated by [`Self::ensure_guest_room`].
    /// `None` when the guest room feature is disabled or not yet initialised.
    guest_room_id: std::sync::RwLock<Option<RoomId>>,
    /// Absolute path to `config.toml`, used by in-BBS commands that persist
    /// policy changes to disk.  `None` in tests and minimal CLI runs.
    config_path: Option<PathBuf>,
    /// Current node public key hex — set by the mesh transport on AppStart.
    node_pubkey: std::sync::RwLock<Option<String>>,
    /// Sending half of the mesh key-ops admin channel.
    /// None when the mesh transport has not registered itself.
    mesh_key_tx:
        std::sync::RwLock<Option<tokio::sync::mpsc::Sender<bbs_plugin_api::MeshKeyRequest>>>,
    /// Sending half of the Meshtastic admin channel.
    /// None when the Meshtastic transport has not registered itself.
    meshtastic_admin_tx: std::sync::RwLock<
        Option<tokio::sync::mpsc::Sender<bbs_plugin_api::MeshtasticAdminRequest>>,
    >,
}

impl BbsHost {
    /// Create a new [`BbsHost`] backed by the given database.
    pub fn new(db: Database) -> Self {
        Self::with_location(db, None)
    }

    /// Create a [`BbsHost`] with an optional GPS location.
    ///
    /// Advert sharing defaults to `true` (matching `[location].share_in_advert`'s
    /// default) — use [`with_config`](Self::with_config) to override it.
    pub fn with_location(db: Database, location: Option<(f64, f64)>) -> Self {
        Self::with_config(db, location, true, AccessPolicy::default(), None)
    }

    /// Create a [`BbsHost`] with a full configuration.
    ///
    /// `config_path` should be the canonicalized path to `config.toml` so
    /// in-BBS sysop commands can persist policy changes to disk.
    pub fn with_config(
        db: Database,
        location: Option<(f64, f64)>,
        share_location_in_advert: bool,
        policy: AccessPolicy,
        config_path: Option<PathBuf>,
    ) -> Self {
        let (events_tx, _) = broadcast::channel(256);
        Self {
            db,
            events_tx,
            sessions: RwLock::new(HashMap::new()),
            next_id: AtomicU64::new(1),
            advert_bus: Arc::new(AdvertBus::new()),
            login_failures: tokio::sync::Mutex::new(HashMap::new()),
            location_state: std::sync::RwLock::new(LocationState {
                location,
                share_in_advert: share_location_in_advert,
            }),
            node_name: std::sync::RwLock::new(None),
            access_policy: RwLock::new(policy),
            guest_room_id: std::sync::RwLock::new(None),
            config_path,
            node_pubkey: std::sync::RwLock::new(None),
            mesh_key_tx: std::sync::RwLock::new(None),
            meshtastic_admin_tx: std::sync::RwLock::new(None),
        }
    }

    /// Set the MeshCore advert node name (the BBS name).
    ///
    /// Called once at startup from `bbs.name`. The caller is responsible for
    /// truncating to an advert-safe length (see
    /// [`bbs_core::mesh_name::truncate_mesh_node_name`](crate::mesh_name::truncate_mesh_node_name)).
    pub fn set_node_name(&self, name: Option<String>) {
        *self.node_name.write().unwrap() = name;
    }

    /// Ensure the guest room exists in the database (creating it if needed)
    /// and cache its ID.
    ///
    /// Must be called **before** wrapping `self` in an `Arc` (i.e., before
    /// handing it to transports).  Returns `Ok(())` immediately when the
    /// guest room feature is not configured.
    pub async fn ensure_guest_room(&self) -> Result<(), String> {
        let name = {
            let policy = self.access_policy.read().await;
            policy.guest_room_name.clone()
        };
        let Some(name) = name else {
            return Ok(());
        };

        let room = match self.db.get_by_name(&name).await {
            Ok(Some(r)) => r,
            Ok(None) => {
                // Create with min_permission_level = Unvalidated so both
                // guests and regular users can read and post.
                let id = RoomStore::create(
                    &self.db,
                    &name,
                    Some("Open room — all users welcome."),
                    false,
                    PermissionLevel::Unvalidated,
                    crate::timestamp::Timestamp::now(),
                )
                .await
                .map_err(|e| format!("guest room create: {e}"))?;

                RoomStore::get_by_id(&self.db, id)
                    .await
                    .map_err(|e| format!("guest room fetch: {e}"))?
                    .ok_or_else(|| "guest room missing after create".to_owned())?
            }
            Err(e) => return Err(format!("guest room lookup: {e}")),
        };

        *self.guest_room_id.write().expect("guest_room_id poisoned") = Some(room.id);
        info!(room_id = %room.id.as_i64(), room_name = %room.name, "guest room configured");
        Ok(())
    }

    /// Return the cached guest room ID, if any.
    fn guest_room_id(&self) -> Option<RoomId> {
        *self.guest_room_id.read().expect("guest_room_id poisoned")
    }
}

// ── Host impl ─────────────────────────────────────────────────────────────────

// async_trait rewrites async fn bodies into Box::pin(async move { … }) closures.
// Clippy's dead_code analysis doesn't follow those closures back to pub(crate)
// helpers, so it incorrectly flags the admin methods as unused. All of them are
// reachable via dyn Host trait dispatch from bbs-web.
#[allow(dead_code)]
#[async_trait]
impl Host for BbsHost {
    async fn process_command(
        &self,
        session: SessionId,
        cmd: Command,
    ) -> Result<Response, HostError> {
        debug!(%session, ?cmd, "processing command");

        // A ban, suspension or deletion made outside this process can't reach
        // into the session map, so the account is checked before every command
        // rather than trusting that it was fine when the user logged in.
        if let Some(response) = self.log_out_if_account_barred(session).await? {
            return Ok(response);
        }

        // Emit a CommandExecuted event for every non-WorkflowReply command so
        // the web admin log view shows live BBS activity.
        // WorkflowReply is excluded to avoid logging passwords.
        if !matches!(cmd, Command::WorkflowReply { .. }) {
            let label = cmd_label(&cmd).to_owned();
            let user = {
                let sessions = self.sessions.read().await;
                sessions.get(&session).and_then(|s| s.username.clone())
            };
            let _ = self.events_tx.send(DomainEvent::CommandExecuted {
                session,
                command: label,
                user,
            });
        }

        // Clear the post-confirm idempotency state for any command other than a
        // bare `.` (which the `Command::Unknown` arm handles as a re-confirm).
        // Once the user does anything else, a stray `.` is no longer a retry. (#107)
        // A bare `C` is the send prompt's cancel, so on a radio it counts as a
        // retry too (elsewhere it is just the room command asking for its argument).
        let is_bare_c = matches!(&cmd, Command::ChangeRoom { target } if target.trim().is_empty());
        let is_repost_dot = matches!(&cmd, Command::Unknown { raw } if raw.trim() == ".")
            || (is_bare_c && self.session_on_radio(session).await);
        if !is_repost_dot {
            let mut sessions = self.sessions.write().await;
            if let Some(r) = sessions.get_mut(&session) {
                r.last_post_confirmation = None;
            }
        }

        match cmd {
            Command::Help { topic } => {
                let level = {
                    let sessions = self.sessions.read().await;
                    sessions.get(&session).map(|r| {
                        if r.username.is_some() {
                            Some(r.level)
                        } else {
                            None
                        }
                    })
                };
                // level = None: unknown session; Some(None): not logged in;
                // Some(Some(lvl)): logged in at lvl.
                let auth_level = level.flatten();
                let on_radio = self.session_on_radio(session).await;
                Ok(Response::Text(help_text(
                    topic.as_deref(),
                    auth_level,
                    on_radio,
                )))
            }

            Command::Whoami => self.handle_whoami(session).await,
            Command::Logout | Command::Quit => {
                self.end_session(session).await?;
                Ok(Response::LoggedOut)
            }

            Command::Register { username } => self.handle_register(session, username).await,
            Command::Login { username } => self.handle_login(session, username).await,
            Command::RegisterOneShot { username, password } => {
                self.handle_register_oneshot(session, username, password)
                    .await
            }
            Command::LoginOneShot { username, password } => {
                self.handle_login_oneshot(session, username, password).await
            }
            Command::WorkflowReply { reply } => self.handle_workflow_reply(session, reply).await,
            Command::Cancel => self.handle_cancel(session).await,

            // Room navigation
            Command::ListRooms => self.handle_list_rooms(session).await,
            Command::GoNextUnread => self.handle_go_next_unread(session).await,
            Command::ChangeRoom { target } => self.handle_change_room(session, &target).await,
            Command::GoMail => self.handle_change_to_room(session, MAIL_ROOM_ID).await,

            // Message reading
            Command::ReadNew => self.handle_read_new(session).await,
            Command::ReadForward { after } => self.handle_read_forward(session, after).await,
            Command::ReadReverse => self.handle_read_reverse(session, None).await,
            Command::ReadReverseFrom { start_at } => {
                self.handle_read_reverse(session, Some(start_at)).await
            }
            Command::ScanMessages => self.handle_scan(session).await,
            Command::FastForward => self.handle_fast_forward(session).await,

            // Message posting / deletion
            Command::EnterMessage { body } => self.handle_enter_message(session, body).await,
            Command::DeleteMessage { id } => self.handle_delete(session, id).await,

            // Moderation / account
            Command::WhoIsOnline => self.handle_who_is_online(session).await,
            Command::ListPending => self.handle_list_pending(session).await,
            Command::ValidateUser { username } => {
                self.handle_validate_user(session, username).await
            }
            Command::SetUserLevel { username, level } => {
                self.handle_set_user_level(session, username, level).await
            }
            Command::BlockUser { target, force } => {
                self.handle_block_user(session, target, force).await
            }
            Command::BanUser { username } => self.handle_ban_user(session, username).await,
            Command::UnbanUser { username } => self.handle_unban_user(session, username).await,
            Command::TimeoutUser { username, days } => {
                self.handle_timeout_user(session, username, days).await
            }

            // Profile / room management
            Command::EditProfile => self.handle_edit_profile(session).await,
            Command::ChangePassword => self.handle_change_password(session).await,
            Command::CreateRoom { name } => self.handle_create_room(session, &name).await,
            Command::DeleteRoom { name } => self.handle_delete_room(session, &name).await,
            Command::EditRoom => Ok(Response::Text(
                "Room editing is not yet implemented.".into(),
            )),
            Command::EditUser { .. } => Ok(Response::Text(
                "User editing is not yet implemented.".into(),
            )),
            Command::ListUsers { filter } => self.handle_list_users(session, filter).await,
            Command::SearchUsers { query } => self.handle_search_users(session, query).await,
            Command::UserInfo { username } => self.handle_user_info(session, username).await,
            Command::DeleteUser { username } => self.handle_delete_user(session, username).await,
            Command::SetUserPassword { username } => {
                self.handle_set_user_password(session, username).await
            }

            // Access policy (Sysop only)
            Command::OpenAccess => self.handle_open_access(session).await,
            Command::CloseAccess => self.handle_close_access(session).await,
            Command::SetGuestRoom { name } => self.handle_set_guest_room(session, name).await,

            Command::Unknown { raw } => {
                // Idempotent post-confirm (#107): if the previous action was a
                // successful post and the user re-sends a bare `.` (because the
                // confirmation was lost on a lossy link), re-emit the *same*
                // confirmation rather than "Unknown command." The post is not
                // repeated — this only re-acknowledges (#121: mail vs room).
                if raw.trim() == "." {
                    let confirmation = {
                        let sessions = self.sessions.read().await;
                        sessions
                            .get(&session)
                            .and_then(|r| r.last_post_confirmation.clone())
                    };
                    if let Some(confirmation) = confirmation {
                        return Ok(Response::Text(confirmation));
                    }
                }
                // Provide a more helpful nudge when the session is not yet
                // authenticated.  A user who types freeform text like "Hi"
                // as their very first message after a BBS restart should be
                // guided to register/login rather than seeing "Unknown command."
                let is_authed = {
                    let sessions = self.sessions.read().await;
                    sessions
                        .get(&session)
                        .map(|r| r.username.is_some())
                        .unwrap_or(false)
                };
                if is_authed {
                    Ok(Response::Text("Unknown command. Type H for help.".into()))
                } else if self.session_on_radio(session).await {
                    Ok(Response::Text(HELP_QUICK_ANON_RADIO.into()))
                } else {
                    Ok(Response::Text(HELP_QUICK_ANON.into()))
                }
            }
            _ => Ok(Response::Error("Command not yet supported.".into())),
        }
    }

    async fn create_session(&self, transport: &'static str) -> Result<SessionId, HostError> {
        let id = SessionId::__internal_new(self.next_id.fetch_add(1, Ordering::Relaxed));
        self.sessions.write().await.insert(
            id,
            SessionRecord {
                transport: transport.to_owned(),
                username: None,
                user_id: None,
                level: PermissionLevel::Unvalidated,
                workflow: Workflow::None,
                current_room: LOBBY_ROOM_ID,
                current_message_id: None,
                last_post_confirmation: None,
            },
        );
        let _ = self.events_tx.send(DomainEvent::SessionCreated {
            session: id,
            transport: transport.to_owned(),
        });
        info!(%id, transport, "session created");
        Ok(id)
    }

    async fn end_session(&self, session: SessionId) -> Result<(), HostError> {
        self.sessions.write().await.remove(&session);
        let _ = self.events_tx.send(DomainEvent::SessionEnded {
            session,
            reason: "end_session".into(),
        });
        info!(%session, "session ended");
        Ok(())
    }

    async fn permission_ctx(&self, session: SessionId) -> Result<PermissionCtx, HostError> {
        let sessions = self.sessions.read().await;
        let r = sessions
            .get(&session)
            .ok_or(HostError::UnknownSession(session))?;
        Ok(PermissionCtx::__internal_new(
            session,
            r.username.clone(),
            r.level,
        ))
    }

    fn events(&self) -> broadcast::Receiver<DomainEvent> {
        self.events_tx.subscribe()
    }

    fn advert_bus(&self) -> Arc<AdvertBus> {
        Arc::clone(&self.advert_bus)
    }

    fn node_location(&self) -> Option<(f64, f64)> {
        self.location_state.read().unwrap().location
    }

    fn set_node_location(&self, location: Option<(f64, f64)>) {
        self.location_state.write().unwrap().location = location;
    }

    fn share_location_in_advert(&self) -> bool {
        self.location_state.read().unwrap().share_in_advert
    }

    fn set_share_location_in_advert(&self, share: bool) {
        self.location_state.write().unwrap().share_in_advert = share;
    }

    fn advert_location_state(&self) -> Option<(f64, f64, bool)> {
        let state = self.location_state.read().unwrap();
        let (lat, lon) = state.location?;
        Some((lat, lon, state.share_in_advert))
    }

    fn set_advert_location_state(
        &self,
        location: Option<Option<(f64, f64)>>,
        share_in_advert: Option<bool>,
    ) {
        let mut state = self.location_state.write().unwrap();
        if let Some(location) = location {
            state.location = location;
        }
        if let Some(share) = share_in_advert {
            state.share_in_advert = share;
        }
    }

    fn mesh_node_name(&self) -> Option<String> {
        self.node_name.read().unwrap().clone()
    }

    fn set_node_pubkey(&self, pubkey_hex: String) {
        *self.node_pubkey.write().expect("node_pubkey poisoned") = Some(pubkey_hex);
    }

    fn node_pubkey(&self) -> Option<String> {
        self.node_pubkey
            .read()
            .expect("node_pubkey poisoned")
            .clone()
    }

    fn register_mesh_key_ops(
        &self,
        sender: tokio::sync::mpsc::Sender<bbs_plugin_api::MeshKeyRequest>,
    ) {
        *self.mesh_key_tx.write().expect("mesh_key_tx poisoned") = Some(sender);
    }

    async fn admin_export_node_key(&self) -> Result<String, bbs_plugin_api::HostError> {
        let tx = self
            .mesh_key_tx
            .read()
            .expect("mesh_key_tx poisoned")
            .clone()
            .ok_or_else(|| {
                bbs_plugin_api::HostError::Internal("mesh transport not connected".into())
            })?;
        let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
        tx.send(bbs_plugin_api::MeshKeyRequest::ExportKey { reply: reply_tx })
            .await
            .map_err(|_| {
                bbs_plugin_api::HostError::Internal("mesh transport disconnected".into())
            })?;
        reply_rx
            .await
            .map_err(|_| bbs_plugin_api::HostError::Internal("key op cancelled".into()))?
            .map_err(bbs_plugin_api::HostError::Internal)
    }

    async fn admin_import_node_key(&self, hex: String) -> Result<(), bbs_plugin_api::HostError> {
        // Validate + decode hex -> 32 bytes.
        if hex.len() != 64 {
            return Err(bbs_plugin_api::HostError::PreconditionFailed(
                "private key must be exactly 64 hex characters (32 bytes)".into(),
            ));
        }
        let mut key = [0u8; 32];
        for (i, chunk) in hex.as_bytes().chunks(2).enumerate() {
            let s = std::str::from_utf8(chunk).map_err(|_| {
                bbs_plugin_api::HostError::PreconditionFailed("invalid hex in private key".into())
            })?;
            key[i] = u8::from_str_radix(s, 16).map_err(|_| {
                bbs_plugin_api::HostError::PreconditionFailed("invalid hex in private key".into())
            })?;
        }
        let tx = self
            .mesh_key_tx
            .read()
            .expect("mesh_key_tx poisoned")
            .clone()
            .ok_or_else(|| {
                bbs_plugin_api::HostError::Internal("mesh transport not connected".into())
            })?;
        let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
        tx.send(bbs_plugin_api::MeshKeyRequest::ImportKey {
            key,
            reply: reply_tx,
        })
        .await
        .map_err(|_| bbs_plugin_api::HostError::Internal("mesh transport disconnected".into()))?;
        reply_rx
            .await
            .map_err(|_| bbs_plugin_api::HostError::Internal("key op cancelled".into()))?
            .map_err(bbs_plugin_api::HostError::Internal)
    }

    async fn admin_apply_mesh_radio(
        &self,
        params: bbs_plugin_api::MeshRadioParams,
    ) -> Result<(), bbs_plugin_api::HostError> {
        let tx = self
            .mesh_key_tx
            .read()
            .expect("mesh_key_tx poisoned")
            .clone()
            .ok_or_else(|| {
                bbs_plugin_api::HostError::Internal("mesh transport not connected".into())
            })?;
        let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
        tx.send(bbs_plugin_api::MeshKeyRequest::ApplyRadio {
            params,
            reply: reply_tx,
        })
        .await
        .map_err(|_| bbs_plugin_api::HostError::Internal("mesh transport disconnected".into()))?;
        tokio::time::timeout(std::time::Duration::from_secs(10), reply_rx)
            .await
            .map_err(|_| bbs_plugin_api::HostError::Internal("radio apply timed out".into()))?
            .map_err(|_| bbs_plugin_api::HostError::Internal("radio apply cancelled".into()))?
            .map_err(bbs_plugin_api::HostError::Internal)
    }

    async fn admin_remove_meshcore_contact(
        &self,
        pubkey: [u8; 32],
    ) -> Result<(), bbs_plugin_api::HostError> {
        let tx = self
            .mesh_key_tx
            .read()
            .expect("mesh_key_tx poisoned")
            .clone()
            .ok_or_else(|| {
                bbs_plugin_api::HostError::Internal("mesh transport not connected".into())
            })?;
        let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
        tx.send(bbs_plugin_api::MeshKeyRequest::RemoveContact {
            pubkey,
            reply: reply_tx,
        })
        .await
        .map_err(|_| bbs_plugin_api::HostError::Internal("mesh transport disconnected".into()))?;
        tokio::time::timeout(std::time::Duration::from_secs(10), reply_rx)
            .await
            .map_err(|_| bbs_plugin_api::HostError::Internal("contact removal timed out".into()))?
            .map_err(|_| bbs_plugin_api::HostError::Internal("contact removal cancelled".into()))?
            .map_err(bbs_plugin_api::HostError::Internal)
    }

    fn register_meshtastic_admin_ops(
        &self,
        sender: tokio::sync::mpsc::Sender<bbs_plugin_api::MeshtasticAdminRequest>,
    ) {
        *self
            .meshtastic_admin_tx
            .write()
            .expect("meshtastic_admin_tx poisoned") = Some(sender);
    }

    async fn admin_get_meshtastic_lora(
        &self,
    ) -> Result<bbs_plugin_api::MeshtasticLoRaConfig, bbs_plugin_api::HostError> {
        let tx = self
            .meshtastic_admin_tx
            .read()
            .expect("meshtastic_admin_tx poisoned")
            .clone()
            .ok_or_else(|| {
                bbs_plugin_api::HostError::Internal("meshtastic transport not connected".into())
            })?;
        let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
        tx.send(bbs_plugin_api::MeshtasticAdminRequest::GetLoRaConfig { reply: reply_tx })
            .await
            .map_err(|_| {
                bbs_plugin_api::HostError::Internal("meshtastic transport disconnected".into())
            })?;
        tokio::time::timeout(std::time::Duration::from_secs(10), reply_rx)
            .await
            .map_err(|_| {
                bbs_plugin_api::HostError::Internal("meshtastic lora get timed out".into())
            })?
            .map_err(|_| {
                bbs_plugin_api::HostError::Internal("meshtastic lora get cancelled".into())
            })?
            .map_err(bbs_plugin_api::HostError::Internal)
    }

    async fn admin_set_meshtastic_lora(
        &self,
        config: bbs_plugin_api::MeshtasticLoRaConfig,
    ) -> Result<(), bbs_plugin_api::HostError> {
        let tx = self
            .meshtastic_admin_tx
            .read()
            .expect("meshtastic_admin_tx poisoned")
            .clone()
            .ok_or_else(|| {
                bbs_plugin_api::HostError::Internal("meshtastic transport not connected".into())
            })?;
        let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
        tx.send(bbs_plugin_api::MeshtasticAdminRequest::SetLoRaConfig {
            config,
            reply: reply_tx,
        })
        .await
        .map_err(|_| {
            bbs_plugin_api::HostError::Internal("meshtastic transport disconnected".into())
        })?;
        tokio::time::timeout(std::time::Duration::from_secs(10), reply_rx)
            .await
            .map_err(|_| {
                bbs_plugin_api::HostError::Internal("meshtastic lora set timed out".into())
            })?
            .map_err(|_| {
                bbs_plugin_api::HostError::Internal("meshtastic lora set cancelled".into())
            })?
            .map_err(bbs_plugin_api::HostError::Internal)
    }

    async fn admin_set_meshtastic_auto_apply(
        &self,
        radio: bbs_plugin_api::MeshtasticAutoApplyRadio,
    ) -> Result<(), bbs_plugin_api::HostError> {
        let tx = self
            .meshtastic_admin_tx
            .read()
            .expect("meshtastic_admin_tx poisoned")
            .clone()
            .ok_or_else(|| {
                bbs_plugin_api::HostError::NotSupported("meshtastic transport not running".into())
            })?;
        let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
        // Bounded like the reply wait: this runs first on every web radio
        // save, so a wedged admin channel must not hang the save.
        tokio::time::timeout(
            std::time::Duration::from_secs(10),
            tx.send(bbs_plugin_api::MeshtasticAdminRequest::SetAutoApplyRadio {
                radio,
                reply: reply_tx,
            }),
        )
        .await
        .map_err(|_| {
            bbs_plugin_api::HostError::Internal("meshtastic auto-apply update timed out".into())
        })?
        .map_err(|_| bbs_plugin_api::HostError::Internal("meshtastic transport stopped".into()))?;
        tokio::time::timeout(std::time::Duration::from_secs(10), reply_rx)
            .await
            .map_err(|_| {
                bbs_plugin_api::HostError::Internal("meshtastic auto-apply update timed out".into())
            })?
            .map_err(|_| {
                bbs_plugin_api::HostError::Internal("meshtastic auto-apply update cancelled".into())
            })?
            .map_err(bbs_plugin_api::HostError::Internal)
    }

    async fn admin_get_meshtastic_owner(
        &self,
    ) -> Result<bbs_plugin_api::MeshtasticOwnerInfo, bbs_plugin_api::HostError> {
        let tx = self
            .meshtastic_admin_tx
            .read()
            .expect("meshtastic_admin_tx poisoned")
            .clone()
            .ok_or_else(|| {
                bbs_plugin_api::HostError::Internal("meshtastic transport not connected".into())
            })?;
        let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
        tx.send(bbs_plugin_api::MeshtasticAdminRequest::GetOwner { reply: reply_tx })
            .await
            .map_err(|_| {
                bbs_plugin_api::HostError::Internal("meshtastic transport disconnected".into())
            })?;
        tokio::time::timeout(std::time::Duration::from_secs(10), reply_rx)
            .await
            .map_err(|_| {
                bbs_plugin_api::HostError::Internal("meshtastic owner get timed out".into())
            })?
            .map_err(|_| {
                bbs_plugin_api::HostError::Internal("meshtastic owner get cancelled".into())
            })?
            .map_err(bbs_plugin_api::HostError::Internal)
    }

    async fn admin_set_meshtastic_owner(
        &self,
        long_name: Option<String>,
        short_name: Option<String>,
    ) -> Result<(), bbs_plugin_api::HostError> {
        let tx = self
            .meshtastic_admin_tx
            .read()
            .expect("meshtastic_admin_tx poisoned")
            .clone()
            .ok_or_else(|| {
                bbs_plugin_api::HostError::Internal("meshtastic transport not connected".into())
            })?;
        let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
        tx.send(bbs_plugin_api::MeshtasticAdminRequest::SetOwner {
            long_name,
            short_name,
            reply: reply_tx,
        })
        .await
        .map_err(|_| {
            bbs_plugin_api::HostError::Internal("meshtastic transport disconnected".into())
        })?;
        tokio::time::timeout(std::time::Duration::from_secs(10), reply_rx)
            .await
            .map_err(|_| {
                bbs_plugin_api::HostError::Internal("meshtastic owner set timed out".into())
            })?
            .map_err(|_| {
                bbs_plugin_api::HostError::Internal("meshtastic owner set cancelled".into())
            })?
            .map_err(bbs_plugin_api::HostError::Internal)
    }

    async fn admin_get_meshtastic_security(
        &self,
    ) -> Result<bbs_plugin_api::MeshtasticSecurityInfo, bbs_plugin_api::HostError> {
        let tx = self
            .meshtastic_admin_tx
            .read()
            .expect("meshtastic_admin_tx poisoned")
            .clone()
            .ok_or_else(|| {
                bbs_plugin_api::HostError::Internal("meshtastic transport not connected".into())
            })?;
        let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
        tx.send(bbs_plugin_api::MeshtasticAdminRequest::GetSecurity { reply: reply_tx })
            .await
            .map_err(|_| {
                bbs_plugin_api::HostError::Internal("meshtastic transport disconnected".into())
            })?;
        tokio::time::timeout(std::time::Duration::from_secs(10), reply_rx)
            .await
            .map_err(|_| {
                bbs_plugin_api::HostError::Internal("meshtastic security get timed out".into())
            })?
            .map_err(|_| {
                bbs_plugin_api::HostError::Internal("meshtastic security get cancelled".into())
            })?
            .map_err(bbs_plugin_api::HostError::Internal)
    }

    async fn admin_get_meshtastic_snapshot(
        &self,
    ) -> Result<bbs_plugin_api::MeshtasticDeviceSnapshot, bbs_plugin_api::HostError> {
        let tx = self
            .meshtastic_admin_tx
            .read()
            .expect("meshtastic_admin_tx poisoned")
            .clone()
            .ok_or_else(|| {
                bbs_plugin_api::HostError::Internal("meshtastic transport not connected".into())
            })?;
        let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
        tx.send(bbs_plugin_api::MeshtasticAdminRequest::GetSnapshot { reply: reply_tx })
            .await
            .map_err(|_| {
                bbs_plugin_api::HostError::Internal("meshtastic transport disconnected".into())
            })?;
        // The snapshot is served from cache, so this resolves near-instantly.
        tokio::time::timeout(std::time::Duration::from_secs(5), reply_rx)
            .await
            .map_err(|_| {
                bbs_plugin_api::HostError::Internal("meshtastic snapshot timed out".into())
            })?
            .map_err(|_| {
                bbs_plugin_api::HostError::Internal("meshtastic snapshot cancelled".into())
            })?
            .map_err(bbs_plugin_api::HostError::Internal)
    }

    async fn admin_reboot_meshtastic(&self, seconds: i32) -> Result<(), bbs_plugin_api::HostError> {
        let tx = self
            .meshtastic_admin_tx
            .read()
            .expect("meshtastic_admin_tx poisoned")
            .clone()
            .ok_or_else(|| {
                bbs_plugin_api::HostError::Internal("meshtastic transport not connected".into())
            })?;
        let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
        tx.send(bbs_plugin_api::MeshtasticAdminRequest::Reboot {
            seconds,
            reply: reply_tx,
        })
        .await
        .map_err(|_| {
            bbs_plugin_api::HostError::Internal("meshtastic transport disconnected".into())
        })?;
        tokio::time::timeout(std::time::Duration::from_secs(10), reply_rx)
            .await
            .map_err(|_| bbs_plugin_api::HostError::Internal("meshtastic reboot timed out".into()))?
            .map_err(|_| bbs_plugin_api::HostError::Internal("meshtastic reboot cancelled".into()))?
            .map_err(bbs_plugin_api::HostError::Internal)
    }

    async fn admin_remove_meshtastic_favorite(
        &self,
        node_num: u32,
    ) -> Result<(), bbs_plugin_api::HostError> {
        let tx = self
            .meshtastic_admin_tx
            .read()
            .expect("meshtastic_admin_tx poisoned")
            .clone()
            .ok_or_else(|| {
                bbs_plugin_api::HostError::Internal("meshtastic transport not connected".into())
            })?;
        let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
        tx.send(bbs_plugin_api::MeshtasticAdminRequest::RemoveFavoriteNode {
            node_num,
            reply: reply_tx,
        })
        .await
        .map_err(|_| {
            bbs_plugin_api::HostError::Internal("meshtastic transport disconnected".into())
        })?;
        tokio::time::timeout(std::time::Duration::from_secs(10), reply_rx)
            .await
            .map_err(|_| {
                bbs_plugin_api::HostError::Internal("meshtastic favorite removal timed out".into())
            })?
            .map_err(|_| {
                bbs_plugin_api::HostError::Internal("meshtastic favorite removal cancelled".into())
            })?
            .map_err(bbs_plugin_api::HostError::Internal)
    }

    // ── Admin / web-UI operations ─────────────────────────────────────────────

    async fn admin_verify_credentials(
        &self,
        username: &str,
        password: &str,
    ) -> Result<PermissionLevel, HostError> {
        let uname = Username::new(username)
            .map_err(|_| HostError::NotFound(format!("user {username:?}")))?;

        let user = UserStore::get_by_username(&self.db, &uname)
            .await
            .map_err(|e| HostError::Storage(format!("{e}")))?
            .ok_or_else(|| HostError::NotFound(format!("user {username:?}")))?;

        // Password first, as at the BBS login prompt: the standing check
        // below can lift an elapsed suspension, and nothing about an account
        // should change, or be hinted at, for a caller who doesn't know its
        // password. See resolve_suspension's doc comment.
        let ok = self
            .db
            .credentials()
            .verify_password(user.id, password, Timestamp::now())
            .await
            .map_err(|e| HostError::Storage(format!("{e}")))?;

        if !ok {
            return Err(HostError::PermissionDenied {
                required: PermissionLevel::Aide,
            });
        }

        // The same standing rule as the per-request re-check in the web admin
        // (`admin_account_level`): an elapsed suspension is lifted here too,
        // so the two can't disagree about the same account.
        let user = match user.status {
            UserStatus::Active => user,
            UserStatus::Banned => match self.resolve_suspension(user).await? {
                LoginSuspensionCheck::Allowed(u) => u,
                _ => {
                    return Err(HostError::PermissionDenied {
                        required: PermissionLevel::Aide,
                    })
                }
            },
            _ => {
                return Err(HostError::PermissionDenied {
                    required: PermissionLevel::Aide,
                })
            }
        };

        if user.permission_level < PermissionLevel::Aide {
            return Err(HostError::PermissionDenied {
                required: PermissionLevel::Aide,
            });
        }

        Ok(user.permission_level)
    }

    async fn admin_account_level(
        &self,
        username: &str,
    ) -> Result<Option<PermissionLevel>, HostError> {
        let Ok(uname) = Username::new(username) else {
            return Ok(None);
        };
        let Some(user) = UserStore::get_by_username(&self.db, &uname)
            .await
            .map_err(|e| HostError::Storage(format!("{e}")))?
        else {
            return Ok(None);
        };
        Ok(match user.status {
            UserStatus::Active => Some(user.permission_level),
            UserStatus::Banned => match self.resolve_suspension(user).await? {
                LoginSuspensionCheck::Allowed(u) => Some(u.permission_level),
                LoginSuspensionCheck::Suspended { .. }
                | LoginSuspensionCheck::PermanentlyBanned => None,
            },
            _ => None,
        })
    }

    async fn admin_list_sessions(&self) -> Result<Vec<AdminSessionInfo>, HostError> {
        let sessions = self.sessions.read().await;
        Ok(sessions
            .iter()
            .map(|(sid, r)| AdminSessionInfo {
                session_id: sid.as_u64(),
                transport: r.transport.clone(),
                username: r.username.as_ref().map(|u| u.as_str().to_owned()),
                permission_level: r.level as u8,
            })
            .collect())
    }

    async fn admin_list_users(
        &self,
        status_filter: Option<u8>,
        limit: u32,
        offset: u32,
    ) -> Result<Vec<AdminUserInfo>, HostError> {
        let filter = match status_filter {
            None => None,
            Some(0) => Some(UserStatus::Active),
            Some(1) => Some(UserStatus::Banned),
            Some(2) => Some(UserStatus::Deleted),
            Some(other) => {
                return Err(HostError::PreconditionFailed(format!(
                    "unknown status filter {other}"
                )))
            }
        };

        // Deleted accounts are hidden from the admin UI entirely (recover via SQL).
        let users = UserStore::list_visible(&self.db, filter, limit, offset)
            .await
            .map_err(|e| HostError::Storage(format!("{e}")))?;

        Ok(users
            .into_iter()
            .map(|u| AdminUserInfo {
                id: u.id.as_i64(),
                username: u.username.as_str().to_owned(),
                display_name: u.display_name,
                status: u.status.to_string(),
                permission_level: u.permission_level as u8,
                created_at: u.created_at.to_rfc3339(),
                last_login_at: u.last_login_at.map(|t| t.to_rfc3339()),
                suspended_until: u.suspended_until.map(|t| t.to_rfc3339()),
            })
            .collect())
    }

    async fn admin_update_user(
        &self,
        username: &str,
        status: Option<u8>,
        permission_level: Option<u8>,
    ) -> Result<(), HostError> {
        let uname = Username::new(username)
            .map_err(|_| HostError::NotFound(format!("user {username:?}")))?;

        let user = UserStore::get_by_username(&self.db, &uname)
            .await
            .map_err(|e| HostError::Storage(format!("{e}")))?
            .ok_or_else(|| HostError::NotFound(format!("user {username:?}")))?;

        let new_status = match status {
            None => None,
            Some(0) => Some(UserStatus::Active),
            Some(1) => Some(UserStatus::Banned),
            Some(2) => Some(UserStatus::Deleted),
            Some(other) => {
                return Err(HostError::PreconditionFailed(format!(
                    "unknown status {other}"
                )))
            }
        };

        let new_level = match permission_level {
            None => None,
            Some(0) => Some(PermissionLevel::Unvalidated),
            Some(10) => Some(PermissionLevel::User),
            Some(50) => Some(PermissionLevel::Aide),
            Some(100) => Some(PermissionLevel::Sysop),
            Some(other) => {
                return Err(HostError::PreconditionFailed(format!(
                    "unknown permission_level {other}"
                )))
            }
        };

        // Status and permission level are orthogonal. Refuse to set a level on an
        // account that is (and stays) non-active: the level would be applied to a
        // banned/deleted account and take effect on re-login. Re-activate first.
        if new_level.is_some() {
            let effective_status = new_status.unwrap_or(user.status);
            if effective_status != UserStatus::Active {
                return Err(HostError::PreconditionFailed(format!(
                    "cannot change permission level of a {effective_status} account; \
                     re-activate it first"
                )));
            }
        }

        // Backstop against removing the last active Sysop (admin lockout). Mirror
        // the count check in handle_set_user_level so the invariant holds on the
        // web/admin path too.
        if user.permission_level == PermissionLevel::Sysop
            && matches!(new_level, Some(l) if l < PermissionLevel::Sysop)
        {
            let active = UserStore::list(&self.db, Some(UserStatus::Active), 500, 0)
                .await
                .map_err(|e| HostError::Storage(format!("{e}")))?;
            let sysops = active
                .iter()
                .filter(|u| u.permission_level == PermissionLevel::Sysop)
                .count();
            if sysops <= 1 {
                return Err(HostError::PreconditionFailed(
                    "cannot demote the last active Sysop; promote another Sysop first".into(),
                ));
            }
        }

        UserStore::update(&self.db, user.id, None, new_status, new_level, None)
            .await
            .map_err(|e| HostError::Storage(format!("{e}")))?;

        // Any explicit status change through this generic path invalidates a
        // stale suspension expiry: reactivating should end a timeout early
        // (not leave it primed to silently reapply if something re-banned
        // the account without going through admin_suspend_user), and a
        // fresh permanent ban or deletion should not carry forward an old
        // timeout's expiry either. Only admin_suspend_user itself ever sets
        // suspended_until (supply-drop-bbs-ax3 / #280).
        if new_status.is_some() {
            UserStore::clear_suspension(&self.db, user.id)
                .await
                .map_err(|e| HostError::Storage(format!("{e}")))?;
        }

        // If banning or deleting, forcibly remove all live sessions and fire SessionEnded.
        if matches!(
            new_status,
            Some(UserStatus::Banned) | Some(UserStatus::Deleted)
        ) {
            // Reflect the actual action in the end reason rather than always "banned".
            let reason = if matches!(new_status, Some(UserStatus::Deleted)) {
                "user deleted"
            } else {
                "user banned"
            };
            let to_end: Vec<SessionId> = {
                let mut sessions = self.sessions.write().await;
                let ids: Vec<SessionId> = sessions
                    .iter()
                    .filter(|(_, r)| r.username.as_ref().map(|u| u.as_str()) == Some(username))
                    .map(|(id, _)| *id)
                    .collect();
                for id in &ids {
                    sessions.remove(id);
                }
                ids
            };
            for id in to_end {
                let _ = self.events_tx.send(DomainEvent::SessionEnded {
                    session: id,
                    reason: reason.into(),
                });
            }
        }

        // If the permission level changed, update in-memory session state for live sessions.
        if let Some(level) = new_level {
            let mut sessions = self.sessions.write().await;
            for r in sessions.values_mut() {
                if r.username.as_ref().map(|u| u.as_str()) == Some(username) {
                    r.level = level;
                }
            }
        }

        Ok(())
    }

    async fn admin_suspend_user(&self, username: &str, days: u8) -> Result<(), HostError> {
        if !(1..=5).contains(&days) {
            return Err(HostError::PreconditionFailed(
                "suspension length must be 1-5 days".into(),
            ));
        }

        let uname = Username::new(username)
            .map_err(|_| HostError::NotFound(format!("user {username:?}")))?;
        let user = UserStore::get_by_username(&self.db, &uname)
            .await
            .map_err(|e| HostError::Storage(format!("{e}")))?
            .ok_or_else(|| HostError::NotFound(format!("user {username:?}")))?;

        let until = Timestamp::from_utc(
            Timestamp::now().as_offset_datetime() + time::Duration::days(days as i64),
        );

        UserStore::suspend(&self.db, user.id, until)
            .await
            .map_err(|e| HostError::Storage(format!("{e}")))?;

        // Same immediate-eviction treatment as a permanent ban — see
        // admin_update_user's matching block above for the rationale.
        let to_end: Vec<SessionId> = {
            let mut sessions = self.sessions.write().await;
            let ids: Vec<SessionId> = sessions
                .iter()
                .filter(|(_, r)| r.username.as_ref().map(|u| u.as_str()) == Some(username))
                .map(|(id, _)| *id)
                .collect();
            for id in &ids {
                sessions.remove(id);
            }
            ids
        };
        for id in to_end {
            let _ = self.events_tx.send(DomainEvent::SessionEnded {
                session: id,
                reason: "user suspended".into(),
            });
        }

        Ok(())
    }

    async fn admin_create_user(
        &self,
        username: &str,
        password: &str,
        permission_level: u8,
    ) -> Result<(), HostError> {
        // Apply the same creation policy as REGISTER so radio/CLI and the web
        // admin agree on what a valid new username is. (#128)
        let uname = validate_new_username(username).map_err(HostError::PreconditionFailed)?;

        let level = match permission_level {
            0 => PermissionLevel::Unvalidated,
            10 => PermissionLevel::User,
            50 => PermissionLevel::Aide,
            100 => PermissionLevel::Sysop,
            other => {
                return Err(HostError::PreconditionFailed(format!(
                    "unknown permission_level {other}"
                )))
            }
        };

        let now = Timestamp::now();
        let user_id = match UserStore::create(&self.db, &uname, None, level, now).await {
            Ok(id) => id,
            Err(crate::db::StoreError::Conflict(_)) => {
                return Err(HostError::PreconditionFailed(format!(
                    "username {username:?} is already taken"
                )));
            }
            Err(e) => return Err(HostError::Storage(format!("create user: {e}"))),
        };

        self.db
            .credentials()
            .set_password(user_id, password, now)
            .await
            .map_err(|e| HostError::Storage(format!("set password: {e}")))?;

        Ok(())
    }

    async fn admin_set_password(&self, username: &str, password: &str) -> Result<(), HostError> {
        let uname = Username::new(username)
            .map_err(|_| HostError::NotFound(format!("user {username:?}")))?;

        let user = UserStore::get_by_username(&self.db, &uname)
            .await
            .map_err(|e| HostError::Storage(format!("{e}")))?
            .ok_or_else(|| HostError::NotFound(format!("user {username:?}")))?;

        self.db
            .credentials()
            .set_password(user.id, password, Timestamp::now())
            .await
            .map_err(|e| HostError::Storage(format!("set password: {e}")))?;

        Ok(())
    }

    async fn admin_list_rooms(&self) -> Result<Vec<AdminRoomSummary>, HostError> {
        self.db
            .admin_list_rooms()
            .await
            .map_err(|e| HostError::Storage(format!("{e}")))
    }

    async fn admin_create_room(
        &self,
        name: &str,
        description: Option<&str>,
    ) -> Result<AdminRoomSummary, HostError> {
        RoomStore::create(
            &self.db,
            name,
            description,
            false,
            PermissionLevel::User,
            Timestamp::now(),
        )
        .await
        .map_err(|e| HostError::Storage(format!("{e}")))?;

        // Fetch the just-created room by name.
        let rooms = self
            .db
            .admin_list_rooms()
            .await
            .map_err(|e| HostError::Storage(format!("{e}")))?;

        rooms
            .into_iter()
            .find(|r| r.name == name)
            .ok_or_else(|| HostError::Internal("created room not found".into()))
    }

    async fn admin_delete_room(&self, room_id: i64) -> Result<bool, HostError> {
        // Protect all five built-in rooms (Lobby=1, Mail=2, Aides=3, Sysop=4, System=5).
        if room_id <= 5 {
            return Err(HostError::PreconditionFailed(
                "system rooms cannot be deleted".into(),
            ));
        }
        let rid = crate::ids::RoomId::new(room_id);
        match RoomStore::delete(&self.db, rid).await {
            Ok(()) => Ok(true),
            Err(crate::db::StoreError::NotFound) => Ok(false),
            Err(e) => Err(HostError::Storage(format!("{e}"))),
        }
    }

    async fn admin_list_messages(
        &self,
        room_id: i64,
        limit: u32,
        after_id: Option<i64>,
    ) -> Result<Vec<AdminMessageRecord>, HostError> {
        use crate::ids::MessageId;
        let rid = crate::ids::RoomId::new(room_id);
        let after = after_id.map(MessageId::new);
        let page = crate::db::MessageStore::list_in_room(&self.db, rid, after, limit)
            .await
            .map_err(|e| HostError::Storage(format!("{e}")))?;

        Ok(page
            .messages
            .into_iter()
            .map(|m| AdminMessageRecord {
                id: m.id.as_i64(),
                sender: m.sender.as_str().to_owned(),
                recipient: m.recipient.as_ref().map(|u| u.as_str().to_owned()),
                content: m.content,
                timestamp: m.timestamp.to_rfc3339(),
            })
            .collect())
    }

    async fn admin_delete_message(&self, message_id: i64) -> Result<bool, HostError> {
        use crate::ids::MessageId;
        crate::db::MessageStore::delete(&self.db, MessageId::new(message_id))
            .await
            .map_err(|e| HostError::Storage(format!("{e}")))
    }

    async fn admin_stats(&self) -> Result<AdminStats, HostError> {
        let active_sessions = self.sessions.read().await.len();
        let discovered_contacts = self.advert_bus.count();
        let protected_contacts = self.advert_bus.count_protected();
        self.db
            .admin_stats(active_sessions, discovered_contacts, protected_contacts)
            .await
            .map_err(|e| HostError::Storage(format!("{e}")))
    }

    async fn admin_reports(&self) -> Result<bbs_plugin_api::AdminReports, HostError> {
        self.db
            .admin_reports()
            .await
            .map_err(|e| HostError::Storage(format!("{e}")))
    }

    async fn record_delivery_sample(
        &self,
        transport: &str,
        sample: bbs_plugin_api::DeliverySampleRecord,
    ) -> Result<(), HostError> {
        self.db
            .delivery_sample_write(transport, &sample)
            .await
            .map_err(|e| HostError::Storage(format!("{e}")))
    }

    async fn delivery_samples(
        &self,
        transport: &str,
        since: u64,
    ) -> Result<Vec<bbs_plugin_api::DeliverySampleRecord>, HostError> {
        self.db
            .delivery_samples_query(transport, since)
            .await
            .map_err(|e| HostError::Storage(format!("{e}")))
    }

    async fn admin_trigger_backup(&self, backup_dir: &str) -> Result<AdminBackupRecord, HostError> {
        use time::format_description::well_known::Rfc3339;

        let now = time::OffsetDateTime::now_utc();
        let stamp = now
            .format(
                &time::format_description::parse("[year][month][day]_[hour][minute][second]")
                    .unwrap(),
            )
            .unwrap_or_else(|_| "backup".to_owned());
        let filename = format!("backup_{stamp}.db");
        let dest = std::path::Path::new(backup_dir).join(&filename);

        self.db
            .admin_backup(&dest.to_string_lossy())
            .await
            .map_err(|e| HostError::Storage(format!("{e}")))?;

        let meta = tokio::fs::metadata(&dest)
            .await
            .map_err(|e| HostError::Storage(format!("read backup metadata: {e}")))?;

        let created_at = now.format(&Rfc3339).unwrap_or_default();

        Ok(AdminBackupRecord {
            filename,
            size_bytes: meta.len(),
            created_at,
            config_filename: None,
            config_size_bytes: None,
        })
    }

    async fn admin_list_backups(
        &self,
        backup_dir: &str,
    ) -> Result<Vec<AdminBackupRecord>, HostError> {
        crate::db::Database::admin_list_backups(backup_dir)
            .await
            .map_err(|e| HostError::Storage(format!("{e}")))
    }

    async fn admin_delete_backup(&self, backup_dir: &str, filename: &str) -> Result<(), HostError> {
        crate::db::Database::admin_delete_backup(backup_dir, filename)
            .await
            .map_err(|e| match e {
                crate::db::StoreError::NotFound => HostError::NotFound(filename.to_owned()),
                e => HostError::Storage(format!("{e}")),
            })
    }

    async fn admin_archive_audit_log(
        &self,
        archive_dir: &str,
        year: i32,
        month: u32,
    ) -> Result<Option<AdminAuditArchive>, HostError> {
        use crate::audit_archive::{archive_name, entry_name, header, ArchiveWriter};

        let storage = |e: crate::db::StoreError| HostError::Storage(format!("{e}"));

        // An archive holds the month it is named for, and nothing else, so
        // this works on a half-open date range. A run on the first of the
        // month doesn't sweep that morning's entries in under last month's
        // name, and a month is archived correctly whether or not the caller
        // happens to be working forward from the oldest one — bounding by id
        // alone would quietly fold every older entry into whichever month
        // was asked for first.
        //
        // `created_at` is stored as `YYYY-MM-DDTHH:MM:SSZ` by the column's
        // own default, fixed width and UTC, so these string comparisons are
        // date comparisons.
        if !(1..=12).contains(&month) {
            return Err(HostError::PreconditionFailed(format!(
                "{month} is not a month"
            )));
        }
        let (next_year, next_month) = if month == 12 {
            (year + 1, 1)
        } else {
            (year, month + 1)
        };
        let month_start = format!("{year:04}-{month:02}-01T00:00:00Z");
        let month_end = format!("{next_year:04}-{next_month:02}-01T00:00:00Z");

        // The id ceiling holds the upper edge still: anything written from
        // here on gets a higher id, stays in the live log, and is neither
        // archived twice nor dropped when the archived range is cleared.
        let Some(through) = self
            .db
            .audit_max_id_before(&month_end)
            .await
            .map_err(storage)?
        else {
            return Ok(None); // Nothing from that month or earlier.
        };
        let count = self
            .db
            .audit_count_in_range(through, &month_start, &month_end)
            .await
            .map_err(storage)?;
        if count == 0 {
            return Ok(None); // Nothing from this month in particular.
        }

        tokio::fs::create_dir_all(archive_dir)
            .await
            .map_err(|e| HostError::Storage(format!("audit archive directory: {e}")))?;
        crate::dir_perms::restrict_to_owner(std::path::Path::new(archive_dir));

        let target = std::path::Path::new(archive_dir).join(archive_name(year, month));
        if tokio::fs::try_exists(&target).await.unwrap_or(false) {
            // The archive is renamed into place before the entries it took
            // are cleared, so an existing archive with those entries still
            // live means a previous run died in that gap. Finish its clear —
            // bounded by the id the archive itself records AND by this
            // month's date range (as the normal path is), so older months
            // that were never archived are not swept up — rather than
            // leaving them to be swept into next month's archive under the
            // wrong name.
            let path = target.clone();
            let expected = entry_name(year, month);
            // A file that can't be opened, isn't a zip, or won't produce a
            // range is all the same answer here: it can't tell us what it
            // holds. Only a file that does is allowed to bound a delete.
            let archived = tokio::task::spawn_blocking(move || {
                crate::audit_archive::archived_through(&path, &expected)
            })
            .await
            .map_err(|e| HostError::Internal(format!("{e}")))?
            .unwrap_or(None);

            match archived {
                Some(archived_through) => {
                    let stranded = self
                        .db
                        .audit_count_in_range(archived_through, &month_start, &month_end)
                        .await
                        .map_err(storage)?;
                    if stranded > 0 {
                        let removed = self
                            .db
                            .audit_delete_in_range(archived_through, &month_start, &month_end)
                            .await
                            .map_err(storage)?;
                        tracing::warn!(
                            "audit archive {}: finished an interrupted clear, removing \
                             {removed} entries already held in it",
                            archive_name(year, month)
                        );
                    }
                    return Ok(None);
                }
                None => {
                    // A file is sitting at the name but won't say what it
                    // holds, so it can't be used to finish a clear. Refusing
                    // would refuse again every hour and that month would
                    // never archive, its entries growing in the live log for
                    // good, behind nothing but a warning. Move the file aside
                    // and archive afresh: it is never deleted, so whatever it
                    // held is still there to look at, and the month stops
                    // being stuck.
                    //
                    // The new name is deliberately not one a listing will
                    // show or the delete endpoint will accept — it isn't a
                    // valid archive, and shouldn't pose as one.
                    let aside = std::path::Path::new(archive_dir).join(format!(
                        "{}.unreadable-{}",
                        archive_name(year, month),
                        Timestamp::now().as_offset_datetime().unix_timestamp()
                    ));
                    tokio::fs::rename(&target, &aside).await.map_err(|e| {
                        HostError::Storage(format!(
                            "an audit archive for {year:04}-{month:02} exists but won't say \
                             what it holds, and could not be moved aside: {e}"
                        ))
                    })?;
                    tracing::warn!(
                        "audit archive {}: the existing file could not be read, so it has \
                         been moved to {} and the month archived afresh",
                        archive_name(year, month),
                        aside.display()
                    );
                }
            }
        }

        // Read the first id for the header, then stream the rest in batches —
        // a log left to grow for months shouldn't need to fit in memory.
        const BATCH: u32 = 500;
        let first_id = self
            .db
            .audit_page_in_range(0, through, &month_start, &month_end, 1)
            .await
            .map_err(storage)?
            .first()
            .map_or(through, |e| e.id);
        let taken_at = Timestamp::now().to_rfc3339();

        let mut writer = ArchiveWriter::create(
            &target,
            &entry_name(year, month),
            &header(count, first_id, through, &taken_at),
        )
        .map_err(|e| HostError::Storage(format!("write audit archive: {e}")))?;

        let mut after = 0i64;
        loop {
            let batch = match self
                .db
                .audit_page_in_range(after, through, &month_start, &month_end, BATCH)
                .await
            {
                Ok(b) => b,
                Err(e) => {
                    writer.abandon();
                    return Err(storage(e));
                }
            };
            if batch.is_empty() {
                break;
            }
            after = batch.last().map_or(after, |e| e.id);
            if let Err(e) = writer.write_batch(&batch) {
                writer.abandon();
                return Err(HostError::Storage(format!("write audit archive: {e}")));
            }
        }

        let written = writer.entries_written();
        let size_bytes = writer
            .finish()
            .map_err(|e| HostError::Storage(format!("finish audit archive: {e}")))?;

        // Only now that the archive is complete and in place: clear what it
        // holds — the same range it was written from, nothing wider. A
        // failure above leaves the live log whole.
        let removed = self
            .db
            .audit_delete_in_range(through, &month_start, &month_end)
            .await
            .map_err(storage)?;
        if removed != written {
            tracing::warn!(
                "audit archive {}: archived {written} entries but cleared {removed}",
                archive_name(year, month)
            );
        }

        // Record the archiving itself, in the now-fresh log.
        let detail = format!("{written} entries, ids {first_id}-{through}");
        if let Err(e) = self
            .db
            .audit_write(
                "system",
                "archive_audit_log",
                Some(&archive_name(year, month)),
                Some(&detail),
            )
            .await
        {
            tracing::warn!("could not record the audit archive in the audit log: {e}");
        }

        Ok(Some(AdminAuditArchive {
            filename: archive_name(year, month),
            size_bytes,
            created_at: taken_at,
            entry_count: Some(written),
        }))
    }

    async fn admin_archive_due_audit_months(
        &self,
        archive_dir: &str,
        before_year: i32,
        before_month: u32,
    ) -> Result<Vec<AdminAuditArchive>, HostError> {
        let storage = |e: crate::db::StoreError| HostError::Storage(format!("{e}"));

        let Some((mut year, mut month)) = self.db.audit_oldest_month().await.map_err(storage)?
        else {
            return Ok(Vec::new()); // Empty log, or a timestamp we can't place.
        };

        let mut written = Vec::new();
        // Walk forward a month at a time, stopping at the month in progress.
        // Bounded by construction: each step advances the month, and the loop
        // only runs while it is behind `before_*`.
        while (year, month) < (before_year, before_month) {
            match self.admin_archive_audit_log(archive_dir, year, month).await {
                Ok(Some(rec)) => written.push(rec),
                // Nothing from that month — the log can have gaps.
                Ok(None) => {}
                // One month failing shouldn't stop the others: a single
                // unreadable archive would otherwise wedge the catch-up and
                // leave the log growing for good.
                Err(e) => tracing::warn!(
                    "audit archive for {year:04}-{month:02} failed, carrying on: {e}"
                ),
            }
            if month == 12 {
                year += 1;
                month = 1;
            } else {
                month += 1;
            }
        }
        Ok(written)
    }

    async fn admin_list_audit_archives(
        &self,
        archive_dir: &str,
    ) -> Result<Vec<AdminAuditArchive>, HostError> {
        crate::db::Database::admin_list_audit_archives(archive_dir)
            .await
            .map_err(|e| HostError::Storage(format!("{e}")))
    }

    async fn admin_delete_audit_archive(
        &self,
        archive_dir: &str,
        filename: &str,
    ) -> Result<(), HostError> {
        crate::db::Database::admin_delete_audit_archive(archive_dir, filename)
            .await
            .map_err(|e| match e {
                crate::db::StoreError::NotFound => HostError::NotFound(filename.to_owned()),
                e => HostError::Storage(format!("{e}")),
            })
    }

    async fn admin_stage_restore(
        &self,
        uploaded_path: &str,
        data_dir: &str,
    ) -> Result<(), HostError> {
        crate::db::Database::stage_restore(
            std::path::Path::new(uploaded_path),
            std::path::Path::new(data_dir),
        )
        .await
        .map_err(|e| HostError::Storage(format!("{e}")))
    }

    async fn admin_stage_backup_restore(
        &self,
        source_path: &str,
        data_dir: &str,
    ) -> Result<(), HostError> {
        use crate::restore_stage::{stage_copy, SourceRules, StageError, WEB_RESTORE_MAX_BYTES};
        stage_copy(
            std::path::Path::new(source_path),
            std::path::Path::new(data_dir),
            "restore_backup_",
            SourceRules {
                max_bytes: Some(WEB_RESTORE_MAX_BYTES),
                follow_symlinks: false,
            },
        )
        .await
        .map_err(|e| match e {
            StageError::NotFound => HostError::NotFound("backup not found".into()),
            StageError::NotRegularFile => HostError::PreconditionFailed(e.to_string()),
            StageError::TooLarge(m) | StageError::NoSpace(m) | StageError::Rejected(m) => {
                HostError::Storage(m)
            }
            StageError::Io(m) => HostError::Internal(m),
        })
    }

    async fn admin_trigger_backup_bundle(
        &self,
        backup_dir: &str,
        config_path: Option<&str>,
    ) -> Result<AdminBackupRecord, HostError> {
        let record = self.admin_trigger_backup(backup_dir).await?;
        let db_path = std::path::Path::new(backup_dir).join(&record.filename);
        let zip_name = record.filename.trim_end_matches(".db").to_owned() + ".zip";
        let zip_path = std::path::Path::new(backup_dir).join(&zip_name);
        let config_path = config_path
            .filter(|p| !p.is_empty())
            .map(std::path::PathBuf::from);

        let (db, entry, zip) = (db_path.clone(), record.filename.clone(), zip_path.clone());
        let bundled = tokio::task::spawn_blocking(move || {
            let db_len = std::fs::metadata(&db)?.len();
            if let Some(dir) = zip.parent() {
                crate::disk_space::ensure_free_space(dir, db_len).map_err(std::io::Error::other)?;
            }
            crate::backup_bundle::bundle_and_drop_bare(&db, &entry, config_path.as_deref(), &zip)
        })
        .await
        .map_err(|e| HostError::Storage(format!("bundling the backup: {e}")))?;

        match bundled {
            Ok(info) => Ok(AdminBackupRecord {
                filename: zip_name,
                size_bytes: info.zip_bytes,
                created_at: record.created_at,
                config_filename: info
                    .config_bytes
                    .map(|_| crate::backup_bundle::CONFIG_ENTRY.to_owned()),
                config_size_bytes: info.config_bytes,
            }),
            Err(e) => {
                // Never lose the backup that was just taken: the database-only
                // copy stays, and the caller is told it has no settings.
                tracing::warn!(
                    "backup: could not bundle the database with the config ({e}); keeping \
                     the database-only backup {}",
                    record.filename
                );
                Ok(record)
            }
        }
    }

    async fn admin_apply_staged_restore(&self, data_dir: &str) -> Result<(), HostError> {
        crate::db::Database::admin_apply_staged_restore(std::path::Path::new(data_dir))
            .await
            .map_err(|e| HostError::Storage(format!("{e}")))
    }

    async fn admin_apply_staged_restore_with(
        &self,
        data_dir: &str,
        include_config: bool,
    ) -> Result<(), HostError> {
        crate::db::Database::admin_apply_staged_restore_with(
            std::path::Path::new(data_dir),
            include_config,
        )
        .await
        .map_err(|e| HostError::Storage(format!("{e}")))
    }

    async fn admin_write_audit(
        &self,
        actor: &str,
        action: &str,
        target: Option<&str>,
        detail: Option<&str>,
    ) -> Result<(), HostError> {
        self.db
            .audit_write(actor, action, target, detail)
            .await
            .map_err(|e| HostError::Storage(format!("{e}")))
    }

    async fn admin_audit_log(
        &self,
        limit: u32,
        offset: u32,
        action_filter: Option<&str>,
    ) -> Result<Vec<bbs_plugin_api::AdminAuditEntry>, HostError> {
        self.db
            .audit_query(limit, offset, action_filter)
            .await
            .map_err(|e| HostError::Storage(format!("{e}")))
    }

    async fn admin_kill_session(&self, session_id: u64) -> Result<bool, HostError> {
        let target = SessionId::__internal_new(session_id);
        let found = self.sessions.write().await.remove(&target).is_some();
        if found {
            let _ = self.events_tx.send(DomainEvent::SessionEnded {
                session: target,
                reason: "admin_kill".into(),
            });
            info!(%target, "session forcibly ended by admin");
        }
        Ok(found)
    }

    async fn admin_update_room(
        &self,
        room_id: i64,
        description: Option<Option<String>>,
        read_only: Option<bool>,
        min_permission_level: Option<u8>,
    ) -> Result<bbs_plugin_api::AdminRoomSummary, HostError> {
        use crate::ids::RoomId;
        let rid = RoomId::new(room_id);

        let new_level = match min_permission_level {
            None => None,
            Some(0) => Some(PermissionLevel::Unvalidated),
            Some(10) => Some(PermissionLevel::User),
            Some(50) => Some(PermissionLevel::Aide),
            Some(100) => Some(PermissionLevel::Sysop),
            Some(other) => {
                return Err(HostError::PreconditionFailed(format!(
                    "unknown min_permission_level {other}"
                )))
            }
        };

        // description: None = leave alone; Some(None) = clear; Some(Some(s)) = set
        let desc_update: Option<Option<&str>> = description.as_ref().map(|inner| inner.as_deref());

        RoomStore::update(&self.db, rid, desc_update, read_only, new_level)
            .await
            .map_err(|e| HostError::Storage(format!("{e}")))?;

        let room = RoomStore::get_by_id(&self.db, rid)
            .await
            .map_err(|e| HostError::Storage(format!("{e}")))?
            .ok_or_else(|| HostError::NotFound(format!("room {room_id}")))?;

        let count = self
            .db
            .room_message_count(room_id)
            .await
            .map_err(|e| HostError::Storage(format!("{e}")))?;

        Ok(bbs_plugin_api::AdminRoomSummary {
            id: room.id.as_i64(),
            name: room.name,
            description: room.description,
            read_only: room.read_only,
            min_permission_level: room.min_permission_level as u8,
            message_count: count,
            created_at: room.created_at.to_rfc3339(),
            deletable: room_id > 5,
            locked: (2..=4).contains(&room_id),
            read_order: RoomStore::get_read_order(&self.db, rid)
                .await
                .map_err(|e| HostError::Storage(format!("{e}")))?
                .as_str()
                .to_owned(),
        })
    }

    async fn admin_set_room_read_order(
        &self,
        room_id: i64,
        read_order: &str,
    ) -> Result<bbs_plugin_api::AdminRoomSummary, HostError> {
        use crate::ids::RoomId;
        use crate::room::ReadOrder;
        let order = ReadOrder::parse(read_order).ok_or_else(|| {
            HostError::PreconditionFailed(format!(
                "unknown read_order {read_order:?}; expected \"oldest_first\" or \"newest_first\""
            ))
        })?;
        if room_id == MAIL_ROOM_ID.as_i64() {
            return Err(HostError::PreconditionFailed(
                "the Mail room has no read order".into(),
            ));
        }
        let rid = RoomId::new(room_id);
        match RoomStore::set_read_order(&self.db, rid, order).await {
            Ok(()) => {}
            Err(crate::db::StoreError::NotFound) => {
                return Err(HostError::NotFound(format!("room {room_id}")));
            }
            Err(e) => return Err(HostError::Storage(format!("{e}"))),
        }
        self.admin_list_rooms()
            .await?
            .into_iter()
            .find(|r| r.id == room_id)
            .ok_or_else(|| HostError::NotFound(format!("room {room_id}")))
    }

    async fn admin_search_messages(
        &self,
        sender: Option<&str>,
        query: Option<&str>,
        limit: u32,
    ) -> Result<Vec<bbs_plugin_api::AdminMessageRecord>, HostError> {
        let capped = limit.min(200);
        self.db
            .admin_search_messages(sender, query, capped)
            .await
            .map_err(|e| HostError::Storage(format!("{e}")))
    }

    async fn admin_get_access_policy(&self) -> Result<AdminAccessPolicy, HostError> {
        let policy = self.access_policy.read().await;
        Ok(AdminAccessPolicy {
            require_verify: policy.require_verify,
            guest_room: policy.guest_room_name.clone(),
            guest_room_id: self.guest_room_id().map(|id| id.as_i64()),
        })
    }

    async fn admin_set_require_verify(&self, require_verify: bool) -> Result<(), HostError> {
        {
            let mut policy = self.access_policy.write().await;
            policy.require_verify = require_verify;
        }
        self.persist_access_policy().await;
        Ok(())
    }

    async fn admin_set_guest_room(&self, name: Option<String>) -> Result<(), HostError> {
        {
            let mut policy = self.access_policy.write().await;
            policy.guest_room_name = name.clone();
        }
        if name.is_some() {
            self.ensure_guest_room().await.map_err(HostError::Storage)?;
        } else {
            *self.guest_room_id.write().expect("guest_room_id poisoned") = None;
        }
        self.persist_access_policy().await;
        Ok(())
    }

    async fn mesh_node_restore(
        &self,
        session: SessionId,
        pubkey: [u8; 32],
        ttl_days: u32,
    ) -> Result<Option<Username>, HostError> {
        // Look up a still-valid binding.
        let user_id = self
            .db
            .node_credentials()
            .lookup(&pubkey, ttl_days)
            .await
            .map_err(|e| HostError::Storage(format!("node_credential lookup: {e}")))?;

        let Some(user_id) = user_id else {
            return Ok(None);
        };

        // Fetch the user — bail out silently if deleted or banned.
        let user = match UserStore::get_by_id(&self.db, user_id)
            .await
            .map_err(|e| HostError::Storage(format!("get user by id: {e}")))?
        {
            Some(u) if u.status == crate::user::UserStatus::Active => u,
            _ => return Ok(None),
        };

        // Bind the session exactly like a normal login.
        UserStore::update(&self.db, user.id, None, None, None, Some(Timestamp::now()))
            .await
            .map_err(|e| HostError::Storage(format!("update last_login: {e}")))?;
        {
            let mut sessions = self.sessions.write().await;
            if let Some(r) = sessions.get_mut(&session) {
                r.username = Some(user.username.clone());
                r.user_id = Some(user.id);
                r.level = user.permission_level;
                r.workflow = Workflow::None;
                r.current_room = LOBBY_ROOM_ID;
            }
        }

        // Refresh last_auth so the TTL clock resets on each successful auto-login.
        self.db
            .node_credentials()
            .upsert(&pubkey, user_id, Timestamp::now())
            .await
            .map_err(|e| HostError::Storage(format!("node_credential upsert: {e}")))?;

        info!(%session, username = %user.username, "mesh: auto-login via stored node credential");
        Ok(Some(user.username))
    }

    async fn mesh_node_bind(&self, session: SessionId, pubkey: [u8; 32]) -> Result<(), HostError> {
        let user_id = {
            let sessions = self.sessions.read().await;
            sessions.get(&session).and_then(|r| r.user_id)
        };
        let Some(user_id) = user_id else {
            return Ok(());
        };
        self.db
            .node_credentials()
            .upsert(&pubkey, user_id, Timestamp::now())
            .await
            .map_err(|e| HostError::Storage(format!("node_credential upsert: {e}")))
    }

    async fn mesh_node_unbind(&self, pubkey: [u8; 32]) -> Result<(), HostError> {
        self.db
            .node_credentials()
            .delete(&pubkey)
            .await
            .map_err(|e| HostError::Storage(format!("node_credential delete: {e}")))
    }
}

// ── Auth helpers ──────────────────────────────────────────────────────────────

impl BbsHost {
    async fn handle_whoami(&self, session: SessionId) -> Result<Response, HostError> {
        let (username, level, current_room) = {
            let sessions = self.sessions.read().await;
            match sessions.get(&session) {
                None => return Ok(Response::Text("Unknown session.".into())),
                Some(r) => match r.username.as_ref() {
                    None => return Ok(Response::Text("Not logged in.".into())),
                    Some(u) => (u.clone(), r.level, r.current_room),
                },
            }
        };
        let room_name = RoomStore::get_by_id(&self.db, current_room)
            .await
            .ok()
            .flatten()
            .map(|r| r.name.to_string())
            .unwrap_or_else(|| format!("room:{}", current_room.as_i64()));
        Ok(Response::Text(format!(
            "Logged in as {} ({}). Current room: {}",
            username.as_str(),
            level,
            room_name
        )))
    }

    async fn handle_cancel(&self, session: SessionId) -> Result<Response, HostError> {
        let mut sessions = self.sessions.write().await;
        if let Some(r) = sessions.get_mut(&session) {
            if matches!(r.workflow, Workflow::None) {
                return Ok(Response::Text("No active workflow.".into()));
            }
            r.workflow = Workflow::None;
        }
        Ok(Response::Text("Cancelled.".into()))
    }

    async fn handle_register(
        &self,
        session: SessionId,
        raw_username: String,
    ) -> Result<Response, HostError> {
        {
            let sessions = self.sessions.read().await;
            if let Some(r) = sessions.get(&session) {
                if r.username.is_some() {
                    return Ok(Response::Error(
                        "Already logged in. Use 'logout' first.".into(),
                    ));
                }
                if !matches!(r.workflow, Workflow::None) {
                    return Ok(Response::Error(
                        "A workflow is already in progress. Type 'cancel' first.".into(),
                    ));
                }
            }
        }

        // Validate the requested username against the documented registration
        // policy and return a specific error up front, so mesh users don't fail
        // late (after the display-name/password steps). See issue #128.
        let username = match validate_new_username(&raw_username) {
            Ok(u) => u,
            Err(msg) => return Ok(Response::Error(msg)),
        };

        let existing = self
            .db
            .get_by_username(&username)
            .await
            .map_err(|e| HostError::Storage(format!("{e}")))?;
        if existing.is_some() {
            return Ok(Response::Error(format!(
                "'{username}' is taken. Try: login {username}"
            )));
        }

        let prompt = format!("Registering '{username}'. Choose a password (min 8 characters):");
        {
            let mut sessions = self.sessions.write().await;
            match sessions.get_mut(&session) {
                Some(r) => {
                    r.workflow = Workflow::Register {
                        username,
                        stage: RegisterStage::Password,
                    };
                }
                // Session unknown — likely a stale ID held by the transport after
                // a logout or server restart. Surface the error so the transport
                // can mint a fresh session and replay REGISTER. Mirrors
                // handle_login. Without this the prompt was returned while the
                // workflow write silently no-opped, so the user's first password
                // reply landed on a dead session and fell through to the
                // anonymous banner (the logout-then-register QA bug).
                None => return Err(HostError::UnknownSession(session)),
            }
        }
        Ok(Response::Prompt {
            text: prompt,
            hide_input: true,
        })
    }

    /// Authenticate `session` as `user`: set the session identity/level/room,
    /// fire `SessionAuthenticated`, and return the `LoggedIn` response. Shared by
    /// the normal login path and the forced-password-change completion. (#134)
    async fn finalize_login(
        &self,
        session: SessionId,
        user: &crate::user::User,
    ) -> Result<Response, HostError> {
        // Unverified users land in the guest room (if configured).
        let initial_room = if user.permission_level < PermissionLevel::User {
            self.guest_room_id().unwrap_or(LOBBY_ROOM_ID)
        } else {
            LOBBY_ROOM_ID
        };
        {
            let mut sessions = self.sessions.write().await;
            match sessions.get_mut(&session) {
                Some(r) => {
                    r.username = Some(user.username.clone());
                    r.user_id = Some(user.id);
                    r.level = user.permission_level;
                    r.workflow = Workflow::None;
                    r.current_room = initial_room;
                }
                // Session unknown — almost always a stale ID the transport kept
                // after a logout or server restart. Surface the error instead of
                // silently writing nothing and still reporting LoggedIn: that
                // left the transport's prefix mapping pinned to a dead session,
                // so every command after a one-shot LOGIN failed with "Unknown
                // session". Returning the error lets the transport mint a fresh
                // session and replay the command. Mirrors handle_login /
                // handle_workflow_reply (and the handle_register fix, 50966ab).
                None => return Err(HostError::UnknownSession(session)),
            }
        }
        let _ = self.events_tx.send(DomainEvent::SessionAuthenticated {
            session,
            user: user.username.clone(),
        });
        Ok(Response::LoggedIn {
            user: user.username.clone(),
        })
    }

    /// If `username` is within its login-backoff window, return the seconds
    /// remaining; otherwise `None`. Lets callers reject immediately instead of
    /// sleeping on the hot path (see `handle_login_oneshot`). Reads the same
    /// counter `record_login_failure` writes.
    async fn check_login_throttle(&self, username: &str) -> Option<u64> {
        let map = self.login_failures.lock().await;
        let (count, last) = map.get(username)?;
        // Same backoff curve as record_login_failure: 2,4,8,16,30 s (capped).
        let backoff = u64::min(2u64.saturating_pow(*count), 30);
        let elapsed = last.elapsed().as_secs();
        (elapsed < backoff).then_some(backoff - elapsed)
    }

    /// Record a failed login for `username` and return the resulting backoff
    /// window (secs). The counter is global per username so parallel sessions
    /// can't bypass it; entries reset after 10 minutes idle and the map is
    /// hard-capped. Shared by the interactive login workflow and the one-shot
    /// login path (see `check_login_throttle`).
    async fn record_login_failure(&self, username: &str) -> u64 {
        let mut map = self.login_failures.lock().await;
        // Evict stale entries before inserting to bound map size — keeps memory
        // O(active_usernames). Hard cap prevents unbounded growth even if
        // eviction somehow misses entries.
        const MAX_FAILURE_ENTRIES: usize = 1_000;
        if map.len() >= MAX_FAILURE_ENTRIES {
            map.retain(|_, (_, t)| t.elapsed().as_secs() <= 600);
            if map.len() >= MAX_FAILURE_ENTRIES {
                map.clear();
            }
        }
        let entry = map
            .entry(username.to_owned())
            .or_insert((0, Instant::now()));
        // Stale entries (>10 min) reset the counter.
        if entry.1.elapsed().as_secs() > 600 {
            *entry = (0, Instant::now());
        }
        entry.0 += 1;
        entry.1 = Instant::now();
        let failures = entry.0;
        // Exponential backoff: 2, 4, 8, 16, 30 s (capped).
        u64::min(2u64.saturating_pow(failures), 30)
    }

    /// Resolve `user`'s suspension state at the point of a successful
    /// password verification (supply-drop-bbs-ax3 / #280) — deliberately
    /// checked only *after* the password is known correct, not merely from
    /// a username lookup, so a suspension message is never disclosed to a
    /// caller who hasn't proven they know the account's own credentials.
    /// This mirrors the "don't reveal whether the account exists" posture
    /// the generic "Login failed." already has for a wrong username; it
    /// would be a weaker version of that same protection to hand out
    /// suspension status for free at the username-entry stage.
    ///
    /// Callers must only call this with `user.status == Banned` — it
    /// doesn't itself re-check that, only distinguishes a timeout from a
    /// permanent ban within it. The interactive/one-shot login handlers
    /// below are the two callers, and each documents exactly how they
    /// combine this with the `status == Banned` gate.
    ///
    /// A timeout that has already elapsed is auto-reactivated (status back
    /// to `Active`, `suspended_until` cleared) as a side effect of this
    /// call, and `Allowed`'s `User` reflects that so the caller doesn't
    /// finalize a login against a stale in-memory `Banned` status.
    async fn resolve_suspension(
        &self,
        user: crate::user::User,
    ) -> Result<LoginSuspensionCheck, HostError> {
        let Some(until) = user.suspended_until else {
            return Ok(LoginSuspensionCheck::PermanentlyBanned);
        };
        // Read the clock once: the expiry check and the days remaining must
        // agree on what "now" is, even if the wall clock steps between two reads.
        let now = Timestamp::now();
        if now >= until {
            // One conditional statement: the account is reactivated only if it
            // is still in this expired timeout. Two separate writes could
            // reactivate an account a sysop had re-suspended or banned since
            // it was read, or leave it Active with the expiry still set.
            let ended = UserStore::end_expired_suspension(&self.db, user.id, now)
                .await
                .map_err(|e| HostError::Storage(format!("{e}")))?;
            if ended {
                let mut user = user;
                user.status = UserStatus::Active;
                user.suspended_until = None;
                return Ok(LoginSuspensionCheck::Allowed(user));
            }
            // The row changed since it was read. Go by what it is now, and
            // refuse if it can't be read.
            let fresh = UserStore::get_by_id(&self.db, user.id)
                .await
                .map_err(|e| HostError::Storage(format!("{e}")))?;
            return Ok(match fresh {
                Some(u) if u.status == UserStatus::Active => LoginSuspensionCheck::Allowed(u),
                Some(u) if u.status == UserStatus::Banned => match u.suspended_until {
                    Some(until) => LoginSuspensionCheck::Suspended {
                        days_remaining: suspension_days_remaining(until, now),
                    },
                    None => LoginSuspensionCheck::PermanentlyBanned,
                },
                _ => LoginSuspensionCheck::PermanentlyBanned,
            });
        }
        Ok(LoginSuspensionCheck::Suspended {
            days_remaining: suspension_days_remaining(until, now),
        })
    }

    /// Create `username` with `password`, attach the new account to `session`,
    /// log them in, and fire the registration side-effects (first-user → Sysop,
    /// sysop notification DMs). Shared by the interactive Confirm step and the
    /// one-shot `REGISTER <user> <password>` path. The caller must have already
    /// validated the username and confirmed it is currently free.
    async fn create_user_and_login(
        &self,
        session: SessionId,
        username: &Username,
        password: &str,
    ) -> Result<Response, HostError> {
        let now = Timestamp::now();
        // Promote the very first registrant to Sysop so the system isn't stuck
        // with no one able to validate new users.
        let is_first = UserStore::list(&self.db, None, 1, 0)
            .await
            .map_err(|e| HostError::Storage(format!("list users: {e}")))?
            .is_empty();
        let initial_level = if is_first {
            PermissionLevel::Sysop
        } else {
            PermissionLevel::Unvalidated
        };
        // Display name defaults to the username (stored as NULL); set via PROFILE.
        let user_id = match UserStore::create(&self.db, username, None, initial_level, now).await {
            Ok(id) => id,
            Err(crate::db::StoreError::Conflict(_)) => {
                // Clears the Register workflow on the interactive Confirm path;
                // a no-op on the one-shot path (no workflow is active there).
                self.clear_workflow(session).await;
                return Ok(Response::Error(format!(
                    "'{username}' was just taken. Try: register <different_username>"
                )));
            }
            Err(e) => return Err(HostError::Storage(format!("create user: {e}"))),
        };
        self.db
            .credentials()
            .set_password(user_id, password, now)
            .await
            .map_err(|e| HostError::Storage(format!("set password: {e}")))?;

        {
            // Unvalidated users land in the guest room (if configured); sysop /
            // first-user lands in Lobby as usual.
            let initial_room = if initial_level < PermissionLevel::User {
                self.guest_room_id().unwrap_or(LOBBY_ROOM_ID)
            } else {
                LOBBY_ROOM_ID
            };
            let mut sessions = self.sessions.write().await;
            match sessions.get_mut(&session) {
                Some(r) => {
                    r.username = Some(username.clone());
                    r.user_id = Some(user_id);
                    r.level = initial_level;
                    r.workflow = Workflow::None;
                    r.current_room = initial_room;
                }
                // Session vanished (stale ID after logout/restart). The account
                // is already persisted; surface the error so the transport
                // refreshes the session and replays, rather than reporting
                // LoggedIn on a dead session. See finalize_login for the full
                // rationale (the one-shot session-squash bug).
                None => return Err(HostError::UnknownSession(session)),
            }
        }
        let _ = self.events_tx.send(DomainEvent::UserCreated {
            user: username.clone(),
        });
        if is_first {
            info!(%session, %username, "first registration — promoted to Sysop");
        } else {
            info!(%session, %username, "registration complete — awaiting validation");

            // DM every active sysop so they know there's a new user waiting to
            // be validated (or banned).
            let sysops: Vec<crate::user::User> = UserStore::list(&self.db, None, 200, 0)
                .await
                .unwrap_or_default()
                .into_iter()
                .filter(|u| {
                    u.permission_level == PermissionLevel::Sysop
                        && u.status == crate::user::UserStatus::Active
                })
                .collect();

            if !sysops.is_empty() {
                let dm_ts = Timestamp::now();
                let dm_body = format!(
                    "New user registered: {username}\nV {username} to verify, B {username} to ban."
                );
                let bbs_sender = Username::__internal_system("bbs");
                for sysop in sysops {
                    let _ = MessageStore::post_direct(
                        &self.db,
                        &bbs_sender,
                        &sysop.username,
                        &dm_body,
                        dm_ts,
                    )
                    .await;
                }
            }
        }
        Ok(Response::LoggedIn {
            user: username.clone(),
        })
    }

    /// One-shot registration: validate, create, and log in from a single
    /// `REGISTER <user> <password>` message — no password prompt/confirmation.
    /// Fewer round-trips dramatically improves success on lossy multi-hop links.
    async fn handle_register_oneshot(
        &self,
        session: SessionId,
        raw_username: String,
        password: Secret,
    ) -> Result<Response, HostError> {
        {
            let sessions = self.sessions.read().await;
            match sessions.get(&session) {
                Some(r) => {
                    if r.username.is_some() {
                        return Ok(Response::Error(
                            "Already logged in. Use 'logout' first.".into(),
                        ));
                    }
                    if !matches!(r.workflow, Workflow::None) {
                        return Ok(Response::Error(
                            "A workflow is already in progress. Type 'cancel' first.".into(),
                        ));
                    }
                }
                // Stale session — reject before creating the account, so the
                // transport refreshes and replays on a fresh session. Surfacing
                // this only after create_user_and_login would persist the
                // account, then the replay would bounce off "username taken".
                None => return Err(HostError::UnknownSession(session)),
            }
        }

        let username = match validate_new_username(&raw_username) {
            Ok(u) => u,
            Err(msg) => return Ok(Response::Error(msg)),
        };
        // Password rule mirrors the interactive flow (min 8). No confirmation
        // step: the single message can't be typo-confirmed, and re-prompting
        // would reintroduce the round-trip this path exists to avoid.
        if password.expose().chars().count() < 8 {
            return Ok(Response::Error(
                "Password must be at least 8 characters. Not registered.".into(),
            ));
        }
        let existing = self
            .db
            .get_by_username(&username)
            .await
            .map_err(|e| HostError::Storage(format!("{e}")))?;
        if existing.is_some() {
            return Ok(Response::Error(format!(
                "'{username}' is taken. Try: login {username} <password>"
            )));
        }

        self.create_user_and_login(session, &username, password.expose())
            .await
    }

    /// One-shot login: authenticate and log in from a single
    /// `LOGIN <user> <password>` message — no password prompt. A temp-password
    /// account (sysop `.PW` reset) still drops into the forced change-password
    /// prompt, which can't be collapsed into one message.
    async fn handle_login_oneshot(
        &self,
        session: SessionId,
        username: Username,
        password: Secret,
    ) -> Result<Response, HostError> {
        {
            let sessions = self.sessions.read().await;
            match sessions.get(&session) {
                Some(r) => {
                    if r.username.is_some() {
                        return Ok(Response::Error(
                            "Already logged in. Use 'logout' first.".into(),
                        ));
                    }
                    if !matches!(r.workflow, Workflow::None) {
                        return Ok(Response::Error(
                            "A workflow is already in progress. Type 'cancel' first.".into(),
                        ));
                    }
                }
                // Stale session (e.g. the transport kept the prefix mapping
                // after a logout). Surface the error so the transport mints a
                // fresh session and replays, instead of authenticating against
                // a dead session and reporting LoggedIn while writing nothing —
                // the one-shot session-squash bug.
                None => return Err(HostError::UnknownSession(session)),
            }
        }

        // Throttle BEFORE verifying, and reject *immediately* rather than sleeping
        // on the hot path: the mesh event loop awaits process_command serially, so
        // a blocking sleep here would stall all traffic on the node — and one-shot
        // login is a single stateless message, trivially scripted. The backoff
        // window is shared with the interactive flow via `record_login_failure`.
        if let Some(wait) = self.check_login_throttle(username.as_str()).await {
            return Ok(Response::Error(format!(
                "Too many login attempts. Try again in {wait}s."
            )));
        }

        let user = self
            .db
            .get_by_username(&username)
            .await
            .map_err(|e| HostError::Storage(format!("{e}")))?;
        // Deleted, or Active-but-wrong-password below, both fall through to
        // the same generic failure — don't reveal whether the account
        // exists. A Banned account (permanent or suspended) is NOT rejected
        // here: its password still needs to verify before a suspension
        // message can be disclosed (supply-drop-bbs-ax3 / #280) — see
        // resolve_suspension's doc comment for why.
        let user = match user {
            Some(u) if matches!(u.status, UserStatus::Active | UserStatus::Banned) => u,
            _ => return Ok(Response::Error("Login failed.".into())),
        };

        let ok = self
            .db
            .credentials()
            .verify_password(user.id, password.expose(), Timestamp::now())
            .await
            .map_err(|e| HostError::Storage(format!("verify password: {e}")))?;

        if !ok {
            let backoff = self.record_login_failure(username.as_str()).await;
            warn!(%session, %username, backoff, "one-shot login failed: wrong password");
            return Ok(Response::Error("Login failed.".into()));
        }

        let user = if user.status == UserStatus::Banned {
            match self.resolve_suspension(user).await? {
                LoginSuspensionCheck::Allowed(u) => u,
                LoginSuspensionCheck::Suspended { days_remaining } => {
                    return Ok(Response::Error(format!(
                        "You have been suspended for {days_remaining} more day(s)."
                    )));
                }
                LoginSuspensionCheck::PermanentlyBanned => {
                    return Ok(Response::Error("Login failed.".into()));
                }
            }
        } else {
            user
        };

        // Success: clear failures, stamp last_login.
        self.login_failures.lock().await.remove(username.as_str());
        UserStore::update(&self.db, user.id, None, None, None, Some(Timestamp::now()))
            .await
            .map_err(|e| HostError::Storage(format!("update last_login: {e}")))?;

        // Temp-password accounts must choose a new password before completing —
        // that step is inherently interactive, so drop into the prompt. (#134)
        let must_change = self
            .db
            .credentials()
            .must_change_password(user.id)
            .await
            .map_err(|e| HostError::Storage(format!("must_change lookup: {e}")))?;
        if must_change {
            let mut sessions = self.sessions.write().await;
            match sessions.get_mut(&session) {
                Some(r) => {
                    r.workflow = Workflow::ForceChangePassword {
                        username: username.clone(),
                        user_id: user.id,
                        stage: ForcePwdStage::EnterNew,
                    };
                }
                // Stale session — don't return a prompt the transport would
                // arm against a dead session. Surface the error so it refreshes
                // and replays. See finalize_login for the full rationale.
                None => return Err(HostError::UnknownSession(session)),
            }
            return Ok(Response::Prompt {
                text: "Your password was reset by an operator. \
                       Choose a new password (min 8 characters):"
                    .into(),
                hide_input: true,
            });
        }

        info!(%session, %username, "one-shot login successful");
        self.finalize_login(session, &user).await
    }

    async fn handle_login(
        &self,
        session: SessionId,
        username: Username,
    ) -> Result<Response, HostError> {
        {
            let sessions = self.sessions.read().await;
            if let Some(r) = sessions.get(&session) {
                if r.username.is_some() {
                    return Ok(Response::Error(
                        "Already logged in. Use 'logout' first.".into(),
                    ));
                }
                if !matches!(r.workflow, Workflow::None) {
                    return Ok(Response::Error(
                        "A workflow is already in progress. Type 'cancel' first.".into(),
                    ));
                }
            }
        }

        let user = self
            .db
            .get_by_username(&username)
            .await
            .map_err(|e| HostError::Storage(format!("{e}")))?;
        // A Banned account (permanent or suspended) is deliberately NOT
        // rejected here, at the username-entry stage — same rationale as
        // the one-shot login path: a suspension message must not be
        // disclosed before the password is known to be correct (see
        // resolve_suspension's doc comment). It's gated for real in the
        // Workflow::Login password-reply arm below.
        match user {
            Some(u) if matches!(u.status, UserStatus::Active | UserStatus::Banned) => {}
            _ => return Ok(Response::Error("Login failed.".into())),
        }

        let prompt = format!("Enter the password for '{username}':");
        {
            let mut sessions = self.sessions.write().await;
            match sessions.get_mut(&session) {
                Some(r) => {
                    r.workflow = Workflow::Login {
                        username,
                        attempts: 0,
                    }
                }
                // Session unknown — likely a stale ID held by the transport
                // after a server restart. Surface the error so the transport
                // can mint a fresh session and retry.
                None => return Err(HostError::UnknownSession(session)),
            }
        }
        Ok(Response::Prompt {
            text: prompt,
            hide_input: true,
        })
    }

    /// Whether `session` is on a radio transport (MeshCore / Meshtastic). One-shot
    /// auth and its help are offered only on radio, where avoiding a prompt
    /// round-trip matters; the CLI keeps the interactive (hidden-input) flow.
    async fn session_on_radio(&self, session: SessionId) -> bool {
        let sessions = self.sessions.read().await;
        sessions
            .get(&session)
            .map(|r| matches!(r.transport.as_str(), "meshcore" | "meshtastic"))
            .unwrap_or(false)
    }

    /// Clear any in-progress workflow for `session` (best-effort; a missing
    /// session is a no-op). Used when a command escapes an active workflow.
    async fn clear_workflow(&self, session: SessionId) {
        let mut sessions = self.sessions.write().await;
        if let Some(r) = sessions.get_mut(&session) {
            r.workflow = Workflow::None;
        }
    }

    async fn handle_workflow_reply(
        &self,
        session: SessionId,
        reply: String,
    ) -> Result<Response, HostError> {
        let workflow = {
            let sessions = self.sessions.read().await;
            match sessions.get(&session) {
                Some(r) => r.workflow.clone(),
                None => return Err(HostError::UnknownSession(session)),
            }
        };

        // While registering or logging in, a re-sent REGISTER/LOGIN command must
        // restart that flow rather than be captured as a field value (e.g. a
        // password). On a lossy mesh link a prompt is easily lost, so a confused
        // user retypes the command — and previously it was silently swallowed,
        // corrupting the account (username vs display name, garbage password).
        // Deliberately limited to REGISTER/LOGIN: other words may be a legitimate
        // password and must not be reinterpreted. CANCEL/STOP already break out
        // upstream in the transport parser.
        if matches!(workflow, Workflow::Register { .. } | Workflow::Login { .. }) {
            match auth_escape(&reply) {
                Some(AuthEscape::Register { username, password }) => {
                    self.clear_workflow(session).await;
                    return match password {
                        Some(pw) => {
                            self.handle_register_oneshot(session, username, pw.into())
                                .await
                        }
                        None => self.handle_register(session, username).await,
                    };
                }
                Some(AuthEscape::Login { username, password }) => {
                    self.clear_workflow(session).await;
                    return match password {
                        Some(pw) => {
                            self.handle_login_oneshot(session, username, pw.into())
                                .await
                        }
                        None => self.handle_login(session, username).await,
                    };
                }
                None => {}
            }
        }

        match workflow {
            Workflow::None => Ok(Response::Error("No active workflow. Type 'H'.".into())),

            // ── Registration ─────────────────────────────────────────────────
            Workflow::Register {
                username,
                stage: RegisterStage::Password,
            } => {
                if reply.chars().count() < 8 {
                    return Ok(Response::Prompt {
                        text: format!(
                            "Password for '{username}' must be at least 8 characters. Try again:"
                        ),
                        hide_input: true,
                    });
                }
                let prompt = format!("Confirm the password for '{username}':");
                let mut sessions = self.sessions.write().await;
                if let Some(r) = sessions.get_mut(&session) {
                    r.workflow = Workflow::Register {
                        username,
                        stage: RegisterStage::Confirm { password: reply },
                    };
                }
                Ok(Response::Prompt {
                    text: prompt,
                    hide_input: true,
                })
            }

            Workflow::Register {
                username,
                stage: RegisterStage::Confirm { password },
            } => {
                if reply != password {
                    let prompt =
                        format!("Passwords didn't match. Choose a password for '{username}':");
                    let mut sessions = self.sessions.write().await;
                    if let Some(r) = sessions.get_mut(&session) {
                        r.workflow = Workflow::Register {
                            username,
                            stage: RegisterStage::Password,
                        };
                    }
                    return Ok(Response::Prompt {
                        text: prompt,
                        hide_input: true,
                    });
                }
                self.create_user_and_login(session, &username, &password)
                    .await
            }

            // ── Login ────────────────────────────────────────────────────────
            Workflow::Login { username, attempts } => {
                let user = self
                    .db
                    .get_by_username(&username)
                    .await
                    .map_err(|e| HostError::Storage(format!("{e}")))?;
                let user = match user {
                    None => {
                        let mut sessions = self.sessions.write().await;
                        if let Some(r) = sessions.get_mut(&session) {
                            r.workflow = Workflow::None;
                        }
                        return Ok(Response::Error("Account no longer exists.".into()));
                    }
                    Some(u) => u,
                };

                let ok = self
                    .db
                    .credentials()
                    .verify_password(user.id, &reply, Timestamp::now())
                    .await
                    .map_err(|e| HostError::Storage(format!("verify password: {e}")))?;

                if ok {
                    // Password verified — now, and only now, it's safe to
                    // disclose a suspension (supply-drop-bbs-ax3 / #280).
                    // See resolve_suspension's doc comment.
                    let user = if user.status == UserStatus::Banned {
                        match self.resolve_suspension(user).await? {
                            LoginSuspensionCheck::Allowed(u) => u,
                            LoginSuspensionCheck::Suspended { days_remaining } => {
                                let mut sessions = self.sessions.write().await;
                                if let Some(r) = sessions.get_mut(&session) {
                                    r.workflow = Workflow::None;
                                }
                                return Ok(Response::Error(format!(
                                    "You have been suspended for {days_remaining} more day(s)."
                                )));
                            }
                            LoginSuspensionCheck::PermanentlyBanned => {
                                let mut sessions = self.sessions.write().await;
                                if let Some(r) = sessions.get_mut(&session) {
                                    r.workflow = Workflow::None;
                                }
                                return Ok(Response::Error("Login failed.".into()));
                            }
                        }
                    } else {
                        user
                    };

                    // Clear failure count on success.
                    self.login_failures.lock().await.remove(username.as_str());
                    UserStore::update(&self.db, user.id, None, None, None, Some(Timestamp::now()))
                        .await
                        .map_err(|e| HostError::Storage(format!("update last_login: {e}")))?;

                    // If a sysop reset this account to a temporary password, hold
                    // the login and require a new password before completing. (#134)
                    let must_change = self
                        .db
                        .credentials()
                        .must_change_password(user.id)
                        .await
                        .map_err(|e| HostError::Storage(format!("must_change lookup: {e}")))?;
                    if must_change {
                        let mut sessions = self.sessions.write().await;
                        if let Some(r) = sessions.get_mut(&session) {
                            r.workflow = Workflow::ForceChangePassword {
                                username: username.clone(),
                                user_id: user.id,
                                stage: ForcePwdStage::EnterNew,
                            };
                        }
                        return Ok(Response::Prompt {
                            text: "Your password was reset by an operator. \
                                   Choose a new password (min 8 characters):"
                                .into(),
                            hide_input: true,
                        });
                    }

                    info!(%session, %username, "login successful");
                    self.finalize_login(session, &user).await
                } else {
                    let delay_secs = self.record_login_failure(username.as_str()).await;
                    warn!(%session, %username, delay_secs, "login failed: wrong password");
                    tokio::time::sleep(std::time::Duration::from_secs(delay_secs)).await;

                    let new_attempts = attempts + 1;
                    if new_attempts >= 3 {
                        let mut sessions = self.sessions.write().await;
                        if let Some(r) = sessions.get_mut(&session) {
                            r.workflow = Workflow::None;
                        }
                        Ok(Response::Error(
                            "Too many failed attempts. Type 'login <username>' to try again."
                                .into(),
                        ))
                    } else {
                        let remaining = 3 - new_attempts;
                        let mut sessions = self.sessions.write().await;
                        if let Some(r) = sessions.get_mut(&session) {
                            r.workflow = Workflow::Login {
                                username,
                                attempts: new_attempts,
                            };
                        }
                        Ok(Response::Prompt {
                            text: format!(
                                "Incorrect password ({remaining} attempt(s) remaining). Try again:"
                            ),
                            hide_input: true,
                        })
                    }
                }
            }

            // ── Message composition ──────────────────────────────────────────
            Workflow::Compose {
                room_id,
                stage: ComposeStage::AwaitingRecipient,
            } => {
                match Username::new(reply.trim()) {
                    Ok(recipient) => {
                        // Verify recipient exists.
                        let exists = self
                            .db
                            .get_by_username(&recipient)
                            .await
                            .map_err(|e| HostError::Storage(format!("{e}")))?
                            .is_some();
                        if !exists {
                            // Stay in AwaitingRecipient.
                            let mut sessions = self.sessions.write().await;
                            if let Some(r) = sessions.get_mut(&session) {
                                r.workflow = Workflow::Compose {
                                    room_id,
                                    stage: ComposeStage::AwaitingRecipient,
                                };
                            }
                            return Ok(Response::Prompt {
                                text: format!(
                                    "User '{}' not found. Enter recipient username:",
                                    reply.trim()
                                ),
                                hide_input: false,
                            });
                        }
                        let mut sessions = self.sessions.write().await;
                        if let Some(r) = sessions.get_mut(&session) {
                            r.workflow = Workflow::Compose {
                                room_id,
                                stage: ComposeStage::AwaitingBody {
                                    recipient: Some(recipient),
                                },
                            };
                        }
                        Ok(Response::Prompt {
                            text: "Enter your message:".into(),
                            hide_input: false,
                        })
                    }
                    Err(_) => {
                        let mut sessions = self.sessions.write().await;
                        if let Some(r) = sessions.get_mut(&session) {
                            r.workflow = Workflow::Compose {
                                room_id,
                                stage: ComposeStage::AwaitingRecipient,
                            };
                        }
                        Ok(Response::Prompt {
                            text: "Invalid username. Enter recipient username:".into(),
                            hide_input: false,
                        })
                    }
                }
            }

            Workflow::Compose {
                room_id,
                stage: ComposeStage::AwaitingBody { recipient },
            } => {
                // Both E paths (inline and multi-step) end in a staged draft
                // that needs "." to confirm; an empty body re-prompts and
                // leaves the workflow as it is.
                self.stage_draft(session, room_id, recipient, &reply).await
            }

            // ── Draft confirmation ────────────────────────────────────────────
            Workflow::Compose {
                stage: ComposeStage::AwaitingConfirmation { recipient, body },
                ..
            } => {
                if reply.trim().eq_ignore_ascii_case("c") {
                    // Abandon the draft: nothing is posted and the user is back at
                    // the command prompt. (`CANCEL` also works, upstream of this.)
                    // One edge: a step-by-step draft whose whole body is "c",
                    // re-sent because the send prompt was lost, arrives here and
                    // cancels. Accepted; the reply says nothing was sent.
                    let mut sessions = self.sessions.write().await;
                    if let Some(r) = sessions.get_mut(&session) {
                        r.workflow = Workflow::None;
                        // Like a successful post, arm the retry slot: on a lossy
                        // link the "Cancelled" reply can be lost, and a re-sent
                        // `C` (or `.`) should hear the same answer rather than
                        // "Usage" or "Unknown command".
                        r.last_post_confirmation = Some(CANCELLED_DRAFT.to_owned());
                    }
                    return Ok(Response::Text(CANCELLED_DRAFT.into()));
                }
                if reply.trim() != "." {
                    // Re-show the staged draft — the confirmation prompt may have
                    // been lost on the first send.
                    let preview = draft_preview(
                        recipient.as_ref(),
                        &body,
                        self.session_on_radio(session).await,
                    );
                    // The workflow state is left as it is: rewriting it from
                    // this snapshot could resurrect a draft a concurrent "."
                    // has just claimed.
                    return Ok(Response::Prompt {
                        text: preview,
                        hide_input: false,
                    });
                }

                // "." received — post the staged message.
                let sender = {
                    let sessions = self.sessions.read().await;
                    sessions
                        .get(&session)
                        .and_then(|r| r.username.clone())
                        .ok_or(HostError::NotAuthenticated)?
                };

                // Claim the draft atomically. `workflow` above is a snapshot
                // taken before any lock was held, so two concurrent "." replies
                // would both see AwaitingConfirmation and both post. Under one
                // write lock, exactly one caller swaps the draft out for
                // Workflow::None and takes it; the other finds nothing to
                // confirm and hears the idempotent last confirmation (#107).
                let claimed = {
                    let mut sessions = self.sessions.write().await;
                    let r = sessions
                        .get_mut(&session)
                        .ok_or(HostError::UnknownSession(session))?;
                    if matches!(
                        r.workflow,
                        Workflow::Compose {
                            stage: ComposeStage::AwaitingConfirmation { .. },
                            ..
                        }
                    ) {
                        match std::mem::replace(&mut r.workflow, Workflow::None) {
                            Workflow::Compose {
                                room_id,
                                stage: ComposeStage::AwaitingConfirmation { recipient, body },
                            } => Ok((room_id, recipient, body)),
                            _ => unreachable!("checked just above under the same lock"),
                        }
                    } else {
                        Err(r.last_post_confirmation.clone())
                    }
                };
                let (room_id, recipient, body) = match claimed {
                    Ok(draft) => draft,
                    Err(Some(confirmation)) => return Ok(Response::Text(confirmation)),
                    Err(None) => {
                        return Ok(Response::Error("Nothing to confirm. Type 'H'.".into()))
                    }
                };

                // Mail needs a recipient; never write a public row into the
                // Mail room (the Mail view would not show it).
                if recipient.is_none() && room_id == MAIL_ROOM_ID {
                    return Ok(Response::Error(
                        "No recipient for this message. Use E @user text.".into(),
                    ));
                }

                let now = Timestamp::now();
                // Mail (a direct recipient) gets a mail-specific confirmation so
                // the sender knows they used the private-mail path, not a public
                // room (#121); room posts keep "Message posted."
                let posted = if let Some(ref rcpt) = recipient {
                    self.db
                        .post_direct(&sender, rcpt, &body, now)
                        .await
                        .map(|mid| {
                            (
                                mid,
                                MessageRecipient::Direct(rcpt.clone()),
                                format!("Mail sent to {}.", rcpt.as_str()),
                            )
                        })
                        .map_err(|e| HostError::Storage(format!("post_direct: {e}")))
                } else {
                    self.db
                        .post_to_room(room_id, &sender, &body, now)
                        .await
                        .map(|mid| {
                            (
                                mid,
                                MessageRecipient::Room(room_id.as_i64().to_string()),
                                "Message posted.".to_owned(),
                            )
                        })
                        .map_err(|e| HostError::Storage(format!("post_to_room: {e}")))
                };
                let (msg_id, event_recipient, confirmation) = match posted {
                    Ok(t) => t,
                    Err(e) => {
                        // The post failed: put the draft back (unless the
                        // session has moved on) so the user can retry with ".".
                        let mut sessions = self.sessions.write().await;
                        if let Some(r) = sessions.get_mut(&session) {
                            if matches!(r.workflow, Workflow::None) {
                                r.workflow = Workflow::Compose {
                                    room_id,
                                    stage: ComposeStage::AwaitingConfirmation { recipient, body },
                                };
                            }
                        }
                        return Err(e);
                    }
                };
                let _ = self.events_tx.send(DomainEvent::MessagePosted {
                    sender,
                    recipient: event_recipient,
                    message_id: msg_id.as_i64() as u64,
                });
                {
                    let mut sessions = self.sessions.write().await;
                    if let Some(r) = sessions.get_mut(&session) {
                        // Arm idempotent re-confirm: a re-sent bare `.` re-emits
                        // this same confirmation rather than erroring (#107).
                        r.last_post_confirmation = Some(confirmation.clone());
                    }
                }
                Ok(Response::Text(confirmation))
            }

            // ── Profile edit ─────────────────────────────────────────────────
            Workflow::EditProfile => {
                let (_, user_id, _, _) = match self.session_auth(session).await {
                    Ok(t) => t,
                    Err(r) => return Ok(r),
                };

                let trimmed = reply.trim();
                let display_name: Option<Option<&str>> = if trimmed == "-" {
                    Some(None) // clear display name
                } else if trimmed.is_empty() {
                    None // no change
                } else {
                    if let Err(e) = crate::user::User::validate_display_name(trimmed) {
                        return Ok(Response::Prompt {
                            text: format!("Invalid display name: {e}. Try again (- to clear):"),
                            hide_input: false,
                        });
                    }
                    Some(Some(trimmed))
                };

                if display_name.is_none() {
                    let mut sessions = self.sessions.write().await;
                    if let Some(r) = sessions.get_mut(&session) {
                        r.workflow = Workflow::None;
                    }
                    return Ok(Response::Text("No change made.".into()));
                }

                UserStore::update(
                    &self.db,
                    user_id,
                    display_name.map(|d| d.map(|s| s as &str)),
                    None,
                    None,
                    None,
                )
                .await
                .map_err(|e| HostError::Storage(format!("update profile: {e}")))?;

                {
                    let mut sessions = self.sessions.write().await;
                    if let Some(r) = sessions.get_mut(&session) {
                        r.workflow = Workflow::None;
                    }
                }
                Ok(Response::Text("Display name updated.".into()))
            }

            // ── Password change ──────────────────────────────────────────────
            Workflow::ChangePassword {
                stage: ChangePwdStage::VerifyOld { attempts },
            } => {
                let (_, user_id, _, _) = match self.session_auth(session).await {
                    Ok(t) => t,
                    Err(r) => return Ok(r),
                };
                let now = Timestamp::now();
                let ok = self
                    .db
                    .credentials()
                    .verify_password(user_id, &reply, now)
                    .await
                    .map_err(|e| HostError::Storage(format!("verify_password: {e}")))?;

                if ok {
                    let mut sessions = self.sessions.write().await;
                    if let Some(r) = sessions.get_mut(&session) {
                        r.workflow = Workflow::ChangePassword {
                            stage: ChangePwdStage::EnterNew,
                        };
                    }
                    Ok(Response::Prompt {
                        text: "New password (min 8 characters):".into(),
                        hide_input: true,
                    })
                } else {
                    let new_attempts = attempts + 1;
                    if new_attempts >= 3 {
                        let mut sessions = self.sessions.write().await;
                        if let Some(r) = sessions.get_mut(&session) {
                            r.workflow = Workflow::None;
                        }
                        Ok(Response::Error(
                            "Too many failed attempts. Password not changed.".into(),
                        ))
                    } else {
                        let mut sessions = self.sessions.write().await;
                        if let Some(r) = sessions.get_mut(&session) {
                            r.workflow = Workflow::ChangePassword {
                                stage: ChangePwdStage::VerifyOld {
                                    attempts: new_attempts,
                                },
                            };
                        }
                        Ok(Response::Prompt {
                            text: "Incorrect password. Current password:".into(),
                            hide_input: true,
                        })
                    }
                }
            }

            Workflow::ChangePassword {
                stage: ChangePwdStage::EnterNew,
            } => {
                if reply.chars().count() < 8 {
                    return Ok(Response::Prompt {
                        text: "Too short (min 8 characters). New password:".into(),
                        hide_input: true,
                    });
                }
                let mut sessions = self.sessions.write().await;
                if let Some(r) = sessions.get_mut(&session) {
                    r.workflow = Workflow::ChangePassword {
                        stage: ChangePwdStage::ConfirmNew {
                            new_password: reply,
                        },
                    };
                }
                Ok(Response::Prompt {
                    text: "Confirm new password:".into(),
                    hide_input: true,
                })
            }

            Workflow::ChangePassword {
                stage: ChangePwdStage::ConfirmNew { new_password },
            } => {
                if reply != new_password {
                    let mut sessions = self.sessions.write().await;
                    if let Some(r) = sessions.get_mut(&session) {
                        r.workflow = Workflow::ChangePassword {
                            stage: ChangePwdStage::EnterNew,
                        };
                    }
                    return Ok(Response::Prompt {
                        text: "Passwords don't match. New password:".into(),
                        hide_input: true,
                    });
                }
                let (_, user_id, _, _) = match self.session_auth(session).await {
                    Ok(t) => t,
                    Err(r) => return Ok(r),
                };
                let now = Timestamp::now();
                self.db
                    .credentials()
                    .set_password(user_id, &new_password, now)
                    .await
                    .map_err(|e| HostError::Storage(format!("set_password: {e}")))?;
                {
                    let mut sessions = self.sessions.write().await;
                    if let Some(r) = sessions.get_mut(&session) {
                        r.workflow = Workflow::None;
                    }
                }
                info!(%session, "user changed password");
                Ok(Response::Text("Password changed successfully.".into()))
            }

            // ── Forced password change at login after a sysop reset (#134) ──────
            Workflow::ForceChangePassword {
                username,
                user_id,
                stage: ForcePwdStage::EnterNew,
            } => {
                if reply.chars().count() < 8 {
                    return Ok(Response::Prompt {
                        text: "Too short (min 8 characters). Choose a new password:".into(),
                        hide_input: true,
                    });
                }
                let mut sessions = self.sessions.write().await;
                if let Some(r) = sessions.get_mut(&session) {
                    r.workflow = Workflow::ForceChangePassword {
                        username,
                        user_id,
                        stage: ForcePwdStage::ConfirmNew {
                            new_password: reply,
                        },
                    };
                }
                Ok(Response::Prompt {
                    text: "Confirm new password:".into(),
                    hide_input: true,
                })
            }

            Workflow::ForceChangePassword {
                username,
                user_id,
                stage: ForcePwdStage::ConfirmNew { new_password },
            } => {
                if reply != new_password {
                    let mut sessions = self.sessions.write().await;
                    if let Some(r) = sessions.get_mut(&session) {
                        r.workflow = Workflow::ForceChangePassword {
                            username,
                            user_id,
                            stage: ForcePwdStage::EnterNew,
                        };
                    }
                    return Ok(Response::Prompt {
                        text: "Passwords don't match. Choose a new password:".into(),
                        hide_input: true,
                    });
                }

                // Set the user's own password and clear the must-change flag.
                self.db
                    .credentials()
                    .set_password(user_id, &new_password, Timestamp::now())
                    .await
                    .map_err(|e| HostError::Storage(format!("set_password: {e}")))?;
                self.db
                    .credentials()
                    .clear_must_change(user_id)
                    .await
                    .map_err(|e| HostError::Storage(format!("clear must_change: {e}")))?;

                // Complete the login that was held pending the password change.
                let user = match UserStore::get_by_username(&self.db, &username)
                    .await
                    .map_err(|e| HostError::Storage(format!("{e}")))?
                {
                    Some(u) => u,
                    None => {
                        let mut sessions = self.sessions.write().await;
                        if let Some(r) = sessions.get_mut(&session) {
                            r.workflow = Workflow::None;
                        }
                        return Ok(Response::Error("Account no longer exists.".into()));
                    }
                };
                info!(%username, "forced password change complete; login finalised");
                self.finalize_login(session, &user).await
            }

            // ── Message reading ──────────────────────────────────────────────
            Workflow::Reading => {
                // One Unicode-whitespace split for every reading-mode key, the
                // same rule the command parser uses, so NBSP and tab separators
                // work here too. Only the keyword is upper-cased; the remainder
                // keeps the case the user typed (it is the draft text for `E`).
                let (keyword, rest) = split_reply_keyword(&reply);
                match (keyword.as_str(), rest) {
                    ("F", "") => return self.handle_read_forward(session, None).await,
                    ("R", "") => return self.handle_read_reverse(session, None).await,
                    ("E", "") => return self.handle_reply_from_reading(session, None).await,
                    // H is the universal help key; in reading mode it shows
                    // contextual help and stays in the reading sub-mode rather
                    // than bouncing the user out (issue #109).
                    ("H" | "?", "") => return Ok(Response::Text(HELP_READING_MODE.into())),
                    // F <id> jumps to a message without leaving reading mode,
                    // so the messages a scan listed can be read by number.
                    ("F", arg) => {
                        if let Ok(id) = arg.parse::<i64>() {
                            return self.handle_read_forward(session, Some(id)).await;
                        }
                    }
                    // R <id> is the reverse counterpart of F <id> (#415).
                    ("R", arg) => {
                        if let Ok(id) = arg.parse::<i64>() {
                            return self.handle_read_reverse(session, Some(id)).await;
                        }
                    }
                    // E <text> starts a reply with that text as the draft
                    // (#410).
                    ("E", text) => {
                        return self
                            .handle_reply_from_reading(session, Some(text.to_owned()))
                            .await;
                    }
                    // D [<id>] deletes without leaving reading mode (issue
                    // #184). Bare "D" targets whatever message is on screen.
                    ("D", arg) => {
                        let delete_id = if arg.is_empty() {
                            let sessions = self.sessions.read().await;
                            sessions
                                .get(&session)
                                .and_then(|r| r.current_message_id)
                                .map(MessageId::as_i64)
                        } else {
                            arg.parse::<i64>().ok()
                        };
                        if let Some(id) = delete_id {
                            let current = {
                                let sessions = self.sessions.read().await;
                                sessions.get(&session).and_then(|r| r.current_message_id)
                            };
                            let response = self.handle_delete(session, id).await;
                            // Deleting the message on screen (or a bare "D")
                            // leaves nothing left to show -- exit reading
                            // mode. Deleting some other id read earlier
                            // leaves the current message intact; stay put.
                            if current.map(MessageId::as_i64) == Some(id) {
                                let mut sessions = self.sessions.write().await;
                                if let Some(r) = sessions.get_mut(&session) {
                                    r.workflow = Workflow::None;
                                    r.current_message_id = None;
                                }
                            }
                            return response;
                        }
                    }
                    _ => {}
                }

                // Any other input exits reading mode.
                {
                    let mut sessions = self.sessions.write().await;
                    if let Some(r) = sessions.get_mut(&session) {
                        r.workflow = Workflow::None;
                        r.current_message_id = None;
                    }
                }
                Ok(Response::Text(
                    "Exited reading mode. Type H for help.".into(),
                ))
            }

            // ── Room selection ────────────────────────────────────────────────
            Workflow::Rooms {
                room_ids,
                next_page_start,
            } => {
                let trimmed = reply.trim();
                // X or empty → cancel
                if trimmed.eq_ignore_ascii_case("x") || trimmed.is_empty() {
                    {
                        let mut sessions = self.sessions.write().await;
                        if let Some(r) = sessions.get_mut(&session) {
                            r.workflow = Workflow::None;
                        }
                    }
                    return Ok(Response::Text("Cancelled.".into()));
                }
                // K again while a further page remains continues pagination
                // (issue #193) — checked before the generic command-fallback
                // below, which would otherwise just re-run K from page one.
                if trimmed.eq_ignore_ascii_case("k") {
                    if let Some(next) = next_page_start {
                        return self.handle_list_rooms_from(session, next).await;
                    }
                    // No further page: fall through to the generic
                    // command-fallback below, which re-lists from the start
                    // — the same behaviour K already had before pagination
                    // existed, for a room list that fit on one page anyway.
                }
                // A room's real id, as displayed by K (issue #187: this used
                // to be a 1-based POSITION in `room_ids`, which silently
                // diverged from the real id whenever a permission-gated room
                // was missing from this session's filtered list — the same
                // number then meant a different room depending on whether it
                // came from K's listing or from `C <number>`).
                //
                // This is a fast path, not an authorization boundary: a
                // number K didn't show falls through to the parser below,
                // which sends anything unrecognised — a bare numeral
                // included — to the same `handle_change_room`. That handler
                // is where permission and guest checks actually happen, for
                // this path and for `C <number>` alike. Don't read
                // `room_ids` as a gate on which rooms are reachable.
                if let Ok(n) = trimmed.parse::<i64>() {
                    let target_id = RoomId::new(n);
                    if room_ids.contains(&target_id) {
                        {
                            let mut sessions = self.sessions.write().await;
                            if let Some(r) = sessions.get_mut(&session) {
                                r.workflow = Workflow::None;
                            }
                        }
                        // Hand off to the same handler `C <number>` uses, so
                        // picking a room off the list can't diverge from
                        // typing its number. It used to go somewhere that
                        // turned guests away from the very room K had just
                        // offered them, and it moved the session before
                        // checking whether the move was allowed. (#368)
                        return self.handle_change_room(session, trimmed).await;
                    }
                }
                // Anything else: re-parse the input through the canonical
                // command parser. If the user typed a real command (e.g. "N",
                // "C Lobby", "G") instead of a room number — often because the
                // command arrived while the room list was still open on a slow
                // link — auto-cancel the selection and run it, rather than
                // discarding it and forcing a wasted re-send round-trip (#108).
                // Input that isn't a recognised command is treated as a room
                // name to switch to, preserving the old fall-through behaviour.
                {
                    let mut sessions = self.sessions.write().await;
                    if let Some(r) = sessions.get_mut(&session) {
                        r.workflow = Workflow::None;
                    }
                }
                let cmd = Command::parse(trimmed, false);
                if matches!(cmd, Command::Unknown { .. }) {
                    self.handle_change_room(session, trimmed).await
                } else {
                    Box::pin(self.process_command(session, cmd)).await
                }
            }

            // ── Pending-user review queue ─────────────────────────────────────
            Workflow::ReviewPending { pending, index } => {
                if index >= pending.len() {
                    let mut sessions = self.sessions.write().await;
                    if let Some(r) = sessions.get_mut(&session) {
                        r.workflow = Workflow::None;
                    }
                    return Ok(Response::Text("No more pending accounts.".into()));
                }

                let username = pending[index].clone();
                let next_index = index + 1;

                match reply.trim().to_uppercase().as_str() {
                    "V" => {
                        // Validate (promote to User tier)
                        let result = self.handle_validate_user(session, username.clone()).await;
                        // Advance or finish
                        self.advance_review_pending(session, pending, next_index)
                            .await?;
                        result
                    }
                    "B" => {
                        // Ban
                        let result = self.handle_ban_user(session, username.clone()).await;
                        self.advance_review_pending(session, pending, next_index)
                            .await?;
                        result
                    }
                    "S" | "X" => {
                        // Skip or exit queue
                        let done =
                            next_index >= pending.len() || reply.trim().to_uppercase() == "X";
                        if done {
                            let mut sessions = self.sessions.write().await;
                            if let Some(r) = sessions.get_mut(&session) {
                                r.workflow = Workflow::None;
                            }
                            Ok(Response::Text("Exited review queue.".into()))
                        } else {
                            self.advance_review_pending(session, pending, next_index)
                                .await
                        }
                    }
                    _ => {
                        // Re-show current entry
                        Ok(Response::Prompt {
                            text: format!(
                                "{} — V Validate  S Skip  B Ban  X Exit",
                                username.as_str()
                            ),
                            hide_input: false,
                        })
                    }
                }
            }
        }
    }
}

// ── Room navigation helpers ───────────────────────────────────────────────────

impl BbsHost {
    /// Check whether the account behind `session` may still be logged in, and
    /// if not, log the account out everywhere and return what to tell the
    /// user. Returns `None` for a session that isn't logged in or whose
    /// account is in good standing.
    ///
    /// The in-process `BAN`, `TIMEOUT` and `.DU` commands and the web admin
    /// end a user's sessions when they act (#127). `supply-drop-bbs user ban`,
    /// `user timeout` and a direct edit of the database run in another process
    /// and can't, so without this a banned user carried on until they logged
    /// out (#377, #381). This catches up on the account's next command.
    ///
    /// Banning keeps the account's permission level (see [`crate::user`]), so
    /// the level re-read in [`Self::session_auth_user`] can't notice a ban;
    /// this reads the status. It is a second read of the same row per command;
    /// the two are kept apart because this one runs before any command and
    /// the other only for commands that need a validated user.
    ///
    /// The session that sent the command is logged out in place rather than
    /// removed: transports map a node to a session id and only drop that
    /// mapping on [`Response::LoggedOut`], so a removed session would leave the
    /// node sending commands into a dead id until it typed `LOGIN`. Keeping
    /// the id and clearing the login gives the user the same footing as a
    /// fresh, unauthenticated session. The account's other sessions, which
    /// aren't mid-command, are removed exactly as the in-process commands do.
    ///
    /// A suspension that has run out is lifted here exactly as it is at login,
    /// so a user whose timeout expires mid-session is not thrown out for it.
    ///
    /// Only a command triggers this. A session of a barred account that never
    /// sends one keeps receiving whatever a transport pushes to it (new-user
    /// notices for aides) until any session of that account sends a command,
    /// which logs them all out. `permission_ctx`, which transports call on
    /// every message, stays a plain map lookup for that reason.
    ///
    /// If the account can't be read, the session carries on: a storage error
    /// is not a reason to lock every user out of the BBS.
    async fn log_out_if_account_barred(
        &self,
        session: SessionId,
    ) -> Result<Option<Response>, HostError> {
        let user_id = {
            let sessions = self.sessions.read().await;
            match sessions.get(&session).and_then(|r| r.user_id) {
                Some(id) => id,
                None => return Ok(None),
            }
        };
        let Some(barred) = self.account_barred(session, user_id).await? else {
            return Ok(None);
        };
        self.log_out_account(user_id, Some(session), barred.reason)
            .await;
        Ok(Some(Response::Error(barred.text)))
    }

    /// Why an account may not hold a session, and what to tell it.
    async fn account_barred(
        &self,
        session: SessionId,
        user_id: UserId,
    ) -> Result<Option<Barred>, HostError> {
        let user = match UserStore::get_by_id(&self.db, user_id).await {
            Ok(user) => user,
            Err(e) => {
                warn!(%session, "could not read the account behind a session, letting it carry on: {e}");
                return Ok(None);
            }
        };
        Ok(match user {
            None => Some(Barred::gone()),
            Some(u) => match u.status {
                UserStatus::Active => None,
                UserStatus::Banned => match self.resolve_suspension(u).await? {
                    LoginSuspensionCheck::Allowed(_) => None,
                    LoginSuspensionCheck::Suspended { days_remaining } => Some(Barred {
                        reason: "user suspended",
                        text: format!(
                            "Your account has been suspended for {days_remaining} more day(s). {LOGGED_OUT}"
                        ),
                    }),
                    LoginSuspensionCheck::PermanentlyBanned => Some(Barred {
                        reason: "user banned",
                        text: format!("Your account has been banned. {LOGGED_OUT}"),
                    }),
                },
                // Deleted, and any status added later: refuse unless the
                // account is known to be allowed in.
                _ => Some(Barred::gone()),
            },
        })
    }

    /// Log `user_id` out of every session it holds. `keep` is logged out in
    /// place (see [`Self::log_out_if_account_barred`] for why); every other
    /// session of the account is removed and reported as ended for `reason`,
    /// the same as the in-process ban.
    async fn log_out_account(&self, user_id: UserId, keep: Option<SessionId>, reason: &str) {
        let removed: Vec<SessionId> = {
            let mut sessions = self.sessions.write().await;
            let ids: Vec<SessionId> = sessions
                .iter()
                .filter(|(id, r)| r.user_id == Some(user_id) && Some(**id) != keep)
                .map(|(id, _)| *id)
                .collect();
            for id in &ids {
                sessions.remove(id);
            }
            if let Some(r) = keep.and_then(|k| sessions.get_mut(&k)) {
                // Only if it still belongs to this account: an in-process
                // eviction may have removed it meanwhile, and a removed id
                // is never reused.
                if r.user_id == Some(user_id) {
                    r.username = None;
                    r.user_id = None;
                    r.level = PermissionLevel::Unvalidated;
                    r.workflow = Workflow::None;
                    r.current_room = LOBBY_ROOM_ID;
                    r.current_message_id = None;
                    r.last_post_confirmation = None;
                }
            }
            ids
        };
        for id in removed {
            let _ = self.events_tx.send(DomainEvent::SessionEnded {
                session: id,
                reason: reason.into(),
            });
        }
        info!(%user_id, reason, "logged an account out of its sessions");
    }

    /// Extract (username, user_id, level, current_room) from a live session,
    /// returning an auth error response if the session isn't logged in.
    async fn session_auth(
        &self,
        session: SessionId,
    ) -> Result<(Username, UserId, PermissionLevel, RoomId), Response> {
        let sessions = self.sessions.read().await;
        let r = match sessions.get(&session) {
            Some(r) => r,
            None => return Err(Response::Error("Unknown session.".into())),
        };
        match (&r.username, r.user_id) {
            (Some(u), Some(id)) => Ok((u.clone(), id, r.level, r.current_room)),
            _ => Err(Response::Error(
                "Not logged in. Use 'login <username>' or 'register <username>'.".into(),
            )),
        }
    }

    /// Like `session_auth` but also requires `PermissionLevel::User` or above.
    /// Unvalidated accounts get a pending-validation message.
    ///
    /// The account's level is re-read on every call, so a change made outside
    /// this process — `supply-drop-bbs user promote` or `demote`, a direct
    /// edit of the database — takes effect on the next command in either
    /// direction, without the user logging out and back in. The level on the
    /// session is a cache, corrected here when it disagrees.
    ///
    /// This does not consult the account's `status`. A ban, suspension or
    /// deletion is handled before any command runs, by
    /// [`Self::log_out_if_account_barred`]. Neither reaches the web admin API,
    /// which keeps its own session cache (#380).
    ///
    /// When `access_policy.require_verify` is `false`, Unvalidated sessions
    /// are promoted to `User` in-memory so they pass this check without a
    /// sysop having to manually validate them.
    async fn session_auth_user(
        &self,
        session: SessionId,
    ) -> Result<(Username, UserId, PermissionLevel, RoomId), Response> {
        let (username, user_id, cached, room_id) = self.session_auth(session).await?;

        // The level held on the session is a cache of the account's. A change
        // made outside this process — `supply-drop-bbs user demote`, a direct
        // edit of the database — cannot reach into this process's session map,
        // so the account is read back on every command.
        //
        // This used to happen only when the cached level was Unvalidated,
        // which caught promotions and nothing else: a demoted user kept the
        // level they logged in with, and with it access to rooms and commands
        // they had just lost, until they happened to log out. The in-BBS
        // `.USER`/`.AIDE` path is fine because it evicts the user's sessions
        // (#127), but a separate process has no way to do that. (#373)
        //
        // It costs one lookup by primary key per command, against commands
        // that arrive at radio speed. `log_out_if_account_barred` reads the
        // same row just before, for the status; see its doc comment.
        let level = match UserStore::get_by_id(&self.db, user_id).await {
            Ok(Some(u)) => u.permission_level,
            // The row is gone. `log_out_if_account_barred` logs such a session
            // out before the command gets here, so this is only reachable if
            // the row vanished in between; the next command catches it.
            Ok(None) => cached,
            // A storage error is not a reason to lock every session out of the
            // BBS, so carry on with the cached level and say why in the log.
            Err(e) => {
                tracing::warn!(
                    "could not re-read the account behind a session, \
                     continuing on its cached permission level: {e}"
                );
                cached
            }
        };

        if level != cached {
            let mut sessions = self.sessions.write().await;
            if let Some(r) = sessions.get_mut(&session) {
                r.level = level;
            }
        }

        if level >= PermissionLevel::User {
            return Ok((username, user_id, level, room_id));
        }

        // If require_verify is disabled, treat Unvalidated as User-level.
        let require_verify = self.access_policy.read().await.require_verify;
        if !require_verify {
            let mut sessions = self.sessions.write().await;
            if let Some(r) = sessions.get_mut(&session) {
                r.level = PermissionLevel::User;
            }
            return Ok((username, user_id, PermissionLevel::User, room_id));
        }

        Err(Response::Text(
            "Your account is pending validation by an aide.\n\
             Type H for help, WHOAMI to see your status, or Q to log out."
                .into(),
        ))
    }

    /// Like [`session_auth_user`] but also allows Unvalidated users through
    /// when a guest room is configured.
    ///
    /// Returns the same tuple as `session_auth_user`; callers check
    /// `level < PermissionLevel::User` to detect guest-only access and
    /// restrict navigation/posting to the guest room.
    async fn session_auth_or_guest(
        &self,
        session: SessionId,
    ) -> Result<(Username, UserId, PermissionLevel, RoomId), Response> {
        match self.session_auth_user(session).await {
            ok @ Ok(_) => ok,
            Err(pending_response) => {
                // If a guest room is configured, let Unvalidated sessions
                // through with their real (Unvalidated) level so handlers
                // can restrict them to that room.
                if self.guest_room_id().is_some() {
                    self.session_auth(session)
                        .await
                        .map_err(|_| pending_response)
                } else {
                    Err(pending_response)
                }
            }
        }
    }

    async fn handle_list_rooms(&self, session: SessionId) -> Result<Response, HostError> {
        self.handle_list_rooms_from(session, 0).await
    }

    /// Split a room-listing line slice into one mesh-safe page, starting at
    /// absolute index `start` within the full numbered-line list — so the
    /// returned `next_page_start`, if any, is directly usable as the next
    /// call's `start`. Builds the page by accumulating lines until the next
    /// one would push it over a conservative byte budget, rather than a
    /// fixed room count: room names have no length limit, so a count-based
    /// page could itself overflow a mesh frame for long enough names
    /// (issue #193: `K`'s single-frame `Response::Prompt` was silently
    /// truncated by the transport once enough short-named rooms pushed it
    /// past MeshCore's ~156-byte frame ceiling — see `MAX_REPLY_BYTES` in
    /// `crates/bbs-mesh/src/transport.rs`; Meshtastic's default ceiling is
    /// looser at ~220 bytes, but nothing here is transport-aware, so the
    /// tighter MeshCore-safe budget is used for every caller — CLI/web have
    /// no such ceiling, and seeing rooms across a couple of short pages
    /// instead of one long one is harmless there).
    fn paginate_room_lines(remaining: &[String], start: usize) -> (Vec<&str>, Option<usize>) {
        // Conservative: MeshCore's real ceiling is ~156 bytes total,
        // including the "Rooms:\n" header (~7 bytes), the "\nEnter # to
        // join, X to cancel" footer (~30 bytes), and the "\n(more — press K
        // again for the next page)" continuation trailer (~44 bytes) when
        // one is shown — leaving roughly this much headroom for the room
        // lines themselves, worst case (trailer present).
        const LINE_BUDGET: usize = 70;
        let mut page = Vec::new();
        let mut used = 0usize;
        for line in remaining {
            let cost = line.len() + 1; // +1 for the '\n' joining lines
            if !page.is_empty() && used + cost > LINE_BUDGET {
                let next = start + page.len();
                return (page, Some(next));
            }
            page.push(line.as_str());
            used += cost;
        }
        (page, None)
    }

    /// Render room-list page starting at `start` (an index into the
    /// unpaginated numbered-line list, not a room id) — see
    /// `Workflow::Rooms::next_page_start`. `handle_list_rooms` always starts
    /// at 0; pressing K again while already paging resumes from the stored
    /// offset.
    async fn handle_list_rooms_from(
        &self,
        session: SessionId,
        start: usize,
    ) -> Result<Response, HostError> {
        let (username, user_id, level, current_room) =
            match self.session_auth_or_guest(session).await {
                Ok(t) => t,
                Err(r) => return Ok(r),
            };

        let is_guest = level < PermissionLevel::User;
        let guest_rid = self.guest_room_id();

        let rooms = {
            let all = self
                .db
                .list_readable(level)
                .await
                .map_err(|e| HostError::Storage(format!("{e}")))?;
            if is_guest {
                // Guests only see the guest room.
                all.into_iter()
                    .filter(|r| Some(r.id) == guest_rid)
                    .collect::<Vec<_>>()
            } else {
                all
            }
        };

        let mut lines = Vec::new();
        for room in &rooms {
            let unread = self.unread_in(&username, user_id, room.id).await?;
            let marker = if unread > 0 { "*" } else { " " };
            let here = if room.id == current_room {
                " [here]"
            } else {
                ""
            };
            let count = if unread > 0 {
                format!(" ({unread} new)")
            } else {
                String::new()
            };
            lines.push(format!("{marker} {}{}{}", room.name, count, here));
        }

        if lines.is_empty() {
            return Ok(Response::Text("No accessible rooms.".into()));
        }

        // Prefix each line with the room's real id (not its position in this
        // filtered list) so the number shown here means the same thing as
        // `C <number>`, the web admin UI's room table, and the database
        // itself — all of which already treat "room number" as the literal
        // `rooms.id` (issue #187: with position-based numbering, a
        // permission-gated room like Aides silently missing from a User's
        // list would shift every later room's displayed number, so a custom
        // room could display under a number that belongs to a different,
        // hidden room).
        let numbered: Vec<String> = rooms
            .iter()
            .zip(lines.iter())
            .map(|(room, l)| format!("{}. {}", room.id.as_i64(), l))
            .collect();

        let room_ids: Vec<RoomId> = rooms.iter().map(|r| r.id).collect();

        // Clamp: the room list may have shrunk since an earlier page was
        // shown (e.g. a room was deleted); fall back to the first page
        // rather than showing nothing.
        let start = if start < numbered.len() { start } else { 0 };
        let (page, next_page_start) = Self::paginate_room_lines(&numbered[start..], start);

        {
            let mut sessions = self.sessions.write().await;
            if let Some(r) = sessions.get_mut(&session) {
                r.workflow = Workflow::Rooms {
                    room_ids,
                    next_page_start,
                };
            }
        }

        let trailer = if next_page_start.is_some() {
            "\n(more — press K again for the next page)"
        } else {
            ""
        };
        Ok(Response::Prompt {
            text: format!(
                "Rooms:\n{}{trailer}\nEnter # to join, X to cancel",
                page.join("\n")
            ),
            hide_input: false,
        })
    }

    /// How many messages in `room_id` this reader hasn't read yet. Mail counts
    /// only the DMs involving them, every other room counts the whole room.
    async fn unread_in(
        &self,
        username: &Username,
        user_id: UserId,
        room_id: RoomId,
    ) -> Result<u64, HostError> {
        if room_id == MAIL_ROOM_ID {
            self.db
                .unread_direct_count(username, user_id, room_id)
                .await
        } else {
            self.db.unread_count(user_id, room_id).await
        }
        .map_err(|e| HostError::Storage(format!("{e}")))
    }

    async fn handle_go_next_unread(&self, session: SessionId) -> Result<Response, HostError> {
        let (username, user_id, level, current_room) =
            match self.session_auth_or_guest(session).await {
                Ok(t) => t,
                Err(r) => return Ok(r),
            };

        let is_guest = level < PermissionLevel::User;
        let guest_rid = self.guest_room_id();

        let rooms = {
            let all = self
                .db
                .list_readable(level)
                .await
                .map_err(|e| HostError::Storage(format!("{e}")))?;
            if is_guest {
                all.into_iter()
                    .filter(|r| Some(r.id) == guest_rid)
                    .collect::<Vec<_>>()
            } else {
                all
            }
        };

        // If the room the reader is already in has unread messages, read
        // those first — a companion session can easily be sitting in the
        // very room a new message just landed in, and "no unread anywhere"
        // would be a confusing answer when N, run in place, finds it right
        // away. Only once the current room is caught up does G move on to
        // hunt through the rest of the list.
        //
        // The room has to still be one this reader may read: raising a room's
        // permission level doesn't evict whoever is sitting in it, and G
        // shouldn't newly volunteer posts the reader has since lost access to.
        // This guards G's own behavior only — `N` and `F` in that same room
        // don't check `min_permission_level` at all, so it isn't a general
        // access control and shouldn't be mistaken for one.
        if let Some(room) = rooms.iter().find(|r| r.id == current_room) {
            if self.unread_in(&username, user_id, current_room).await? > 0 {
                if let Some(resp) = self.read_new_unless_empty(session, &room.name).await? {
                    return Ok(resp);
                }
            }
        }

        // Walk the room list starting just after the current room,
        // wrapping around. Skip the current room — already checked above.
        let start = rooms
            .iter()
            .position(|r| r.id == current_room)
            .map(|i| i + 1)
            .unwrap_or(0);

        let mut moved = false;
        for room in rooms[start..].iter().chain(rooms[..start].iter()) {
            if room.id == current_room {
                continue;
            }
            if self.unread_in(&username, user_id, room.id).await? > 0 {
                self.set_current_room(session, room.id).await;
                moved = true;
                if let Some(resp) = self.read_new_unless_empty(session, &room.name).await? {
                    return Ok(resp);
                }
                // Nothing the reader can actually see in there — the unread
                // counts don't know about blocked senders — so keep looking
                // rather than stopping here and reporting nothing, which is
                // the very failure this handler exists to avoid.
            }
        }

        // Nothing anywhere. Any room entered along the way had nothing to
        // show, so put the reader back where they started instead of
        // stranding them in the last one tried.
        if moved {
            self.set_current_room(session, current_room).await;
        }
        Ok(Response::Text("No unread messages in any room.".into()))
    }

    /// Read a room's new messages, separating "showed the reader something"
    /// from "there was nothing here after all".
    ///
    /// Returns `None` only for [`handle_read_new`]'s own "no new messages"
    /// answer for `room_name`, which is what a room whose unread messages are
    /// all from blocked senders produces. Everything else — including an
    /// error, or an auth response from a session evicted mid-call — comes back
    /// as `Some` to be surfaced, rather than being mistaken for an empty room
    /// and silently swallowed.
    async fn read_new_unless_empty(
        &self,
        session: SessionId,
        room_name: &str,
    ) -> Result<Option<Response>, HostError> {
        let empty = format!("No new messages in {room_name}.");
        Ok(match self.handle_read_new(session).await? {
            Response::Text(t) if t == empty => None,
            other => Some(other),
        })
    }

    async fn handle_change_room(
        &self,
        session: SessionId,
        target: &str,
    ) -> Result<Response, HostError> {
        if target.trim().is_empty() {
            // A bare `C` right after a draft was posted or cancelled is a retry
            // of the send prompt's `C` (its reply was lost): repeat the outcome.
            // Only on a radio, where replies get lost; on the CLI or web a bare
            // `C` is someone asking how to change room, not a retry.
            let outcome = {
                let sessions = self.sessions.read().await;
                sessions
                    .get(&session)
                    .filter(|r| matches!(r.transport.as_str(), "meshcore" | "meshtastic"))
                    .and_then(|r| r.last_post_confirmation.clone())
            };
            if let Some(outcome) = outcome {
                return Ok(Response::Text(outcome));
            }
            return Ok(Response::Text("Usage: C <room name or number>".into()));
        }

        let (username, user_id, level, _) = match self.session_auth_or_guest(session).await {
            Ok(t) => t,
            Err(r) => return Ok(r),
        };

        // Try by name first; then by numeric ID.
        let room = if let Ok(id) = target.parse::<i64>() {
            RoomStore::get_by_id(&self.db, RoomId::new(id))
                .await
                .map_err(|e| HostError::Storage(format!("{e}")))?
        } else {
            self.db
                .get_by_name(target.trim())
                .await
                .map_err(|e| HostError::Storage(format!("{e}")))?
        };

        let room = match room {
            None => return Ok(Response::Error(format!("Room '{target}' not found."))),
            Some(r) => r,
        };

        self.enter_room(session, &room, &username, user_id, level)
            .await
    }

    async fn handle_change_to_room(
        &self,
        session: SessionId,
        room_id: RoomId,
    ) -> Result<Response, HostError> {
        // `session_auth_or_guest`, so a guest asking for Mail is turned away
        // by the room rule below with the same wording every other room path
        // uses, rather than by the generic pending-validation message. (#372)
        let (username, user_id, level, _) = match self.session_auth_or_guest(session).await {
            Ok(t) => t,
            Err(r) => return Ok(r),
        };

        let room = match RoomStore::get_by_id(&self.db, room_id)
            .await
            .map_err(|e| HostError::Storage(format!("{e}")))?
        {
            Some(r) => r,
            // Was an Err(HostError::NotFound), which every transport renders
            // through Display as "not found: room room:2" — an internal
            // string, doubled, shown to a user. Say what the other paths say.
            None => {
                return Ok(Response::Error(format!(
                    "Room '{}' not found.",
                    room_id.as_i64()
                )))
            }
        };

        self.enter_room(session, &room, &username, user_id, level)
            .await
    }

    /// Put `session` in `room` and report what's waiting there.
    ///
    /// The permission rule, the guest rule, and the wording of both the
    /// refusals and the confirmation live here only. They used to be written
    /// out separately in each room-entry handler, which is how `M` came to
    /// answer a guest differently from `C` for the same reason. (#372)
    async fn enter_room(
        &self,
        session: SessionId,
        room: &crate::room::Room,
        username: &Username,
        user_id: UserId,
        level: PermissionLevel,
    ) -> Result<Response, HostError> {
        if level < room.min_permission_level {
            return Ok(Response::Error(format!(
                "You don't have permission to enter '{}'.",
                room.name
            )));
        }

        // Guests may only navigate to the guest room.
        if level < PermissionLevel::User && Some(room.id) != self.guest_room_id() {
            return Ok(Response::Text(
                "You must be verified to access that room.".into(),
            ));
        }

        self.set_current_room(session, room.id).await;
        let unread = self.unread_in(username, user_id, room.id).await?;

        let msg = if unread > 0 {
            format!("Now in: {} ({unread} new). Type N to read.", room.name)
        } else {
            format!("Now in: {} (no new messages).", room.name)
        };
        Ok(Response::Text(msg))
    }

    /// Start a reply compose from reading mode.
    ///
    /// Looks up the current message, switches to `Workflow::Compose` with the
    /// sender pre-populated as recipient (Mail room) or no recipient (room
    /// post), and returns a body prompt so the user can type their reply
    /// without leaving the reading context manually.
    ///
    /// With `body = Some(text)` (`E <text>`), the text is staged as a draft
    /// awaiting the usual `.` confirmation instead of prompting for it.
    async fn handle_reply_from_reading(
        &self,
        session: SessionId,
        body: Option<String>,
    ) -> Result<Response, HostError> {
        let (me, _, level, room_id) = match self.session_auth_user(session).await {
            Ok(t) => t,
            Err(r) => return Ok(r),
        };

        let room = RoomStore::get_by_id(&self.db, room_id)
            .await
            .map_err(|e| HostError::Storage(format!("{e}")))?
            .ok_or_else(|| HostError::NotFound(format!("{room_id}")))?;

        if room.read_only && level < PermissionLevel::Aide {
            return Ok(Response::Error(format!("'{}' is read-only.", room.name)));
        }

        let msg_id = {
            let sessions = self.sessions.read().await;
            sessions.get(&session).and_then(|r| r.current_message_id)
        };

        // In Mail the reply goes to the other party of the current message: its
        // sender, or, for a message the user sent themselves, its recipient.
        // In a regular room there is no specific recipient.
        let recipient: Option<Username> = if room_id == MAIL_ROOM_ID {
            let msg = match msg_id {
                Some(mid) => MessageStore::get_by_id(&self.db, mid)
                    .await
                    .map_err(|e| HostError::Storage(format!("{e}")))?,
                None => None,
            };
            let target = msg.map(|m| {
                if m.sender == me {
                    m.recipient.unwrap_or(m.sender)
                } else {
                    m.sender
                }
            });
            match target {
                Some(t) => Some(t),
                // No message on screen (empty mailbox, deleted message): a
                // reply here would otherwise be posted as a public row in the
                // Mail room.
                None => {
                    return Ok(Response::Error(
                        "No message to reply to. Use E @user text.".into(),
                    ))
                }
            }
        } else {
            None
        };

        if let Some(body) = body {
            return self.stage_draft(session, room_id, recipient, &body).await;
        }

        let prompt = match &recipient {
            Some(r) => format!("Reply to {}:", r.as_str()),
            None => format!("Post to {}:", room.name),
        };

        {
            let mut sessions = self.sessions.write().await;
            if let Some(r) = sessions.get_mut(&session) {
                r.workflow = Workflow::Compose {
                    room_id,
                    stage: ComposeStage::AwaitingBody { recipient },
                };
            }
        }

        Ok(Response::Prompt {
            text: prompt,
            hide_input: false,
        })
    }

    /// Stage `body` as a draft awaiting the usual `.` confirmation and return
    /// the preview. The one place every compose path ends in, so the checks
    /// cannot drift apart: the body must be non-empty (after trimming) and
    /// within [`crate::message::Message::CONTENT_MAX_LEN`] bytes, the room
    /// must be writable by the user, and Mail needs a recipient.
    async fn stage_draft(
        &self,
        session: SessionId,
        room_id: RoomId,
        recipient: Option<Username>,
        body: &str,
    ) -> Result<Response, HostError> {
        let (_, _, level, _) = match self.session_auth_or_guest(session).await {
            Ok(t) => t,
            Err(r) => return Ok(r),
        };
        let body = body.trim();
        if body.is_empty() {
            return Ok(Response::Prompt {
                text: "Message cannot be empty. Enter your message:".into(),
                hide_input: false,
            });
        }
        if let Err(e) = crate::message::Message::validate_content(body) {
            return Ok(Response::Error(format!("Message not sent: {e}.")));
        }
        if room_id == MAIL_ROOM_ID && recipient.is_none() {
            return Ok(Response::Error(
                "No recipient for this message. Use E @user text.".into(),
            ));
        }
        let room = RoomStore::get_by_id(&self.db, room_id)
            .await
            .map_err(|e| HostError::Storage(format!("{e}")))?
            .ok_or_else(|| HostError::NotFound(format!("{room_id}")))?;
        if room.read_only && level < PermissionLevel::Aide {
            return Ok(Response::Error(format!("'{}' is read-only.", room.name)));
        }

        // Read before the sessions lock is taken: the preview is clipped for
        // radio sessions.
        let on_radio = self.session_on_radio(session).await;
        let preview = draft_preview(recipient.as_ref(), body, on_radio);
        {
            let mut sessions = self.sessions.write().await;
            if let Some(r) = sessions.get_mut(&session) {
                r.workflow = Workflow::Compose {
                    room_id,
                    stage: ComposeStage::AwaitingConfirmation {
                        recipient,
                        body: body.to_owned(),
                    },
                };
            }
        }
        Ok(Response::Prompt {
            text: preview,
            hide_input: false,
        })
    }

    /// Advance the `ReviewPending` queue to `next_index`, showing the next
    /// account or finishing the workflow when the list is exhausted.
    async fn advance_review_pending(
        &self,
        session: SessionId,
        pending: Vec<Username>,
        next_index: usize,
    ) -> Result<Response, HostError> {
        if next_index >= pending.len() {
            let mut sessions = self.sessions.write().await;
            if let Some(r) = sessions.get_mut(&session) {
                r.workflow = Workflow::None;
            }
            return Ok(Response::Text(
                "Review complete — no more pending accounts.".into(),
            ));
        }

        let next_user = &pending[next_index];
        let prompt = format!(
            "#{} of {}: {}  — V Validate  S Skip  B Ban  X Exit",
            next_index + 1,
            pending.len(),
            next_user.as_str()
        );

        {
            let mut sessions = self.sessions.write().await;
            if let Some(r) = sessions.get_mut(&session) {
                r.workflow = Workflow::ReviewPending {
                    pending,
                    index: next_index,
                };
            }
        }

        Ok(Response::Prompt {
            text: prompt,
            hide_input: false,
        })
    }

    async fn set_current_room(&self, session: SessionId, room_id: RoomId) {
        let mut sessions = self.sessions.write().await;
        if let Some(r) = sessions.get_mut(&session) {
            if r.current_room != room_id {
                r.current_message_id = None;
                r.workflow = Workflow::None;
            }
            r.current_room = room_id;
        }
    }
}

// ── Access-policy sysop command handlers ─────────────────────────────────────

impl BbsHost {
    /// Handle `OPENACCESS` — disable the verification requirement immediately.
    async fn handle_open_access(&self, session: SessionId) -> Result<Response, HostError> {
        let (actor, _, level, _) = match self.session_auth_user(session).await {
            Ok(t) => t,
            Err(r) => return Ok(r),
        };
        if level < PermissionLevel::Sysop {
            return Ok(Response::Text("Sysop permission required.".into()));
        }
        {
            let mut policy = self.access_policy.write().await;
            policy.require_verify = false;
        }
        self.persist_access_policy().await;
        if let Err(e) = self
            .db
            .audit_write(actor.as_str(), "open_access", None, None)
            .await
        {
            warn!("audit write failed: {e}");
        }
        Ok(Response::Text(
            "Open access enabled. New registrations no longer require verification.".into(),
        ))
    }

    /// Handle `CLOSEACCESS` — restore the verification requirement immediately.
    async fn handle_close_access(&self, session: SessionId) -> Result<Response, HostError> {
        let (actor, _, level, _) = match self.session_auth_user(session).await {
            Ok(t) => t,
            Err(r) => return Ok(r),
        };
        if level < PermissionLevel::Sysop {
            return Ok(Response::Text("Sysop permission required.".into()));
        }
        {
            let mut policy = self.access_policy.write().await;
            policy.require_verify = true;
        }
        self.persist_access_policy().await;
        if let Err(e) = self
            .db
            .audit_write(actor.as_str(), "close_access", None, None)
            .await
        {
            warn!("audit write failed: {e}");
        }
        Ok(Response::Text(
            "Verification requirement restored. New accounts must be validated.".into(),
        ))
    }

    /// Handle `GUESTROOM <name>` / `GUESTROOM OFF`.
    async fn handle_set_guest_room(
        &self,
        session: SessionId,
        name: Option<String>,
    ) -> Result<Response, HostError> {
        let (actor, _, level, _) = match self.session_auth_user(session).await {
            Ok(t) => t,
            Err(r) => return Ok(r),
        };
        if level < PermissionLevel::Sysop {
            return Ok(Response::Text("Sysop permission required.".into()));
        }

        let reply = match name {
            None => {
                // Disable guest room.
                {
                    let mut policy = self.access_policy.write().await;
                    policy.guest_room_name = None;
                }
                *self.guest_room_id.write().expect("guest_room_id poisoned") = None;
                self.persist_access_policy().await;
                if let Err(e) = self
                    .db
                    .audit_write(actor.as_str(), "set_guest_room", Some("off"), None)
                    .await
                {
                    warn!("audit write failed: {e}");
                }
                "Guest room disabled. Unverified users will see the pending-validation message."
                    .to_owned()
            }
            Some(ref room_name) => {
                // Enable / change guest room — ensure it exists.
                {
                    let mut policy = self.access_policy.write().await;
                    policy.guest_room_name = Some(room_name.clone());
                }
                // Re-run ensure_guest_room to create it if needed.
                if let Err(e) = self.ensure_guest_room().await {
                    // Roll back in-memory change on failure.
                    let mut policy = self.access_policy.write().await;
                    policy.guest_room_name = None;
                    return Ok(Response::Text(format!("Failed to set guest room: {e}")));
                }
                self.persist_access_policy().await;
                if let Err(e) = self
                    .db
                    .audit_write(
                        actor.as_str(),
                        "set_guest_room",
                        Some(room_name.as_str()),
                        None,
                    )
                    .await
                {
                    warn!("audit write failed: {e}");
                }
                format!("Guest room set to '{room_name}'. Unverified users will be placed there.")
            }
        };

        Ok(Response::Text(reply))
    }

    /// Persist the current access policy to `config.toml`.
    ///
    /// Failures are logged as warnings but not propagated — the in-memory
    /// state is already updated and the sysop can restart to re-read the file.
    async fn persist_access_policy(&self) {
        let Some(path) = self.config_path.clone() else {
            warn!("no config_path set — access policy change will not survive restart");
            return;
        };

        let (require_verify, guest_room_name) = {
            let policy = self.access_policy.read().await;
            (policy.require_verify, policy.guest_room_name.clone())
        };

        // Read through write is one locked critical section — see
        // crate::config_lock's module doc comment (supply-drop-bbs / #227).
        // Every config-mutating call site must go through this lock; this
        // one previously didn't, silently reopening the race the lock
        // exists to close.
        let path_for_closure = path.clone();
        let result = crate::config_lock::with_config_lock(&path, move || {
            let content = std::fs::read_to_string(&path_for_closure)?;
            let mut doc = content
                .parse::<toml_edit::DocumentMut>()
                .map_err(std::io::Error::other)?;

            if doc.get("bbs").is_none() {
                doc["bbs"] = toml_edit::Item::Table(toml_edit::Table::new());
            }

            doc["bbs"]["require_verify"] = toml_edit::value(require_verify);

            match guest_room_name {
                Some(name) => {
                    doc["bbs"]["guest_room"] = toml_edit::value(name);
                }
                None => {
                    if let Some(bbs) = doc.get_mut("bbs").and_then(|t| t.as_table_mut()) {
                        bbs.remove("guest_room");
                    }
                }
            }

            crate::config_lock::atomic_write_file(&path_for_closure, doc.to_string().as_bytes())
        })
        .await;

        if let Err(e) = result {
            warn!(
                "persist_access_policy: could not read/parse/write {}: {e}",
                path.display()
            );
        } else {
            info!(path = %path.display(), "access policy persisted to config");
        }
    }
}

// ── Message helpers ───────────────────────────────────────────────────────────

impl BbsHost {
    async fn handle_read_new(&self, session: SessionId) -> Result<Response, HostError> {
        let (username, user_id, level, room_id) = match self.session_auth_or_guest(session).await {
            Ok(t) => t,
            Err(r) => return Ok(r),
        };

        let is_guest = level < PermissionLevel::User;
        let guest_rid = self.guest_room_id();
        if is_guest && Some(room_id) != guest_rid {
            return Ok(Response::Text(
                "You can only read messages in the Guests room.".into(),
            ));
        }

        let room = RoomStore::get_by_id(&self.db, room_id)
            .await
            .map_err(|e| HostError::Storage(format!("{e}")))?
            .ok_or_else(|| HostError::NotFound(format!("{room_id}")))?;

        let raw_after = self
            .db
            .get_last_read(user_id, room_id)
            .await
            .map_err(|e| HostError::Storage(format!("{e}")))?;

        // If get_last_read returns None, it could mean either:
        //   (a) the user has never visited this room, or
        //   (b) the read pointer was reset to NULL by ON DELETE SET NULL when
        //       the exact message the user last read was deleted.
        //
        // Case (b) would incorrectly flood the user with all historical
        // messages on the next N.  Detect it by checking for an existing
        // user_room_state row and, if found, repair the pointer to the newest
        // message currently in the room so no old messages appear as "new".
        let after = if raw_after.is_none() {
            let has_state = self
                .db
                .has_read_state(user_id, room_id)
                .await
                .map_err(|e| HostError::Storage(format!("{e}")))?;

            if has_state {
                // Pointer was reset by a delete. Catch the cursor up to the
                // newest existing message so subsequent reads start fresh.
                let newest = if room_id == MAIL_ROOM_ID {
                    // For the mail room use the latest DM involving this user.
                    self.db
                        .list_direct(&username, None, 1)
                        .await
                        .map_err(|e| HostError::Storage(format!("{e}")))?
                        .messages
                        .into_iter()
                        .next()
                } else {
                    self.db
                        .list_recent_in_room(room_id, 1)
                        .await
                        .map_err(|e| HostError::Storage(format!("{e}")))?
                        .into_iter()
                        .next()
                };
                if let Some(msg) = newest {
                    self.db
                        .mark_read(user_id, room_id, msg.id)
                        .await
                        .map_err(|e| HostError::Storage(format!("{e}")))?;
                    // Return early — the cursor is now at the latest message;
                    // nothing is "new" from the user's perspective.
                    return Ok(Response::Text(format!("No new messages in {}.", room.name)));
                }
                // Room is empty after the deletion.
                return Ok(Response::Text(format!("No new messages in {}.", room.name)));
            }
            None // Truly never visited — show from beginning.
        } else {
            raw_after
        };

        // A newest-first room (#420) shows the newest unread page first.
        // The Mail room is private and always reads oldest-first.
        if room_id != MAIL_ROOM_ID
            && RoomStore::get_read_order(&self.db, room_id)
                .await
                .map_err(|e| HostError::Storage(format!("{e}")))?
                == crate::room::ReadOrder::NewestFirst
        {
            return self
                .read_new_newest_first(user_id, &username, &room.name, room_id, after)
                .await;
        }

        let page = if room_id == MAIL_ROOM_ID {
            self.db
                .list_direct(&username, after, MESH_PAGE)
                .await
                .map_err(|e| HostError::Storage(format!("{e}")))?
        } else {
            self.db
                .list_in_room(room_id, after, MESH_PAGE)
                .await
                .map_err(|e| HostError::Storage(format!("{e}")))?
        };

        let blocked = self
            .db
            .blocks_by(username.as_str())
            .await
            .map_err(|e| HostError::Storage(format!("{e}")))?;
        let visible: Vec<_> = page
            .messages
            .iter()
            .filter(|m| !blocked.contains(m.sender.as_str()))
            .collect();

        // Advance read pointer to last message in the raw page (including
        // blocked messages) so N doesn't re-deliver them on the next call.
        if let Some(last) = page.messages.last() {
            self.db
                .mark_read(user_id, room_id, last.id)
                .await
                .map_err(|e| HostError::Storage(format!("{e}")))?;
        }

        if visible.is_empty() {
            return Ok(Response::Text(format!("No new messages in {}.", room.name)));
        }

        // Merge the "new messages" header into the first message rather than
        // emitting it as a standalone MultiText element. On mesh each element is
        // a separate radio frame; a lone header frame can arrive while the body
        // frame is lost, leaving the user with a header and no content — and `N`
        // has already advanced the read pointer, so the message no longer counts
        // as new (room list says "1 new", `G` then finds none, `F` still reads
        // it). Combining guarantees any delivered header carries a message. (#106)
        let header = format!("[{} — new messages]", room.name);
        let mut parts: Vec<String> = Vec::with_capacity(visible.len() + 1);
        for (i, msg) in visible.iter().enumerate() {
            if i == 0 {
                parts.push(format!("{header}\n{}", format_message(msg)));
            } else {
                parts.push(format_message(msg));
            }
        }
        if let Some(cursor) = page.next_cursor {
            parts.push(format!(
                "(more — type N again or F {} to continue)",
                // F starts AT an id, so the next message is the id after the last shown.
                cursor.as_i64().saturating_add(1)
            ));
        }
        Ok(Response::MultiText(parts))
    }

    /// `N` for a newest-first room (#420; every room except Mail): the newest
    /// page of unread messages, newest at the top.
    ///
    /// A bounded window of the newest raw messages is fetched, only ids above
    /// the read pointer are kept and blocked senders dropped; up to
    /// [`MESH_PAGE`] visible messages are shown. The read pointer then moves to
    /// the newest raw message fetched (blocked senders included), so it is
    /// monotonic. If more visible unread messages remain below the page, a
    /// trailing hint names the next-older one (`R <id>`). If no visible unread
    /// message is in the window the reply is "No new messages". The fetch and
    /// the pointer update are separate queries, not one atomic step: a message
    /// posted in between is simply picked up by the next `N`.
    async fn read_new_newest_first(
        &self,
        user_id: UserId,
        username: &Username,
        room_name: &str,
        room_id: RoomId,
        after: Option<MessageId>,
    ) -> Result<Response, HostError> {
        let mut unread = self
            .db
            .list_recent_in_room(room_id, NEWEST_FIRST_WINDOW)
            .await
            .map_err(|e| HostError::Storage(format!("{e}")))?;
        unread.retain(|m| after.is_none_or(|a| m.id > a));

        let blocked = self
            .db
            .blocks_by(username.as_str())
            .await
            .map_err(|e| HostError::Storage(format!("{e}")))?;
        let mut visible: Vec<_> = unread
            .iter()
            .filter(|m| !blocked.contains(m.sender.as_str()))
            .collect();
        let older = if visible.len() > MESH_PAGE as usize {
            visible.get(MESH_PAGE as usize).map(|m| m.id)
        } else {
            None
        };
        visible.truncate(MESH_PAGE as usize);

        if let Some(newest) = unread.first() {
            self.db
                .mark_read(user_id, room_id, newest.id)
                .await
                .map_err(|e| HostError::Storage(format!("{e}")))?;
        }

        if visible.is_empty() {
            return Ok(Response::Text(format!("No new messages in {room_name}.")));
        }

        // Header merged into the first frame, as in the oldest-first path (#106).
        let header = format!("[{room_name} — new messages]");
        let mut parts: Vec<String> = Vec::with_capacity(visible.len() + 1);
        for (i, msg) in visible.iter().enumerate() {
            if i == 0 {
                parts.push(format!("{header}\n{}", format_message(msg)));
            } else {
                parts.push(format_message(msg));
            }
        }
        if let Some(id) = older {
            // `R <id>` starts AT that message and steps backwards.
            parts.push(format!("(older: R {} to continue)", id.as_i64()));
        }
        Ok(Response::MultiText(parts))
    }

    /// Step from `cursor` (forward, or back) to the neighbouring message the
    /// reader has not blocked, in the room or in their mail. `N` and scan hide
    /// blocked senders; `F` and `R` step over them the same way. One step skips
    /// at most [`MAX_BLOCKED_SKIP`] blocked messages, so a long unbroken run
    /// from one blocked sender cannot turn a keypress into an unbounded number
    /// of queries; past that it reports [`ReadStep::Skipped`] and the reader
    /// carries on from there with the next keypress.
    async fn neighbour_step(
        &self,
        room_id: RoomId,
        username: &Username,
        cursor: Option<MessageId>,
        forward: bool,
        blocked: &std::collections::HashSet<String>,
    ) -> Result<ReadStep, HostError> {
        let storage = |e: crate::db::StoreError| HostError::Storage(format!("{e}"));
        let mut at = cursor;
        let mut last_skipped = None;
        for _ in 0..MAX_BLOCKED_SKIP {
            let found = match (room_id == MAIL_ROOM_ID, forward) {
                (true, true) => self.db.next_direct(username, at).await,
                (true, false) => self.db.prev_direct(username, at).await,
                (false, true) => self.db.next_in_room(room_id, at).await,
                (false, false) => self.db.prev_in_room(room_id, at).await,
            }
            .map_err(storage)?;
            match found {
                Some(m) if blocked.contains(m.sender.as_str()) => {
                    at = Some(m.id);
                    last_skipped = Some(m.id);
                }
                Some(m) => return Ok(ReadStep::Found(m)),
                None => return Ok(ReadStep::End { last_skipped }),
            }
        }
        Ok(match at {
            Some(id) => ReadStep::Skipped(id),
            None => ReadStep::End { last_skipped },
        })
    }

    /// The reply when a step ended part-way through a long run of blocked
    /// messages: move the reading position to where it stopped and say to
    /// press the same key again. `key` is `F` or `R`.
    async fn stopped_in_blocked_run(
        &self,
        session: SessionId,
        at: MessageId,
        key: &str,
    ) -> Response {
        {
            let mut sessions = self.sessions.write().await;
            if let Some(r) = sessions.get_mut(&session) {
                r.current_message_id = Some(at);
                r.workflow = Workflow::Reading;
            }
        }
        Response::Prompt {
            text: format!(
                "Skipped a long run of blocked messages.\n{key} - Keep going  H - Help  X - Exit"
            ),
            hide_input: false,
        }
    }

    /// Whether there is anything to read next to `msg_id` in that direction.
    /// A capped walk counts as "yes": more may follow the blocked run.
    async fn has_neighbour(
        &self,
        room_id: RoomId,
        username: &Username,
        msg_id: MessageId,
        forward: bool,
        blocked: &std::collections::HashSet<String>,
    ) -> Result<bool, HostError> {
        Ok(!matches!(
            self.neighbour_step(room_id, username, Some(msg_id), forward, blocked)
                .await?,
            ReadStep::End { .. }
        ))
    }

    async fn handle_read_forward(
        &self,
        session: SessionId,
        after: Option<i64>,
    ) -> Result<Response, HostError> {
        let (username, user_id, level, room_id) = match self.session_auth_or_guest(session).await {
            Ok(t) => t,
            Err(r) => return Ok(r),
        };

        let is_guest = level < PermissionLevel::User;
        let guest_rid = self.guest_room_id();
        if is_guest && Some(room_id) != guest_rid {
            return Ok(Response::Text(
                "You can only read messages in the Guests room.".into(),
            ));
        }

        let room = RoomStore::get_by_id(&self.db, room_id)
            .await
            .map_err(|e| HostError::Storage(format!("{e}")))?
            .ok_or_else(|| HostError::NotFound(format!("{room_id}")))?;

        // Explicit "F <id>" overrides session state and starts AT that message.
        // The cursor is "show what comes after this id", so an explicit id is
        // stepped back by one; if the id is gone (deleted, or in another room)
        // the first message after it is shown.
        let (cursor, already_reading) = {
            let sessions = self.sessions.read().await;
            let r = sessions.get(&session);
            let cursor = after
                .map(|id| MessageId::new(id.saturating_sub(1)))
                .or_else(|| r.and_then(|r| r.current_message_id));
            let already_reading = r.is_some_and(|r| matches!(r.workflow, Workflow::Reading));
            (cursor, already_reading)
        };

        // First F with no cursor and not yet in reading mode → show intro.
        if cursor.is_none() && !already_reading {
            let count = if room_id == MAIL_ROOM_ID {
                self.db.count_direct(&username).await
            } else {
                self.db.count_in_room(room_id).await
            }
            .map_err(|e| HostError::Storage(format!("{e}")))?;

            {
                let mut sessions = self.sessions.write().await;
                if let Some(r) = sessions.get_mut(&session) {
                    r.workflow = Workflow::Reading;
                }
            }

            return Ok(Response::Prompt {
                text: format!(
                    "[{} — Reading]\n{} message(s)\nF - Forward  R - Backward  H - Help  X - Exit",
                    room.name, count
                ),
                hide_input: false,
            });
        }

        let blocked = self
            .db
            .blocks_by(username.as_str())
            .await
            .map_err(|e| HostError::Storage(format!("{e}")))?;
        let msg = match self
            .neighbour_step(room_id, &username, cursor, true, &blocked)
            .await?
        {
            ReadStep::Found(m) => m,
            ReadStep::Skipped(at) => {
                return Ok(self.stopped_in_blocked_run(session, at, "F").await);
            }
            ReadStep::End { last_skipped } => {
                // Only blocked messages were left: mark them read so they do
                // not keep the room showing as unread (`N` does the same).
                if let Some(last) = last_skipped {
                    let _ = self.db.mark_read(user_id, room_id, last).await;
                }
                // The prompt offers R / H / X, so the session is in reading
                // mode. `F <id>` past the last message from the command prompt
                // used to leave the workflow unset, and the very next `R` was
                // answered "No active workflow".
                {
                    let mut sessions = self.sessions.write().await;
                    if let Some(r) = sessions.get_mut(&session) {
                        r.workflow = Workflow::Reading;
                    }
                }
                return Ok(Response::Prompt {
                    text: format!(
                        "No more messages in {}.\nR - Backward  H - Help  X - Exit",
                        room.name
                    ),
                    hide_input: false,
                });
            }
        };

        // Advance read pointer and update session cursor.
        let _ = self.db.mark_read(user_id, room_id, msg.id).await;
        {
            let mut sessions = self.sessions.write().await;
            if let Some(r) = sessions.get_mut(&session) {
                r.current_message_id = Some(msg.id);
                r.workflow = Workflow::Reading;
            }
        }

        // Check neighbours for conditional nav hints.
        let has_prev = self
            .has_neighbour(room_id, &username, msg.id, false, &blocked)
            .await?;
        let has_next = self
            .has_neighbour(room_id, &username, msg.id, true, &blocked)
            .await?;

        Ok(Response::Prompt {
            text: build_message_with_nav(&msg, has_prev, has_next),
            hide_input: false,
        })
    }

    /// Reverse-read.
    ///
    /// `start_at = None` steps back from the reading cursor (or, with no
    /// cursor and not yet reading, shows the reading intro); only this step
    /// navigation advances the read pointer.
    ///
    /// `start_at = Some(id)` (reading mode's `R <id>`) starts AT that message,
    /// mirroring `F <id>`. The message is looked up by id and must be visible to
    /// the reader: in this room (or, in Mail, to or from them) and not from a
    /// blocked sender. If it is not (deleted, another room, blocked), the
    /// nearest earlier visible message is shown instead, with a notice naming
    /// the id that was not shown. An explicit jump never moves the read
    /// pointer, so a mistyped id cannot mark everything up to it as read.
    async fn handle_read_reverse(
        &self,
        session: SessionId,
        start_at: Option<i64>,
    ) -> Result<Response, HostError> {
        let (username, user_id, level, room_id) = match self.session_auth_or_guest(session).await {
            Ok(t) => t,
            Err(r) => return Ok(r),
        };

        let is_guest = level < PermissionLevel::User;
        let guest_rid = self.guest_room_id();
        if is_guest && Some(room_id) != guest_rid {
            return Ok(Response::Text(
                "You can only read messages in the Guests room.".into(),
            ));
        }

        let room = RoomStore::get_by_id(&self.db, room_id)
            .await
            .map_err(|e| HostError::Storage(format!("{e}")))?
            .ok_or_else(|| HostError::NotFound(format!("{room_id}")))?;

        // R with no position → jump to last message; otherwise go one back.
        let (cursor, already_reading) = {
            let sessions = self.sessions.read().await;
            let r = sessions.get(&session);
            let cursor = r.and_then(|r| r.current_message_id);
            let already_reading = r.is_some_and(|r| matches!(r.workflow, Workflow::Reading));
            (cursor, already_reading)
        };

        // First R with no cursor and not yet in reading mode → show intro.
        if start_at.is_none() && cursor.is_none() && !already_reading {
            let count = if room_id == MAIL_ROOM_ID {
                self.db.count_direct(&username).await
            } else {
                self.db.count_in_room(room_id).await
            }
            .map_err(|e| HostError::Storage(format!("{e}")))?;

            {
                let mut sessions = self.sessions.write().await;
                if let Some(r) = sessions.get_mut(&session) {
                    r.workflow = Workflow::Reading;
                }
            }

            return Ok(Response::Prompt {
                text: format!(
                    "[{} — Reading]\n{} message(s)\nF - Forward  R - Backward  H - Help  X - Exit",
                    room.name, count
                ),
                hide_input: false,
            });
        }

        let blocked = self
            .db
            .blocks_by(username.as_str())
            .await
            .map_err(|e| HostError::Storage(format!("{e}")))?;

        let mut notice = None;
        let found = match start_at {
            None => {
                self.neighbour_step(room_id, &username, cursor, false, &blocked)
                    .await?
            }
            Some(id) => {
                let wanted = MessageId::new(id);
                let direct = MessageStore::get_by_id(&self.db, wanted)
                    .await
                    .map_err(|e| HostError::Storage(format!("{e}")))?
                    .filter(|m| !blocked.contains(m.sender.as_str()));
                let visible = match direct {
                    Some(m) if room_id == MAIL_ROOM_ID => ((m.sender == username
                        || m.recipient.as_ref() == Some(&username))
                        && m.recipient.is_some())
                    .then_some(m),
                    Some(m) => self
                        .db
                        .is_in_room(m.id, room_id)
                        .await
                        .map_err(|e| HostError::Storage(format!("{e}")))?
                        .then_some(m),
                    None => None,
                };
                match visible {
                    Some(m) => ReadStep::Found(m),
                    None => {
                        // The query behind a step is strictly "earlier than the
                        // cursor", so stepping back from `id` itself lands on
                        // the nearest earlier visible message.
                        let step = self
                            .neighbour_step(room_id, &username, Some(wanted), false, &blocked)
                            .await?;
                        if let ReadStep::Found(m) = &step {
                            notice = Some(format!(
                                "#{id} is not available; showing #{}.",
                                m.id.as_i64()
                            ));
                        }
                        step
                    }
                }
            }
        };
        let msg = match found {
            ReadStep::Found(m) => m,
            ReadStep::Skipped(at) => {
                return Ok(self.stopped_in_blocked_run(session, at, "R").await);
            }
            ReadStep::End { .. } => {
                let missing = start_at
                    .map(|id| format!("#{id} is not available.\n"))
                    .unwrap_or_default();
                return Ok(Response::Prompt {
                    text: format!(
                        "{missing}No previous messages in {}.\nF - Forward  H - Help  X - Exit",
                        room.name
                    ),
                    hide_input: false,
                });
            }
        };

        // Only step navigation advances the read pointer; a jump to an explicit
        // id leaves it where it is. A failed write is logged, not fatal: the
        // message is still shown.
        if start_at.is_none() {
            if let Err(e) = self.db.mark_read(user_id, room_id, msg.id).await {
                warn!(
                    room = room_id.as_i64(),
                    "could not advance the read pointer: {e}"
                );
            }
        }
        {
            let mut sessions = self.sessions.write().await;
            if let Some(r) = sessions.get_mut(&session) {
                r.current_message_id = Some(msg.id);
                r.workflow = Workflow::Reading;
            }
        }

        // Check neighbours for conditional nav hints.
        let has_prev = self
            .has_neighbour(room_id, &username, msg.id, false, &blocked)
            .await?;
        let has_next = self
            .has_neighbour(room_id, &username, msg.id, true, &blocked)
            .await?;

        let body = build_message_with_nav(&msg, has_prev, has_next);
        Ok(Response::Prompt {
            text: match notice {
                Some(n) => format!("{n}\n{body}"),
                None => body,
            },
            hide_input: false,
        })
    }

    async fn handle_scan(&self, session: SessionId) -> Result<Response, HostError> {
        let (username, _, level, room_id) = match self.session_auth_or_guest(session).await {
            Ok(t) => t,
            Err(r) => return Ok(r),
        };

        let is_guest = level < PermissionLevel::User;
        let guest_rid = self.guest_room_id();
        if is_guest && Some(room_id) != guest_rid {
            return Ok(Response::Text(
                "You can only read messages in the Guests room.".into(),
            ));
        }

        let room = RoomStore::get_by_id(&self.db, room_id)
            .await
            .map_err(|e| HostError::Storage(format!("{e}")))?
            .ok_or_else(|| HostError::NotFound(format!("{room_id}")))?;

        // Mail is stored via `post_direct`, which never writes `room_messages`,
        // so the room join finds nothing there; use the direct-message query
        // exactly as N/F/R do (#408).
        let page = if room_id == MAIL_ROOM_ID {
            self.db.list_direct(&username, None, MESH_PAGE * 2).await
        } else {
            self.db.list_in_room(room_id, None, MESH_PAGE * 2).await
        }
        .map_err(|e| HostError::Storage(format!("{e}")))?;

        let blocked = self
            .db
            .blocks_by(username.as_str())
            .await
            .map_err(|e| HostError::Storage(format!("{e}")))?;
        let visible: Vec<_> = page
            .messages
            .iter()
            .filter(|m| !blocked.contains(m.sender.as_str()))
            .collect();

        if visible.is_empty() {
            return Ok(Response::Text(format!("No messages in {}.", room.name)));
        }

        let mut lines = vec![format!("[{} — scan]", room.name)];
        for msg in &visible {
            let flat: String = msg.content.replace('\r', "").replace('\n', " ");
            let snippet: String = flat.chars().take(40).collect();
            let ellipsis = if flat.chars().count() > 40 { "…" } else { "" };
            lines.push(format!(
                "#{} {}: {}{}",
                msg.id.as_i64(),
                msg.sender.as_str(),
                snippet,
                ellipsis
            ));
        }
        if page.next_cursor.is_some() {
            lines.push("(more — type F <id> to read from a message)".into());
        }
        Ok(Response::Text(lines.join("\n")))
    }

    async fn handle_enter_message(
        &self,
        session: SessionId,
        inline_body: Option<String>,
    ) -> Result<Response, HostError> {
        let (_sender, _, level, room_id) = match self.session_auth_or_guest(session).await {
            Ok(t) => t,
            Err(r) => return Ok(r),
        };
        let is_guest = level < PermissionLevel::User;
        let guest_rid = self.guest_room_id();
        if is_guest && Some(room_id) != guest_rid {
            return Ok(Response::Text(
                "You can only post messages in the Guests room.".into(),
            ));
        }

        // Guests cannot send mail.
        if is_guest && room_id == MAIL_ROOM_ID {
            return Ok(Response::Text("You must be verified to send mail.".into()));
        }

        {
            let sessions = self.sessions.read().await;
            if let Some(r) = sessions.get(&session) {
                if !matches!(r.workflow, Workflow::None) {
                    return Ok(Response::Error(
                        "A workflow is already in progress. Type 'cancel' first.".into(),
                    ));
                }
            }
        }

        let room = RoomStore::get_by_id(&self.db, room_id)
            .await
            .map_err(|e| HostError::Storage(format!("{e}")))?
            .ok_or_else(|| HostError::NotFound(format!("{room_id}")))?;

        if room.read_only && level < PermissionLevel::Aide {
            return Ok(Response::Error(format!("'{}' is read-only.", room.name)));
        }

        // ── Inline mode: body (and optional @recipient) supplied on the same line ──
        // Stage as a draft (AwaitingConfirmation) rather than posting immediately.
        // The user must send a lone "." to confirm. This makes the send idempotent
        // on lossy links: if "Message posted." is lost, retrying "." is safe.
        if let Some(raw) = inline_body {
            let raw = raw.trim();
            if raw.is_empty() {
                // Treat bare "E " (with trailing space) same as bare "E".
                // Fall through to the prompt flow below.
            } else if room_id == MAIL_ROOM_ID {
                // Mail inline: "E @recipient message" or "E recipient message"
                let (first, rest) = raw
                    .split_once(|c: char| c.is_whitespace())
                    .map(|(a, b)| (a, Some(b)))
                    .unwrap_or((raw, None));
                let recipient_str = first.trim_start_matches('@');
                match Username::new(recipient_str) {
                    Ok(recipient) => {
                        let exists = self
                            .db
                            .get_by_username(&recipient)
                            .await
                            .map_err(|e| HostError::Storage(format!("{e}")))?
                            .is_some();
                        if !exists {
                            return Ok(Response::Error(format!(
                                "User '{}' not found.",
                                recipient.as_str()
                            )));
                        }
                        let body = rest.unwrap_or("").trim();
                        if body.is_empty() {
                            return Ok(Response::Prompt {
                                text: format!("Enter message for {}:", recipient.as_str()),
                                hide_input: false,
                            });
                        }
                        return self
                            .stage_draft(session, room_id, Some(recipient), body)
                            .await;
                    }
                    Err(_) => {
                        return Ok(Response::Prompt {
                            text: "Enter recipient username:".into(),
                            hide_input: false,
                        });
                    }
                }
            } else {
                // Room inline: "E message text" → stage draft.
                return self.stage_draft(session, room_id, None, raw).await;
            }
        }

        // ── Prompt flow: no inline body ──────────────────────────────────────
        if room_id == MAIL_ROOM_ID {
            let mut sessions = self.sessions.write().await;
            if let Some(r) = sessions.get_mut(&session) {
                r.workflow = Workflow::Compose {
                    room_id,
                    stage: ComposeStage::AwaitingRecipient,
                };
            }
            return Ok(Response::Prompt {
                text: "Enter recipient username:".into(),
                hide_input: false,
            });
        }

        let mut sessions = self.sessions.write().await;
        if let Some(r) = sessions.get_mut(&session) {
            r.workflow = Workflow::Compose {
                room_id,
                stage: ComposeStage::AwaitingBody { recipient: None },
            };
        }
        Ok(Response::Prompt {
            text: format!("Enter your message for {}:", room.name),
            hide_input: false,
        })
    }

    async fn handle_delete(&self, session: SessionId, id: i64) -> Result<Response, HostError> {
        let (username, _, level, room_id) = match self.session_auth_user(session).await {
            Ok(t) => t,
            Err(r) => return Ok(r),
        };

        let msg_id = crate::ids::MessageId::new(id);
        let msg = MessageStore::get_by_id(&self.db, msg_id)
            .await
            .map_err(|e| HostError::Storage(format!("{e}")))?;

        let msg = match msg {
            None => return Ok(Response::Error(format!("Message #{id} not found."))),
            Some(m) => m,
        };

        // Message must be visible from the current room.
        // DMs live in the Mail room; room messages require a room_messages join.
        let in_room = if msg.recipient.is_some() {
            room_id == MAIL_ROOM_ID
        } else {
            MessageStore::is_in_room(&self.db, msg_id, room_id)
                .await
                .map_err(|e| HostError::Storage(format!("{e}")))?
        };
        if !in_room {
            return Ok(Response::Error(format!("Message #{id} not found.")));
        }

        let can_delete = level >= PermissionLevel::Aide
            || msg.sender == username
            || msg.recipient.as_ref() == Some(&username);

        if !can_delete {
            return Ok(Response::Error(
                "You can only delete your own messages.".into(),
            ));
        }

        // Audit when a privileged user moderates someone else's content. The
        // audit row commits in the same transaction as the delete, so a
        // privileged destruction of (possibly private) mail is never
        // unaudited. For mail the detail names both parties.
        if level >= PermissionLevel::Aide && msg.sender != username {
            let detail = match &msg.recipient {
                Some(r) => format!("by {} to {}", msg.sender.as_str(), r.as_str()),
                None => format!("by {}", msg.sender.as_str()),
            };
            let target = format!("#{id}");
            self.db
                .delete_message_audited(
                    msg_id,
                    Some(crate::db::MessageDeleteAudit {
                        actor: username.as_str(),
                        action: "delete_message",
                        target: &target,
                        detail: &detail,
                    }),
                )
                .await
                .map_err(|e| HostError::Storage(format!("{e}")))?;
        } else {
            MessageStore::delete(&self.db, msg_id)
                .await
                .map_err(|e| HostError::Storage(format!("{e}")))?;
        }

        Ok(Response::Text(format!("Message #{id} deleted.")))
    }

    async fn handle_fast_forward(&self, session: SessionId) -> Result<Response, HostError> {
        let (username, user_id, level, room_id) = match self.session_auth_or_guest(session).await {
            Ok(t) => t,
            Err(r) => return Ok(r),
        };

        let is_guest = level < PermissionLevel::User;
        let guest_rid = self.guest_room_id();
        if is_guest && Some(room_id) != guest_rid {
            return Ok(Response::Text(
                "You can only read messages in the Guests room.".into(),
            ));
        }

        // Mail has no `room_messages` rows; take the newest direct message
        // instead (#408). The pointer is the user's single high-water mark, so
        // in Mail it moves to the newest message *addressed to them*, never to
        // mail they sent, and the reply says how many unread messages that
        // skipped (counted before the pointer moves).
        let storage = |e: crate::db::StoreError| HostError::Storage(format!("{e}"));
        let (latest, unread) = if room_id == MAIL_ROOM_ID {
            let unread = self
                .db
                .unread_direct_count(&username, user_id, room_id)
                .await
                .map_err(storage)?;
            (
                self.db.latest_direct_to(&username).await.map_err(storage)?,
                unread,
            )
        } else {
            let unread = self
                .db
                .unread_count(user_id, room_id)
                .await
                .map_err(storage)?;
            (
                self.db
                    .list_recent_in_room(room_id, 1)
                    .await
                    .map_err(storage)?
                    .into_iter()
                    .next()
                    .map(|m| m.id),
                unread,
            )
        };

        if let Some(latest) = latest {
            self.db
                .mark_read(user_id, room_id, latest)
                .await
                .map_err(storage)?;
            Ok(Response::Text(format!(
                "Skipped to latest message ({unread} unread skipped)."
            )))
        } else {
            Ok(Response::Text("No messages in this room.".into()))
        }
    }
}

// ── Moderation helpers ────────────────────────────────────────────────────────

impl BbsHost {
    async fn handle_who_is_online(&self, session: SessionId) -> Result<Response, HostError> {
        match self.session_auth_user(session).await {
            Ok(_) => {}
            Err(r) => return Ok(r),
        }

        let sessions = self.sessions.read().await;
        let mut names: Vec<String> = sessions
            .values()
            .filter_map(|r| {
                r.username
                    .as_ref()
                    .map(|u| format!("{} [{}]", u.as_str(), r.level))
            })
            .collect();
        let anon = sessions.values().filter(|r| r.username.is_none()).count();
        drop(sessions);

        names.sort();
        let mut lines = vec![format!(
            "Online ({} user{}):",
            names.len(),
            if names.len() == 1 { "" } else { "s" }
        )];
        lines.extend(names);
        if anon > 0 {
            lines.push(format!("(+{anon} unauthenticated)"));
        }
        Ok(Response::Text(lines.join("\n")))
    }

    async fn handle_list_pending(&self, session: SessionId) -> Result<Response, HostError> {
        let (_, _, level, _) = match self.session_auth_user(session).await {
            Ok(t) => t,
            Err(r) => return Ok(r),
        };
        if level < PermissionLevel::Aide {
            return Ok(Response::Error("Aide access required.".into()));
        }

        let all_active = UserStore::list(&self.db, Some(UserStatus::Active), 200, 0)
            .await
            .map_err(|e| HostError::Storage(format!("{e}")))?;

        let pending: Vec<_> = all_active
            .iter()
            .filter(|u| u.permission_level == PermissionLevel::Unvalidated)
            .collect();

        if pending.is_empty() {
            return Ok(Response::Text("No accounts pending validation.".into()));
        }

        let usernames: Vec<Username> = pending.iter().map(|u| u.username.clone()).collect();
        let first_name = usernames[0].as_str().to_owned();
        let total = usernames.len();

        {
            let mut sessions = self.sessions.write().await;
            if let Some(r) = sessions.get_mut(&session) {
                r.workflow = Workflow::ReviewPending {
                    pending: usernames,
                    index: 0,
                };
            }
        }

        Ok(Response::Prompt {
            text: format!("#1 of {total}: {first_name}  — V Validate  S Skip  B Ban  X Exit"),
            hide_input: false,
        })
    }

    async fn handle_validate_user(
        &self,
        session: SessionId,
        username: Username,
    ) -> Result<Response, HostError> {
        let (actor, _, level, _) = match self.session_auth_user(session).await {
            Ok(t) => t,
            Err(r) => return Ok(r),
        };
        if level < PermissionLevel::Aide {
            return Ok(Response::Error("Aide access required.".into()));
        }

        let user = UserStore::get_by_username(&self.db, &username)
            .await
            .map_err(|e| HostError::Storage(format!("{e}")))?;

        let user = match user {
            None => return Ok(Response::Error("User not found.".into())),
            Some(u) => u,
        };

        if user.permission_level != PermissionLevel::Unvalidated {
            return Ok(Response::Error(format!(
                "'{}' is already {} — not pending validation.",
                username.as_str(),
                user.permission_level
            )));
        }

        UserStore::update(
            &self.db,
            user.id,
            None,
            None,
            Some(PermissionLevel::User),
            None,
        )
        .await
        .map_err(|e| HostError::Storage(format!("{e}")))?;

        // Promote any active sessions for this user immediately.
        {
            let mut sessions = self.sessions.write().await;
            for r in sessions.values_mut() {
                if r.username.as_ref() == Some(&username) {
                    r.level = PermissionLevel::User;
                }
            }
        }

        if let Err(e) = self
            .db
            .audit_write(actor.as_str(), "validate", Some(username.as_str()), None)
            .await
        {
            tracing::warn!("audit write failed: {e}");
        }

        let _ = self.events_tx.send(DomainEvent::UserValidated {
            user: username.clone(),
        });
        info!(%actor, %username, "user validated");
        Ok(Response::Text(format!(
            "'{}' validated — account is now active.",
            username.as_str()
        )))
    }

    /// Set a user's permission level (Sysop only). Backs `.AIDE`/`.SYSOP`/`.USER`
    /// over mesh/CLI; the web admin uses `admin_update_user`. See issue #127.
    async fn handle_set_user_level(
        &self,
        session: SessionId,
        username: Username,
        level: PermissionLevel,
    ) -> Result<Response, HostError> {
        let (actor, _, actor_level, _) = match self.session_auth_user(session).await {
            Ok(t) => t,
            Err(r) => return Ok(r),
        };
        if actor_level < PermissionLevel::Sysop {
            return Ok(Response::Error("Sysop access required.".into()));
        }
        // Guard against self-lockout — a sysop can't change their own level.
        if actor == username {
            return Ok(Response::Error("You can't change your own level.".into()));
        }

        let user = match UserStore::get_by_username(&self.db, &username)
            .await
            .map_err(|e| HostError::Storage(format!("{e}")))?
        {
            None => return Ok(Response::Error("User not found.".into())),
            Some(u) => u,
        };

        // Status and permission_level are orthogonal. Refuse to touch the level
        // of a non-active (banned/deleted) account: the new level would be
        // pushed into any live session below, re-empowering a user who is still
        // flagged banned. Re-activate first. (#127)
        if user.status != UserStatus::Active {
            return Ok(Response::Error(format!(
                "'{}' is {} — re-activate the account before changing its level.",
                username.as_str(),
                user.status
            )));
        }

        // Promotion to a role is for already-validated accounts; an unvalidated
        // account must be validated first (V) so it isn't silently activated here.
        if user.permission_level == PermissionLevel::Unvalidated {
            return Ok(Response::Error(format!(
                "'{}' isn't validated yet — use V {} first.",
                username.as_str(),
                username.as_str()
            )));
        }
        if user.permission_level == level {
            return Ok(Response::Error(format!(
                "'{}' is already {level}.",
                username.as_str()
            )));
        }

        // Backstop against removing the last Sysop. The self-change guard above
        // already prevents a lone sysop from demoting themselves over the mesh,
        // but enforce the invariant locally so it holds regardless of how this
        // handler is reached. (#127)
        if user.permission_level == PermissionLevel::Sysop && level < PermissionLevel::Sysop {
            let active = UserStore::list(&self.db, Some(UserStatus::Active), 500, 0)
                .await
                .map_err(|e| HostError::Storage(format!("{e}")))?;
            let sysops = active
                .iter()
                .filter(|u| u.permission_level == PermissionLevel::Sysop)
                .count();
            if sysops <= 1 {
                return Ok(Response::Error(
                    "Can't demote the last Sysop — promote another Sysop first.".into(),
                ));
            }
        }

        UserStore::update(&self.db, user.id, None, None, Some(level), None)
            .await
            .map_err(|e| HostError::Storage(format!("set level: {e}")))?;

        // Reflect the change in any live sessions. On a *demotion*, end the
        // user's sessions so they must re-authenticate at the lower level — a
        // stale elevated session must not outlive a privilege drop (mirrors the
        // web convention of invalidating a demoted user's token). On a
        // promotion, raise the level in place. (#127 follow-up)
        if level < user.permission_level {
            let ended: Vec<SessionId> = {
                let mut sessions = self.sessions.write().await;
                let ids: Vec<SessionId> = sessions
                    .iter()
                    .filter(|(_, r)| r.username.as_ref() == Some(&username))
                    .map(|(id, _)| *id)
                    .collect();
                for id in &ids {
                    sessions.remove(id);
                }
                ids
            };
            for id in ended {
                let _ = self.events_tx.send(DomainEvent::SessionEnded {
                    session: id,
                    reason: "permission level lowered".into(),
                });
            }
        } else {
            let mut sessions = self.sessions.write().await;
            for r in sessions.values_mut() {
                if r.username.as_ref() == Some(&username) {
                    r.level = level;
                }
            }
        }

        // A privilege change must never be silently un-audited: propagate a
        // failed audit write as an error instead of only logging it, so the
        // operation is reported failed rather than dropping the audit trail for
        // an escalation. (#127 follow-up)
        let detail = format!("level -> {level}");
        self.db
            .audit_write(
                actor.as_str(),
                "set_level",
                Some(username.as_str()),
                Some(&detail),
            )
            .await
            .map_err(|e| HostError::Storage(format!("audit log failed: {e}")))?;

        info!(%actor, %username, %level, "user level changed");
        Ok(Response::Text(format!(
            "'{}' is now {level}.",
            username.as_str()
        )))
    }

    async fn handle_block_user(
        &self,
        session: SessionId,
        target: Username,
        force: Option<bool>,
    ) -> Result<Response, HostError> {
        let (caller, caller_id, _, _) = match self.session_auth_user(session).await {
            Ok(t) => t,
            Err(r) => return Ok(r),
        };

        if caller == target {
            return Ok(Response::Error("You cannot block yourself.".into()));
        }

        let exists = self
            .db
            .get_by_username(&target)
            .await
            .map_err(|e| HostError::Storage(format!("{e}")))?
            .is_some();
        if !exists {
            return Ok(Response::Error("User not found.".into()));
        }

        let blocker = caller.as_str();
        let blocked = target.as_str();
        let currently = self
            .db
            .is_blocking(blocker, blocked)
            .await
            .map_err(|e| HostError::Storage(format!("{e}")))?;

        match force {
            Some(true) => {
                if currently {
                    return Ok(Response::Text(format!("'{blocked}' is already blocked.")));
                }
                self.db
                    .block_user(blocker, blocked)
                    .await
                    .map_err(|e| HostError::Storage(format!("{e}")))?;
                Ok(Response::Text(format!("'{blocked}' is now blocked.")))
            }
            Some(false) => {
                if !currently {
                    return Ok(Response::Text(format!(
                        "'{blocked}' is not currently blocked."
                    )));
                }
                self.unblock_and_report(caller_id, blocker, blocked).await
            }
            None => {
                if currently {
                    self.unblock_and_report(caller_id, blocker, blocked).await
                } else {
                    self.db
                        .block_user(blocker, blocked)
                        .await
                        .map_err(|e| HostError::Storage(format!("{e}")))?;
                    Ok(Response::Text(format!("'{blocked}' is now blocked.")))
                }
            }
        }
    }

    /// Lift a block and say what it hid.
    ///
    /// Messages sent while the block was up that reading has already carried
    /// the read pointer past won't come back in `N` — the pointer moved over
    /// them unseen so `N` wouldn't re-fetch the same hidden page forever.
    /// Rather than resurface them (which would mean rewinding the pointer and
    /// re-delivering everyone else's messages from that stretch too), say how
    /// many there were and where to start reading. (#367)
    async fn unblock_and_report(
        &self,
        blocker_id: UserId,
        blocker: &str,
        blocked: &str,
    ) -> Result<Response, HostError> {
        // Read before the block row goes away — it holds the start point.
        let hidden = self
            .db
            .hidden_while_blocked(blocker_id.as_i64(), blocker, blocked)
            .await
            .map_err(|e| HostError::Storage(format!("{e}")))?;

        self.db
            .unblock_user(blocker, blocked)
            .await
            .map_err(|e| HostError::Storage(format!("{e}")))?;

        let mut msg = format!("'{blocked}' is no longer blocked.");
        if let Some(h) = hidden {
            let plural = if h.count == 1 { "message" } else { "messages" };
            msg.push_str(&format!(
                " {} earlier {plural} of theirs stayed hidden — F {} to read from the oldest.",
                h.count,
                h.oldest.as_i64()
            ));
        }
        Ok(Response::Text(msg))
    }

    async fn handle_ban_user(
        &self,
        session: SessionId,
        username: Username,
    ) -> Result<Response, HostError> {
        let (actor, _, level, _) = match self.session_auth_user(session).await {
            Ok(t) => t,
            Err(r) => return Ok(r),
        };
        if level < PermissionLevel::Aide {
            return Ok(Response::Error("Aide access required.".into()));
        }

        let user = UserStore::get_by_username(&self.db, &username)
            .await
            .map_err(|e| HostError::Storage(format!("{e}")))?;

        let user = match user {
            None => return Ok(Response::Error("User not found.".into())),
            Some(u) => u,
        };

        if user.status == UserStatus::Banned {
            return Ok(Response::Error(format!(
                "'{}' is already banned.",
                username.as_str()
            )));
        }

        if user.permission_level >= level {
            return Ok(Response::Error(format!(
                "Cannot ban '{}' — equal or higher permission tier.",
                username.as_str()
            )));
        }

        UserStore::update(
            &self.db,
            user.id,
            None,
            Some(UserStatus::Banned),
            None,
            None,
        )
        .await
        .map_err(|e| HostError::Storage(format!("{e}")))?;
        // A permanent ban must not carry forward a stale expiry from an
        // earlier timeout (supply-drop-bbs-ax3 / #280) — see
        // admin_update_user's matching comment for the full rationale.
        UserStore::clear_suspension(&self.db, user.id)
            .await
            .map_err(|e| HostError::Storage(format!("{e}")))?;

        // Force-end any active sessions for this user.
        let to_end: Vec<SessionId> = {
            let mut sessions = self.sessions.write().await;
            let ids: Vec<SessionId> = sessions
                .iter()
                .filter(|(_, r)| r.username.as_ref() == Some(&username))
                .map(|(id, _)| *id)
                .collect();
            for id in &ids {
                sessions.remove(id);
            }
            ids
        };
        for id in to_end {
            let _ = self.events_tx.send(DomainEvent::SessionEnded {
                session: id,
                reason: "user banned".into(),
            });
        }

        if let Err(e) = self
            .db
            .audit_write(actor.as_str(), "ban", Some(username.as_str()), None)
            .await
        {
            tracing::warn!("audit write failed: {e}");
        }

        warn!(%actor, %username, "user banned");
        Ok(Response::Text(format!(
            "'{}' has been banned.",
            username.as_str()
        )))
    }

    async fn handle_timeout_user(
        &self,
        session: SessionId,
        username: Username,
        days: u8,
    ) -> Result<Response, HostError> {
        let (actor, _, level, _) = match self.session_auth_user(session).await {
            Ok(t) => t,
            Err(r) => return Ok(r),
        };
        if level < PermissionLevel::Aide {
            return Ok(Response::Error("Aide access required.".into()));
        }

        let user = UserStore::get_by_username(&self.db, &username)
            .await
            .map_err(|e| HostError::Storage(format!("{e}")))?;

        let user = match user {
            None => return Ok(Response::Error("User not found.".into())),
            Some(u) => u,
        };

        if user.status == UserStatus::Banned {
            let msg = if user.suspended_until.is_some() {
                format!("'{}' is already suspended.", username.as_str())
            } else {
                format!(
                    "'{}' is already permanently banned — UNBAN first to replace with a timeout.",
                    username.as_str()
                )
            };
            return Ok(Response::Error(msg));
        }

        if user.permission_level >= level {
            return Ok(Response::Error(format!(
                "Cannot suspend '{}' — equal or higher permission tier.",
                username.as_str()
            )));
        }

        self.admin_suspend_user(username.as_str(), days).await?;

        if let Err(e) = self
            .db
            .audit_write(
                actor.as_str(),
                "timeout",
                Some(username.as_str()),
                Some(&format!("{{\"days\":{days}}}")),
            )
            .await
        {
            tracing::warn!("audit write failed: {e}");
        }

        warn!(%actor, %username, days, "user suspended");
        Ok(Response::Text(format!(
            "'{}' has been suspended for {days} day(s).",
            username.as_str()
        )))
    }
}

// ── Additional command handlers ───────────────────────────────────────────────

impl BbsHost {
    async fn handle_unban_user(
        &self,
        session: SessionId,
        username: Username,
    ) -> Result<Response, HostError> {
        let (actor, _, level, _) = match self.session_auth_user(session).await {
            Ok(t) => t,
            Err(r) => return Ok(r),
        };
        if level < PermissionLevel::Sysop {
            return Ok(Response::Error("Sysop access required.".into()));
        }

        let user = UserStore::get_by_username(&self.db, &username)
            .await
            .map_err(|e| HostError::Storage(format!("{e}")))?;

        let user = match user {
            None => return Ok(Response::Error("User not found.".into())),
            Some(u) => u,
        };

        if user.status != UserStatus::Banned {
            return Ok(Response::Error(format!(
                "'{}' is not currently banned.",
                username.as_str()
            )));
        }

        UserStore::update(
            &self.db,
            user.id,
            None,
            Some(UserStatus::Active),
            None,
            None,
        )
        .await
        .map_err(|e| HostError::Storage(format!("{e}")))?;
        // Ends a timeout early, if this was a suspension rather than a
        // permanent ban (supply-drop-bbs-ax3 / #280) — harmless no-op
        // otherwise.
        UserStore::clear_suspension(&self.db, user.id)
            .await
            .map_err(|e| HostError::Storage(format!("{e}")))?;

        if let Err(e) = self
            .db
            .audit_write(actor.as_str(), "unban", Some(username.as_str()), None)
            .await
        {
            tracing::warn!("audit write failed: {e}");
        }

        info!(%actor, %username, "user unbanned");
        Ok(Response::Text(format!(
            "'{}' has been unbanned.",
            username.as_str()
        )))
    }

    async fn handle_list_users(
        &self,
        session: SessionId,
        filter: Option<String>,
    ) -> Result<Response, HostError> {
        let (_, _, level, _) = match self.session_auth_user(session).await {
            Ok(t) => t,
            Err(r) => return Ok(r),
        };

        let (status_filter, label) = match filter.as_deref() {
            None | Some("active") => (Some(UserStatus::Active), "active"),
            Some("banned") => (Some(UserStatus::Banned), "banned"),
            Some("deleted") if level >= PermissionLevel::Sysop => {
                (Some(UserStatus::Deleted), "deleted")
            }
            Some("all") if level >= PermissionLevel::Sysop => (None, "all"),
            Some("deleted") | Some("all") => {
                return Ok(Response::Error(
                    "Sysop access required for that filter.".into(),
                ))
            }
            Some(other) => {
                return Ok(Response::Error(format!(
                    "Unknown filter '{other}'. Use: active, banned, all (sysop)."
                )))
            }
        };

        let users = UserStore::list(&self.db, status_filter, 50, 0)
            .await
            .map_err(|e| HostError::Storage(format!("{e}")))?;

        if users.is_empty() {
            return Ok(Response::Text(format!("No {label} users found.")));
        }

        let mut lines = vec![format!("Users ({label}, {}):", users.len())];
        for u in &users {
            let lvl = match u.permission_level {
                PermissionLevel::Sysop => "sysop",
                PermissionLevel::Aide => "aide",
                PermissionLevel::User => "user",
                PermissionLevel::Unvalidated => "unval",
            };
            lines.push(format!(" {} [{}]", u.username.as_str(), lvl));
        }
        Ok(Response::Text(lines.join("\n")))
    }

    async fn handle_search_users(
        &self,
        session: SessionId,
        query: String,
    ) -> Result<Response, HostError> {
        // User search exposes every account's level and status, so it is an
        // Aide-and-above tool (docs, `Command::SearchUsers`, #411).
        match self.session_auth_user(session).await {
            Ok((_, _, level, _)) if level >= PermissionLevel::Aide => {}
            Ok(_) => return Ok(Response::Error("Aide access required.".into())),
            Err(r) => return Ok(r),
        }
        if query.is_empty() {
            return Ok(Response::Error("Usage: SEARCH <username>".into()));
        }

        let all = UserStore::list(&self.db, None, 500, 0)
            .await
            .map_err(|e| HostError::Storage(format!("{e}")))?;

        let q = query.to_lowercase();
        let matches: Vec<_> = all
            .iter()
            .filter(|u| u.username.as_str().to_lowercase().contains(&q))
            .collect();

        if matches.is_empty() {
            return Ok(Response::Text(format!("No users matching '{query}'.")));
        }

        let mut lines = vec![format!("Search '{query}' ({}):", matches.len())];
        for u in matches {
            let lvl = match u.permission_level {
                PermissionLevel::Sysop => "sysop",
                PermissionLevel::Aide => "aide",
                PermissionLevel::User => "user",
                PermissionLevel::Unvalidated => "unval",
            };
            let status = match u.status {
                UserStatus::Active => "",
                UserStatus::Banned => " [banned]",
                UserStatus::Deleted => " [deleted]",
            };
            lines.push(format!(" {} [{}]{}", u.username.as_str(), lvl, status));
        }
        Ok(Response::Text(lines.join("\n")))
    }

    async fn handle_user_info(
        &self,
        session: SessionId,
        username: Username,
    ) -> Result<Response, HostError> {
        match self.session_auth_user(session).await {
            Ok(_) => {}
            Err(r) => return Ok(r),
        }

        let user = UserStore::get_by_username(&self.db, &username)
            .await
            .map_err(|e| HostError::Storage(format!("{e}")))?;

        let user = match user {
            None => return Ok(Response::Error("User not found.".into())),
            Some(u) => u,
        };

        let session_count = {
            let sessions = self.sessions.read().await;
            sessions
                .values()
                .filter(|r| r.username.as_ref() == Some(&username))
                .count()
        };

        let lvl = match user.permission_level {
            PermissionLevel::Sysop => "sysop",
            PermissionLevel::Aide => "aide",
            PermissionLevel::User => "user",
            PermissionLevel::Unvalidated => "unvalidated",
        };
        let status = match user.status {
            UserStatus::Active => "active",
            UserStatus::Banned => "banned",
            UserStatus::Deleted => "deleted",
        };

        let mut lines = vec![
            format!("User: {}", user.username.as_str()),
            format!("Level: {lvl}  Status: {status}"),
        ];
        if let Some(ref dn) = user.display_name {
            lines.push(format!("Name: {dn}"));
        }
        lines.push(format!("Joined: {}", user.created_at));
        if let Some(last) = user.last_login_at {
            lines.push(format!("Last login: {last}"));
        }
        if session_count > 0 {
            lines.push(format!(
                "Online ({} session{})",
                session_count,
                if session_count == 1 { "" } else { "s" }
            ));
        }
        Ok(Response::Text(lines.join("\n")))
    }

    async fn handle_delete_user(
        &self,
        session: SessionId,
        username: Username,
    ) -> Result<Response, HostError> {
        let (actor, _, level, _) = match self.session_auth_user(session).await {
            Ok(t) => t,
            Err(r) => return Ok(r),
        };
        if level < PermissionLevel::Sysop {
            return Ok(Response::Error("Sysop access required.".into()));
        }

        let user = UserStore::get_by_username(&self.db, &username)
            .await
            .map_err(|e| HostError::Storage(format!("{e}")))?;

        let user = match user {
            None => return Ok(Response::Error("User not found.".into())),
            Some(u) => u,
        };

        if user.status == UserStatus::Deleted {
            return Ok(Response::Error(format!(
                "'{}' is already deleted.",
                username.as_str()
            )));
        }
        if user.permission_level >= level {
            return Ok(Response::Error(format!(
                "Cannot delete '{}' — equal or higher permission tier.",
                username.as_str()
            )));
        }

        UserStore::update(
            &self.db,
            user.id,
            None,
            Some(UserStatus::Deleted),
            None,
            None,
        )
        .await
        .map_err(|e| HostError::Storage(format!("{e}")))?;

        {
            let mut sessions = self.sessions.write().await;
            let to_end: Vec<SessionId> = sessions
                .iter()
                .filter(|(_, r)| r.username.as_ref() == Some(&username))
                .map(|(id, _)| *id)
                .collect();
            for id in to_end {
                sessions.remove(&id);
            }
        }

        if let Err(e) = self
            .db
            .audit_write(actor.as_str(), "delete_user", Some(username.as_str()), None)
            .await
        {
            tracing::warn!("audit write failed: {e}");
        }

        warn!(%actor, %username, "user deleted");
        Ok(Response::Text(format!(
            "'{}' has been deleted.",
            username.as_str()
        )))
    }

    async fn handle_edit_profile(&self, session: SessionId) -> Result<Response, HostError> {
        match self.session_auth_user(session).await {
            Ok(_) => {}
            Err(r) => return Ok(r),
        }
        {
            let sessions = self.sessions.read().await;
            if let Some(r) = sessions.get(&session) {
                if !matches!(r.workflow, Workflow::None) {
                    return Ok(Response::Error(
                        "A workflow is already in progress. Type 'cancel' first.".into(),
                    ));
                }
            }
        }
        {
            let mut sessions = self.sessions.write().await;
            if let Some(r) = sessions.get_mut(&session) {
                r.workflow = Workflow::EditProfile;
            }
        }
        Ok(Response::Prompt {
            text: "Enter your new display name (- to clear, CANCEL to abort):".into(),
            hide_input: false,
        })
    }

    async fn handle_change_password(&self, session: SessionId) -> Result<Response, HostError> {
        match self.session_auth_user(session).await {
            Ok(_) => {}
            Err(r) => return Ok(r),
        }
        {
            let sessions = self.sessions.read().await;
            if let Some(r) = sessions.get(&session) {
                if !matches!(r.workflow, Workflow::None) {
                    return Ok(Response::Error(
                        "A workflow is already in progress. Type 'cancel' first.".into(),
                    ));
                }
            }
        }
        {
            let mut sessions = self.sessions.write().await;
            if let Some(r) = sessions.get_mut(&session) {
                r.workflow = Workflow::ChangePassword {
                    stage: ChangePwdStage::VerifyOld { attempts: 0 },
                };
            }
        }
        Ok(Response::Prompt {
            text: "Current password:".into(),
            hide_input: true,
        })
    }

    async fn handle_set_user_password(
        &self,
        session: SessionId,
        target: Username,
    ) -> Result<Response, HostError> {
        let (actor, _, level, _) = match self.session_auth_user(session).await {
            Ok(t) => t,
            Err(r) => return Ok(r),
        };
        if level < PermissionLevel::Sysop {
            return Ok(Response::Error("Sysop access required.".into()));
        }
        let user = match UserStore::get_by_username(&self.db, &target)
            .await
            .map_err(|e| HostError::Storage(format!("{e}")))?
        {
            Some(u) => u,
            None => {
                return Ok(Response::Error(format!(
                    "User '{}' not found.",
                    target.as_str()
                )))
            }
        };

        // Generate a single-use temporary password server-side (never chosen
        // over the air) and flag the account so the user must pick a new one at
        // their next login. The temp value is returned to the sysop to convey
        // out-of-band. (#134)
        let temp = self
            .db
            .credentials()
            .reset_to_temp_password(user.id, Timestamp::now())
            .await
            .map_err(|e| HostError::Storage(format!("reset password: {e}")))?;

        if let Err(e) = self
            .db
            .audit_write(
                actor.as_str(),
                "set_user_password",
                Some(target.as_str()),
                None,
            )
            .await
        {
            tracing::warn!("audit write failed: {e}");
        }
        info!(%actor, %target, "sysop reset user to a temporary password");
        Ok(Response::Text(format!(
            "Temporary password for '{}': {temp}\n\
             They must change it at next login. Share it securely — it is visible on-air.",
            target.as_str()
        )))
    }

    async fn handle_create_room(
        &self,
        session: SessionId,
        name: &str,
    ) -> Result<Response, HostError> {
        let (actor, _, level, _) = match self.session_auth_user(session).await {
            Ok(t) => t,
            Err(r) => return Ok(r),
        };
        if level < PermissionLevel::Sysop {
            return Ok(Response::Error("Sysop access required.".into()));
        }

        let existing = self
            .db
            .get_by_name(name)
            .await
            .map_err(|e| HostError::Storage(format!("{e}")))?;
        if existing.is_some() {
            return Ok(Response::Error(format!("Room '{name}' already exists.")));
        }

        let room_id = RoomStore::create(
            &self.db,
            name,
            None,
            false,
            PermissionLevel::User,
            Timestamp::now(),
        )
        .await
        .map_err(|e| HostError::Storage(format!("create room: {e}")))?;

        if let Err(e) = self
            .db
            .audit_write(actor.as_str(), "create_room", Some(name), None)
            .await
        {
            tracing::warn!("audit write failed: {e}");
        }

        info!(%actor, %name, room = room_id.as_i64(), "room created");
        Ok(Response::Text(format!(
            "Room '{}' created (id={}).",
            name,
            room_id.as_i64()
        )))
    }

    async fn handle_delete_room(
        &self,
        session: SessionId,
        name: &str,
    ) -> Result<Response, HostError> {
        let (actor, _, level, _) = match self.session_auth_user(session).await {
            Ok(t) => t,
            Err(r) => return Ok(r),
        };
        if level < PermissionLevel::Sysop {
            return Ok(Response::Error("Sysop access required.".into()));
        }

        let room = self
            .db
            .get_by_name(name)
            .await
            .map_err(|e| HostError::Storage(format!("{e}")))?;

        let room = match room {
            None => return Ok(Response::Error(format!("Room '{name}' not found."))),
            Some(r) => r,
        };

        // Protect the three built-in system rooms.
        if room.id == LOBBY_ROOM_ID || room.id == MAIL_ROOM_ID || room.id == RoomId::new(3) {
            return Ok(Response::Error(format!(
                "Cannot delete system room '{}'.",
                room.name
            )));
        }

        RoomStore::delete(&self.db, room.id)
            .await
            .map_err(|e| HostError::Storage(format!("delete room: {e}")))?;

        if let Err(e) = self
            .db
            .audit_write(actor.as_str(), "delete_room", Some(name), None)
            .await
        {
            tracing::warn!("audit write failed: {e}");
        }

        info!(%actor, %name, "room deleted");
        Ok(Response::Text(format!("Room '{name}' deleted.")))
    }
}

// ── Command label (for log events) ───────────────────────────────────────────

/// Most bytes of draft preview sent to a radio session. MeshCore hard-truncates
/// a reply at 156 bytes and Meshtastic at 220; staying under the smaller keeps
/// the send/cancel instructions from being cut off after a long draft.
const RADIO_DRAFT_PREVIEW_MAX_BYTES: usize = 150;

/// The reply to cancelling a draft at the send prompt.
const CANCELLED_DRAFT: &str = "Cancelled. Nothing was sent.";

/// The staged-message preview shown before a post or mail is sent: the draft,
/// then how to confirm or abandon it. `C` cancels only at this prompt; `CANCEL`
/// works at every prompt. On a radio the echoed draft is clipped (with an
/// ellipsis) so the instructions always fit in one frame.
fn draft_preview(recipient: Option<&Username>, body: &str, on_radio: bool) -> String {
    const SUFFIX: &str = "\nType . to send, C to cancel";
    let prefix = recipient.map_or_else(String::new, |r| format!("To {}: ", r.as_str()));
    let body = if on_radio {
        let room = RADIO_DRAFT_PREVIEW_MAX_BYTES.saturating_sub(prefix.len() + SUFFIX.len());
        clip_to_bytes(body, room)
    } else {
        std::borrow::Cow::Borrowed(body)
    };
    format!("{prefix}{body}{SUFFIX}")
}

/// `s` cut to at most `max` bytes on a character boundary, ending in "…" when
/// anything was removed. When `max` is too small to hold the ellipsis the result
/// is empty, so the limit holds either way.
fn clip_to_bytes(s: &str, max: usize) -> std::borrow::Cow<'_, str> {
    const ELLIPSIS: &str = "…";
    if s.len() <= max {
        return std::borrow::Cow::Borrowed(s);
    }
    let Some(keep) = max.checked_sub(ELLIPSIS.len()) else {
        return std::borrow::Cow::Borrowed("");
    };
    let mut end = 0;
    for (i, c) in s.char_indices() {
        if i + c.len_utf8() > keep {
            break;
        }
        end = i + c.len_utf8();
    }
    std::borrow::Cow::Owned(format!("{}{ELLIPSIS}", &s[..end]))
}

fn cmd_label(cmd: &Command) -> &'static str {
    match cmd {
        Command::Help { .. } => "Help",
        Command::Login { .. } => "Login",
        Command::Register { .. } => "Register",
        Command::RegisterOneShot { .. } => "RegisterOneShot",
        Command::LoginOneShot { .. } => "LoginOneShot",
        Command::WorkflowReply { .. } => "WorkflowReply",
        Command::Cancel => "Cancel",
        Command::Logout | Command::Quit => "Logout",
        Command::Whoami => "Whoami",
        Command::ListRooms => "ListRooms",
        Command::GoNextUnread => "GoNextUnread",
        Command::ChangeRoom { .. } => "ChangeRoom",
        Command::GoMail => "GoMail",
        Command::ReadNew => "ReadNew",
        Command::ReadForward { .. } => "ReadForward",
        Command::ReadReverse => "ReadReverse",
        Command::ReadReverseFrom { .. } => "ReadReverseFrom",
        Command::ScanMessages => "ScanMessages",
        Command::FastForward => "FastForward",
        Command::EnterMessage { .. } => "EnterMessage",
        Command::DeleteMessage { .. } => "DeleteMessage",
        Command::WhoIsOnline => "WhoIsOnline",
        Command::ListPending => "ListPending",
        Command::ValidateUser { .. } => "ValidateUser",
        Command::SetUserLevel { .. } => "SetUserLevel",
        Command::BlockUser { .. } => "BlockUser",
        Command::BanUser { .. } => "BanUser",
        Command::UnbanUser { .. } => "UnbanUser",
        Command::TimeoutUser { .. } => "TimeoutUser",
        Command::EditProfile => "EditProfile",
        Command::ChangePassword => "ChangePassword",
        Command::EditRoom => "EditRoom",
        Command::EditUser { .. } => "EditUser",
        Command::CreateRoom { .. } => "CreateRoom",
        Command::DeleteRoom { .. } => "DeleteRoom",
        Command::Unknown { .. } => "Unknown",
        _ => "Other",
    }
}

// ── Username creation policy ────────────────────────────────────────────────────

/// The single source of truth for **new-username policy**, shared by the
/// `REGISTER` flow and admin user creation.
///
/// This is deliberately stricter than [`Username::new`]: the [`Username`] type is
/// the *storage* invariant (it must keep accepting every name already persisted,
/// so it stays lenient), whereas this is the *creation* policy — at least 3
/// characters, letters/digits/`-`/`_`, no leading or trailing `-`/`_`, not a
/// reserved name, within the type's length limit. Checks run most-specific-first
/// so the error names the rule that actually failed (e.g. a short name that also
/// starts with `-` reports "too short", not "bad character"). The upper-length
/// and reserved-name checks are delegated to [`Username::new`]. See issue #128.
fn validate_new_username(raw: &str) -> Result<Username, String> {
    // Mirror Username::new's normalisation (trim, strip one leading `@`,
    // lowercase) so length and charset are judged on the stored form.
    let trimmed = raw.trim();
    let normalized = trimmed
        .strip_prefix('@')
        .unwrap_or(trimmed)
        .to_ascii_lowercase();

    if normalized.is_empty() {
        return Err("Username can't be empty.".to_owned());
    }
    if normalized.chars().count() < 3 {
        return Err("Username must be at least 3 characters.".to_owned());
    }
    if !normalized
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Err("Username may only contain letters, digits, - and _.".to_owned());
    }
    let bytes = normalized.as_bytes();
    if matches!(bytes[0], b'-' | b'_') || matches!(bytes[bytes.len() - 1], b'-' | b'_') {
        return Err("Username can't start or end with - or _.".to_owned());
    }

    // Delegate the reserved-name and upper-length checks to the type, and use it
    // to construct the validated value. Any remaining failure carries its own
    // specific message.
    Username::new(normalized).map_err(|e| e.to_string())
}

// ── Help text ─────────────────────────────────────────────────────────────────

fn help_text(topic: Option<&str>, level: Option<PermissionLevel>, on_radio: bool) -> String {
    let logged_in = level.is_some();
    let is_aide = level >= Some(PermissionLevel::Aide);
    let is_sysop = level >= Some(PermissionLevel::Sysop);

    match topic {
        None => {
            if logged_in {
                HELP_QUICK_LOGGED_IN.to_owned()
            } else if on_radio {
                // Radio transports advertise one-shot auth (fewer round-trips).
                HELP_QUICK_ANON_RADIO.to_owned()
            } else {
                HELP_QUICK_ANON.to_owned()
            }
        }
        Some(t) => match t.to_ascii_lowercase().as_str() {
            "all" if logged_in => {
                // Operators must be able to discover their own toolset from
                // in-app help, so list the Aide/Sysop topics for those levels. (#126)
                let mut overview = HELP_OVERVIEW.to_owned();
                if is_aide {
                    overview.push_str("\nH AIDE — Moderation");
                }
                if is_sysop {
                    overview.push_str("\nH SYSOP — Admin");
                }
                overview
            }
            // Topics are spelled out. A bare letter that is also a command
            // (M, R, U, N) must reach `help_for_command` so `H N` explains the
            // N command instead of the Navigation topic (#407).
            "mail" if logged_in => HELP_MAIL.to_owned(),
            "read" | "reading" if logged_in => HELP_READING.to_owned(),
            // `P` and `A` are not commands, so the single letters stay as
            // topic aliases (they were documented in v1.4.2).
            "p" | "post" | "posting" if logged_in => HELP_POSTING.to_owned(),
            // SEARCH is Aide+, so a plain User's topic text leaves it out.
            "users" if is_aide => HELP_USERS_AIDE.to_owned(),
            "users" if logged_in => HELP_USERS.to_owned(),
            "nav" | "navigation" if logged_in => HELP_NAVIGATION.to_owned(),
            "a" | "acct" | "account" if logged_in => HELP_ACCOUNT.to_owned(),
            "aide" if is_aide => HELP_AIDE.to_owned(),
            "sysop" if is_sysop => HELP_SYSOP.to_owned(),
            cmd => help_for_command(cmd, level),
        },
    }
}

fn help_for_command(cmd: &str, level: Option<PermissionLevel>) -> String {
    let logged_in = level.is_some();
    let is_aide = level >= Some(PermissionLevel::Aide);
    let is_sysop = level >= Some(PermissionLevel::Sysop);

    let detail = match cmd {
        // ── Always available ─────────────────────────────────────────────
        "h" | "help" | "?" => {
            if logged_in {
                "H — show this help\n\
                 H MAIL/READ/POST/USERS/NAV/ACCT for topics\n\
                 H <cmd> for detail on one command (eg. H N)"
            } else {
                "H — show this help."
            }
        }
        "q" => {
            if logged_in {
                "Q — log out"
            } else {
                "Q — quit"
            }
        }
        "register" => {
            "REGISTER <user> — create an account (you'll be prompted for a password).\n\
             On a radio you can also do it in one message: REGISTER <user> <password>."
        }
        "login" => {
            "LOGIN <user> — log in (you'll be prompted for a password).\n\
             On a radio, one message works too: LOGIN <user> <password>."
        }
        "cancel" => "CANCEL — cancel the current workflow",

        // ── Logged-in only ───────────────────────────────────────────────
        "n" if logged_in => "N — read new messages since last visit",
        "f" if logged_in => "F — forward-read (oldest first)\nF <id> to start from a specific message",
        "r" if logged_in => "R — reverse-read (newest first)\nR <id> to start from a specific message",
        "s" if logged_in => "S — scan message headers in this room",
        "search" if is_aide => "SEARCH <query> — find users by username (substring match)",
        ".ff" if logged_in => ".FF — fast-forward past unread\nResets your last-read pointer to the latest message.",
        "e" if logged_in => "E — enter a message\nE <text> to post without a prompt\nIn Mail: E @user message",
        "d" if logged_in => "D <id> — delete a message\nAides and sysops can delete any message.",
        "g" if logged_in => "G — read unread here, else go to the next room with unread",
        "c" if logged_in => "C <name> — change room by name or number",
        "k" if logged_in => "K — list known rooms",
        "m" if logged_in => {
            "M — go to Mail (private messages)\n\
             In Mail: E to write, N to read new,\n\
             F/R older/newer, S scan, D <#> delete.\n\
             H MAIL for full mail help."
        }
        "w" if logged_in => "W — who's online",
        "b" if logged_in => {
            "B <user> — block / unblock user\n\
             Prefix + to force-block, - to force-unblock, or omit to toggle.\n\
             Hides their messages from you."
        }
        "profile" if logged_in => "PROFILE — edit your display name",
        "passwd" if logged_in => {
            "PASSWD — change your password\n\
             You'll be asked for your current password, then the new one twice."
        }
        "stop" if logged_in => "STOP — stop pending messages",

        // ── Aide+ only ───────────────────────────────────────────────────
        "v" if is_aide => "V — validate pending users\nEnters the user validation workflow.",
        "pending" if is_aide => "PENDING — list users awaiting validation",
        ".er" if is_aide => ".ER — edit current room\nEdit name, description, read-only flag, or min permission level.",
        ".eu" if is_aide => ".EU <user> — edit a user's profile or permissions\nAides cannot promote to Sysop.",
        "ban" if is_aide => "BAN <user> — ban a user account",
        "timeout" if is_aide => {
            "TIMEOUT <user> <days> — suspend a user account for 1-5 days\n\
             Logs them out immediately and rejects login with the days \
             remaining shown; reactivates automatically once the timeout \
             elapses. UNBAN lifts it early."
        }
        "u" | "users" if logged_in => {
            "U — list active user accounts\n\
             U banned — list banned accounts\n\
             U all — list all accounts (sysop)"
        }
        "whois" if logged_in => {
            "WHOIS <user> — show account details\n\
             Includes level, status, join date, last login, and active sessions."
        }

        // ── Sysop+ only ──────────────────────────────────────────────────
        "unban" if is_sysop => "UNBAN <user> — lift a ban",
        ".aide" | ".sysop" | ".user" if is_sysop => {
            ".AIDE/.SYSOP/.USER <user> — set a user's permission level\n\
             Promote a validated user to Aide or Sysop, or demote to User.\n\
             Validate pending users with V first."
        }
        ".c" if is_sysop => ".C — create a new room\nEnters the room creation workflow.",
        ".dr" if is_sysop => ".DR <name> — delete a room",
        ".du" if is_sysop => ".DU <user> — soft-delete a user account\nSets status to deleted and ends active sessions.",
        ".pw" if is_sysop => ".PW <user> — reset a user to a single-use temp password\nReturns a temp password to share; they must change it at next login.",
        "openaccess" if is_sysop => {
            "OPENACCESS — disable verification requirement (SHTF mode)\n\
             All registrations immediately receive User-level access.\n\
             Takes effect immediately and persists to config.toml."
        }
        "closeaccess" if is_sysop => {
            "CLOSEACCESS — restore verification requirement\n\
             New accounts must be validated by an aide or sysop.\n\
             Takes effect immediately and persists to config.toml."
        }
        "guestroom" if is_sysop => {
            "GUESTROOM <name> — set guest room (created if needed)\n\
             Unverified users are placed here and cannot leave.\n\
             GUESTROOM OFF to disable.\n\
             Takes effect immediately and persists to config.toml."
        }

        other => {
            return format!(
                "No help for '{other}'.\n\
                 H for commands, H mail/read/post/users/nav/acct for topics."
            )
        }
    };
    detail.to_owned()
}

const HELP_QUICK_ANON: &str = "\
REGISTER <user>  create an account\n\
LOGIN <user>     log in to your account";

/// Anonymous help shown on radio transports, where one-shot auth
/// (`REGISTER/LOGIN <user> <password>`) avoids a lossy prompt round-trip.
const HELP_QUICK_ANON_RADIO: &str = "\
REGISTER <user> <password>\n\
LOGIN <user> <password>\n\
(omit password to be prompted)";

// 156 bytes — must stay ≤ MAX_REPLY_BYTES (MAX_FRAME_SIZE(172) - 16 bytes overhead).
const HELP_QUICK_LOGGED_IN: &str = "\
 K  list rooms\n\
 C  change room\n\
 N  new messages\n\
 E  enter message\n\
 G  next unread\n\
 M  go to Mail\n\
 W  who's online\n\
 Q  log out\n\
H all - help topics";

const HELP_OVERVIEW: &str = "\
H MAIL — Mail\n\
H READ — Reading\n\
H POST — Posting\n\
H USERS — Users\n\
H NAV — Navigation\n\
H ACCT — Account";

const HELP_READING: &str = "\
Reading:\n\
 N    read new messages\n\
 F    forward (oldest first)\n\
 R    reverse (newest first)\n\
 F/R <#>  start at message #\n\
 S    scan headers\n\
 .FF  skip past unread";

/// Contextual help shown when `H`/`?` is pressed inside the one-at-a-time
/// reading sub-mode (`Workflow::Reading`). Lists only the keys valid there.
const HELP_READING_MODE: &str = "\
Reading mode:\n\
 F  next message\n\
 R  previous message\n\
 F/R <#>  jump to message\n\
 E  reply (E <text> drafts)\n\
 D  delete message\n\
 H  this help  X  exit";

const HELP_POSTING: &str = "\
Posting:\n\
 D <#>  delete\n\
 E      enter message (prompts)\n\
 E msg  draft a post (. sends, C cancels)\n\
 E @user msg  draft a DM inline";

const HELP_NAVIGATION: &str = "\
Navigation:\n\
 C    change room\n\
 G    unread here, else next room\n\
 K    list known rooms\n\
 M    go to Mail";

const HELP_MAIL: &str = "\
Mail (private messages):\n\
 M    go to Mail\n\
 E    write (prompts)\n\
 E @user msg  send inline\n\
 N    read new\n\
 F/R  older/newer\n\
 S    scan\n\
 D <#> delete";

const HELP_ACCOUNT: &str = "\
Account:\n\
 B      block / unblock a user\n\
 PASSWD  change your password\n\
 PROFILE edit your display name\n\
 Q      log out\n\
 W      who's online\n\
H USERS — Users";

const HELP_AIDE: &str = "\
Aide:\n\
 PENDING  pending users\n\
 V <u>   validate user\n\
 BAN <u>  ban a user\n\
 TIMEOUT <u> <d> suspend\n\
 .ER     edit current room\n\
H USERS — Users";

const HELP_USERS: &str = "\
Users:\n\
 U         list active\n\
 U banned  list banned\n\
 U all     list all\n\
 WHOIS <u> details";

/// `H USERS` for Aide and above: SEARCH is Aide+.
const HELP_USERS_AIDE: &str = "\
Users:\n\
 U         list active\n\
 U banned  list banned\n\
 U all     list all\n\
 SEARCH <q> find\n\
 WHOIS <u> details";

const HELP_SYSOP: &str = "\
Sysop:\n\
 .AIDE/.SYSOP/.USER <u>\n\
 .C .DR .DU .PW rooms/users\n\
 UNBAN <u> lift a ban\n\
 OPENACCESS skip verify\n\
 CLOSEACCESS require verify\n\
 GUESTROOM <name>|OFF";

// ── Formatting helpers ────────────────────────────────────────────────────────

fn build_message_with_nav(msg: &Message, has_prev: bool, has_next: bool) -> String {
    let mut nav = Vec::new();
    if has_prev {
        nav.push("R - Previous");
    }
    if has_next {
        nav.push("F - Next");
    }
    nav.push("E - Reply");
    format!("{}\n{}", format_message(msg), nav.join("  "))
}

fn format_message(msg: &Message) -> String {
    let id = msg.id.as_i64();
    let sender = msg.sender.as_str();
    // Collapse embedded newlines so a multiline body doesn't corrupt the listing
    // format (lines are separated by \n in the response text).
    let content = msg.content.replace('\r', "").replace('\n', " ");
    if let Some(ref recipient) = msg.recipient {
        let r = recipient.as_str();
        format!("#{id} [DM→{r}] {sender}: {content}")
    } else {
        format!("#{id} {sender}: {content}")
    }
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use bbs_plugin_api::{Command, Username};
    use tempfile::NamedTempFile;

    /// Every canned help string must fit in one companion frame.
    ///
    /// `SendTxtMsg` wire layout adds 16 bytes of overhead on top of the text.
    /// With `MAX_FRAME_SIZE = 172` the maximum text is 156 bytes.
    #[test]
    fn help_strings_fit_mesh_payload() {
        // MAX_FRAME_SIZE(172) - 16 bytes overhead = 156 bytes max text.
        const MESH_MAX: usize = 156;
        let cases = [
            ("HELP_QUICK_ANON", HELP_QUICK_ANON),
            ("HELP_QUICK_ANON_RADIO", HELP_QUICK_ANON_RADIO),
            ("HELP_QUICK_LOGGED_IN", HELP_QUICK_LOGGED_IN),
            ("HELP_OVERVIEW", HELP_OVERVIEW),
            ("HELP_MAIL", HELP_MAIL),
            ("HELP_READING", HELP_READING),
            ("HELP_READING_MODE", HELP_READING_MODE),
            ("HELP_POSTING", HELP_POSTING),
            ("HELP_NAVIGATION", HELP_NAVIGATION),
            ("HELP_ACCOUNT", HELP_ACCOUNT),
            ("HELP_AIDE", HELP_AIDE),
            ("HELP_USERS", HELP_USERS),
            ("HELP_USERS_AIDE", HELP_USERS_AIDE),
            ("HELP_SYSOP", HELP_SYSOP),
        ];
        for (name, s) in cases {
            assert!(
                s.len() <= MESH_MAX,
                "{name} is {} bytes — exceeds {MESH_MAX}-byte MeshCore payload limit",
                s.len()
            );
        }
    }

    /// Issue #126: `H all` must list the Aide/Sysop help topics for users at
    /// those levels so operators can discover their admin toolset in-app.
    #[test]
    fn help_all_lists_admin_topics_by_level() {
        let user = help_text(Some("all"), Some(PermissionLevel::User), false);
        assert!(
            !user.contains("AIDE") && !user.contains("SYSOP"),
            "a plain User should not see admin topics: {user}"
        );

        let aide = help_text(Some("all"), Some(PermissionLevel::Aide), false);
        assert!(
            aide.contains("H AIDE"),
            "aide should see the AIDE topic: {aide}"
        );
        assert!(
            !aide.contains("H SYSOP"),
            "an aide should not see the SYSOP topic: {aide}"
        );

        let sysop = help_text(Some("all"), Some(PermissionLevel::Sysop), false);
        assert!(
            sysop.contains("H AIDE") && sysop.contains("H SYSOP"),
            "sysop should see both admin topics: {sysop}"
        );
        // Must still fit one MeshCore frame.
        const MESH_MAX: usize = 156;
        assert!(
            sysop.len() <= MESH_MAX,
            "sysop `H all` is {} bytes — exceeds {MESH_MAX}",
            sysop.len()
        );
    }

    async fn make_host() -> (Arc<BbsHost>, NamedTempFile) {
        let f = NamedTempFile::new().unwrap();
        let db = Database::open(&f.path().to_string_lossy())
            .await
            .expect("db open");
        (Arc::new(BbsHost::new(db)), f)
    }

    /// Bypass the validation workflow for a registered user in tests.
    async fn force_validate(host: &BbsHost, username: &Username) {
        let user = UserStore::get_by_username(&host.db, username)
            .await
            .unwrap()
            .unwrap();
        UserStore::update(
            &host.db,
            user.id,
            None,
            None,
            Some(PermissionLevel::User),
            None,
        )
        .await
        .unwrap();
        // Also update any active sessions.
        let mut sessions = host.sessions.write().await;
        for r in sessions.values_mut() {
            if r.username.as_ref() == Some(username) {
                r.level = PermissionLevel::User;
            }
        }
    }

    #[tokio::test]
    async fn create_and_end_session() {
        let (host, _db) = make_host().await;
        let sid = host.create_session("test").await.unwrap();
        assert_eq!(host.sessions.read().await.len(), 1);
        host.end_session(sid).await.unwrap();
        assert_eq!(host.sessions.read().await.len(), 0);
    }

    #[tokio::test]
    async fn end_unknown_session_is_ok() {
        let (host, _db) = make_host().await;
        let fake = SessionId::__internal_new(9999);
        host.end_session(fake).await.unwrap();
    }

    #[tokio::test]
    async fn permission_ctx_unknown_session_errors() {
        let (host, _db) = make_host().await;
        let fake = SessionId::__internal_new(9999);
        assert!(matches!(
            host.permission_ctx(fake).await,
            Err(HostError::UnknownSession(_))
        ));
    }

    #[tokio::test]
    async fn permission_ctx_pre_auth_is_unvalidated() {
        let (host, _db) = make_host().await;
        let sid = host.create_session("test").await.unwrap();
        let ctx = host.permission_ctx(sid).await.unwrap();
        assert_eq!(ctx.level(), PermissionLevel::Unvalidated);
        assert!(ctx.username().is_none());
    }

    #[tokio::test]
    async fn help_command_returns_text() {
        let (host, _db) = make_host().await;
        let sid = host.create_session("test").await.unwrap();
        let resp = host
            .process_command(sid, Command::Help { topic: None })
            .await
            .unwrap();
        assert!(matches!(resp, Response::Text(_)));
    }

    #[tokio::test]
    async fn whoami_pre_auth() {
        let (host, _db) = make_host().await;
        let sid = host.create_session("test").await.unwrap();
        let resp = host.process_command(sid, Command::Whoami).await.unwrap();
        let Response::Text(text) = resp else {
            panic!("expected Text")
        };
        assert!(text.contains("Not logged in"));
    }

    #[tokio::test]
    async fn logout_ends_session() {
        let (host, _db) = make_host().await;
        let sid = host.create_session("test").await.unwrap();
        let resp = host.process_command(sid, Command::Logout).await.unwrap();
        assert_eq!(resp, Response::LoggedOut);
        assert_eq!(host.sessions.read().await.len(), 0);
    }

    /// Regression: REGISTER against a session the host no longer has must surface
    /// `UnknownSession` — so the mesh transport refreshes and replays it — rather
    /// than fabricate a "choose a password" prompt while silently dropping the
    /// workflow write. `handle_login` already did this; `handle_register` did
    /// not, which is why a logout-then-register dropped the first password reply
    /// to the anonymous banner (the over-the-air QA bug).
    #[tokio::test]
    async fn register_on_ended_session_errors() {
        let (host, _db) = make_host().await;
        let sid = host.create_session("meshcore").await.unwrap();
        host.end_session(sid).await.unwrap();
        let resp = host
            .process_command(
                sid,
                Command::Register {
                    username: "ghost".into(),
                },
            )
            .await;
        assert!(
            matches!(resp, Err(HostError::UnknownSession(_))),
            "REGISTER on an ended session must surface UnknownSession, got: {resp:?}"
        );
    }

    /// `handle_login` has surfaced `UnknownSession` on a missing session all
    /// along — this pins that parity so the two auth entry points can't drift.
    #[tokio::test]
    async fn login_on_ended_session_errors() {
        let (host, _db) = make_host().await;
        let uname = Username::new("ghostl").unwrap();

        // Register + validate a real user so LOGIN gets past the username lookup
        // and reaches the session write (where the missing-session check lives).
        let sid = host.create_session("meshcore").await.unwrap();
        host.process_command(
            sid,
            Command::Register {
                username: uname.as_str().to_owned(),
            },
        )
        .await
        .unwrap();
        host.process_command(
            sid,
            Command::WorkflowReply {
                reply: "password1".into(),
            },
        )
        .await
        .unwrap();
        host.process_command(
            sid,
            Command::WorkflowReply {
                reply: "password1".into(),
            },
        )
        .await
        .unwrap();
        force_validate(&host, &uname).await;

        // Now LOGIN on a session the host has ended.
        let sid2 = host.create_session("meshcore").await.unwrap();
        host.end_session(sid2).await.unwrap();
        let resp = host
            .process_command(sid2, Command::Login { username: uname })
            .await;
        assert!(
            matches!(resp, Err(HostError::UnknownSession(_))),
            "LOGIN on an ended session must surface UnknownSession, got: {resp:?}"
        );
    }

    /// Regression for the one-shot session-squash bug: a `LOGIN <user> <pw>`
    /// against a session the host no longer has must surface `UnknownSession`,
    /// NOT report `LoggedIn` while writing nothing. The latter pinned the mesh
    /// transport's prefix mapping to a dead session, so every command after a
    /// one-shot login failed with "Unknown session" / the anonymous banner.
    #[tokio::test]
    async fn login_oneshot_on_ended_session_errors() {
        let (host, _db) = make_host().await;
        let uname = Username::new("ghosto").unwrap();

        // Register + validate a real user so the one-shot login passes the
        // username/password checks and reaches finalize_login.
        let sid = host.create_session("meshcore").await.unwrap();
        host.process_command(
            sid,
            Command::RegisterOneShot {
                username: uname.as_str().to_owned(),
                password: "password1".into(),
            },
        )
        .await
        .unwrap();
        force_validate(&host, &uname).await;

        // One-shot login on a session the host has ended.
        let sid2 = host.create_session("meshcore").await.unwrap();
        host.end_session(sid2).await.unwrap();
        let resp = host
            .process_command(
                sid2,
                Command::LoginOneShot {
                    username: uname,
                    password: "password1".into(),
                },
            )
            .await;
        assert!(
            matches!(resp, Err(HostError::UnknownSession(_))),
            "one-shot LOGIN on an ended session must surface UnknownSession, got: {resp:?}"
        );
    }

    /// One-shot REGISTER on a dead session must surface `UnknownSession` BEFORE
    /// persisting the account — otherwise the transport's replay on a fresh
    /// session would bounce off "username taken", and the original session
    /// stays squashed.
    #[tokio::test]
    async fn register_oneshot_on_ended_session_errors() {
        let (host, _db) = make_host().await;
        let sid = host.create_session("meshcore").await.unwrap();
        host.end_session(sid).await.unwrap();
        let resp = host
            .process_command(
                sid,
                Command::RegisterOneShot {
                    username: "ghostr".into(),
                    password: "password1".into(),
                },
            )
            .await;
        assert!(
            matches!(resp, Err(HostError::UnknownSession(_))),
            "one-shot REGISTER on an ended session must surface UnknownSession, got: {resp:?}"
        );
        // The account must NOT have been created (no orphaned half-registration).
        let exists = host
            .db
            .get_by_username(&Username::new("ghostr").unwrap())
            .await
            .unwrap();
        assert!(
            exists.is_none(),
            "one-shot REGISTER on a dead session must not persist the account"
        );
    }

    #[tokio::test]
    async fn events_broadcasts_session_created() {
        let (host, _db) = make_host().await;
        let mut rx = host.events();
        let sid = host.create_session("test").await.unwrap();
        let ev = rx.recv().await.unwrap();
        assert!(matches!(ev, DomainEvent::SessionCreated { session, .. } if session == sid));
    }

    #[tokio::test]
    async fn register_and_login_full_flow() {
        let (host, _db) = make_host().await;
        let sid = host.create_session("test").await.unwrap();
        let uname = Username::new("alice").unwrap();

        let r = host
            .process_command(
                sid,
                Command::Register {
                    username: uname.as_str().to_owned(),
                },
            )
            .await
            .unwrap();
        // Registration goes straight to a self-describing password prompt — no
        // display-name step (it defaults to the username; set later via PROFILE).
        assert!(
            matches!(&r, Response::Prompt { text, .. }
                if text.to_lowercase().contains("password") && text.contains("alice")),
            "expected a self-describing password prompt, got: {r:?}"
        );

        host.process_command(
            sid,
            Command::WorkflowReply {
                reply: "s3cr3t!!".into(),
            },
        )
        .await
        .unwrap();
        let r = host
            .process_command(
                sid,
                Command::WorkflowReply {
                    reply: "s3cr3t!!".into(),
                },
            )
            .await
            .unwrap();
        assert_eq!(
            r,
            Response::LoggedIn {
                user: uname.clone()
            }
        );

        // First registrant is promoted to Sysop automatically.
        let ctx = host.permission_ctx(sid).await.unwrap();
        assert_eq!(ctx.level(), PermissionLevel::Sysop);
        assert_eq!(ctx.username(), Some(&uname));
        let sessions = host.sessions.read().await;
        assert_eq!(sessions[&sid].current_room, LOBBY_ROOM_ID);
    }

    #[tokio::test]
    async fn room_navigation_requires_auth() {
        let (host, _db) = make_host().await;
        let sid = host.create_session("test").await.unwrap();
        let resp = host.process_command(sid, Command::ListRooms).await.unwrap();
        assert!(matches!(resp, Response::Error(_)));
    }

    #[tokio::test]
    async fn list_rooms_after_login() {
        let (host, _db) = make_host().await;
        let sid = host.create_session("test").await.unwrap();
        let uname = Username::new("bob").unwrap();

        // Register bob.
        host.process_command(
            sid,
            Command::Register {
                username: uname.as_str().to_owned(),
            },
        )
        .await
        .unwrap();
        host.process_command(
            sid,
            Command::WorkflowReply {
                reply: "password1".into(),
            },
        )
        .await
        .unwrap();
        host.process_command(
            sid,
            Command::WorkflowReply {
                reply: "password1".into(),
            },
        )
        .await
        .unwrap();

        // Validate bob so he can use room commands.
        force_validate(&host, &uname).await;

        // K now returns Prompt (Workflow::Rooms) so the user can pick by number.
        let resp = host.process_command(sid, Command::ListRooms).await.unwrap();
        let Response::Prompt { text, .. } = resp else {
            panic!("expected Prompt from ListRooms")
        };
        assert!(text.contains("Lobby"));
    }

    #[tokio::test]
    async fn enter_and_read_message() {
        let (host, _db) = make_host().await;
        let sid = host.create_session("test").await.unwrap();
        let uname = Username::new("carol").unwrap();

        // Register carol.
        host.process_command(
            sid,
            Command::Register {
                username: uname.as_str().to_owned(),
            },
        )
        .await
        .unwrap();
        host.process_command(
            sid,
            Command::WorkflowReply {
                reply: "password1".into(),
            },
        )
        .await
        .unwrap();
        host.process_command(
            sid,
            Command::WorkflowReply {
                reply: "password1".into(),
            },
        )
        .await
        .unwrap();

        // Validate carol so she can post messages.
        force_validate(&host, &uname).await;

        // Enter a message.
        let r = host
            .process_command(sid, Command::EnterMessage { body: None })
            .await
            .unwrap();
        assert!(matches!(r, Response::Prompt { .. }));
        let r = host
            .process_command(
                sid,
                Command::WorkflowReply {
                    reply: "Hello, Lobby!".into(),
                },
            )
            .await
            .unwrap();
        // After body input the host should now show a confirmation prompt.
        assert!(
            matches!(r, Response::Prompt { .. }),
            "expected confirmation Prompt after body, got: {r:?}"
        );
        // Send "." to confirm and post.
        let r = host
            .process_command(sid, Command::WorkflowReply { reply: ".".into() })
            .await
            .unwrap();
        assert_eq!(r, Response::Text("Message posted.".into()));

        // Read new — should see it (read pointer was at 0 before posting).
        // Note: the message we just posted is now at the read pointer, so
        // a second read should find nothing. First read should work.
        let r2 = host.process_command(sid, Command::ReadNew).await.unwrap();
        // Either sees the message or says "no new" depending on whether mark_read
        // ran during post. Since we don't mark on post, we should see it.
        let _ = r2; // just assert it doesn't error
    }

    #[tokio::test]
    async fn cancel_clears_workflow() {
        let (host, _db) = make_host().await;
        let sid = host.create_session("test").await.unwrap();

        // Start a registration workflow.
        let uname = Username::new("dave").unwrap();
        host.process_command(
            sid,
            Command::Register {
                username: uname.as_str().to_owned(),
            },
        )
        .await
        .unwrap();

        // Cancel it.
        let r = host.process_command(sid, Command::Cancel).await.unwrap();
        assert!(matches!(r, Response::Text(_)));

        // Should no longer be in a workflow — next WorkflowReply is an error.
        let r = host
            .process_command(
                sid,
                Command::WorkflowReply {
                    reply: "anything".into(),
                },
            )
            .await
            .unwrap();
        assert!(matches!(r, Response::Error(_)));
    }

    #[tokio::test]
    async fn login_wrong_password_lockout() {
        let (host, _db) = make_host().await;
        let sid = host.create_session("test").await.unwrap();
        let uname = Username::new("eve").unwrap();

        // Register eve.
        host.process_command(
            sid,
            Command::Register {
                username: uname.as_str().to_owned(),
            },
        )
        .await
        .unwrap();
        host.process_command(
            sid,
            Command::WorkflowReply {
                reply: "password1".into(),
            },
        )
        .await
        .unwrap();
        host.process_command(
            sid,
            Command::WorkflowReply {
                reply: "password1".into(),
            },
        )
        .await
        .unwrap();
        host.process_command(sid, Command::Logout).await.unwrap();

        // Login with wrong password 3 times.
        let sid2 = host.create_session("test").await.unwrap();
        host.process_command(
            sid2,
            Command::Login {
                username: uname.clone(),
            },
        )
        .await
        .unwrap();

        for _ in 0..2 {
            let r = host
                .process_command(
                    sid2,
                    Command::WorkflowReply {
                        reply: "wrong".into(),
                    },
                )
                .await
                .unwrap();
            assert!(matches!(r, Response::Prompt { .. }));
        }

        let r = host
            .process_command(
                sid2,
                Command::WorkflowReply {
                    reply: "wrong".into(),
                },
            )
            .await
            .unwrap();
        assert!(matches!(r, Response::Error(_)));
    }

    // ── Registration: sysop notification ─────────────────────────────────────

    /// Full registration workflow for a username/password pair.
    async fn do_register(host: &BbsHost, sid: SessionId, username: &str, password: &str) {
        let uname = Username::new(username).unwrap();
        host.process_command(
            sid,
            Command::Register {
                username: uname.as_str().to_owned(),
            },
        )
        .await
        .unwrap();
        // password
        host.process_command(
            sid,
            Command::WorkflowReply {
                reply: password.into(),
            },
        )
        .await
        .unwrap();
        // confirm
        host.process_command(
            sid,
            Command::WorkflowReply {
                reply: password.into(),
            },
        )
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn registration_dms_sysop() {
        let (host, _db) = make_host().await;

        // First registrant — auto-promoted to sysop.
        let s1 = host.create_session("test").await.unwrap();
        do_register(&host, s1, "sysop", "s3cr3t!!").await;

        let sysop_name = Username::new("sysop").unwrap();

        // No DMs yet (first user, no notification sent).
        let page = MessageStore::list_direct(&host.db, &sysop_name, None, 10)
            .await
            .unwrap();
        assert!(
            page.messages.is_empty(),
            "first registrant should receive no notification DM"
        );

        // Second registrant — should trigger a DM to sysop.
        let s2 = host.create_session("test").await.unwrap();
        do_register(&host, s2, "newuser", "abc12345").await;

        let page = MessageStore::list_direct(&host.db, &sysop_name, None, 10)
            .await
            .unwrap();
        assert_eq!(
            page.messages.len(),
            1,
            "sysop should receive exactly one notification DM"
        );
        let dm = &page.messages[0];
        assert_eq!(dm.sender, Username::__internal_system("bbs"));
        assert_eq!(dm.recipient.as_ref(), Some(&sysop_name));
        assert!(
            dm.content.contains("newuser"),
            "DM should mention the new username"
        );
        assert!(
            dm.content.to_lowercase().contains("verify")
                || dm.content.to_lowercase().contains("v newuser"),
            "DM should hint at the verify command"
        );
    }

    /// Registration no longer has a display-name step: REGISTER advances straight
    /// to a password prompt, and the account is created with no display name (it
    /// shows the username until changed via PROFILE). This removes the lossy
    /// round-trip and the failure mode where a re-sent command was captured as
    /// the display name.
    #[tokio::test]
    async fn register_skips_display_name_step() {
        let (host, _db) = make_host().await;
        let sid = host.create_session("test").await.unwrap();

        let resp = host
            .process_command(
                sid,
                Command::Register {
                    username: "qatester1".to_owned(),
                },
            )
            .await
            .unwrap();
        // First prompt is the password (self-describing), not a display-name ask.
        match &resp {
            Response::Prompt { text, .. } => {
                let t = text.to_lowercase();
                assert!(t.contains("password"), "expected password prompt: {text}");
                assert!(
                    !t.contains("display name"),
                    "registration must not ask for a display name: {text}"
                );
                assert!(
                    text.contains("qatester1"),
                    "prompt should name the user: {text}"
                );
            }
            other => panic!("expected a prompt, got {other:?}"),
        }
        let stage_is_password = {
            let sessions = host.sessions.read().await;
            matches!(
                sessions[&sid].workflow,
                Workflow::Register {
                    stage: RegisterStage::Password,
                    ..
                }
            )
        };
        assert!(stage_is_password, "should be at the password stage");

        // Complete registration; the account has no display name.
        host.process_command(
            sid,
            Command::WorkflowReply {
                reply: "hunter2!".into(),
            },
        )
        .await
        .unwrap();
        let done = host
            .process_command(
                sid,
                Command::WorkflowReply {
                    reply: "hunter2!".into(),
                },
            )
            .await
            .unwrap();
        assert!(matches!(done, Response::LoggedIn { .. }));
        let user = host
            .db
            .get_by_username(&Username::new("qatester1").unwrap())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            user.display_name, None,
            "display name should default to None"
        );
    }

    /// A re-sent REGISTER while mid-registration restarts registration with the
    /// new username instead of being captured as a password — the core fix for
    /// the lost-prompt corruption (a "Failed" REGISTER set the username, the next
    /// REGISTER became the display name, and chat text became the password).
    #[tokio::test]
    async fn register_command_escapes_active_registration() {
        let (host, _db) = make_host().await;
        let sid = host.create_session("test").await.unwrap();

        host.process_command(
            sid,
            Command::Register {
                username: "tcf".to_owned(),
            },
        )
        .await
        .unwrap();

        // User didn't see the prompt and retypes the command with a new name.
        let resp = host
            .process_command(
                sid,
                Command::WorkflowReply {
                    reply: "REGISTER tcm1".into(),
                },
            )
            .await
            .unwrap();

        // It restarts registration as 'tcm1' (a fresh password prompt for tcm1),
        // NOT captured as tcf's password.
        match &resp {
            Response::Prompt { text, .. } => {
                assert!(text.contains("tcm1"), "should restart as tcm1: {text}");
                assert!(
                    text.to_lowercase().contains("password"),
                    "should prompt for password: {text}"
                );
            }
            other => panic!("expected a prompt, got {other:?}"),
        }
        let registering_tcm1 = {
            let sessions = host.sessions.read().await;
            matches!(
                &sessions[&sid].workflow,
                Workflow::Register { username, .. } if username.as_str() == "tcm1"
            )
        };
        assert!(registering_tcm1, "workflow should now be registering tcm1");
    }

    /// A LOGIN command escapes an active registration (switches flows), and a
    /// REGISTER escapes an active login. Passwords are never reinterpreted.
    #[tokio::test]
    async fn login_register_escape_each_other() {
        let (host, _db) = make_host().await;

        // Seed an existing account to log into.
        let setup = host.create_session("test").await.unwrap();
        do_register(&host, setup, "alice", "s3cr3t!!").await;

        // Mid-registration, LOGIN switches to the login flow.
        let sid = host.create_session("test").await.unwrap();
        host.process_command(
            sid,
            Command::Register {
                username: "bob".to_owned(),
            },
        )
        .await
        .unwrap();
        let resp = host
            .process_command(
                sid,
                Command::WorkflowReply {
                    reply: "login alice".into(),
                },
            )
            .await
            .unwrap();
        assert!(
            matches!(&resp, Response::Prompt { text, .. } if text.to_lowercase().contains("password") && text.contains("alice")),
            "LOGIN should switch to login for alice, got: {resp:?}"
        );
        let logging_in = {
            let sessions = host.sessions.read().await;
            matches!(&sessions[&sid].workflow, Workflow::Login { username, .. } if username.as_str() == "alice")
        };
        assert!(logging_in, "should be in the login workflow for alice");

        // A password that merely *looks* like normal text is NOT reinterpreted:
        // an ordinary password is accepted as the password.
        let s2 = host.create_session("test").await.unwrap();
        host.process_command(
            s2,
            Command::Register {
                username: "carol".to_owned(),
            },
        )
        .await
        .unwrap();
        let resp = host
            .process_command(
                s2,
                Command::WorkflowReply {
                    reply: "hello world pw".into(),
                },
            )
            .await
            .unwrap();
        // Advanced to confirm — the text was taken as the password, not a command.
        assert!(
            matches!(&resp, Response::Prompt { text, .. } if text.to_lowercase().contains("confirm")),
            "ordinary text should be taken as the password, got: {resp:?}"
        );
    }

    // ── One-shot auth (REGISTER/LOGIN <user> <password>) ──────────────────────

    /// `REGISTER <user> <password>` creates the account and logs in from a single
    /// message — no prompts. Far fewer round-trips on lossy multi-hop links.
    #[tokio::test]
    async fn register_oneshot_creates_and_logs_in() {
        let (host, _db) = make_host().await;
        let sid = host.create_session("test").await.unwrap();

        let resp = host
            .process_command(
                sid,
                Command::RegisterOneShot {
                    username: "alice".into(),
                    password: "hunter2!".into(),
                },
            )
            .await
            .unwrap();
        assert!(
            matches!(resp, Response::LoggedIn { .. }),
            "one-shot register should log in immediately, got: {resp:?}"
        );

        let user = host
            .db
            .get_by_username(&Username::new("alice").unwrap())
            .await
            .unwrap()
            .expect("account created");
        assert_eq!(user.display_name, None, "display name defaults to username");
        let ctx = host.permission_ctx(sid).await.unwrap();
        assert_eq!(ctx.username(), Some(&Username::new("alice").unwrap()));
        assert_eq!(
            ctx.level(),
            PermissionLevel::Sysop,
            "first registrant is promoted to Sysop"
        );
    }

    #[tokio::test]
    async fn register_oneshot_rejects_short_password() {
        let (host, _db) = make_host().await;
        let sid = host.create_session("test").await.unwrap();

        let resp = host
            .process_command(
                sid,
                Command::RegisterOneShot {
                    username: "alice".into(),
                    password: "short".into(),
                },
            )
            .await
            .unwrap();
        assert!(
            matches!(&resp, Response::Error(e) if e.to_lowercase().contains("8 characters")),
            "short password should be rejected, got: {resp:?}"
        );
        assert!(
            host.db
                .get_by_username(&Username::new("alice").unwrap())
                .await
                .unwrap()
                .is_none(),
            "no account should be created on a rejected one-shot register"
        );
    }

    #[tokio::test]
    async fn login_oneshot_succeeds_with_correct_password() {
        let (host, _db) = make_host().await;
        let s0 = host.create_session("test").await.unwrap();
        do_register(&host, s0, "alice", "s3cr3t!!").await;

        let sid = host.create_session("test").await.unwrap();
        let resp = host
            .process_command(
                sid,
                Command::LoginOneShot {
                    username: Username::new("alice").unwrap(),
                    password: "s3cr3t!!".into(),
                },
            )
            .await
            .unwrap();
        assert!(
            matches!(resp, Response::LoggedIn { .. }),
            "one-shot login should authenticate, got: {resp:?}"
        );
        let ctx = host.permission_ctx(sid).await.unwrap();
        assert_eq!(ctx.username(), Some(&Username::new("alice").unwrap()));
    }

    #[tokio::test]
    async fn login_oneshot_wrong_password_fails() {
        let (host, _db) = make_host().await;
        let s0 = host.create_session("test").await.unwrap();
        do_register(&host, s0, "alice", "s3cr3t!!").await;

        let sid = host.create_session("test").await.unwrap();
        let resp = host
            .process_command(
                sid,
                Command::LoginOneShot {
                    username: Username::new("alice").unwrap(),
                    password: "wrongpass".into(),
                },
            )
            .await
            .unwrap();
        assert!(
            matches!(&resp, Response::Error(e) if e.contains("Login failed")),
            "wrong one-shot password should fail, got: {resp:?}"
        );
        let ctx = host.permission_ctx(sid).await.unwrap();
        assert_eq!(
            ctx.username(),
            None,
            "must not be authenticated after a bad password"
        );
    }

    /// A failed one-shot login must NOT sleep on the event loop; instead the next
    /// rapid attempt is rejected immediately by the shared backoff throttle. This
    /// is what stops one-shot login from being a scriptable event-loop-stall DoS.
    #[tokio::test]
    async fn login_oneshot_throttles_rapid_failures() {
        let (host, _db) = make_host().await;
        let s0 = host.create_session("test").await.unwrap();
        do_register(&host, s0, "alice", "s3cr3t!!").await;

        let sid = host.create_session("test").await.unwrap();
        let bad = |pw: &str| Command::LoginOneShot {
            username: Username::new("alice").unwrap(),
            password: pw.into(),
        };

        // First wrong attempt: generic failure, records a backoff window.
        let r1 = host.process_command(sid, bad("wrongone")).await.unwrap();
        assert!(
            matches!(&r1, Response::Error(e) if e.contains("Login failed")),
            "first failure should be a generic Login failed, got: {r1:?}"
        );
        // Immediate second attempt is throttled (rejected fast, not slept on).
        let r2 = host.process_command(sid, bad("wrongtwo")).await.unwrap();
        assert!(
            matches!(&r2, Response::Error(e) if e.to_lowercase().contains("too many")),
            "rapid second attempt should be throttled, got: {r2:?}"
        );
    }

    /// A re-sent `REGISTER <user> <password>` mid-registration escapes the
    /// interactive flow and completes one-shot — the lost-prompt recovery path,
    /// now collapsed to a single message.
    #[tokio::test]
    async fn workflow_reply_register_with_password_escapes_to_one_shot() {
        let (host, _db) = make_host().await;
        let sid = host.create_session("test").await.unwrap();

        host.process_command(
            sid,
            Command::Register {
                username: "aaa".into(),
            },
        )
        .await
        .unwrap();
        let resp = host
            .process_command(
                sid,
                Command::WorkflowReply {
                    reply: "register bob hunter2!".into(),
                },
            )
            .await
            .unwrap();
        assert!(
            matches!(resp, Response::LoggedIn { .. }),
            "one-shot escape should create + log in 'bob', got: {resp:?}"
        );
        assert!(
            host.db
                .get_by_username(&Username::new("bob").unwrap())
                .await
                .unwrap()
                .is_some(),
            "'bob' should have been created"
        );
        assert!(
            host.db
                .get_by_username(&Username::new("aaa").unwrap())
                .await
                .unwrap()
                .is_none(),
            "the abandoned 'aaa' registration must not have created an account"
        );
        let ctx = host.permission_ctx(sid).await.unwrap();
        assert_eq!(ctx.username(), Some(&Username::new("bob").unwrap()));
    }

    #[test]
    fn auth_escape_recognizes_register_and_login_only() {
        assert_eq!(
            auth_escape("REGISTER tcm1"),
            Some(AuthEscape::Register {
                username: "tcm1".into(),
                password: None
            })
        );
        assert_eq!(
            auth_escape("  register   TCF  "),
            Some(AuthEscape::Register {
                username: "TCF".into(),
                password: None
            })
        );
        assert_eq!(
            auth_escape("login alice"),
            Some(AuthEscape::Login {
                username: Username::new("alice").unwrap(),
                password: None
            })
        );
        // A trailing word is taken as a one-shot password.
        assert_eq!(
            auth_escape("register bob hunter2!"),
            Some(AuthEscape::Register {
                username: "bob".into(),
                password: Some("hunter2!".into())
            })
        );
        assert_eq!(
            auth_escape("login alice s3cr3tpw"),
            Some(AuthEscape::Login {
                username: Username::new("alice").unwrap(),
                password: Some("s3cr3tpw".into())
            })
        );
        // No argument → not an escape (a bare keyword is left to the workflow).
        assert_eq!(auth_escape("register"), None);
        assert_eq!(auth_escape("login"), None);
        // Other words are never escapes — they may be a legitimate password.
        assert_eq!(auth_escape("hello there friend"), None);
        assert_eq!(auth_escape("help"), None);
        assert_eq!(auth_escape("s3cr3t!!"), None);
    }

    /// Issue #128: `REGISTER` validates the username up front and returns a
    /// specific error (too short / invalid chars / reserved) instead of
    /// accepting invalid names into the flow or showing a generic banner.
    #[tokio::test]
    async fn register_enforces_username_rules() {
        let (host, _db) = make_host().await;
        let sid = host.create_session("test").await.unwrap();

        let too_short = host
            .process_command(
                sid,
                Command::Register {
                    username: "ab".into(),
                },
            )
            .await
            .unwrap();
        assert!(
            matches!(&too_short, Response::Error(e) if e.contains("3 character")),
            "too-short username should be rejected specifically, got: {too_short:?}"
        );

        let bad_chars = host
            .process_command(
                sid,
                Command::Register {
                    username: "bad!name".into(),
                },
            )
            .await
            .unwrap();
        assert!(
            matches!(&bad_chars, Response::Error(e) if e.to_lowercase().contains("letters, digits")),
            "invalid-charset username should be rejected specifically, got: {bad_chars:?}"
        );

        let reserved = host
            .process_command(
                sid,
                Command::Register {
                    username: "bbs".into(),
                },
            )
            .await
            .unwrap();
        assert!(
            matches!(&reserved, Response::Error(e) if e.to_lowercase().contains("reserved")),
            "reserved username should be rejected specifically, got: {reserved:?}"
        );

        // A valid username advances straight to the password prompt.
        let ok = host
            .process_command(
                sid,
                Command::Register {
                    username: "alice".into(),
                },
            )
            .await
            .unwrap();
        assert!(
            matches!(&ok, Response::Prompt { text, .. } if text.to_lowercase().contains("password")),
            "valid username should start registration, got: {ok:?}"
        );
    }

    /// A demotion made outside this process has to reach a live session.
    ///
    /// `supply-drop-bbs user demote` writes to the database from another
    /// process and cannot evict sessions the way the in-BBS `.USER` command
    /// does, so the level is read back per command. Before that, the session
    /// kept the level it logged in with and the aide-only commands that came
    /// with it. (#373)
    #[tokio::test]
    async fn a_demotion_from_outside_the_process_takes_effect_at_once() {
        let (host, _db) = make_host().await;

        // First registrant is Sysop and stays logged in throughout.
        let sysop_sid = host.create_session("test").await.unwrap();
        register_and_login(
            &host,
            sysop_sid,
            &Username::new("sysop").unwrap(),
            "pass1234",
        )
        .await;

        let aide_sid = host.create_session("test").await.unwrap();
        let aide_name = Username::new("bob").unwrap();
        register_and_login(&host, aide_sid, &aide_name, "pass1234").await;
        let aide_id = UserStore::get_by_username(&host.db, &aide_name)
            .await
            .unwrap()
            .unwrap()
            .id;
        UserStore::update(
            &host.db,
            aide_id,
            None,
            None,
            Some(PermissionLevel::Aide),
            None,
        )
        .await
        .unwrap();

        // An aide can see the pending-user queue.
        let allowed = host
            .process_command(aide_sid, Command::ListPending)
            .await
            .unwrap();
        assert!(
            !matches!(allowed, Response::Error(_)),
            "an aide should be allowed PENDING, got: {allowed:?}"
        );

        // Demote straight in the database, as a separate process would. The
        // session map still says Aide.
        UserStore::update(
            &host.db,
            aide_id,
            None,
            None,
            Some(PermissionLevel::User),
            None,
        )
        .await
        .unwrap();

        let refused = host
            .process_command(aide_sid, Command::ListPending)
            .await
            .unwrap();
        assert!(
            matches!(refused, Response::Error(ref e) if e.contains("Aide access required")),
            "the demotion should take effect on the next command, got: {refused:?}"
        );

        // And the session's cached level was corrected, not just the answer.
        let sessions = host.sessions.read().await;
        assert_eq!(
            sessions[&aide_sid].level,
            PermissionLevel::User,
            "the session should hold the level the account now has"
        );
    }

    /// Log in `name` as the second registrant (a User; the first registrant,
    /// who becomes Sysop, stays logged in on its own session) and return the
    /// session, the account id, and an event receiver past the logins.
    async fn second_user_logged_in(
        host: &BbsHost,
        name: &str,
    ) -> (SessionId, UserId, broadcast::Receiver<DomainEvent>) {
        let sysop_sid = host.create_session("test").await.unwrap();
        register_and_login(
            host,
            sysop_sid,
            &Username::new("sysop").unwrap(),
            "pass1234",
        )
        .await;
        let sid = host.create_session("test").await.unwrap();
        let uname = Username::new(name).unwrap();
        register_and_login(host, sid, &uname, "pass1234").await;
        let id = UserStore::get_by_username(&host.db, &uname)
            .await
            .unwrap()
            .unwrap()
            .id;
        let rx = host.events_tx.subscribe();
        (sid, id, rx)
    }

    /// The session still exists, so the transport's id stays good, but nobody
    /// is logged in on it any more.
    async fn logged_out_in_place(host: &BbsHost, sid: SessionId) -> bool {
        let sessions = host.sessions.read().await;
        match sessions.get(&sid) {
            Some(r) => r.username.is_none() && r.user_id.is_none(),
            None => false,
        }
    }

    fn expect_session_ended(
        rx: &mut broadcast::Receiver<DomainEvent>,
        sid: SessionId,
        reason: &str,
    ) {
        loop {
            match rx.try_recv() {
                Ok(DomainEvent::SessionEnded { session, reason: r }) => {
                    assert_eq!(session, sid);
                    assert_eq!(r, reason);
                    return;
                }
                Ok(_) => continue,
                Err(e) => panic!("expected SessionEnded({reason}), got {e:?}"),
            }
        }
    }

    const BANNED: &str = "Your account has been banned. You have been logged out.";
    const GONE: &str = "Your account no longer exists. You have been logged out.";
    const SUSPENDED_3: &str =
        "Your account has been suspended for 3 more day(s). You have been logged out.";

    /// A ban made outside this process ends the live session on its next
    /// command, and the command does not run.
    ///
    /// Banning keeps the permission level, so the per-command level re-read
    /// sees nothing to change; the status has to be read. The CLI used to
    /// print "session ended" here while the session went on. (#377, #381)
    #[tokio::test]
    async fn a_ban_from_outside_the_process_ends_the_session() {
        let (host, _db) = make_host().await;
        let (sid, id, _rx) = second_user_logged_in(&host, "mallory").await;
        let before = host.process_command(sid, Command::ReadNew).await.unwrap();
        assert!(!matches!(before, Response::Error(_)), "got: {before:?}");

        UserStore::update(&host.db, id, None, Some(UserStatus::Banned), None, None)
            .await
            .unwrap();

        let resp = host.process_command(sid, Command::ReadNew).await.unwrap();
        assert_eq!(resp, Response::Error(BANNED.into()));
        assert!(logged_out_in_place(&host, sid).await);

        // The id is still good: the next command is refused as not logged in,
        // not as an unknown session, and a login is refused as a ban.
        let next = host.process_command(sid, Command::ReadNew).await.unwrap();
        assert!(
            matches!(&next, Response::Error(e) if e.starts_with("Not logged in")),
            "got: {next:?}"
        );
    }

    /// The same for a sysop, whose preserved level would otherwise keep every
    /// sysop command open to them. This is the compromised-account case the
    /// CLI ban exists for. (#381)
    #[tokio::test]
    async fn a_banned_sysop_loses_sysop_commands_at_once() {
        let (host, _db) = make_host().await;
        let sid = host.create_session("test").await.unwrap();
        let name = Username::new("root").unwrap();
        register_and_login(&host, sid, &name, "pass1234").await;
        let id = UserStore::get_by_username(&host.db, &name)
            .await
            .unwrap()
            .unwrap()
            .id;
        let allowed = host
            .process_command(sid, Command::ListPending)
            .await
            .unwrap();
        assert!(!matches!(allowed, Response::Error(_)), "got: {allowed:?}");

        UserStore::update(&host.db, id, None, Some(UserStatus::Banned), None, None)
            .await
            .unwrap();

        let resp = host
            .process_command(sid, Command::ListPending)
            .await
            .unwrap();
        assert_eq!(resp, Response::Error(BANNED.into()));
        assert!(logged_out_in_place(&host, sid).await);
    }

    /// A suspension made outside this process ends the session and says how
    /// long is left.
    #[tokio::test]
    async fn a_suspension_from_outside_the_process_ends_the_session() {
        let (host, _db) = make_host().await;
        let (sid, id, _rx) = second_user_logged_in(&host, "mallory").await;

        let until =
            Timestamp::from_utc(Timestamp::now().as_offset_datetime() + time::Duration::hours(60));
        UserStore::suspend(&host.db, id, until).await.unwrap();

        let resp = host.process_command(sid, Command::ListRooms).await.unwrap();
        assert_eq!(resp, Response::Error(SUSPENDED_3.into()));
        assert!(logged_out_in_place(&host, sid).await);
    }

    /// A suspension that runs out while the user is logged in is lifted, as at
    /// login, rather than throwing them out.
    #[tokio::test]
    async fn an_expired_suspension_is_lifted_not_enforced() {
        let (host, _db) = make_host().await;
        let (sid, id, _rx) = second_user_logged_in(&host, "carol").await;

        let until =
            Timestamp::from_utc(Timestamp::now().as_offset_datetime() - time::Duration::hours(1));
        UserStore::suspend(&host.db, id, until).await.unwrap();

        let resp = host.process_command(sid, Command::ListRooms).await.unwrap();
        assert!(
            !matches!(resp, Response::Error(_)),
            "an expired suspension should not refuse the command, got: {resp:?}"
        );
        assert!(!logged_out_in_place(&host, sid).await);
        let user = UserStore::get_by_id(&host.db, id).await.unwrap().unwrap();
        assert_eq!(
            user.status,
            UserStatus::Active,
            "the suspension should be lifted"
        );
        assert_eq!(user.suspended_until, None);
    }

    /// A soft-deleted account ends the session.
    #[tokio::test]
    async fn a_deleted_account_ends_the_session() {
        let (host, _db) = make_host().await;
        let (sid, id, _rx) = second_user_logged_in(&host, "dave").await;
        UserStore::update(&host.db, id, None, Some(UserStatus::Deleted), None, None)
            .await
            .unwrap();
        let resp = host.process_command(sid, Command::ListRooms).await.unwrap();
        assert_eq!(resp, Response::Error(GONE.into()));
        assert!(logged_out_in_place(&host, sid).await);
    }

    /// An account row removed outright ends the session too, where the level
    /// re-read used to carry on with the cached level.
    #[tokio::test]
    async fn a_removed_account_row_ends_the_session() {
        let (host, _db) = make_host().await;
        let (sid, id, _rx) = second_user_logged_in(&host, "erin").await;
        UserStore::hard_delete(&host.db, id).await.unwrap();
        let resp = host.process_command(sid, Command::ListRooms).await.unwrap();
        assert_eq!(resp, Response::Error(GONE.into()));
        assert!(logged_out_in_place(&host, sid).await);
    }

    /// The account's other sessions go too, the way the in-process ban sweeps
    /// them, not just the one that sent the command.
    #[tokio::test]
    async fn a_ban_logs_the_account_out_of_its_other_sessions_too() {
        let (host, _db) = make_host().await;
        let (sid, id, mut rx) = second_user_logged_in(&host, "mallory").await;
        let second = host.create_session("test").await.unwrap();
        let ok = host
            .process_command(
                second,
                Command::LoginOneShot {
                    username: Username::new("mallory").unwrap(),
                    password: "pass1234".into(),
                },
            )
            .await
            .unwrap();
        assert!(matches!(ok, Response::LoggedIn { .. }), "got: {ok:?}");
        while rx.try_recv().is_ok() {}

        UserStore::update(&host.db, id, None, Some(UserStatus::Banned), None, None)
            .await
            .unwrap();
        let resp = host.process_command(sid, Command::ReadNew).await.unwrap();
        assert_eq!(resp, Response::Error(BANNED.into()));

        assert!(logged_out_in_place(&host, sid).await);
        assert!(
            !host.sessions.read().await.contains_key(&second),
            "the account's other session should be removed"
        );
        expect_session_ended(&mut rx, second, "user banned");
    }

    /// Only the barred account's sessions end. Another user's session, and a
    /// session nobody has logged into, carry on.
    #[tokio::test]
    async fn barring_one_account_leaves_other_sessions_alone() {
        let (host, _db) = make_host().await;
        let (sid, id, _rx) = second_user_logged_in(&host, "mallory").await;
        let other = host.create_session("test").await.unwrap();
        register_and_login(&host, other, &Username::new("frank").unwrap(), "pass1234").await;
        let anon = host.create_session("test").await.unwrap();

        UserStore::update(&host.db, id, None, Some(UserStatus::Banned), None, None)
            .await
            .unwrap();

        let resp = host
            .process_command(other, Command::ListRooms)
            .await
            .unwrap();
        assert!(!matches!(resp, Response::Error(_)), "got: {resp:?}");
        let resp = host
            .process_command(anon, Command::Help { topic: None })
            .await
            .unwrap();
        assert!(!matches!(resp, Response::Error(_)), "got: {resp:?}");
        {
            let sessions = host.sessions.read().await;
            assert!(sessions.contains_key(&other));
            assert!(sessions.contains_key(&anon));
            assert!(
                sessions.get(&sid).and_then(|r| r.user_id).is_some(),
                "a barred session is logged out on its own next command, not someone else's"
            );
        }

        // The barred session itself is refused on its own next command.
        let resp = host.process_command(sid, Command::ListRooms).await.unwrap();
        assert_eq!(resp, Response::Error(BANNED.into()));
        assert!(logged_out_in_place(&host, sid).await);
    }

    /// The same read that catches a demotion still catches a promotion, which
    /// is what it was originally there for.
    #[tokio::test]
    async fn a_promotion_from_outside_the_process_still_takes_effect() {
        let (host, _db) = make_host().await;

        let sysop_sid = host.create_session("test").await.unwrap();
        register_and_login(
            &host,
            sysop_sid,
            &Username::new("sysop").unwrap(),
            "pass1234",
        )
        .await;

        // A second account stays Unvalidated, so rooms are closed to it.
        let sid = host.create_session("test").await.unwrap();
        let name = Username::new("bob").unwrap();
        register_and_login(&host, sid, &name, "pass1234").await;
        let id = UserStore::get_by_username(&host.db, &name)
            .await
            .unwrap()
            .unwrap()
            .id;

        let before = host.process_command(sid, Command::ListRooms).await.unwrap();
        assert!(
            matches!(before, Response::Text(ref t) if t.contains("pending validation")),
            "an unvalidated account should be held back, got: {before:?}"
        );

        UserStore::update(&host.db, id, None, None, Some(PermissionLevel::User), None)
            .await
            .unwrap();

        let after = host.process_command(sid, Command::ListRooms).await.unwrap();
        assert!(
            matches!(after, Response::Prompt { .. }),
            "the promotion should take effect on the next command, got: {after:?}"
        );
    }

    /// Issue #127: a sysop can promote/demote a validated user's level, with
    /// guards (validated-first, no self-change, sysop-only).
    #[tokio::test]
    async fn set_user_level_promotes_and_guards() {
        let (host, _db) = make_host().await;
        let sysop = host.create_session("test").await.unwrap();
        register_and_login(&host, sysop, &Username::new("alice").unwrap(), "pass1234").await;

        // bob registers (auto-logged-in, Unvalidated).
        let bob_sid = host.create_session("test").await.unwrap();
        do_register(&host, bob_sid, "bob", "pass5678").await;
        let bob = Username::new("bob").unwrap();

        // Unvalidated target → directed to validate first.
        let r = host
            .process_command(
                sysop,
                Command::SetUserLevel {
                    username: bob.clone(),
                    level: PermissionLevel::Aide,
                },
            )
            .await
            .unwrap();
        assert!(
            matches!(&r, Response::Error(e) if e.to_lowercase().contains("validated")),
            "unvalidated target should be rejected, got: {r:?}"
        );

        // Validate bob, then promote to Aide.
        host.process_command(
            sysop,
            Command::ValidateUser {
                username: bob.clone(),
            },
        )
        .await
        .unwrap();
        let r = host
            .process_command(
                sysop,
                Command::SetUserLevel {
                    username: bob.clone(),
                    level: PermissionLevel::Aide,
                },
            )
            .await
            .unwrap();
        assert!(
            matches!(&r, Response::Text(t) if t.to_lowercase().contains("aide")),
            "promotion should confirm, got: {r:?}"
        );
        assert_eq!(
            UserStore::get_by_username(&host.db, &bob)
                .await
                .unwrap()
                .unwrap()
                .permission_level,
            PermissionLevel::Aide
        );

        // Self-change is refused.
        let r = host
            .process_command(
                sysop,
                Command::SetUserLevel {
                    username: Username::new("alice").unwrap(),
                    level: PermissionLevel::User,
                },
            )
            .await
            .unwrap();
        assert!(
            matches!(&r, Response::Error(e) if e.to_lowercase().contains("own level")),
            "self-change should be refused, got: {r:?}"
        );

        // Non-sysop (bob, now Aide) cannot set levels.
        let r = host
            .process_command(
                bob_sid,
                Command::SetUserLevel {
                    username: Username::new("alice").unwrap(),
                    level: PermissionLevel::User,
                },
            )
            .await
            .unwrap();
        assert!(
            matches!(&r, Response::Error(e) if e.to_lowercase().contains("sysop")),
            "non-sysop should be refused, got: {r:?}"
        );
    }

    /// Issue #128: the shared creation policy reports the most specific failure
    /// (so callers don't get a misleading reason) and normalises like the type.
    #[test]
    fn validate_new_username_policy_and_error_order() {
        // Too short wins over the leading-dash rule.
        assert!(validate_new_username("-a")
            .unwrap_err()
            .contains("3 character"));
        // Leading/trailing -/_ on a long-enough name has its own message.
        assert!(validate_new_username("-abc")
            .unwrap_err()
            .contains("start or end"));
        // Charset violations are specific.
        assert!(validate_new_username("bad!name")
            .unwrap_err()
            .to_lowercase()
            .contains("letters, digits"));
        // Reserved names are rejected as reserved.
        assert!(validate_new_username("bbs")
            .unwrap_err()
            .to_lowercase()
            .contains("reserved"));
        // Normalisation matches Username::new (strip leading `@`, lowercase).
        assert_eq!(validate_new_username("@Alice").unwrap().as_str(), "alice");
    }

    /// #127 follow-up: a demotion must end the user's live session(s) so a stale
    /// elevated session can't outlive the privilege drop; a promotion updates the
    /// session level in place.
    #[tokio::test]
    async fn set_user_level_demotion_ends_session() {
        let (host, _db) = make_host().await;
        let mut ev_rx = host.events_tx.subscribe();
        let sysop = host.create_session("test").await.unwrap();
        register_and_login(&host, sysop, &Username::new("alice").unwrap(), "pass1234").await;

        // bob: validated, then promoted to Aide, with a live session.
        let bob_sid = host.create_session("test").await.unwrap();
        do_register(&host, bob_sid, "bob", "pass5678").await;
        let bob = Username::new("bob").unwrap();
        host.process_command(
            sysop,
            Command::ValidateUser {
                username: bob.clone(),
            },
        )
        .await
        .unwrap();
        host.process_command(
            sysop,
            Command::SetUserLevel {
                username: bob.clone(),
                level: PermissionLevel::Aide,
            },
        )
        .await
        .unwrap();
        // Promotion keeps the session alive (level raised in place).
        assert!(
            host.sessions.read().await.contains_key(&bob_sid),
            "promotion should keep the session"
        );
        while ev_rx.try_recv().is_ok() {}

        // Demote bob → his live session must be ended.
        host.process_command(
            sysop,
            Command::SetUserLevel {
                username: bob.clone(),
                level: PermissionLevel::User,
            },
        )
        .await
        .unwrap();
        assert!(
            !host.sessions.read().await.contains_key(&bob_sid),
            "demotion must end the user's live session"
        );
        let mut ended = false;
        while let Ok(ev) = ev_rx.try_recv() {
            if matches!(ev, DomainEvent::SessionEnded { session, .. } if session == bob_sid) {
                ended = true;
            }
        }
        assert!(ended, "demotion should fire SessionEnded for the user");
    }

    /// #127: a sysop must not change the level of a banned/deleted account
    /// (it would be re-empowered in any live session), and a legitimate
    /// demotion must still succeed while another Sysop remains.
    #[tokio::test]
    async fn set_user_level_guards_banned_and_last_sysop() {
        let (host, _db) = make_host().await;
        let sysop = host.create_session("test").await.unwrap();
        register_and_login(&host, sysop, &Username::new("alice").unwrap(), "pass1234").await;

        // bob: validated (→ User), then banned.
        let bob_sid = host.create_session("test").await.unwrap();
        do_register(&host, bob_sid, "bob", "pass5678").await;
        let bob = Username::new("bob").unwrap();
        host.process_command(
            sysop,
            Command::ValidateUser {
                username: bob.clone(),
            },
        )
        .await
        .unwrap();
        let bob_id = UserStore::get_by_username(&host.db, &bob)
            .await
            .unwrap()
            .unwrap()
            .id;
        UserStore::update(&host.db, bob_id, None, Some(UserStatus::Banned), None, None)
            .await
            .unwrap();

        let r = host
            .process_command(
                sysop,
                Command::SetUserLevel {
                    username: bob.clone(),
                    level: PermissionLevel::Aide,
                },
            )
            .await
            .unwrap();
        assert!(
            matches!(&r, Response::Error(e)
                if e.to_lowercase().contains("re-activate") || e.to_lowercase().contains("banned")),
            "level change on a banned account should be refused, got: {r:?}"
        );
        assert_eq!(
            UserStore::get_by_username(&host.db, &bob)
                .await
                .unwrap()
                .unwrap()
                .permission_level,
            PermissionLevel::User,
            "banned user's level must be unchanged"
        );

        // carol promoted to Sysop, then demoted — alice remains, so it succeeds.
        let carol_sid = host.create_session("test").await.unwrap();
        do_register(&host, carol_sid, "carol", "pass9012").await;
        let carol = Username::new("carol").unwrap();
        host.process_command(
            sysop,
            Command::ValidateUser {
                username: carol.clone(),
            },
        )
        .await
        .unwrap();
        host.process_command(
            sysop,
            Command::SetUserLevel {
                username: carol.clone(),
                level: PermissionLevel::Sysop,
            },
        )
        .await
        .unwrap();
        let r = host
            .process_command(
                sysop,
                Command::SetUserLevel {
                    username: carol.clone(),
                    level: PermissionLevel::User,
                },
            )
            .await
            .unwrap();
        assert!(
            matches!(&r, Response::Text(t) if t.to_lowercase().contains("user")),
            "demoting a sysop while another remains should succeed, got: {r:?}"
        );
    }

    /// Issue #134: `.PW` generates a single-use temp password (returned to the
    /// sysop, not chosen over-air); the user is forced to set a new password
    /// before their next login completes, and the temp stops working afterwards.
    #[tokio::test]
    async fn sysop_temp_password_reset_and_forced_change() {
        let (host, _db) = make_host().await;
        let sysop = host.create_session("test").await.unwrap();
        register_and_login(&host, sysop, &Username::new("alice").unwrap(), "pass1234").await;

        // bob registers (auto-logged-in).
        let bob_sid = host.create_session("test").await.unwrap();
        do_register(&host, bob_sid, "bob", "oldpass1").await;
        let bob = || Username::new("bob").unwrap();

        // Sysop resets bob → a temporary password is returned (not entered over-air).
        let resp = host
            .process_command(sysop, Command::SetUserPassword { username: bob() })
            .await
            .unwrap();
        let temp = match &resp {
            Response::Text(t) => {
                assert!(
                    t.to_lowercase().contains("temporary password"),
                    "reset should return a temp password, got: {t}"
                );
                t.lines()
                    .next()
                    .unwrap()
                    .rsplit(": ")
                    .next()
                    .unwrap()
                    .to_owned()
            }
            other => panic!("expected Text, got {other:?}"),
        };
        assert!(temp.len() >= 8, "temp password too short: {temp:?}");

        // bob logs in with the temp → forced to choose a new password, NOT yet in.
        let s = host.create_session("test").await.unwrap();
        host.process_command(s, Command::Login { username: bob() })
            .await
            .unwrap();
        let resp = host
            .process_command(
                s,
                Command::WorkflowReply {
                    reply: temp.clone(),
                },
            )
            .await
            .unwrap();
        assert!(
            matches!(&resp, Response::Prompt { text, .. } if text.to_lowercase().contains("new password")),
            "temp login should force a password change, got: {resp:?}"
        );
        assert!(
            host.permission_ctx(s).await.unwrap().username().is_none(),
            "login must not complete until the password is changed"
        );

        // Choose + confirm a new password → login completes.
        host.process_command(
            s,
            Command::WorkflowReply {
                reply: "newpass1".into(),
            },
        )
        .await
        .unwrap();
        let resp = host
            .process_command(
                s,
                Command::WorkflowReply {
                    reply: "newpass1".into(),
                },
            )
            .await
            .unwrap();
        assert!(
            matches!(&resp, Response::LoggedIn { .. }),
            "login should complete after the forced change, got: {resp:?}"
        );
        assert!(host.permission_ctx(s).await.unwrap().username().is_some());

        // The new password logs in directly (no forced change).
        let s2 = host.create_session("test").await.unwrap();
        host.process_command(s2, Command::Login { username: bob() })
            .await
            .unwrap();
        let resp = host
            .process_command(
                s2,
                Command::WorkflowReply {
                    reply: "newpass1".into(),
                },
            )
            .await
            .unwrap();
        assert!(
            matches!(&resp, Response::LoggedIn { .. }),
            "new password should log in directly, got: {resp:?}"
        );
    }

    // ── Password change ───────────────────────────────────────────────────────

    #[tokio::test]
    async fn passwd_change_full_flow() {
        let (host, _db) = make_host().await;
        let sid = host.create_session("test").await.unwrap();
        do_register(&host, sid, "alice", "oldpass1").await;

        // Start PASSWD workflow.
        let r = host
            .process_command(sid, Command::ChangePassword)
            .await
            .unwrap();
        assert!(
            matches!(
                r,
                Response::Prompt {
                    hide_input: true,
                    ..
                }
            ),
            "should prompt for current password"
        );

        // Provide current password.
        let r = host
            .process_command(
                sid,
                Command::WorkflowReply {
                    reply: "oldpass1".into(),
                },
            )
            .await
            .unwrap();
        assert!(
            matches!(
                r,
                Response::Prompt {
                    hide_input: true,
                    ..
                }
            ),
            "should prompt for new password"
        );

        // Provide new password.
        let r = host
            .process_command(
                sid,
                Command::WorkflowReply {
                    reply: "newpass99".into(),
                },
            )
            .await
            .unwrap();
        assert!(
            matches!(
                r,
                Response::Prompt {
                    hide_input: true,
                    ..
                }
            ),
            "should prompt for confirmation"
        );

        // Confirm new password.
        let r = host
            .process_command(
                sid,
                Command::WorkflowReply {
                    reply: "newpass99".into(),
                },
            )
            .await
            .unwrap();
        assert_eq!(r, Response::Text("Password changed successfully.".into()));

        // Verify new password works — log out, log back in with new password.
        host.process_command(sid, Command::Logout).await.unwrap();
        let sid2 = host.create_session("test").await.unwrap();
        let uname = Username::new("alice").unwrap();
        host.process_command(sid2, Command::Login { username: uname })
            .await
            .unwrap();
        let r = host
            .process_command(
                sid2,
                Command::WorkflowReply {
                    reply: "newpass99".into(),
                },
            )
            .await
            .unwrap();
        assert!(
            matches!(r, Response::LoggedIn { .. }),
            "new password should log in"
        );
    }

    #[tokio::test]
    async fn passwd_wrong_current_password_is_retried() {
        let (host, _db) = make_host().await;
        let sid = host.create_session("test").await.unwrap();
        do_register(&host, sid, "bob", "correct8").await;

        host.process_command(sid, Command::ChangePassword)
            .await
            .unwrap();

        // Wrong password — twice.
        let r1 = host
            .process_command(
                sid,
                Command::WorkflowReply {
                    reply: "wrongpwd".into(),
                },
            )
            .await
            .unwrap();
        assert!(
            matches!(r1, Response::Prompt { .. }),
            "first wrong attempt should re-prompt"
        );

        let r2 = host
            .process_command(
                sid,
                Command::WorkflowReply {
                    reply: "wrongpwd".into(),
                },
            )
            .await
            .unwrap();
        assert!(
            matches!(r2, Response::Prompt { .. }),
            "second wrong attempt should re-prompt"
        );

        // Third wrong attempt — workflow should be aborted with an error.
        let r3 = host
            .process_command(
                sid,
                Command::WorkflowReply {
                    reply: "wrongpwd".into(),
                },
            )
            .await
            .unwrap();
        assert!(
            matches!(r3, Response::Error(_)),
            "third wrong attempt should abort"
        );

        // Workflow is cleared — new commands should work normally.
        let r = host.process_command(sid, Command::ListRooms).await.unwrap();
        assert!(
            !matches!(r, Response::Error(_)),
            "session should be usable after aborted PASSWD"
        );
    }

    #[tokio::test]
    async fn passwd_confirm_mismatch_retries_new_password() {
        let (host, _db) = make_host().await;
        let sid = host.create_session("test").await.unwrap();
        do_register(&host, sid, "carol", "startpwd").await;

        host.process_command(sid, Command::ChangePassword)
            .await
            .unwrap();

        // Correct current password.
        host.process_command(
            sid,
            Command::WorkflowReply {
                reply: "startpwd".into(),
            },
        )
        .await
        .unwrap();

        // New password.
        host.process_command(
            sid,
            Command::WorkflowReply {
                reply: "mynewpwd1".into(),
            },
        )
        .await
        .unwrap();

        // Mismatched confirmation → should go back to EnterNew prompt.
        let r = host
            .process_command(
                sid,
                Command::WorkflowReply {
                    reply: "differentp".into(),
                },
            )
            .await
            .unwrap();
        assert!(
            matches!(
                r,
                Response::Prompt {
                    hide_input: true,
                    ..
                }
            ),
            "mismatch should re-prompt for new password"
        );
    }

    #[tokio::test]
    async fn first_registrant_gets_no_sysop_dm() {
        // Regression: the first user (who IS the sysop) must not receive a
        // spurious notification about themselves.
        let (host, _db) = make_host().await;
        let sid = host.create_session("test").await.unwrap();
        do_register(&host, sid, "admin", "password1").await;

        let admin_name = Username::new("admin").unwrap();
        let page = MessageStore::list_direct(&host.db, &admin_name, None, 10)
            .await
            .unwrap();
        assert!(
            page.messages.is_empty(),
            "first registrant should not get a DM about themselves"
        );
    }

    // ── Access policy tests ───────────────────────────────────────────────────

    async fn make_host_with_policy(policy: AccessPolicy) -> (Arc<BbsHost>, NamedTempFile) {
        let f = NamedTempFile::new().unwrap();
        let db = Database::open(&f.path().to_string_lossy())
            .await
            .expect("db open");
        let host = BbsHost::with_config(db, None, true, policy, None);
        host.ensure_guest_room().await.expect("ensure_guest_room");
        (Arc::new(host), f)
    }

    /// require_verify = false: unvalidated user gets full access right after registration.
    #[tokio::test]
    async fn open_access_unvalidated_treated_as_user() {
        let policy = AccessPolicy {
            require_verify: false,
            guest_room_name: None,
        };
        let (host, _db) = make_host_with_policy(policy).await;

        // First user (sysop).
        let s1 = host.create_session("test").await.unwrap();
        do_register(&host, s1, "admin", "s3cr3t!!").await;

        // Second user — Unvalidated in DB but require_verify = false.
        let s2 = host.create_session("test").await.unwrap();
        do_register(&host, s2, "alice", "alice123!!").await;

        // alice should get a room list (Prompt), not a "pending" text.
        let r = host.process_command(s2, Command::ListRooms).await.unwrap();
        assert!(
            matches!(r, Response::Prompt { .. }),
            "expected room list prompt, got: {r:?}"
        );
    }

    /// guest_room configured: guest user only sees the guest room in K.
    #[tokio::test]
    async fn guest_room_list_only_shows_guest_room() {
        let policy = AccessPolicy {
            require_verify: true,
            guest_room_name: Some("Guests".to_owned()),
        };
        let (host, _db) = make_host_with_policy(policy).await;

        // Register sysop (first).
        let s1 = host.create_session("test").await.unwrap();
        do_register(&host, s1, "admin", "s3cr3t!!").await;

        // Register alice (unvalidated guest).
        let s2 = host.create_session("test").await.unwrap();
        do_register(&host, s2, "alice", "alice123!!").await;

        // K should return a prompt listing only "Guests" room.
        let r = host.process_command(s2, Command::ListRooms).await.unwrap();
        match r {
            Response::Prompt { text, .. } => {
                assert!(
                    text.contains("Guests"),
                    "guest room should be listed: {text}"
                );
                assert!(
                    !text.contains("Lobby"),
                    "Lobby should be hidden from guests: {text}"
                );
            }
            other => panic!("expected Prompt, got: {other:?}"),
        }
    }

    /// `M` for a room that has gone missing used to answer with a raw
    /// internal string — `HostError::NotFound`'s Display wrapped around
    /// `RoomId`'s, giving "not found: room room:2". Every other room path
    /// says "Room 'N' not found." (#372)
    #[tokio::test]
    async fn a_missing_room_reads_the_same_on_every_path() {
        let (host, _db) = make_host().await;

        let sid = host.create_session("test").await.unwrap();
        register_and_login(&host, sid, &Username::new("sysop").unwrap(), "pass1234").await;

        // A room id that was never created.
        let resp = host
            .handle_change_to_room(sid, RoomId::new(4242))
            .await
            .expect("a missing room is an answer, not an error");
        let text = match resp {
            Response::Error(t) | Response::Text(t) => t,
            other => panic!("unexpected response: {other:?}"),
        };
        assert_eq!(text, "Room '4242' not found.");
        assert!(
            !text.contains("not found: room"),
            "the internal Display form must not reach the user: {text:?}"
        );

        // And `C 4242` says the same thing.
        let via_c = host
            .process_command(
                sid,
                Command::ChangeRoom {
                    target: "4242".into(),
                },
            )
            .await
            .unwrap();
        let c_text = match via_c {
            Response::Error(t) | Response::Text(t) => t,
            other => panic!("unexpected response: {other:?}"),
        };
        assert_eq!(c_text, text, "both paths should word it the same way");
    }

    /// A guest sent `M` used to get the generic pending-validation message,
    /// where every other room path tells them it's the room they can't reach.
    /// Same reason, same wording now. (#372)
    #[tokio::test]
    async fn a_guest_is_refused_mail_the_same_way_as_any_other_room() {
        let policy = AccessPolicy {
            require_verify: true,
            guest_room_name: Some("Guests".to_owned()),
        };
        let (host, _db) = make_host_with_policy(policy).await;

        let s1 = host.create_session("test").await.unwrap();
        do_register(&host, s1, "admin", "s3cr3t!!").await;

        let s2 = host.create_session("test").await.unwrap();
        do_register(&host, s2, "alice", "alice123!!").await;

        let via_m = host.process_command(s2, Command::GoMail).await.unwrap();
        let m_text = match via_m {
            Response::Error(t) | Response::Text(t) => t,
            other => panic!("unexpected response: {other:?}"),
        };
        // Mail requires User, so this is the permission refusal rather than
        // the guest-room one — either is fine, the point is that it's a
        // refusal about the room and not the generic account message.
        assert_eq!(m_text, "You don't have permission to enter 'Mail'.");
        assert!(
            !m_text.contains("pending validation"),
            "M should refuse by room, not by account state: {m_text:?}"
        );

        // Naming the same room by hand says exactly the same thing.
        let via_c = host
            .process_command(
                s2,
                Command::ChangeRoom {
                    target: "Mail".into(),
                },
            )
            .await
            .unwrap();
        let c_text = match via_c {
            Response::Error(t) | Response::Text(t) => t,
            other => panic!("unexpected response: {other:?}"),
        };
        assert_eq!(c_text, m_text, "both refusals should read the same");

        // And the guest is still in their own room, not moved into Mail.
        let sessions = host.sessions.read().await;
        assert_eq!(
            sessions[&s2].current_room,
            host.guest_room_id().expect("guest room configured"),
            "a refused M must not move the guest"
        );
    }

    /// guest_room configured: guest cannot navigate to Lobby.
    #[tokio::test]
    async fn guest_cannot_change_to_non_guest_room() {
        let policy = AccessPolicy {
            require_verify: true,
            guest_room_name: Some("Guests".to_owned()),
        };
        let (host, _db) = make_host_with_policy(policy).await;

        let s1 = host.create_session("test").await.unwrap();
        do_register(&host, s1, "admin", "s3cr3t!!").await;

        let s2 = host.create_session("test").await.unwrap();
        do_register(&host, s2, "alice", "alice123!!").await;

        let r = host
            .process_command(
                s2,
                Command::ChangeRoom {
                    target: "Lobby".to_owned(),
                },
            )
            .await
            .unwrap();
        assert!(
            matches!(r, Response::Text(ref t) if t.contains("verified")),
            "expected verification required message, got: {r:?}"
        );
    }

    /// A guest sees their own room in the `K` list ("Guests [here]") and can
    /// pick it by number, the same as `C Guests` by name already allowed.
    /// This used to answer "pending validation by an aide" instead. (#368)
    #[tokio::test]
    async fn guest_can_select_their_own_room_by_number() {
        let policy = AccessPolicy {
            require_verify: true,
            guest_room_name: Some("Guests".to_owned()),
        };
        let (host, _db) = make_host_with_policy(policy).await;

        let s1 = host.create_session("test").await.unwrap();
        do_register(&host, s1, "admin", "s3cr3t!!").await;

        let s2 = host.create_session("test").await.unwrap();
        do_register(&host, s2, "alice", "alice123!!").await;

        let guest_rid = host.guest_room_id().expect("guest room configured");

        // `K` first: the numeric selection arrives as a workflow reply, which
        // is the path that was broken — `C <number>` goes elsewhere and was
        // always fine.
        host.process_command(s2, Command::ListRooms).await.unwrap();
        let r = host
            .process_command(
                s2,
                Command::WorkflowReply {
                    reply: guest_rid.as_i64().to_string(),
                },
            )
            .await
            .unwrap();
        assert!(
            matches!(r, Response::Text(ref t) if t.contains("Now in: Guests")),
            "guest should enter their own room by number, got: {r:?}"
        );
    }

    /// The ordinary case the guest fix routes through: a validated user
    /// picking a room off the K list still lands in it, with the same
    /// message as before the handoff changed.
    #[tokio::test]
    async fn validated_user_can_still_select_a_room_by_number() {
        let (host, _db) = make_host().await;

        let sid = host.create_session("test").await.unwrap();
        register_and_login(&host, sid, &Username::new("sysop").unwrap(), "pass1234").await;

        let custom = RoomStore::create(
            &host.db,
            "Custom Room",
            None,
            false,
            PermissionLevel::User,
            Timestamp::now(),
        )
        .await
        .unwrap();

        host.process_command(sid, Command::ListRooms).await.unwrap();
        let r = host
            .process_command(
                sid,
                Command::WorkflowReply {
                    reply: custom.as_i64().to_string(),
                },
            )
            .await
            .unwrap();
        assert!(
            matches!(r, Response::Text(ref t) if t.contains("Now in: Custom Room")),
            "a validated user should enter the room they picked, got: {r:?}"
        );

        let sessions = host.sessions.read().await;
        assert_eq!(
            sessions[&sid].current_room, custom,
            "the session should actually be in the room it reported"
        );
    }

    /// A refused selection must leave the session where it was. The old path
    /// called set_current_room before the permission check could say no, so
    /// a denied pick still moved the reader. (#368)
    ///
    /// Reaching a refusal takes a race, because K only ever lists rooms the
    /// reader may already enter: list the room, raise its level, then pick
    /// it. That's the window the pre-move bug lived in.
    #[tokio::test]
    async fn a_refused_room_selection_leaves_the_session_put() {
        let (host, _db) = make_host().await;

        let custom = RoomStore::create(
            &host.db,
            "Custom Room",
            None,
            false,
            PermissionLevel::User,
            Timestamp::now(),
        )
        .await
        .unwrap();

        // First registrant is Sysop; make a plain User to do the picking.
        let admin_sid = host.create_session("test").await.unwrap();
        register_and_login(
            &host,
            admin_sid,
            &Username::new("sysop").unwrap(),
            "pass1234",
        )
        .await;

        let user_sid = host.create_session("test").await.unwrap();
        let user_name = Username::new("alice").unwrap();
        register_and_login(&host, user_sid, &user_name, "pass1234").await;
        let user_id = UserStore::get_by_username(&host.db, &user_name)
            .await
            .unwrap()
            .unwrap()
            .id;
        UserStore::update(
            &host.db,
            user_id,
            None,
            None,
            Some(PermissionLevel::User),
            None,
        )
        .await
        .unwrap();

        let started_in = {
            let sessions = host.sessions.read().await;
            sessions[&user_sid].current_room
        };

        // K lists Custom Room, which alice may enter at this point.
        host.process_command(user_sid, Command::ListRooms)
            .await
            .unwrap();

        // It becomes Sysop-only before she picks it.
        RoomStore::update(&host.db, custom, None, None, Some(PermissionLevel::Sysop))
            .await
            .unwrap();

        let r = host
            .process_command(
                user_sid,
                Command::WorkflowReply {
                    reply: custom.as_i64().to_string(),
                },
            )
            .await
            .unwrap();
        assert!(
            !matches!(r, Response::Text(ref t) if t.contains("Now in: Custom Room")),
            "a User must not enter a room that just became Sysop-only, got: {r:?}"
        );

        let sessions = host.sessions.read().await;
        assert_eq!(
            sessions[&user_sid].current_room, started_in,
            "a refused pick must not move the session"
        );
    }

    /// guest_room configured: guest can post in the guest room.
    #[tokio::test]
    async fn guest_can_post_in_guest_room() {
        let policy = AccessPolicy {
            require_verify: true,
            guest_room_name: Some("Guests".to_owned()),
        };
        let (host, _db) = make_host_with_policy(policy).await;

        let s1 = host.create_session("test").await.unwrap();
        do_register(&host, s1, "admin", "s3cr3t!!").await;

        let s2 = host.create_session("test").await.unwrap();
        do_register(&host, s2, "alice", "alice123!!").await;

        // alice starts in guest room after registration.
        // EnterMessage in guest room should give a compose prompt.
        let r = host
            .process_command(
                s2,
                Command::EnterMessage {
                    body: Some("hello from guest".to_owned()),
                },
            )
            .await
            .unwrap();
        assert!(
            matches!(r, Response::Prompt { .. }),
            "expected compose prompt, got: {r:?}"
        );
    }

    /// guest_room configured: after validation, user lands in Lobby on next login.
    #[tokio::test]
    async fn verified_user_lands_in_lobby() {
        let policy = AccessPolicy {
            require_verify: true,
            guest_room_name: Some("Guests".to_owned()),
        };
        let (host, _db) = make_host_with_policy(policy).await;

        let s1 = host.create_session("test").await.unwrap();
        do_register(&host, s1, "admin", "s3cr3t!!").await;

        let s2 = host.create_session("test").await.unwrap();
        do_register(&host, s2, "alice", "alice123!!").await;

        // alice should be in guest room (not Lobby).
        {
            let sessions = host.sessions.read().await;
            let r = sessions.get(&s2).unwrap();
            assert_ne!(
                r.current_room, LOBBY_ROOM_ID,
                "unverified user should not start in Lobby"
            );
        }

        // Promote alice to User.
        let alice_name = Username::new("alice").unwrap();
        force_validate(&host, &alice_name).await;

        // Log alice out and back in.
        host.end_session(s2).await.unwrap();
        let s3 = host.create_session("test").await.unwrap();
        host.process_command(
            s3,
            Command::Login {
                username: alice_name,
            },
        )
        .await
        .unwrap();
        host.process_command(
            s3,
            Command::WorkflowReply {
                reply: "alice123!!".to_owned(),
            },
        )
        .await
        .unwrap();

        {
            let sessions = host.sessions.read().await;
            let r = sessions.get(&s3).unwrap();
            assert_eq!(
                r.current_room, LOBBY_ROOM_ID,
                "verified user should land in Lobby after login"
            );
        }
    }

    #[tokio::test]
    async fn admin_update_user_ban_evicts_live_session() {
        let (host, _db) = make_host().await;
        let mut ev_rx = host.events_tx.subscribe();

        // Register + log in "alice".
        let sid = host.create_session("test").await.unwrap();
        let uname = Username::new("alice").unwrap();
        register_and_login(&host, sid, &uname, "hunter99").await;

        // Confirm the session is authenticated.
        let ctx = host.permission_ctx(sid).await.unwrap();
        assert!(ctx.username().is_some(), "alice should be logged in");

        // Drain the SessionCreated + SessionAuthenticated events fired above.
        while ev_rx.try_recv().is_ok() {}

        // Ban alice via the web-API path.
        host.admin_update_user("alice", Some(1), None)
            .await
            .unwrap();

        // Session must be gone from the map.
        assert!(
            host.sessions.read().await.get(&sid).is_none(),
            "banned user's session must be removed"
        );

        // SessionEnded event must have been fired.
        let ended = ev_rx.try_recv().expect("SessionEnded event expected");
        assert!(
            matches!(ended, DomainEvent::SessionEnded { session, .. } if session == sid),
            "expected SessionEnded for alice's session, got {ended:?}"
        );
    }

    /// Web/admin guards: `admin_update_user` refuses to set a level on a
    /// non-active account (re-empower) and refuses to demote the last active
    /// Sysop (admin lockout). A legitimate re-activate+level and a demotion with
    /// another Sysop remaining both succeed.
    #[tokio::test]
    async fn admin_update_user_level_guards() {
        let (host, _db) = make_host().await;

        // alice = sole sysop (first registrant).
        let sid = host.create_session("test").await.unwrap();
        register_and_login(&host, sid, &Username::new("alice").unwrap(), "pass1234").await;

        // Demoting the last active Sysop is refused.
        let r = host.admin_update_user("alice", None, Some(10)).await;
        assert!(
            matches!(&r, Err(HostError::PreconditionFailed(m)) if m.to_lowercase().contains("last active sysop")),
            "last-sysop demotion should be refused, got: {r:?}"
        );

        // bob registers (Unvalidated, active), then is banned.
        let bob_sid = host.create_session("test").await.unwrap();
        do_register(&host, bob_sid, "bob", "pass5678").await;
        host.admin_update_user("bob", Some(1), None).await.unwrap();

        // Setting a level on the banned account is refused.
        let r = host.admin_update_user("bob", None, Some(50)).await;
        assert!(
            matches!(&r, Err(HostError::PreconditionFailed(m)) if m.to_lowercase().contains("re-activate")),
            "level change on a banned account should be refused, got: {r:?}"
        );
        assert_eq!(
            UserStore::get_by_username(&host.db, &Username::new("bob").unwrap())
                .await
                .unwrap()
                .unwrap()
                .permission_level,
            PermissionLevel::Unvalidated,
            "banned user's level must be unchanged"
        );

        // Re-activate and set the level in one call: allowed.
        host.admin_update_user("bob", Some(0), Some(50))
            .await
            .unwrap();
        assert_eq!(
            UserStore::get_by_username(&host.db, &Username::new("bob").unwrap())
                .await
                .unwrap()
                .unwrap()
                .permission_level,
            PermissionLevel::Aide
        );

        // With a second Sysop present, demoting one is allowed.
        let carol_sid = host.create_session("test").await.unwrap();
        do_register(&host, carol_sid, "carol", "pass9012").await;
        host.admin_update_user("carol", None, Some(100))
            .await
            .unwrap();
        host.admin_update_user("carol", None, Some(10))
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn ban_command_evicts_live_session_and_fires_event() {
        let (host, _db) = make_host().await;
        let mut ev_rx = host.events_tx.subscribe();

        // Register a sysop.
        let sysop_sid = host.create_session("test").await.unwrap();
        let sysop = Username::new("sysop").unwrap();
        register_and_login(&host, sysop_sid, &sysop, "pass12345678").await;
        // First registrant auto-gets sysop — verify.
        assert_eq!(
            host.permission_ctx(sysop_sid).await.unwrap().level(),
            PermissionLevel::Sysop
        );

        // Register alice.
        let alice_sid = host.create_session("test").await.unwrap();
        let alice = Username::new("alice").unwrap();
        register_and_login(&host, alice_sid, &alice, "hunter99").await;

        // Drain events so far.
        while ev_rx.try_recv().is_ok() {}

        // Sysop bans alice via the in-BBS command.
        let resp = host
            .process_command(
                sysop_sid,
                Command::BanUser {
                    username: alice.clone(),
                },
            )
            .await
            .unwrap();
        assert!(
            matches!(resp, Response::Text(_)),
            "ban should return Text, got {resp:?}"
        );

        // Alice's session must be removed.
        assert!(
            host.sessions.read().await.get(&alice_sid).is_none(),
            "banned alice's session must be removed"
        );

        // Drain events until we see SessionEnded for alice's session.
        let found = loop {
            match ev_rx.try_recv() {
                Ok(DomainEvent::SessionEnded { session, .. }) if session == alice_sid => {
                    break true;
                }
                Ok(_) => continue,
                Err(_) => break false,
            }
        };
        assert!(found, "SessionEnded for alice's session was not fired");
    }

    // ── supply-drop-bbs-ax3 / #280: user suspension ("timeout") ───────────────

    #[tokio::test]
    async fn admin_suspend_user_rejects_out_of_range_days() {
        let (host, _db) = make_host().await;
        let sid = host.create_session("test").await.unwrap();
        let alice = Username::new("alice").unwrap();
        register_and_login(&host, sid, &alice, "hunter99").await;

        for bad in [0u8, 6, 255] {
            let r = host.admin_suspend_user("alice", bad).await;
            assert!(
                matches!(&r, Err(HostError::PreconditionFailed(_))),
                "days={bad} should be rejected, got {r:?}"
            );
        }
    }

    #[tokio::test]
    async fn admin_suspend_user_evicts_live_session() {
        let (host, _db) = make_host().await;
        let mut ev_rx = host.events_tx.subscribe();

        let sid = host.create_session("test").await.unwrap();
        let alice = Username::new("alice").unwrap();
        register_and_login(&host, sid, &alice, "hunter99").await;
        while ev_rx.try_recv().is_ok() {}

        host.admin_suspend_user("alice", 2).await.unwrap();

        assert!(
            host.sessions.read().await.get(&sid).is_none(),
            "suspended alice's session must be removed"
        );
        let ended = ev_rx.try_recv().expect("SessionEnded event expected");
        assert!(
            matches!(ended, DomainEvent::SessionEnded { session, .. } if session == sid),
            "expected SessionEnded for alice's session, got {ended:?}"
        );

        let stored = UserStore::get_by_username(&host.db, &alice)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(stored.status, UserStatus::Banned);
        assert!(stored.suspended_until.is_some());
    }

    /// Days remaining round up, and a wall clock that reads a few seconds off
    /// moves the answer only across a day boundary (#331): the integration tests
    /// above keep clear of those boundaries, and this pins them down.
    #[test]
    fn suspension_days_remaining_rounds_up_at_the_day_boundaries() {
        let now = Timestamp::from_utc(time::OffsetDateTime::UNIX_EPOCH);
        let after = |secs: i64| {
            Timestamp::from_utc(now.as_offset_datetime() + time::Duration::seconds(secs))
        };
        const DAY: i64 = 86_400;
        assert_eq!(suspension_days_remaining(after(1), now), 1);
        assert_eq!(suspension_days_remaining(after(3 * 3600), now), 1);
        assert_eq!(suspension_days_remaining(after(DAY), now), 1);
        assert_eq!(suspension_days_remaining(after(DAY + 1), now), 2);
        assert_eq!(suspension_days_remaining(after(60 * 3600), now), 3);
        assert_eq!(suspension_days_remaining(after(3 * DAY), now), 3);
        assert_eq!(suspension_days_remaining(after(3 * DAY + 1), now), 4);
        // Never below 1, even for an `until` that is not after `now`.
        assert_eq!(suspension_days_remaining(now, now), 1);
        assert_eq!(suspension_days_remaining(after(-5), now), 1);
    }

    /// `admin_suspend_user` stores `days` whole days from now. Checked with an
    /// hour of slack each way rather than against a before/after bracket: the
    /// wall clock can step by seconds (#331), and a day count is what matters.
    #[tokio::test]
    async fn admin_suspend_user_stores_whole_days_from_now() {
        let (host, _db) = make_host().await;
        let sid = host.create_session("test").await.unwrap();
        let alice = Username::new("alice").unwrap();
        register_and_login(&host, sid, &alice, "hunter99").await;

        for days in [1u8, 3, 5] {
            host.admin_suspend_user("alice", days).await.unwrap();
            let until = UserStore::get_by_username(&host.db, &alice)
                .await
                .unwrap()
                .unwrap()
                .suspended_until
                .expect("a timeout has an end");
            let ahead = (until.as_offset_datetime() - Timestamp::now().as_offset_datetime())
                .whole_seconds();
            let want = i64::from(days) * 86_400;
            assert!(
                (want - 3600..=want + 3600).contains(&ahead),
                "{days} day(s) should end about {want}s from now, got {ahead}s"
            );
        }
    }

    /// The core UX #280 asks for: a login attempt during an active timeout
    /// is told how many days remain, not a generic "Login failed."
    #[tokio::test]
    async fn login_while_suspended_reports_days_remaining() {
        let (host, _db) = make_host().await;
        let sid = host.create_session("test").await.unwrap();
        let alice = Username::new("alice").unwrap();
        register_and_login(&host, sid, &alice, "hunter99").await;
        host.process_command(sid, Command::Logout).await.unwrap();

        // Two and a half days out, set directly: it rounds up to 3 by 12 hours
        // either way, so a wall clock that steps by a few seconds (see #331)
        // can't tip it into "4". `admin_suspend_user("alice", 3)` would sit within
        // a second of the 2 to 3 day boundary the moment the clock moved back.
        let alice_id = UserStore::get_by_username(&host.db, &alice)
            .await
            .unwrap()
            .unwrap()
            .id;
        let until =
            Timestamp::from_utc(Timestamp::now().as_offset_datetime() + time::Duration::hours(60));
        UserStore::suspend(&host.db, alice_id, until).await.unwrap();

        let sid2 = host.create_session("test").await.unwrap();
        host.process_command(
            sid2,
            Command::Login {
                username: alice.clone(),
            },
        )
        .await
        .unwrap();
        let r = host
            .process_command(
                sid2,
                Command::WorkflowReply {
                    reply: "hunter99".into(),
                },
            )
            .await
            .unwrap();
        match r {
            Response::Error(msg) => {
                assert!(
                    msg.contains("suspended for 3 more day"),
                    "expected a message naming the days remaining, got: {msg:?}"
                );
            }
            other => panic!("expected Response::Error naming days remaining, got {other:?}"),
        }
        // Must not be logged in.
        assert!(host
            .permission_ctx(sid2)
            .await
            .unwrap()
            .username()
            .is_none());
    }

    /// The same check on the one-shot (LOGIN <user> <password> in one
    /// message) path used by radio transports.
    #[tokio::test]
    async fn one_shot_login_while_suspended_reports_days_remaining() {
        let (host, _db) = make_host().await;
        let sid = host.create_session("test").await.unwrap();
        let alice = Username::new("alice").unwrap();
        register_and_login(&host, sid, &alice, "hunter99").await;
        host.process_command(sid, Command::Logout).await.unwrap();

        host.admin_suspend_user("alice", 1).await.unwrap();

        let sid2 = host.create_session("test").await.unwrap();
        let r = host
            .process_command(
                sid2,
                Command::LoginOneShot {
                    username: alice.clone(),
                    password: "hunter99".into(),
                },
            )
            .await
            .unwrap();
        match r {
            Response::Error(msg) => assert!(
                msg.contains("suspended for"),
                "expected a suspension message, got: {msg:?}"
            ),
            other => panic!("expected Response::Error, got {other:?}"),
        }
    }

    /// A permanent ban (never suspended) must keep the pre-existing generic
    /// "Login failed." — not the new suspension-specific message, and not
    /// disclosed any differently than before this feature existed.
    #[tokio::test]
    async fn login_while_permanently_banned_still_gets_generic_message() {
        let (host, _db) = make_host().await;
        let sid = host.create_session("test").await.unwrap();
        let alice = Username::new("alice").unwrap();
        register_and_login(&host, sid, &alice, "hunter99").await;
        host.process_command(sid, Command::Logout).await.unwrap();

        host.admin_update_user("alice", Some(1), None)
            .await
            .unwrap();

        let sid2 = host.create_session("test").await.unwrap();
        host.process_command(
            sid2,
            Command::Login {
                username: alice.clone(),
            },
        )
        .await
        .unwrap();
        let r = host
            .process_command(
                sid2,
                Command::WorkflowReply {
                    reply: "hunter99".into(),
                },
            )
            .await
            .unwrap();
        assert!(
            matches!(&r, Response::Error(msg) if msg == "Login failed."),
            "a permanent ban must give the generic message, got {r:?}"
        );
    }

    /// A timeout that has already elapsed auto-reactivates the account on
    /// the next login attempt, rather than requiring an explicit UNBAN.
    #[tokio::test]
    async fn expired_suspension_auto_reactivates_on_next_login() {
        let (host, _db) = make_host().await;
        let sid = host.create_session("test").await.unwrap();
        let alice = Username::new("alice").unwrap();
        register_and_login(&host, sid, &alice, "hunter99").await;
        host.process_command(sid, Command::Logout).await.unwrap();

        let alice_id = UserStore::get_by_username(&host.db, &alice)
            .await
            .unwrap()
            .unwrap()
            .id;
        // Directly set an already-past suspended_until — admin_suspend_user
        // itself only ever computes a future one. An hour, not a second: this
        // WSL2 VM's wall clock has been seen stepping back by more than two
        // seconds under load (#331), and a margin that thin turned the test
        // into a coin flip.
        let past =
            Timestamp::from_utc(Timestamp::now().as_offset_datetime() - time::Duration::hours(1));
        UserStore::suspend(&host.db, alice_id, past).await.unwrap();

        let sid2 = host.create_session("test").await.unwrap();
        host.process_command(
            sid2,
            Command::Login {
                username: alice.clone(),
            },
        )
        .await
        .unwrap();
        let r = host
            .process_command(
                sid2,
                Command::WorkflowReply {
                    reply: "hunter99".into(),
                },
            )
            .await
            .unwrap();
        assert!(
            matches!(r, Response::LoggedIn { .. }),
            "an elapsed timeout must not block login, got {r:?}"
        );

        let stored = UserStore::get_by_username(&host.db, &alice)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(stored.status, UserStatus::Active);
        assert!(stored.suspended_until.is_none());
    }

    /// UNBAN lifts an active timeout early, same as it lifts a permanent
    /// ban.
    #[tokio::test]
    async fn unban_ends_an_active_suspension_early() {
        let (host, _db) = make_host().await;
        let sysop_sid = host.create_session("test").await.unwrap();
        let sysop = Username::new("sysop").unwrap();
        register_and_login(&host, sysop_sid, &sysop, "pass12345678").await;

        let alice_sid = host.create_session("test").await.unwrap();
        let alice = Username::new("alice").unwrap();
        register_and_login(&host, alice_sid, &alice, "hunter99").await;

        host.admin_suspend_user("alice", 5).await.unwrap();

        let resp = host
            .process_command(
                sysop_sid,
                Command::UnbanUser {
                    username: alice.clone(),
                },
            )
            .await
            .unwrap();
        assert!(matches!(resp, Response::Text(_)));

        let stored = UserStore::get_by_username(&host.db, &alice)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(stored.status, UserStatus::Active);
        assert!(
            stored.suspended_until.is_none(),
            "unban must clear the suspension expiry, not just flip status"
        );
    }

    /// The in-BBS TIMEOUT command, end to end: an Aide can invoke it, a
    /// plain User cannot, and it refuses an out-of-range day count.
    #[tokio::test]
    async fn handle_timeout_user_permission_and_range_checks() {
        let (host, _db) = make_host().await;
        let sysop_sid = host.create_session("test").await.unwrap();
        let sysop = Username::new("sysop").unwrap();
        register_and_login(&host, sysop_sid, &sysop, "pass12345678").await;

        let bob_sid = host.create_session("test").await.unwrap();
        let bob = Username::new("bob").unwrap();
        register_and_login(&host, bob_sid, &bob, "pass56789012").await;
        // bob is a plain (validated) User — promote from Unvalidated first.
        host.admin_update_user("bob", None, Some(10)).await.unwrap();

        let alice_sid = host.create_session("test").await.unwrap();
        let alice = Username::new("alice").unwrap();
        register_and_login(&host, alice_sid, &alice, "hunter99").await;
        host.admin_update_user("alice", None, Some(10))
            .await
            .unwrap();

        // A plain User is refused.
        let r = host
            .process_command(
                bob_sid,
                Command::TimeoutUser {
                    username: alice.clone(),
                    days: 2,
                },
            )
            .await
            .unwrap();
        assert!(
            matches!(&r, Response::Error(m) if m.contains("Aide")),
            "a plain User must be refused, got {r:?}"
        );

        // A Sysop (Aide+) can suspend.
        let r = host
            .process_command(
                sysop_sid,
                Command::TimeoutUser {
                    username: alice.clone(),
                    days: 2,
                },
            )
            .await
            .unwrap();
        assert!(
            matches!(&r, Response::Text(m) if m.contains("suspended")),
            "expected a success message, got {r:?}"
        );

        // Already suspended — a second TIMEOUT is refused, not silently
        // re-applied.
        let r = host
            .process_command(
                sysop_sid,
                Command::TimeoutUser {
                    username: alice.clone(),
                    days: 1,
                },
            )
            .await
            .unwrap();
        assert!(
            matches!(&r, Response::Error(m) if m.contains("already")),
            "an already-suspended user should be refused, got {r:?}"
        );
    }

    /// A random password for tests that don't care what it is, so no fixed
    /// credential is written into the source.
    fn random_test_password() -> String {
        format!("pw-{}", uuid::Uuid::new_v4().simple())
    }

    // ── Test helper: register + login in one call ─────────────────────────────

    /// Register `username` with `password` and complete the login flow.
    /// The session is left authenticated on return.
    async fn register_and_login(
        host: &BbsHost,
        sid: SessionId,
        username: &Username,
        password: &str,
    ) {
        // Step 1: initiate registration.
        host.process_command(
            sid,
            Command::Register {
                username: username.as_str().to_owned(),
            },
        )
        .await
        .unwrap();
        // Step 2: enter password.
        host.process_command(
            sid,
            Command::WorkflowReply {
                reply: password.into(),
            },
        )
        .await
        .unwrap();
        // Step 3: confirm password — should log in.
        let resp = host
            .process_command(
                sid,
                Command::WorkflowReply {
                    reply: password.into(),
                },
            )
            .await
            .unwrap();
        assert!(
            matches!(resp, Response::LoggedIn { .. }),
            "register_and_login: expected LoggedIn, got {resp:?}"
        );
    }

    // ── Bug-01: pre-auth Unknown command gives helpful guidance ───────────────

    /// Pre-auth sessions should get a register/login nudge for unrecognised
    /// input, not the generic "Unknown command. Type H for help."
    #[tokio::test]
    async fn unknown_command_pre_auth_suggests_register_or_login() {
        let (host, _db) = make_host().await;
        let sid = host.create_session("test").await.unwrap();

        let resp = host
            .process_command(sid, Command::Unknown { raw: "Hi".into() })
            .await
            .unwrap();

        let Response::Text(text) = resp else {
            panic!("expected Text, got {resp:?}");
        };
        let lower = text.to_lowercase();
        assert!(
            lower.contains("register") || lower.contains("login"),
            "pre-auth unknown-command response should mention register/login, got: {text:?}"
        );
    }

    /// Authenticated sessions still get "Unknown command. Type H for help."
    #[tokio::test]
    async fn unknown_command_post_auth_returns_generic_message() {
        let (host, _db) = make_host().await;
        let sid = host.create_session("test").await.unwrap();
        let uname = Username::new("alice").unwrap();
        register_and_login(&host, sid, &uname, "pass1234").await;

        let resp = host
            .process_command(
                sid,
                Command::Unknown {
                    raw: "gibberish".into(),
                },
            )
            .await
            .unwrap();

        let Response::Text(text) = resp else {
            panic!("expected Text, got {resp:?}");
        };
        assert!(
            text.to_lowercase().contains("unknown command"),
            "authenticated unknown-command should say 'Unknown command', got: {text:?}"
        );
    }

    /// Issue #106: `N` must not emit the "new messages" header as a standalone
    /// frame. Over a lossy radio link the header frame could arrive while the
    /// message-body frame is lost, leaving the user with a header and no
    /// content — even though `N` has already advanced the read pointer, so the
    /// message no longer shows as new (room list said "1 new", `G` then finds
    /// none, yet `F` can still read it). The header is merged into the first
    /// message frame so any delivered header always carries a message.
    #[tokio::test]
    async fn read_new_header_merged_with_first_message() {
        use crate::db::MessageStore as _;
        use crate::ids::RoomId;

        let (host, _tmp) = make_host().await;
        let sid = host.create_session("test").await.unwrap();
        let alice = Username::new("alice").unwrap();
        register_and_login(&host, sid, &alice, "pass1234").await;
        let alice_id = UserStore::get_by_username(&host.db, &alice)
            .await
            .unwrap()
            .unwrap()
            .id;
        let lobby = RoomId::new(1);

        // Another user posts a message alice hasn't read.
        let bob = Username::new("bob").unwrap();
        host.db
            .post_to_room(lobby, &bob, "hello from bob", Timestamp::now())
            .await
            .unwrap();

        // The unread accounting (room list / G) reports the message.
        assert_eq!(host.db.unread_count(alice_id, lobby).await.unwrap(), 1);

        let resp = host.process_command(sid, Command::ReadNew).await.unwrap();
        let parts = match resp {
            Response::MultiText(p) => p,
            other => panic!("expected MultiText, got {other:?}"),
        };

        // The first frame — the only one guaranteed to arrive together with the
        // header — must carry BOTH the header and the first message body.
        assert!(
            parts[0].contains("new messages") && parts[0].contains("hello from bob"),
            "first frame must carry header + first message, got: {parts:?}"
        );
        // The header must never be a standalone frame.
        let lone_header = format!("[{} — new messages]", "Lobby");
        assert!(
            !parts.iter().any(|p| p.trim() == lone_header),
            "header must not be a standalone frame, got: {parts:?}"
        );
    }

    // ── #420: per-room read order ─────────────────────────────────────────────

    /// A logged-in alice, a room's worth of posts from bob, and the lobby set to
    /// `order`. Returns the posted ids oldest first.
    async fn order_fixture(
        order: crate::room::ReadOrder,
        posts: usize,
    ) -> (Arc<BbsHost>, NamedTempFile, SessionId, UserId, Vec<i64>) {
        use crate::db::MessageStore as _;
        let (host, tmp) = make_host().await;
        let sid = host.create_session("test").await.unwrap();
        let alice = Username::new("alice").unwrap();
        let pw = random_test_password();
        register_and_login(&host, sid, &alice, &pw).await;
        let uid = UserStore::get_by_username(&host.db, &alice)
            .await
            .unwrap()
            .unwrap()
            .id;
        RoomStore::set_read_order(&host.db, RoomId::new(1), order)
            .await
            .unwrap();
        let bob = Username::new("bob").unwrap();
        let mut ids = Vec::new();
        for i in 1..=posts {
            let id = host
                .db
                .post_to_room(RoomId::new(1), &bob, &format!("m{i}"), Timestamp::now())
                .await
                .unwrap();
            ids.push(id.as_i64());
        }
        (host, tmp, sid, uid, ids)
    }

    async fn read_new_parts(host: &BbsHost, sid: SessionId) -> Vec<String> {
        match host.process_command(sid, Command::ReadNew).await.unwrap() {
            Response::MultiText(p) => p,
            Response::Text(t) => vec![t],
            other => panic!("unexpected {other:?}"),
        }
    }

    #[tokio::test]
    async fn newest_first_room_shows_newest_unread_first_and_moves_pointer_to_newest() {
        use crate::db::MessageStore as _;
        use crate::room::ReadOrder;
        let (host, _tmp, sid, uid, ids) = order_fixture(ReadOrder::NewestFirst, 3).await;

        let parts = read_new_parts(&host, sid).await;
        assert_eq!(parts.len(), 3, "{parts:?}");
        assert!(
            parts[0].contains("new messages") && parts[0].contains("m3"),
            "{parts:?}"
        );
        assert!(
            parts[1].contains("m2") && parts[2].contains("m1"),
            "{parts:?}"
        );
        assert!(!parts.iter().any(|p| p.contains("older:")), "{parts:?}");
        assert_eq!(
            host.db.get_last_read(uid, RoomId::new(1)).await.unwrap(),
            Some(MessageId::new(ids[2]))
        );
        // Nothing is unread now.
        assert_eq!(
            read_new_parts(&host, sid).await,
            vec!["No new messages in Lobby."]
        );
    }

    #[tokio::test]
    async fn newest_first_older_hint_only_when_older_unread_exist() {
        use crate::room::ReadOrder;
        // MESH_PAGE = 5: exactly a page of unread -> no hint.
        let (host, _tmp, sid, _uid, _ids) =
            order_fixture(ReadOrder::NewestFirst, MESH_PAGE as usize).await;
        let parts = read_new_parts(&host, sid).await;
        assert_eq!(parts.len(), MESH_PAGE as usize, "{parts:?}");
        assert!(!parts.iter().any(|p| p.contains("older:")), "{parts:?}");

        // A page and two more: newest five shown, hint points at the next older.
        let (host, _tmp, sid, uid, ids) =
            order_fixture(ReadOrder::NewestFirst, MESH_PAGE as usize + 2).await;
        let parts = read_new_parts(&host, sid).await;
        assert_eq!(parts.len(), MESH_PAGE as usize + 1, "{parts:?}");
        assert!(parts[0].contains("m7"), "{parts:?}");
        assert!(parts[4].contains("m3"), "{parts:?}");
        let hint = parts.last().unwrap();
        assert_eq!(
            hint,
            &format!("(older: R {} to continue)", ids[1]),
            "hint names the next older message"
        );
        assert!(hint.len() <= 156);
        // The older ones are not shown again by N.
        assert_eq!(
            read_new_parts(&host, sid).await,
            vec!["No new messages in Lobby."]
        );
        // ...but the id in the hint is readable with R <id> in reading mode.
        let intro = host
            .process_command(sid, Command::ReadReverse)
            .await
            .unwrap();
        assert!(matches!(intro, Response::Prompt { .. }), "{intro:?}");
        let text = shown(say(&host, sid, &format!("R {}", ids[1])).await);
        assert!(text.contains("m2"), "{text:?}");
        let _ = uid;
    }

    #[tokio::test]
    async fn newest_first_only_shows_messages_newer_than_the_pointer() {
        use crate::db::MessageStore as _;
        use crate::room::ReadOrder;
        let (host, _tmp, sid, uid, ids) = order_fixture(ReadOrder::NewestFirst, 8).await;
        host.db
            .mark_read(uid, RoomId::new(1), MessageId::new(ids[5]))
            .await
            .unwrap();
        let parts = read_new_parts(&host, sid).await;
        assert_eq!(parts.len(), 2, "{parts:?}");
        assert!(
            parts[0].contains("m8") && parts[1].contains("m7"),
            "{parts:?}"
        );
    }

    #[tokio::test]
    async fn newest_first_hides_blocked_senders_but_still_advances_past_them() {
        use crate::db::MessageStore as _;
        use crate::room::ReadOrder;
        let (host, _tmp, sid, uid, ids) = order_fixture(ReadOrder::NewestFirst, 2).await;
        let eve = Username::new("eve").unwrap();
        let eve_id = host
            .db
            .post_to_room(RoomId::new(1), &eve, "from eve", Timestamp::now())
            .await
            .unwrap();
        host.db.block_user("alice", "eve").await.unwrap();

        let parts = read_new_parts(&host, sid).await;
        assert_eq!(parts.len(), 2, "{parts:?}");
        assert!(
            parts[0].contains("m2") && parts[1].contains("m1"),
            "{parts:?}"
        );
        assert!(!parts.iter().any(|p| p.contains("from eve")), "{parts:?}");
        // Pointer is at the newest raw message, the blocked one.
        assert_eq!(
            host.db.get_last_read(uid, RoomId::new(1)).await.unwrap(),
            Some(eve_id)
        );
        let _ = ids;
    }

    #[tokio::test]
    async fn newest_first_keeps_older_unread_when_newest_page_is_all_blocked() {
        use crate::db::MessageStore as _;
        use crate::room::ReadOrder;
        let (host, _tmp, sid, _uid, ids) = order_fixture(ReadOrder::NewestFirst, 3).await;
        let eve = Username::new("eve").unwrap();
        for i in 0..MESH_PAGE {
            host.db
                .post_to_room(RoomId::new(1), &eve, &format!("e{i}"), Timestamp::now())
                .await
                .unwrap();
        }
        host.db.block_user("alice", "eve").await.unwrap();
        let parts = read_new_parts(&host, sid).await;
        assert_eq!(parts.len(), 3, "older unread must still show: {parts:?}");
        assert!(
            parts[0].contains("m3") && parts[2].contains("m1"),
            "{parts:?}"
        );
        let _ = ids;
    }

    #[tokio::test]
    async fn newest_first_hint_names_a_visible_message() {
        use crate::db::MessageStore as _;
        use crate::room::ReadOrder;
        let (host, _tmp, sid, _uid, ids) =
            order_fixture(ReadOrder::NewestFirst, MESH_PAGE as usize).await;
        // A blocked message sits right below the visible page.
        let eve = Username::new("eve").unwrap();
        let eve_id = host
            .db
            .post_to_room(RoomId::new(1), &eve, "from eve", Timestamp::now())
            .await
            .unwrap();
        // Make the blocked message the oldest unread by posting visible ones after it.
        let mut newer = Vec::new();
        for i in 0..MESH_PAGE {
            let id = host
                .db
                .post_to_room(
                    RoomId::new(1),
                    &Username::new("bob").unwrap(),
                    &format!("n{i}"),
                    Timestamp::now(),
                )
                .await
                .unwrap();
            newer.push(id.as_i64());
        }
        host.db.block_user("alice", "eve").await.unwrap();
        let parts = read_new_parts(&host, sid).await;
        let hint = parts.last().unwrap();
        // Next older visible message is the newest of the first batch, not eve's.
        assert_eq!(
            hint,
            &format!("(older: R {} to continue)", ids[MESH_PAGE as usize - 1])
        );
        assert_ne!(*hint, format!("(older: R {} to continue)", eve_id.as_i64()));
    }

    #[test]
    fn newest_first_hint_fits_the_radio_limit_with_a_19_digit_id() {
        let hint = format!("(older: R {} to continue)", i64::MAX);
        assert!(hint.len() <= 156, "{} bytes", hint.len());
    }

    #[tokio::test]
    async fn top_level_r_with_an_id_reads_from_that_message() {
        use crate::room::ReadOrder;
        let (host, _tmp, sid, _uid, ids) = order_fixture(ReadOrder::OldestFirst, 3).await;
        let r = host
            .process_command(sid, Command::ReadReverseFrom { start_at: ids[1] })
            .await
            .unwrap();
        let text = shown(r);
        assert!(text.contains("m2"), "{text:?}");
    }

    #[tokio::test]
    async fn oldest_first_room_is_unchanged() {
        use crate::room::ReadOrder;
        let (host, _tmp, sid, _uid, ids) =
            order_fixture(ReadOrder::OldestFirst, MESH_PAGE as usize + 2).await;
        let parts = read_new_parts(&host, sid).await;
        assert!(parts[0].contains("m1"), "{parts:?}");
        assert!(parts[4].contains("m5"), "{parts:?}");
        assert_eq!(
            parts[5],
            format!("(more — type N again or F {} to continue)", ids[4] + 1)
        );
        let parts = read_new_parts(&host, sid).await;
        assert!(
            parts[0].contains("m6") && parts[1].contains("m7"),
            "{parts:?}"
        );
    }

    #[tokio::test]
    async fn mail_room_ignores_read_order() {
        use crate::db::MessageStore as _;
        use crate::room::ReadOrder;
        let (host, _tmp, sid, _uid, _ids) = order_fixture(ReadOrder::OldestFirst, 0).await;
        // Even a row forced to newest_first in the database must not matter.
        RoomStore::set_read_order(&host.db, RoomId::new(2), ReadOrder::NewestFirst)
            .await
            .unwrap();
        let alice = Username::new("alice").unwrap();
        let bob = Username::new("bob").unwrap();
        for t in ["d1", "d2"] {
            host.db
                .post_direct(&bob, &alice, t, Timestamp::now())
                .await
                .unwrap();
        }
        host.process_command(sid, Command::GoMail).await.unwrap();
        let parts = read_new_parts(&host, sid).await;
        assert!(
            parts[0].contains("d1") && parts[1].contains("d2"),
            "{parts:?}"
        );
    }

    #[tokio::test]
    async fn admin_set_room_read_order_validates_and_reports() {
        let (host, _tmp) = make_host().await;
        let rooms = host.admin_list_rooms().await.unwrap();
        assert!(rooms.iter().all(|r| r.read_order == "oldest_first"));

        let r = host
            .admin_set_room_read_order(1, "newest_first")
            .await
            .unwrap();
        assert_eq!((r.id, r.read_order.as_str()), (1, "newest_first"));
        let again = host.admin_list_rooms().await.unwrap();
        assert_eq!(again[0].read_order, "newest_first");
        assert_eq!(again[1].read_order, "oldest_first");

        // A user-created room can be set and shows in admin_update_room's reply.
        let room = host.admin_create_room("alerts", None).await.unwrap();
        host.admin_set_room_read_order(room.id, "newest_first")
            .await
            .unwrap();
        let upd = host
            .admin_update_room(room.id, None, Some(true), None)
            .await
            .unwrap();
        assert_eq!(upd.read_order, "newest_first");

        assert!(matches!(
            host.admin_set_room_read_order(1, "sideways").await,
            Err(HostError::PreconditionFailed(_))
        ));
        assert!(matches!(
            host.admin_set_room_read_order(2, "newest_first").await,
            Err(HostError::PreconditionFailed(_))
        ));
        assert!(matches!(
            host.admin_set_room_read_order(9999, "newest_first").await,
            Err(HostError::NotFound(_))
        ));
        assert_eq!(
            host.admin_list_rooms().await.unwrap()[0].read_order,
            "newest_first"
        );
    }

    // ── Bug-02: stale unread counter after pointer reset ──────────────────────

    /// After the pointed-to message is deleted (ON DELETE SET NULL resets the
    /// read pointer), `unread_count` must return 0 — not re-count every old
    /// message as if they were all new.
    #[tokio::test]
    async fn unread_count_zero_after_read_pointer_reset_by_delete() {
        use crate::db::MessageStore as _;
        use crate::ids::RoomId;

        let (host, _tmp) = make_host().await;
        let sid = host.create_session("test").await.unwrap();
        let uname = Username::new("alice").unwrap();
        register_and_login(&host, sid, &uname, "pass1234").await;

        // Get alice's user_id from the host's DB.
        let user_id = UserStore::get_by_username(&host.db, &uname)
            .await
            .unwrap()
            .unwrap()
            .id;

        // Post a message to the Lobby, then read it so the pointer advances.
        host.process_command(
            sid,
            Command::EnterMessage {
                body: Some("hello world".into()),
            },
        )
        .await
        .unwrap();
        // Confirm the draft.
        host.process_command(sid, Command::WorkflowReply { reply: ".".into() })
            .await
            .unwrap();
        // N: read the message and advance the pointer.
        host.process_command(sid, Command::ReadNew).await.unwrap();

        let lobby = RoomId::new(1);
        let before = host.db.unread_count(user_id, lobby).await.unwrap();
        assert_eq!(before, 0, "should be 0 after reading");

        // Simulate an admin deleting the exact message the pointer lands on.
        let last_read = host.db.get_last_read(user_id, lobby).await.unwrap();
        assert!(last_read.is_some(), "pointer must be set after N");
        let msg_id = last_read.unwrap();
        MessageStore::delete(&host.db, msg_id).await.unwrap();

        // The pointer is now NULL (or rescued to a previous message by delete()).
        // Either way, unread_count must stay 0 — no stale "N new" counters.
        let after = host.db.unread_count(user_id, lobby).await.unwrap();
        assert_eq!(
            after, 0,
            "unread_count must be 0 after the pointed-to message is deleted"
        );
    }

    /// Issue #109: `H` inside the one-at-a-time reading sub-mode shows
    /// contextual reading help and stays in reading mode, rather than bouncing
    /// the user out (which previously cost a second round-trip to get help).
    #[tokio::test]
    async fn reading_mode_h_shows_help_and_stays() {
        let (host, _tmp) = make_host().await;
        let sid = host.create_session("test").await.unwrap();
        let uname = Username::new("alice").unwrap();
        register_and_login(&host, sid, &uname, "pass1234").await;

        // Post a message so the room has something to read.
        host.process_command(
            sid,
            Command::EnterMessage {
                body: Some("hello".into()),
            },
        )
        .await
        .unwrap();
        host.process_command(sid, Command::WorkflowReply { reply: ".".into() })
            .await
            .unwrap();

        // Enter reading mode with F.
        host.process_command(sid, Command::ReadForward { after: None })
            .await
            .unwrap();
        {
            let sessions = host.sessions.read().await;
            assert!(
                matches!(sessions[&sid].workflow, Workflow::Reading),
                "F should enter reading mode"
            );
        }

        // H during reading → contextual help, NOT an exit.
        let resp = host
            .process_command(sid, Command::WorkflowReply { reply: "H".into() })
            .await
            .unwrap();
        let text = match resp {
            Response::Text(t) => t,
            other => panic!("expected Text help, got {other:?}"),
        };
        assert!(
            text.to_lowercase().contains("reading mode"),
            "H should return reading-mode help, got: {text:?}"
        );
        assert!(
            !text.to_lowercase().contains("exited"),
            "H should not exit reading mode, got: {text:?}"
        );

        // Still in reading mode after H.
        {
            let sessions = host.sessions.read().await;
            assert!(
                matches!(sessions[&sid].workflow, Workflow::Reading),
                "H should keep the user in reading mode"
            );
        }
    }

    /// Post `bodies` to the lobby as `sid`; returns the ids the room assigned.
    async fn post_all(host: &BbsHost, sid: SessionId, bodies: &[&str]) -> Vec<i64> {
        for body in bodies {
            host.process_command(
                sid,
                Command::EnterMessage {
                    body: Some((*body).into()),
                },
            )
            .await
            .unwrap();
            host.process_command(sid, Command::WorkflowReply { reply: ".".into() })
                .await
                .unwrap();
        }
        crate::db::MessageStore::list_in_room(&host.db, RoomId::new(1), None, 100)
            .await
            .unwrap()
            .messages
            .iter()
            .map(|m| m.id.as_i64())
            .collect()
    }

    async fn say(host: &BbsHost, sid: SessionId, text: &str) -> Response {
        host.process_command(
            sid,
            Command::WorkflowReply {
                reply: text.to_owned(),
            },
        )
        .await
        .unwrap()
    }

    fn shown(resp: Response) -> String {
        match resp {
            Response::Prompt { text, .. } | Response::Text(text) => text,
            other => panic!("expected text, got {other:?}"),
        }
    }

    /// `F <id>` starts AT that message (the help says "start from a specific
    /// message"); it used to show the one after it, so `F 3` after a scan that
    /// listed #3 showed the next message instead.
    #[tokio::test]
    async fn f_with_an_id_starts_at_that_message() {
        let (host, _tmp) = make_host().await;
        let sid = host.create_session("test").await.unwrap();
        register_and_login(&host, sid, &Username::new("alice").unwrap(), "pass1234").await;
        let ids = post_all(&host, sid, &["first", "second", "third"]).await;

        let resp = host
            .process_command(
                sid,
                Command::ReadForward {
                    after: Some(ids[1]),
                },
            )
            .await
            .unwrap();
        let text = shown(resp);
        assert!(
            text.contains("second") && !text.contains("third"),
            "F {} should show that message, got: {text:?}",
            ids[1]
        );

        // The first message can be read directly too (nothing before it).
        let text = shown(
            host.process_command(
                sid,
                Command::ReadForward {
                    after: Some(ids[0]),
                },
            )
            .await
            .unwrap(),
        );
        assert!(text.contains("first"), "{text:?}");
    }

    /// An id that no longer exists starts at the next message after it (the
    /// documented fallback; the test above pins the exact-id behaviour).
    #[tokio::test]
    async fn f_with_a_missing_id_starts_at_the_next_message() {
        let (host, _tmp) = make_host().await;
        let sid = host.create_session("test").await.unwrap();
        register_and_login(&host, sid, &Username::new("alice").unwrap(), "pass1234").await;
        let ids = post_all(&host, sid, &["first", "second", "third"]).await;
        host.admin_delete_message(ids[1]).await.unwrap();

        let text = shown(
            host.process_command(
                sid,
                Command::ReadForward {
                    after: Some(ids[1]),
                },
            )
            .await
            .unwrap(),
        );
        assert!(text.contains("third"), "{text:?}");
    }

    /// `F <id>` while already reading used to fall into "any other input exits
    /// reading mode", so a scan's messages could not be read by number one
    /// after another. It shows the message and stays in reading mode, including
    /// for the last message in the room.
    #[tokio::test]
    async fn f_with_an_id_inside_reading_mode_stays_in_reading_mode() {
        let (host, _tmp) = make_host().await;
        let sid = host.create_session("test").await.unwrap();
        register_and_login(&host, sid, &Username::new("alice").unwrap(), "pass1234").await;
        let ids = post_all(&host, sid, &["first", "second", "third"]).await;

        // Into reading mode by reading the first message by number.
        host.process_command(
            sid,
            Command::ReadForward {
                after: Some(ids[0]),
            },
        )
        .await
        .unwrap();
        {
            let sessions = host.sessions.read().await;
            assert!(matches!(sessions[&sid].workflow, Workflow::Reading));
        }

        for (id, body) in [(ids[2], "third"), (ids[1], "second"), (ids[2], "third")] {
            let text = shown(say(&host, sid, &format!("F {id}")).await);
            assert!(
                text.contains(body) && !text.to_lowercase().contains("exited"),
                "F {id} should show {body:?}, got: {text:?}"
            );
            let sessions = host.sessions.read().await;
            assert!(
                matches!(sessions[&sid].workflow, Workflow::Reading),
                "F {id} must leave the user in reading mode"
            );
        }

        // The last message was read by number: a bare F now says there is no
        // more, still in reading mode.
        let text = shown(say(&host, sid, "F").await);
        assert!(text.contains("No more messages"), "{text:?}");
        let sessions = host.sessions.read().await;
        assert!(matches!(sessions[&sid].workflow, Workflow::Reading));
    }

    /// The `N` paging hint names the id to continue from. `F` starts AT an id,
    /// so the hint must name the one after the last message shown, not that
    /// message (which it would repeat).
    #[tokio::test]
    async fn the_n_paging_hint_continues_after_the_last_message_shown() {
        let (host, _tmp) = make_host().await;
        let sid = host.create_session("test").await.unwrap();
        register_and_login(&host, sid, &Username::new("alice").unwrap(), "pass1234").await;
        let ids = post_all(&host, sid, &["m1", "m2", "m3", "m4", "m5", "m6", "m7"]).await;

        let parts = match host.process_command(sid, Command::ReadNew).await.unwrap() {
            Response::MultiText(p) => p,
            other => panic!("expected MultiText, got {other:?}"),
        };
        let hint = parts.last().unwrap();
        let continue_at = ids[5];
        assert!(
            hint.contains(&format!("F {continue_at} "))
                || hint.contains(&format!("F {continue_at})")),
            "hint should name {continue_at} (the first message not shown), got: {hint:?}"
        );

        // And following the hint shows exactly that message.
        let text = shown(
            host.process_command(
                sid,
                Command::ReadForward {
                    after: Some(continue_at),
                },
            )
            .await
            .unwrap(),
        );
        assert!(text.contains("m6"), "{text:?}");
    }

    /// Ids at or below zero start from the first message rather than
    /// panicking or reporting nothing.
    #[tokio::test]
    async fn f_with_zero_or_a_negative_id_starts_from_the_first_message() {
        let (host, _tmp) = make_host().await;
        let sid = host.create_session("test").await.unwrap();
        register_and_login(&host, sid, &Username::new("alice").unwrap(), "pass1234").await;
        post_all(&host, sid, &["first", "second"]).await;

        for id in [0, -3, i64::MIN] {
            let text = shown(
                host.process_command(sid, Command::ReadForward { after: Some(id) })
                    .await
                    .unwrap(),
            );
            assert!(text.contains("first"), "F {id}: {text:?}");
        }
    }

    /// Only a number after `F` is a jump; anything else still exits reading
    /// mode as it always did.
    #[tokio::test]
    async fn f_with_something_other_than_a_number_still_exits_reading_mode() {
        let (host, _tmp) = make_host().await;
        let sid = host.create_session("test").await.unwrap();
        register_and_login(&host, sid, &Username::new("alice").unwrap(), "pass1234").await;
        post_all(&host, sid, &["first"]).await;
        host.process_command(sid, Command::ReadForward { after: None })
            .await
            .unwrap();

        let text = shown(say(&host, sid, "F x").await);
        assert!(text.to_lowercase().contains("exited"), "{text:?}");
        let sessions = host.sessions.read().await;
        assert!(!matches!(sessions[&sid].workflow, Workflow::Reading));
    }

    /// `F <id>` past the last message from the command prompt says there is no
    /// more and offers R, so the session must be in reading mode for `R` to work.
    #[tokio::test]
    async fn f_past_the_last_message_leaves_reading_mode_on_so_r_works() {
        let (host, _tmp) = make_host().await;
        let sid = host.create_session("test").await.unwrap();
        register_and_login(&host, sid, &Username::new("alice").unwrap(), "pass1234").await;
        let ids = post_all(&host, sid, &["first", "last"]).await;

        let text = shown(
            host.process_command(
                sid,
                Command::ReadForward {
                    after: Some(ids[1] + 1),
                },
            )
            .await
            .unwrap(),
        );
        assert!(text.contains("No more messages"), "{text:?}");
        {
            let sessions = host.sessions.read().await;
            assert!(matches!(sessions[&sid].workflow, Workflow::Reading));
        }
        let text = shown(say(&host, sid, "R").await);
        assert!(
            !text.contains("No active workflow") && text.contains("last"),
            "{text:?}"
        );
    }

    /// alice (logged in), plus a registered bob whose messages alice has
    /// blocked. Posts to the lobby in `order`, each entry `"a:text"` (alice) or
    /// `"b:text"` (bob), and returns `(host, tempfile, alice_session, ids)`.
    async fn room_with_a_blocked_sender(
        order: &[&str],
    ) -> (Arc<BbsHost>, NamedTempFile, SessionId, Vec<i64>) {
        use crate::db::MessageStore as _;
        let (host, tmp) = make_host().await;
        let sid = host.create_session("test").await.unwrap();
        let alice = Username::new("alice").unwrap();
        register_and_login(&host, sid, &alice, "pass1234").await;
        let bob_sid = host.create_session("test").await.unwrap();
        let bob = Username::new("bob").unwrap();
        register_and_login(&host, bob_sid, &bob, "pass1234").await;

        let mut ids = Vec::new();
        for entry in order {
            let (who, text) = entry.split_once(':').unwrap();
            let sender = if who == "a" { &alice } else { &bob };
            let id = host
                .db
                .post_to_room(RoomId::new(1), sender, text, Timestamp::now())
                .await
                .unwrap();
            ids.push(id.as_i64());
        }
        host.db.block_user("alice", "bob").await.unwrap();
        (host, tmp, sid, ids)
    }

    async fn read_from(host: &BbsHost, sid: SessionId, id: i64) -> String {
        shown(
            host.process_command(sid, Command::ReadForward { after: Some(id) })
                .await
                .unwrap(),
        )
    }

    /// `N` and scan hide a blocked sender; `F` and `R` used to show them anyway.
    #[tokio::test]
    async fn f_and_r_step_over_a_blocked_sender() {
        let (host, _tmp, sid, ids) = room_with_a_blocked_sender(&["a:m1", "b:b1", "a:m2"]).await;

        // From m1, F goes to m2 (b1 is hidden), and R comes back to m1.
        assert!(read_from(&host, sid, ids[0]).await.contains("m1"));
        let text = shown(say(&host, sid, "F").await);
        assert!(
            text.contains("m2") && !text.contains("b1"),
            "F should skip the blocked sender, got: {text:?}"
        );
        let text = shown(say(&host, sid, "R").await);
        assert!(
            text.contains("m1") && !text.contains("b1"),
            "R should skip the blocked sender, got: {text:?}"
        );

        // Jumping straight to a blocked sender's id lands on the next message
        // that is shown, not on theirs.
        let text = shown(say(&host, sid, &format!("F {}", ids[1])).await);
        assert!(text.contains("m2") && !text.contains("b1"), "{text:?}");
    }

    /// Nav hints look past blocked messages: after the last visible message
    /// there is no "F - Next" even though a blocked message follows it, and
    /// before the first one there is no "R - Previous".
    #[tokio::test]
    async fn nav_hints_ignore_blocked_messages() {
        let (host, _tmp, sid, ids) =
            room_with_a_blocked_sender(&["b:b0", "a:m1", "b:b1", "a:m2", "b:b2"]).await;

        let text = read_from(&host, sid, ids[3]).await;
        assert!(text.contains("m2"), "{text:?}");
        assert!(
            !text.contains("F - Next"),
            "only a blocked message follows, so there is no next: {text:?}"
        );
        assert!(text.contains("R - Previous"), "{text:?}");

        let text = shown(say(&host, sid, "F").await);
        assert!(text.contains("No more messages"), "{text:?}");

        // m1 has only a blocked message before it.
        let text = read_from(&host, sid, ids[1]).await;
        assert!(text.contains("m1"), "{text:?}");
        assert!(!text.contains("R - Previous"), "{text:?}");
        assert!(text.contains("F - Next"), "{text:?}");
    }

    /// Blocked messages read past at the end of the room are marked read, so
    /// they do not leave the room showing unread (as `N` already ensures).
    #[tokio::test]
    async fn reading_past_trailing_blocked_messages_leaves_nothing_unread() {
        use crate::db::MessageStore as _;
        let (host, _tmp, sid, ids) = room_with_a_blocked_sender(&["a:m1", "b:b1"]).await;
        let alice = UserStore::get_by_username(&host.db, &Username::new("alice").unwrap())
            .await
            .unwrap()
            .unwrap();
        read_from(&host, sid, ids[0]).await;
        let text = shown(say(&host, sid, "F").await);
        assert!(text.contains("No more messages"), "{text:?}");
        assert_eq!(
            host.db
                .unread_count(alice.id, RoomId::new(1))
                .await
                .unwrap(),
            0
        );
    }

    /// A run of blocked messages longer than one step skips does not read as
    /// the end of the room: the reader is told, and the next `F` carries on.
    #[tokio::test]
    async fn a_long_run_of_blocked_messages_is_crossed_over_two_keypresses() {
        let mut order = vec!["a:m1"];
        let blocked: Vec<String> = (0..=MAX_BLOCKED_SKIP).map(|i| format!("b:x{i}")).collect();
        order.extend(blocked.iter().map(String::as_str));
        order.push("a:m2");
        let (host, _tmp, sid, ids) = room_with_a_blocked_sender(&order).await;

        let text = read_from(&host, sid, ids[0]).await;
        assert!(
            text.contains("m1") && text.contains("F - Next"),
            "more follows the blocked run: {text:?}"
        );
        let text = shown(say(&host, sid, "F").await);
        assert!(text.contains("Skipped a long run"), "{text:?}");
        let text = shown(say(&host, sid, "F").await);
        assert!(text.contains("m2"), "{text:?}");
    }

    /// Issue #184: `D <#>` inside reading mode previously fell through to the
    /// catch-all "any other input exits reading mode" arm instead of being
    /// recognised as a delete — the message survived, and only a *second*,
    /// out-of-reading-mode `D <#>` actually deleted it. A single `D <#>`
    /// while reading must delete immediately.
    #[tokio::test]
    async fn reading_mode_d_with_id_deletes_immediately() {
        let (host, _tmp) = make_host().await;
        let sid = host.create_session("test").await.unwrap();
        let uname = Username::new("alice").unwrap();
        register_and_login(&host, sid, &uname, "pass1234").await;

        host.process_command(
            sid,
            Command::EnterMessage {
                body: Some("delete me".into()),
            },
        )
        .await
        .unwrap();
        host.process_command(sid, Command::WorkflowReply { reply: ".".into() })
            .await
            .unwrap();

        // First F shows the reading-mode intro (no message yet); the second
        // actually loads and displays the first message.
        host.process_command(sid, Command::ReadForward { after: None })
            .await
            .unwrap();
        host.process_command(sid, Command::WorkflowReply { reply: "F".into() })
            .await
            .unwrap();
        let msg_id = {
            let sessions = host.sessions.read().await;
            sessions[&sid]
                .current_message_id
                .expect("reading mode must track the displayed message")
                .as_i64()
        };

        let resp = host
            .process_command(
                sid,
                Command::WorkflowReply {
                    reply: format!("D {msg_id}"),
                },
            )
            .await
            .unwrap();
        let text = match resp {
            Response::Text(t) => t,
            other => panic!("expected a deletion confirmation, got {other:?}"),
        };
        assert!(
            text.contains("deleted"),
            "a single D <#> in reading mode should delete immediately, got: {text:?}"
        );
        assert!(
            !text.to_lowercase().contains("exited"),
            "a successful delete should not be reported as merely exiting, got: {text:?}"
        );
        assert!(
            MessageStore::get_by_id(&host.db, crate::ids::MessageId::new(msg_id))
                .await
                .unwrap()
                .is_none(),
            "the message must actually be gone after one D <#>"
        );

        // Deleting the on-screen message leaves nothing to keep reading.
        let sessions = host.sessions.read().await;
        assert!(
            matches!(sessions[&sid].workflow, Workflow::None),
            "reading mode should end once its message is deleted"
        );
    }

    /// Bare `D` (no id) targets whatever message reading mode currently has
    /// on screen, without the caller needing to know its numeric id.
    #[tokio::test]
    async fn reading_mode_bare_d_deletes_current_message() {
        let (host, _tmp) = make_host().await;
        let sid = host.create_session("test").await.unwrap();
        let uname = Username::new("alice").unwrap();
        register_and_login(&host, sid, &uname, "pass1234").await;

        host.process_command(
            sid,
            Command::EnterMessage {
                body: Some("delete me too".into()),
            },
        )
        .await
        .unwrap();
        host.process_command(sid, Command::WorkflowReply { reply: ".".into() })
            .await
            .unwrap();
        host.process_command(sid, Command::ReadForward { after: None })
            .await
            .unwrap();
        host.process_command(sid, Command::WorkflowReply { reply: "F".into() })
            .await
            .unwrap();
        let msg_id = {
            let sessions = host.sessions.read().await;
            sessions[&sid].current_message_id.unwrap().as_i64()
        };

        let resp = host
            .process_command(sid, Command::WorkflowReply { reply: "D".into() })
            .await
            .unwrap();
        assert!(
            matches!(&resp, Response::Text(t) if t.contains("deleted")),
            "bare D should delete the on-screen message, got: {resp:?}"
        );
        assert!(
            MessageStore::get_by_id(&host.db, crate::ids::MessageId::new(msg_id))
                .await
                .unwrap()
                .is_none()
        );
    }

    /// Deleting a message OTHER than the one currently on screen (e.g. one
    /// read earlier in the same session) must not disturb the in-progress
    /// reading flow — only deleting the displayed message ends it.
    #[tokio::test]
    async fn reading_mode_d_with_other_id_stays_in_reading_mode() {
        let (host, _tmp) = make_host().await;
        let sid = host.create_session("test").await.unwrap();
        let uname = Username::new("alice").unwrap();
        register_and_login(&host, sid, &uname, "pass1234").await;

        for body in ["first", "second"] {
            host.process_command(
                sid,
                Command::EnterMessage {
                    body: Some(body.into()),
                },
            )
            .await
            .unwrap();
            host.process_command(sid, Command::WorkflowReply { reply: ".".into() })
                .await
                .unwrap();
        }

        // Enter reading mode (intro only), then F loads the first message,
        // then a second F advances to the second message.
        host.process_command(sid, Command::ReadForward { after: None })
            .await
            .unwrap();
        host.process_command(sid, Command::WorkflowReply { reply: "F".into() })
            .await
            .unwrap();
        let first_id = {
            let sessions = host.sessions.read().await;
            sessions[&sid].current_message_id.unwrap().as_i64()
        };
        host.process_command(sid, Command::WorkflowReply { reply: "F".into() })
            .await
            .unwrap();
        let second_id = {
            let sessions = host.sessions.read().await;
            sessions[&sid].current_message_id.unwrap().as_i64()
        };
        assert_ne!(first_id, second_id);

        // Delete the FIRST message while the SECOND is on screen.
        let resp = host
            .process_command(
                sid,
                Command::WorkflowReply {
                    reply: format!("D {first_id}"),
                },
            )
            .await
            .unwrap();
        assert!(matches!(resp, Response::Text(t) if t.contains("deleted")));

        // Still reading the second message — its own delete didn't fire.
        let sessions = host.sessions.read().await;
        assert!(
            matches!(sessions[&sid].workflow, Workflow::Reading),
            "deleting an earlier message must not exit the current reading session"
        );
        assert_eq!(
            sessions[&sid].current_message_id.map(|m| m.as_i64()),
            Some(second_id)
        );
    }

    /// After pointer reset, pressing N should return "No new messages" rather
    /// than flooding the user with all historical messages.
    #[tokio::test]
    async fn read_new_no_messages_after_pointer_reset_by_delete() {
        let (host, _tmp) = make_host().await;
        let sid = host.create_session("test").await.unwrap();
        let uname = Username::new("alice").unwrap();
        register_and_login(&host, sid, &uname, "pass1234").await;

        // Post and read a message.
        host.process_command(
            sid,
            Command::EnterMessage {
                body: Some("message one".into()),
            },
        )
        .await
        .unwrap();
        host.process_command(sid, Command::WorkflowReply { reply: ".".into() })
            .await
            .unwrap();
        host.process_command(sid, Command::ReadNew).await.unwrap();

        // Find and delete the pointed-to message.
        use crate::db::MessageStore as _;
        use crate::ids::RoomId;
        let lobby = RoomId::new(1);
        let user_id = UserStore::get_by_username(&host.db, &uname)
            .await
            .unwrap()
            .unwrap()
            .id;
        let msg_id = host
            .db
            .get_last_read(user_id, lobby)
            .await
            .unwrap()
            .unwrap();
        MessageStore::delete(&host.db, msg_id).await.unwrap();

        // Pressing N again should say "no new messages", not re-show old ones.
        let resp = host.process_command(sid, Command::ReadNew).await.unwrap();
        let text = match &resp {
            Response::Text(t) => t.as_str(),
            Response::MultiText(parts) => parts.first().map(|s| s.as_str()).unwrap_or(""),
            other => panic!("unexpected response: {other:?}"),
        };
        assert!(
            text.to_lowercase().contains("no new messages"),
            "N after pointer reset should say 'no new messages', got: {text:?}"
        );
    }

    // ── Bug-03 / #108: Workflow::Rooms executes command keywords ──────────────

    /// When a command keyword (e.g. "N") arrives as a workflow reply during
    /// room selection — often because it was sent while the room list was still
    /// open on a slow link — the BBS should auto-cancel the selection and run
    /// the command, not discard it with a "re-send" message or treat it as a
    /// room name ("Room 'N' not found"). See issue #108.
    #[tokio::test]
    async fn rooms_workflow_executes_command_keyword() {
        let (host, _db) = make_host().await;
        let sid = host.create_session("test").await.unwrap();
        let uname = Username::new("alice").unwrap();
        register_and_login(&host, sid, &uname, "pass1234").await;

        // Enter room-selection workflow.
        let resp = host.process_command(sid, Command::ListRooms).await.unwrap();
        assert!(
            matches!(resp, Response::Prompt { .. }),
            "K should enter Workflow::Rooms and return Prompt"
        );

        // "N" arrives as a WorkflowReply while the room list is open.
        let resp = host
            .process_command(sid, Command::WorkflowReply { reply: "N".into() })
            .await
            .unwrap();

        // It should execute as ReadNew: not an error, and not the old
        // "cancelled / re-send" message, and not "Room 'N' not found".
        if let Response::Text(t) = &resp {
            let lower = t.to_lowercase();
            assert!(
                !lower.contains("cancel") && !lower.contains("re-send"),
                "command should execute, not cancel, got: {t:?}"
            );
            assert!(
                !lower.contains("not found"),
                "command should not be treated as a room name, got: {t:?}"
            );
        } else {
            panic!("expected Text (ReadNew result), got: {resp:?}");
        }

        // The room-selection workflow must be cleared.
        {
            let sessions = host.sessions.read().await;
            assert!(
                matches!(sessions[&sid].workflow, Workflow::None),
                "room selection should be auto-cancelled after running the command"
            );
        }
    }

    /// `list_readable` has to follow the room linked list, not whatever order
    /// SQLite hands back. Reorder a room to the head and it must come back
    /// first — with a bare `WHERE` and no `ORDER BY` it stayed in rowid
    /// order, and "next room" in `G`/`K` meant nothing in particular. (#366)
    #[tokio::test]
    async fn list_readable_follows_the_room_walk_order() {
        let (host, _db) = make_host().await;

        let late = RoomStore::create(
            &host.db,
            "Zulu",
            None,
            false,
            PermissionLevel::User,
            Timestamp::now(),
        )
        .await
        .unwrap();

        // Freshly created rooms land at the tail, so this one starts last.
        let before = RoomStore::list_readable(&host.db, PermissionLevel::Sysop)
            .await
            .unwrap();
        assert_eq!(
            before.last().map(|r| r.id),
            Some(late),
            "a new room should start at the tail of the walk order"
        );

        // Move it to the head; rowid order is unchanged by this.
        RoomStore::reorder(&host.db, late, None).await.unwrap();

        let after = RoomStore::list_readable(&host.db, PermissionLevel::Sysop)
            .await
            .unwrap();
        assert_eq!(
            after.first().map(|r| r.id),
            Some(late),
            "list_readable must reflect the reorder, not rowid order"
        );
        assert_eq!(
            after.len(),
            before.len(),
            "reordering must not add or drop rooms"
        );
    }

    /// Permission filtering still applies on top of the walk order: a User
    /// doesn't see the Aide/Sysop rooms a Sysop does, and what they do see
    /// stays in the same relative order.
    #[tokio::test]
    async fn list_readable_filters_by_permission_while_keeping_order() {
        let (host, _db) = make_host().await;

        let as_sysop = RoomStore::list_readable(&host.db, PermissionLevel::Sysop)
            .await
            .unwrap();
        let as_user = RoomStore::list_readable(&host.db, PermissionLevel::User)
            .await
            .unwrap();

        assert!(
            as_user.len() < as_sysop.len(),
            "a User should see fewer rooms than a Sysop, got {} and {}",
            as_user.len(),
            as_sysop.len()
        );
        assert!(
            as_user
                .iter()
                .all(|r| r.min_permission_level <= PermissionLevel::User),
            "a User must not be shown a room above their level"
        );

        // The User's rooms appear in the same relative order as in the
        // Sysop's full walk.
        let sysop_ids: Vec<_> = as_sysop.iter().map(|r| r.id).collect();
        let user_ids: Vec<_> = as_user.iter().map(|r| r.id).collect();
        let filtered: Vec<_> = sysop_ids
            .into_iter()
            .filter(|id| user_ids.contains(id))
            .collect();
        assert_eq!(
            user_ids, filtered,
            "filtering must preserve the walk order, not reshuffle it"
        );
    }

    // ── Issue #187: K lists rooms by real id, not filtered-list position ──────

    /// A room's default `min_permission_level` (User) means every custom
    /// room a Sysop creates ends up ABOVE the built-in Aide/Sysop/System
    /// rooms in real id, but below them in a User's *filtered* list (they
    /// don't see Aides/Sysop/System at all). K must display and accept the
    /// room's real id — not its position in that filtered list, which would
    /// silently collide with a different, hidden room's real id.
    #[tokio::test]
    async fn list_rooms_shows_real_id_not_filtered_position() {
        let (host, _db) = make_host().await;

        // A custom room created after the built-in Lobby/Mail/Aides/Sysop/
        // System rooms gets the next real id after them.
        let custom_id = RoomStore::create(
            &host.db,
            "BAYCO ARES",
            None,
            false,
            PermissionLevel::User,
            Timestamp::now(),
        )
        .await
        .unwrap();

        let sid = host.create_session("test").await.unwrap();
        let uname = Username::new("alice").unwrap();
        register_and_login(&host, sid, &uname, "pass1234").await;

        // A User-level session that doesn't see Aides/Sysop/System (all
        // gated above User) would put BAYCO ARES at filtered-list position
        // 3 — colliding with Aides' real id if K numbered by position
        // rather than real id. Page forward if needed (issue #193: K now
        // pages a room list too long for one mesh frame) to find whichever
        // page BAYCO ARES lands on.
        let resp = host.process_command(sid, Command::ListRooms).await.unwrap();
        let mut text = match resp {
            Response::Prompt { text, .. } => text,
            other => panic!("expected Prompt, got {other:?}"),
        };
        let mut pages = 0;
        let bayco_line = loop {
            if let Some(l) = text.lines().find(|l| l.contains("BAYCO ARES")) {
                break l.to_owned();
            }
            pages += 1;
            assert!(
                pages < 15 && text.contains("more"),
                "BAYCO ARES missing from the room list across all pages, \
                 last page: {text:?}"
            );
            let resp = host
                .process_command(sid, Command::WorkflowReply { reply: "K".into() })
                .await
                .unwrap();
            text = match resp {
                Response::Prompt { text, .. } => text,
                other => panic!("expected Prompt on continued page, got {other:?}"),
            };
        };
        let bayco_line = bayco_line.as_str();
        let displayed_number = bayco_line
            .trim_start()
            .split('.')
            .next()
            .unwrap_or_default();
        assert_eq!(
            displayed_number,
            custom_id.as_i64().to_string(),
            "K must number BAYCO ARES by its real id ({}), not its position \
             in this session's filtered list, got line: {bayco_line:?}",
            custom_id.as_i64()
        );

        // Selecting by that real id must actually land in BAYCO ARES.
        let resp = host
            .process_command(
                sid,
                Command::WorkflowReply {
                    reply: custom_id.as_i64().to_string(),
                },
            )
            .await
            .unwrap();
        assert!(
            matches!(&resp, Response::Text(t) if t.to_uppercase().contains("BAYCO ARES")),
            "selecting K's displayed number for BAYCO ARES must join BAYCO ARES, got: {resp:?}"
        );
        {
            let sessions = host.sessions.read().await;
            assert_eq!(
                sessions[&sid].current_room, custom_id,
                "current room must be BAYCO ARES, not whatever sat at position 3"
            );
        }
    }

    /// Reported bug: G ("next room with unread") returned "No unread messages
    /// in any room." while N, run right after, found a new message straight
    /// away. Root cause was that G skipped the reader's own current room
    /// while hunting for unread — exactly the case where a companion
    /// session's current room is the one that just got a new message. G now
    /// checks the current room first, matching what N would show there,
    /// before moving on to the rest of the room list.
    #[tokio::test]
    async fn go_next_unread_reads_the_current_room_first_if_it_has_unread() {
        let (host, _db) = make_host().await;

        let custom_id = RoomStore::create(
            &host.db,
            "Custom Room",
            None,
            false,
            PermissionLevel::User,
            Timestamp::now(),
        )
        .await
        .unwrap();

        let sysop_sid = host.create_session("test").await.unwrap();
        let sysop_name = Username::new("sysop").unwrap();
        register_and_login(&host, sysop_sid, &sysop_name, "pass1234").await;

        // Bob registers now (not later), so his "new user registered" notice
        // to the sysop's Mail can be drained before the room under test gets
        // its own message — otherwise this G would land on Mail instead of
        // Custom Room, for reasons unrelated to what this test checks.
        let bob_sid = host.create_session("test").await.unwrap();
        let bob_name = Username::new("bob").unwrap();
        register_and_login(&host, bob_sid, &bob_name, "pass1234").await;
        host.process_command(sysop_sid, Command::GoNextUnread)
            .await
            .unwrap();

        // Sysop switches into the custom room and stays there.
        host.process_command(
            sysop_sid,
            Command::ChangeRoom {
                target: "Custom Room".into(),
            },
        )
        .await
        .unwrap();

        host.db
            .post_to_room(custom_id, &bob_name, "hi from bob", Timestamp::now())
            .await
            .unwrap();

        // G should read the current room's new message directly, the same
        // as N would, instead of hunting past it and finding nothing.
        let g_resp = host
            .process_command(sysop_sid, Command::GoNextUnread)
            .await
            .unwrap();
        let g_text = match g_resp {
            Response::MultiText(parts) => parts.join("\n"),
            Response::Text(t) => t,
            Response::Prompt { text, .. } => text,
            other => panic!("unexpected response: {other:?}"),
        };
        assert!(
            g_text.contains("hi from bob"),
            "G should read the current room's own unread message, got: {g_text:?}"
        );
    }

    /// With the current room caught up, G still falls through to search the
    /// rest of the room list — the pre-existing "go find unread elsewhere"
    /// behavior is unchanged.
    #[tokio::test]
    async fn go_next_unread_still_searches_other_rooms_once_current_is_caught_up() {
        let (host, _db) = make_host().await;

        let custom_id = RoomStore::create(
            &host.db,
            "Custom Room",
            None,
            false,
            PermissionLevel::User,
            Timestamp::now(),
        )
        .await
        .unwrap();

        let sysop_sid = host.create_session("test").await.unwrap();
        let sysop_name = Username::new("sysop").unwrap();
        register_and_login(&host, sysop_sid, &sysop_name, "pass1234").await;

        let bob_sid = host.create_session("test").await.unwrap();
        let bob_name = Username::new("bob").unwrap();
        register_and_login(&host, bob_sid, &bob_name, "pass1234").await;

        // Drain the registration notice. That first G moves the sysop into
        // Mail and reads it, so Mail — the room they're now sitting in — is
        // the caught-up "current room" for the G under test.
        host.process_command(sysop_sid, Command::GoNextUnread)
            .await
            .unwrap();

        host.db
            .post_to_room(custom_id, &bob_name, "hi from bob", Timestamp::now())
            .await
            .unwrap();

        let g_resp = host
            .process_command(sysop_sid, Command::GoNextUnread)
            .await
            .unwrap();
        let g_text = match g_resp {
            Response::MultiText(parts) => parts.join("\n"),
            Response::Text(t) => t,
            Response::Prompt { text, .. } => text,
            other => panic!("unexpected response: {other:?}"),
        };
        assert!(
            g_text.contains("hi from bob"),
            "G should still find unread in another room when the current one is caught up, got: {g_text:?}"
        );
    }

    /// The current-room-first path counts Mail by the reader's own DMs, not
    /// by the whole room — G run while sitting in Mail reads a new DM in
    /// place rather than hunting past it.
    #[tokio::test]
    async fn go_next_unread_reads_mail_in_place_when_that_is_the_current_room() {
        let (host, _db) = make_host().await;

        let sysop_sid = host.create_session("test").await.unwrap();
        let sysop_name = Username::new("sysop").unwrap();
        register_and_login(&host, sysop_sid, &sysop_name, "pass1234").await;

        let bob_sid = host.create_session("test").await.unwrap();
        let bob_name = Username::new("bob").unwrap();
        register_and_login(&host, bob_sid, &bob_name, "pass1234").await;

        // First G moves the sysop into Mail and clears the registration notice.
        host.process_command(sysop_sid, Command::GoNextUnread)
            .await
            .unwrap();

        // Bob DMs the sysop, landing a new message in the room they're in.
        host.db
            .post_direct(
                &bob_name,
                &sysop_name,
                "psst, a direct message",
                Timestamp::now(),
            )
            .await
            .unwrap();

        let resp = host
            .process_command(sysop_sid, Command::GoNextUnread)
            .await
            .unwrap();
        let text = match resp {
            Response::MultiText(parts) => parts.join("\n"),
            Response::Text(t) => t,
            Response::Prompt { text, .. } => text,
            other => panic!("unexpected response: {other:?}"),
        };
        assert!(
            text.contains("psst, a direct message"),
            "G should read the new DM in Mail without moving, got: {text:?}"
        );
    }

    /// If everything unread in the current room is from a blocked sender,
    /// the room has nothing to show — G must not stop there. It carries on
    /// and finds the room that does have something readable.
    #[tokio::test]
    async fn go_next_unread_passes_over_a_current_room_of_only_blocked_messages() {
        let (host, _db) = make_host().await;

        let custom_id = RoomStore::create(
            &host.db,
            "Custom Room",
            None,
            false,
            PermissionLevel::User,
            Timestamp::now(),
        )
        .await
        .unwrap();

        let sysop_sid = host.create_session("test").await.unwrap();
        let sysop_name = Username::new("sysop").unwrap();
        register_and_login(&host, sysop_sid, &sysop_name, "pass1234").await;

        let bob_sid = host.create_session("test").await.unwrap();
        let bob_name = Username::new("bob").unwrap();
        register_and_login(&host, bob_sid, &bob_name, "pass1234").await;

        // Drain the registration notice, then park the sysop in the Lobby.
        host.process_command(sysop_sid, Command::GoNextUnread)
            .await
            .unwrap();
        host.process_command(
            sysop_sid,
            Command::ChangeRoom {
                target: "Lobby".into(),
            },
        )
        .await
        .unwrap();

        // Sysop blocks bob, then bob posts in the Lobby (the current room,
        // now all-blocked) and in the custom room.
        host.process_command(
            sysop_sid,
            Command::BlockUser {
                target: bob_name.clone(),
                force: Some(true),
            },
        )
        .await
        .unwrap();
        let lobby_id = RoomStore::get_by_name(&host.db, "Lobby")
            .await
            .unwrap()
            .unwrap()
            .id;
        host.db
            .post_to_room(lobby_id, &bob_name, "blocked chatter", Timestamp::now())
            .await
            .unwrap();
        host.db
            .post_to_room(custom_id, &bob_name, "also blocked", Timestamp::now())
            .await
            .unwrap();

        // The Lobby's only unread message is from a blocked sender, so it has
        // nothing to show: G must carry on past it to the custom room rather
        // than stopping in the Lobby and calling it a day.
        let resp = host
            .process_command(sysop_sid, Command::GoNextUnread)
            .await
            .unwrap();
        let text = match resp {
            Response::MultiText(parts) => parts.join("\n"),
            Response::Text(t) => t,
            Response::Prompt { text, .. } => text,
            other => panic!("unexpected response: {other:?}"),
        };
        assert!(
            !text.contains("blocked chatter") && !text.contains("also blocked"),
            "G must not surface a blocked sender's messages, got: {text:?}"
        );
        assert_eq!(
            text, "No unread messages in any room.",
            "with every unread message blocked, G has genuinely nothing to show"
        );
    }

    /// Before the current-room-first change, G was a dead command for
    /// guests: their room list is filtered to just the guest room, which is
    /// also the room they're in, and the loop skips the current room — so G
    /// always answered "no unread messages in any room" no matter what was
    /// waiting there. Reading the current room first makes it work.
    #[tokio::test]
    async fn go_next_unread_works_for_a_guest_in_the_guest_room() {
        let policy = AccessPolicy {
            require_verify: true,
            guest_room_name: Some("Guests".to_owned()),
        };
        let (host, _db) = make_host_with_policy(policy).await;

        let admin_sid = host.create_session("test").await.unwrap();
        do_register(&host, admin_sid, "admin", "s3cr3t!!").await;

        // alice stays Unvalidated, so she's a guest sitting in the guest room.
        let alice_sid = host.create_session("test").await.unwrap();
        do_register(&host, alice_sid, "alice", "alice123!!").await;

        let guest_rid = host.guest_room_id().expect("guest room configured");
        let admin_name = Username::new("admin").unwrap();
        host.db
            .post_to_room(guest_rid, &admin_name, "welcome, guest", Timestamp::now())
            .await
            .unwrap();

        let resp = host
            .process_command(alice_sid, Command::GoNextUnread)
            .await
            .unwrap();
        let text = match resp {
            Response::MultiText(parts) => parts.join("\n"),
            Response::Text(t) => t,
            Response::Prompt { text, .. } => text,
            other => panic!("unexpected response: {other:?}"),
        };
        assert!(
            text.contains("welcome, guest"),
            "G should read the guest room's unread for a guest, got: {text:?}"
        );
    }

    /// A room whose unread messages are all from a blocked sender must not
    /// swallow the search: G has to keep going and find the room further
    /// down the list that does have something readable. Needs three rooms —
    /// with only two, the blocked room is the last one tried and the bug is
    /// invisible.
    #[tokio::test]
    async fn go_next_unread_looks_past_a_blocked_only_room_to_a_later_one() {
        let (host, _db) = make_host().await;

        let blocked_room = RoomStore::create(
            &host.db,
            "Blocked Room",
            None,
            false,
            PermissionLevel::User,
            Timestamp::now(),
        )
        .await
        .unwrap();
        let good_room = RoomStore::create(
            &host.db,
            "Good Room",
            None,
            false,
            PermissionLevel::User,
            Timestamp::now(),
        )
        .await
        .unwrap();

        let sysop_sid = host.create_session("test").await.unwrap();
        let sysop_name = Username::new("sysop").unwrap();
        register_and_login(&host, sysop_sid, &sysop_name, "pass1234").await;

        let bob_sid = host.create_session("test").await.unwrap();
        let bob_name = Username::new("bob").unwrap();
        register_and_login(&host, bob_sid, &bob_name, "pass1234").await;
        let carol_sid = host.create_session("test").await.unwrap();
        let carol_name = Username::new("carol").unwrap();
        register_and_login(&host, carol_sid, &carol_name, "pass1234").await;

        // Drain Mail, then park the sysop in the Lobby with nothing new.
        host.process_command(sysop_sid, Command::GoNextUnread)
            .await
            .unwrap();
        host.process_command(
            sysop_sid,
            Command::ChangeRoom {
                target: "Lobby".into(),
            },
        )
        .await
        .unwrap();

        host.process_command(
            sysop_sid,
            Command::BlockUser {
                target: bob_name.clone(),
                force: Some(true),
            },
        )
        .await
        .unwrap();

        // Blocked Room sorts before Good Room, so G reaches it first.
        host.db
            .post_to_room(blocked_room, &bob_name, "nothing to see", Timestamp::now())
            .await
            .unwrap();
        host.db
            .post_to_room(good_room, &carol_name, "hi from carol", Timestamp::now())
            .await
            .unwrap();

        let resp = host
            .process_command(sysop_sid, Command::GoNextUnread)
            .await
            .unwrap();
        let text = match resp {
            Response::MultiText(parts) => parts.join("\n"),
            Response::Text(t) => t,
            Response::Prompt { text, .. } => text,
            other => panic!("unexpected response: {other:?}"),
        };
        assert!(
            text.contains("hi from carol"),
            "G should have looked past the blocked-only room to the readable one, got: {text:?}"
        );
    }

    // ── Issue #362: monthly audit log archives ────────────────────────────

    /// Archiving writes every entry to the zip, clears the live log, and
    /// leaves one entry behind: the record that it archived.
    #[tokio::test]
    async fn archiving_the_audit_log_moves_entries_into_the_archive() {
        let (host, _db) = make_host().await;
        let dir = tempfile::tempdir().unwrap();
        let dir_str = dir.path().to_string_lossy().to_string();

        for i in 0..3 {
            host.db
                .audit_write_in_2026_09_for_test("sysop", "ban", &format!("bob{i}"))
                .await
                .unwrap();
        }

        let rec = host
            .admin_archive_audit_log(&dir_str, 2026, 9)
            .await
            .unwrap()
            .expect("something to archive");
        assert_eq!(rec.filename, "audit-2026-09.zip");
        assert_eq!(rec.entry_count, Some(3));
        assert!(rec.size_bytes > 0);
        assert!(dir.path().join("audit-2026-09.zip").exists());

        // The live log now holds only the note that archiving happened.
        let left = host.admin_audit_log(50, 0, None).await.unwrap();
        assert_eq!(left.len(), 1, "expected only the archive record: {left:?}");
        assert_eq!(left[0].action, "archive_audit_log");
        assert_eq!(left[0].target.as_deref(), Some("audit-2026-09.zip"));

        // And the archive really holds the three originals.
        let body = read_archive_text(dir.path(), "audit-2026-09.zip", "audit-2026-09.txt");
        assert!(body.contains("# entries: 3"));
        for i in 0..3 {
            assert!(body.contains(&format!("bob{i}")), "missing bob{i}: {body}");
        }
    }

    /// An empty log archives to nothing rather than an empty zip.
    #[tokio::test]
    async fn archiving_an_empty_audit_log_writes_no_file() {
        let (host, _db) = make_host().await;
        let dir = tempfile::tempdir().unwrap();
        let dir_str = dir.path().to_string_lossy().to_string();

        let rec = host
            .admin_archive_audit_log(&dir_str, 2026, 9)
            .await
            .unwrap();
        assert!(rec.is_none(), "nothing to archive should write nothing");
        assert!(!dir.path().join("audit-2026-09.zip").exists());
    }

    /// A month that already has an archive is never overwritten, and the
    /// interrupted-clear recovery is bounded by what that archive holds — so
    /// entries written after it was taken survive a second run untouched.
    #[tokio::test]
    async fn a_second_run_cannot_touch_entries_the_archive_does_not_hold() {
        let (host, _db) = make_host().await;
        let dir = tempfile::tempdir().unwrap();
        let dir_str = dir.path().to_string_lossy().to_string();

        host.db
            .audit_write_in_2026_09_for_test("sysop", "ban", "bob")
            .await
            .unwrap();
        let first = host
            .admin_archive_audit_log(&dir_str, 2026, 9)
            .await
            .unwrap()
            .expect("first archive");
        let before = std::fs::metadata(dir.path().join(&first.filename))
            .unwrap()
            .len();

        host.db
            .audit_write_in_2026_09_for_test("sysop", "ban", "carol")
            .await
            .unwrap();
        let again = host
            .admin_archive_audit_log(&dir_str, 2026, 9)
            .await
            .expect("a second run should not be an error");
        assert!(again.is_none(), "nothing new should be archived");

        // The archive on disk is untouched.
        assert_eq!(
            std::fs::metadata(dir.path().join(&first.filename))
                .unwrap()
                .len(),
            before,
            "the existing archive must not be rewritten"
        );

        // And carol, written after the archive was taken, is still here.
        let left = host.admin_audit_log(50, 0, None).await.unwrap();
        assert!(
            left.iter().any(|e| e.target.as_deref() == Some("carol")),
            "an entry the archive doesn't hold must not be cleared: {left:?}"
        );
    }

    /// A log holding several months is archived one month per file, each
    /// named for what it holds. It used to take everything in the log and
    /// stamp it with a single month's name, so a BBS that had been off for a
    /// while wrote months of history into one misleadingly-named archive.
    #[tokio::test]
    async fn each_month_is_archived_under_its_own_name() {
        let (host, _db) = make_host().await;
        let dir = tempfile::tempdir().unwrap();
        let dir_str = dir.path().to_string_lossy().to_string();

        // Three months of history, plus an entry in the month in progress.
        for (id, when) in [
            (1, "2026-07-14T09:00:00Z"),
            (2, "2026-07-20T09:00:00Z"),
            (3, "2026-08-02T09:00:00Z"),
            (4, "2026-10-05T09:00:00Z"),
        ] {
            host.db
                .audit_write_at_for_test(id, "sysop", "ban", &format!("target{id}"), when)
                .await
                .unwrap();
        }

        // Catch up everything before November.
        let written = host
            .admin_archive_due_audit_months(&dir_str, 2026, 11)
            .await
            .unwrap();

        // One archive per month that held entries, oldest first. Archiving
        // writes its own note stamped with the real clock, so a month can
        // also appear for that note alone — what matters is that each seeded
        // month got its own file, in order.
        let names: Vec<String> = written.iter().map(|r| r.filename.clone()).collect();
        for expected in [
            "audit-2026-07.zip",
            "audit-2026-08.zip",
            "audit-2026-10.zip",
        ] {
            assert!(
                names.iter().any(|n| n == expected),
                "expected {expected} among {names:?}"
            );
        }
        let mut sorted = names.clone();
        sorted.sort();
        assert_eq!(names, sorted, "archives should be written oldest first");

        // July's two entries are in July's archive, and only those.
        let july = read_archive_text(dir.path(), "audit-2026-07.zip", "audit-2026-07.txt");
        assert!(july.contains("target1") && july.contains("target2"));
        assert!(
            !july.contains("target3") && !july.contains("target4"),
            "July's archive must not hold another month's entries: {july}"
        );

        // August's single entry is in August's.
        let august = read_archive_text(dir.path(), "audit-2026-08.zip", "audit-2026-08.txt");
        assert!(august.contains("target3"));
        assert!(!august.contains("target1"));

        // The log is empty apart from the notes archiving left behind.
        let left = host.admin_audit_log(50, 0, None).await.unwrap();
        assert!(
            left.iter().all(|e| e.action == "archive_audit_log"),
            "only archive records should remain: {left:?}"
        );
    }

    /// Archiving one month must not drag older months in with it. Bounding
    /// only by id made that happen and hid it, because the catch-up always
    /// asks for the oldest month first — anything calling for a single month
    /// directly would have folded every earlier entry into it.
    #[tokio::test]
    async fn archiving_one_month_leaves_older_months_alone() {
        let (host, _db) = make_host().await;
        let dir = tempfile::tempdir().unwrap();
        let dir_str = dir.path().to_string_lossy().to_string();

        host.db
            .audit_write_at_for_test(1, "sysop", "ban", "july", "2026-07-14T09:00:00Z")
            .await
            .unwrap();
        host.db
            .audit_write_at_for_test(2, "sysop", "ban", "august", "2026-08-14T09:00:00Z")
            .await
            .unwrap();

        // Ask for August alone, skipping July.
        let rec = host
            .admin_archive_audit_log(&dir_str, 2026, 8)
            .await
            .unwrap()
            .expect("August has an entry");
        assert_eq!(rec.entry_count, Some(1), "August holds one entry, not two");

        let august = read_archive_text(dir.path(), "audit-2026-08.zip", "audit-2026-08.txt");
        assert!(august.contains("august"));
        assert!(
            !august.contains("july"),
            "July's entry must not be in August's archive: {august}"
        );

        // And July is still live, waiting for its own archive.
        let left = host.admin_audit_log(50, 0, None).await.unwrap();
        assert!(
            left.iter().any(|e| e.target.as_deref() == Some("july")),
            "July's entry must stay in the live log: {left:?}"
        );
    }

    /// A month number that isn't a month is refused rather than producing a
    /// file no listing would ever show.
    #[tokio::test]
    async fn a_month_outside_one_to_twelve_is_refused() {
        let (host, _db) = make_host().await;
        let dir = tempfile::tempdir().unwrap();
        let dir_str = dir.path().to_string_lossy().to_string();

        host.db
            .audit_write("sysop", "ban", Some("bob"), None)
            .await
            .unwrap();

        for bad in [0, 13, 99] {
            assert!(
                host.admin_archive_audit_log(&dir_str, 2026, bad)
                    .await
                    .is_err(),
                "month {bad} should be refused"
            );
        }
        // Nothing was written, and nothing was cleared.
        assert_eq!(host.admin_audit_log(50, 0, None).await.unwrap().len(), 1);
    }

    /// The month in progress isn't over, so it isn't archived.
    #[tokio::test]
    async fn the_current_month_is_left_alone() {
        let (host, _db) = make_host().await;
        let dir = tempfile::tempdir().unwrap();
        let dir_str = dir.path().to_string_lossy().to_string();

        host.db
            .audit_write_at_for_test(1, "sysop", "ban", "old", "2026-09-10T09:00:00Z")
            .await
            .unwrap();
        host.db
            .audit_write_at_for_test(2, "sysop", "ban", "current", "2026-10-02T09:00:00Z")
            .await
            .unwrap();

        let written = host
            .admin_archive_due_audit_months(&dir_str, 2026, 10)
            .await
            .unwrap();
        assert_eq!(written.len(), 1, "only September is complete");
        assert_eq!(written[0].filename, "audit-2026-09.zip");

        let left = host.admin_audit_log(50, 0, None).await.unwrap();
        assert!(
            left.iter().any(|e| e.target.as_deref() == Some("current")),
            "an entry from the month in progress must stay live: {left:?}"
        );
    }

    /// The archive is renamed into place before the entries it holds are
    /// cleared. A crash in that gap used to strand them: the month would
    /// never be archived again (its file exists) and they'd be swept into the
    /// next month's archive under the wrong name. Re-running now finishes
    /// that clear instead.
    #[tokio::test]
    async fn a_second_run_finishes_an_interrupted_clear() {
        let (host, _db) = make_host().await;
        let dir = tempfile::tempdir().unwrap();
        let dir_str = dir.path().to_string_lossy().to_string();

        host.db
            .audit_write_in_2026_09_for_test("sysop", "ban", "bob")
            .await
            .unwrap();
        host.admin_archive_audit_log(&dir_str, 2026, 9)
            .await
            .unwrap()
            .expect("first archive");

        // Stand in for the crash: the archive is on disk, and the entries it
        // holds are back in the live log with their original ids.
        let archived_through = crate::audit_archive::archived_through(
            &dir.path().join("audit-2026-09.zip"),
            &crate::audit_archive::entry_name(2026, 9),
        )
        .unwrap()
        .expect("the archive records its range");
        host.db
            .audit_restore_for_test(archived_through, "sysop", "ban", "bob")
            .await
            .unwrap();
        assert_eq!(
            host.db.audit_count_through(archived_through).await.unwrap(),
            1,
            "the stranded entry should be back in the live log"
        );

        // Re-running clears them rather than refusing or re-archiving.
        let again = host
            .admin_archive_audit_log(&dir_str, 2026, 9)
            .await
            .expect("re-running should not be an error");
        assert!(
            again.is_none(),
            "nothing new was archived, so no record should come back"
        );
        assert_eq!(
            host.db.audit_count_through(archived_through).await.unwrap(),
            0,
            "the stranded entry should have been cleared"
        );
    }

    /// Crash recovery is bounded by the archive's month, not just its id
    /// ceiling: an earlier month that was never archived (its own archive
    /// failed, and the catch-up loop carried on) must survive finishing a
    /// later month's interrupted clear.
    #[tokio::test]
    async fn finishing_an_interrupted_clear_keeps_earlier_unarchived_months() {
        let (host, _db) = make_host().await;
        let dir = tempfile::tempdir().unwrap();
        let dir_str = dir.path().to_string_lossy().to_string();

        host.db
            .audit_write_at_for_test(1, "sysop", "ban", "august", "2026-08-10T09:00:00Z")
            .await
            .unwrap();
        host.db
            .audit_write_in_2026_09_for_test("sysop", "ban", "september")
            .await
            .unwrap();
        host.admin_archive_audit_log(&dir_str, 2026, 9)
            .await
            .unwrap()
            .expect("september archive");

        // Crash stand-in: September's entry is back in the live log.
        let archived_through = crate::audit_archive::archived_through(
            &dir.path().join("audit-2026-09.zip"),
            &crate::audit_archive::entry_name(2026, 9),
        )
        .unwrap()
        .expect("the archive records its range");
        host.db
            .audit_restore_for_test(archived_through, "sysop", "ban", "september")
            .await
            .unwrap();

        let again = host
            .admin_archive_audit_log(&dir_str, 2026, 9)
            .await
            .expect("re-running should not be an error");
        assert!(again.is_none());

        let left = host.admin_audit_log(50, 0, None).await.unwrap();
        assert!(
            left.iter().any(|e| e.target.as_deref() == Some("august")),
            "the never-archived August entry must survive: {left:?}"
        );
        assert!(
            !left
                .iter()
                .any(|e| e.target.as_deref() == Some("september")),
            "the stranded September entry should be cleared: {left:?}"
        );
    }

    /// An existing archive whose range can't be read leaves the live log
    /// alone and says so, rather than guessing at what it holds.
    #[tokio::test]
    async fn an_unreadable_archive_refuses_rather_than_guessing() {
        let (host, _db) = make_host().await;
        let dir = tempfile::tempdir().unwrap();
        let dir_str = dir.path().to_string_lossy().to_string();

        // Not a zip at all.
        std::fs::write(dir.path().join("audit-2026-09.zip"), b"not a zip").unwrap();
        host.db
            .audit_write_in_2026_09_for_test("sysop", "ban", "bob")
            .await
            .unwrap();

        // It can't be read, so it can't be used to finish a clear. Refusing
        // for good would leave this month un-archived for ever behind a log
        // line, so the file is moved aside and the month archived afresh.
        let rec = host
            .admin_archive_audit_log(&dir_str, 2026, 9)
            .await
            .expect("archiving should not be stuck behind an unreadable file")
            .expect("there was an entry to archive");
        assert_eq!(rec.filename, "audit-2026-09.zip");

        // The unreadable file still exists, under a name that isn't an
        // archive — nothing deletes audit data, and it mustn't pose as a
        // valid archive either.
        let aside: Vec<String> = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(Result::ok)
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.contains(".unreadable-"))
            .collect();
        assert_eq!(aside.len(), 1, "the old file should be kept: {aside:?}");
        assert_eq!(
            std::fs::read(dir.path().join(&aside[0])).unwrap(),
            b"not a zip",
            "its contents should be untouched"
        );
        assert!(
            !crate::audit_archive::is_audit_archive(&aside[0]),
            "the moved-aside file must not pass as an archive: {}",
            aside[0]
        );

        // And the fresh archive is the real one, holding the entry.
        let listed = host.admin_list_audit_archives(&dir_str).await.unwrap();
        assert_eq!(listed.len(), 1, "only the fresh archive lists: {listed:?}");
        let body = read_archive_text(dir.path(), "audit-2026-09.zip", "audit-2026-09.txt");
        assert!(body.contains("bob"), "the entry should be archived: {body}");
    }

    /// The catch-up crosses a year boundary — December to January is where
    /// the month arithmetic is easiest to get wrong.
    #[tokio::test]
    async fn the_catch_up_crosses_a_year_boundary() {
        let (host, _db) = make_host().await;
        let dir = tempfile::tempdir().unwrap();
        let dir_str = dir.path().to_string_lossy().to_string();

        host.db
            .audit_write_at_for_test(1, "sysop", "ban", "december", "2025-12-20T09:00:00Z")
            .await
            .unwrap();
        host.db
            .audit_write_at_for_test(2, "sysop", "ban", "january", "2026-01-05T09:00:00Z")
            .await
            .unwrap();

        let written = host
            .admin_archive_due_audit_months(&dir_str, 2026, 2)
            .await
            .unwrap();
        let names: Vec<_> = written.iter().map(|r| r.filename.clone()).collect();
        assert!(
            names.iter().any(|n| n == "audit-2025-12.zip"),
            "December 2025 should get its own archive: {names:?}"
        );
        assert!(
            names.iter().any(|n| n == "audit-2026-01.zip"),
            "January 2026 should get its own archive: {names:?}"
        );

        let dec = read_archive_text(dir.path(), "audit-2025-12.zip", "audit-2025-12.txt");
        assert!(dec.contains("december") && !dec.contains("january"));
    }

    /// Archives list newest first, and only this feature's own files are
    /// listed — the directory can be shared with database backups.
    #[tokio::test]
    async fn listing_archives_ignores_everything_else_in_the_directory() {
        let (host, _db) = make_host().await;
        let dir = tempfile::tempdir().unwrap();
        let dir_str = dir.path().to_string_lossy().to_string();

        std::fs::write(dir.path().join("backup_2026-09-01.zip"), b"not ours").unwrap();
        std::fs::write(dir.path().join("notes.txt"), b"not ours").unwrap();

        host.db
            .audit_write_in_2026_09_for_test("sysop", "ban", "bob")
            .await
            .unwrap();
        host.admin_archive_audit_log(&dir_str, 2026, 9)
            .await
            .unwrap()
            .unwrap();

        let listed = host.admin_list_audit_archives(&dir_str).await.unwrap();
        assert_eq!(listed.len(), 1, "only our archive should list: {listed:?}");
        assert_eq!(listed[0].filename, "audit-2026-09.zip");
    }

    /// Deleting takes a sysop's named archive and refuses anything else,
    /// including a database backup sharing the directory.
    #[tokio::test]
    async fn deleting_an_archive_refuses_files_that_are_not_archives() {
        let (host, _db) = make_host().await;
        let dir = tempfile::tempdir().unwrap();
        let dir_str = dir.path().to_string_lossy().to_string();

        let backup = dir.path().join("backup_2026-09-01.zip");
        std::fs::write(&backup, b"not ours").unwrap();

        host.db
            .audit_write_in_2026_09_for_test("sysop", "ban", "bob")
            .await
            .unwrap();
        host.admin_archive_audit_log(&dir_str, 2026, 9)
            .await
            .unwrap()
            .unwrap();

        // A backup is not an archive.
        assert!(
            host.admin_delete_audit_archive(&dir_str, "backup_2026-09-01.zip")
                .await
                .is_err(),
            "a database backup must not be deletable through this"
        );
        assert!(backup.exists(), "the backup should still be there");

        // Nor is a traversal.
        assert!(host
            .admin_delete_audit_archive(&dir_str, "../audit-2026-09.zip")
            .await
            .is_err());

        // The real archive goes when asked for by name.
        host.admin_delete_audit_archive(&dir_str, "audit-2026-09.zip")
            .await
            .unwrap();
        assert!(!dir.path().join("audit-2026-09.zip").exists());

        // And deleting it again says so rather than pretending.
        assert!(host
            .admin_delete_audit_archive(&dir_str, "audit-2026-09.zip")
            .await
            .is_err());
    }

    /// Entries written while an archive is being built keep their place in
    /// the live log: the archive is bounded by the id it started from.
    #[tokio::test]
    async fn entries_written_after_the_bound_survive_archiving() {
        let (host, _db) = make_host().await;
        let dir = tempfile::tempdir().unwrap();
        let dir_str = dir.path().to_string_lossy().to_string();

        host.db
            .audit_write("sysop", "ban", Some("early"), None)
            .await
            .unwrap();
        let through = host
            .db
            .audit_max_id_before("9999-12-31T23:59:59Z")
            .await
            .unwrap()
            .unwrap();

        // Stand in for a write that lands mid-archive.
        host.db
            .audit_write("sysop", "ban", Some("late"), None)
            .await
            .unwrap();

        let removed = host.db.audit_delete_through(through).await.unwrap();
        assert_eq!(removed, 1, "only the bounded entry should go");

        let left = host.admin_audit_log(50, 0, None).await.unwrap();
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].target.as_deref(), Some("late"));
        let _ = dir_str;
    }

    fn read_archive_text(dir: &std::path::Path, zip_name: &str, entry: &str) -> String {
        use std::io::Read as _;
        let file = std::fs::File::open(dir.join(zip_name)).unwrap();
        let mut zip = zip::ZipArchive::new(file).unwrap();
        let mut body = String::new();
        zip.by_name(entry)
            .unwrap()
            .read_to_string(&mut body)
            .unwrap();
        body
    }

    /// Reading past a blocked sender moves the read pointer over their
    /// messages without showing them, so unblocking can't bring them back in
    /// N. Unblocking now says how many there were and where to start. (#367)
    #[tokio::test]
    async fn unblocking_reports_what_the_block_hid() {
        let (host, _db) = make_host().await;

        let alice_sid = host.create_session("test").await.unwrap();
        let alice_name = Username::new("alice").unwrap();
        register_and_login(&host, alice_sid, &alice_name, "pass1234").await;

        let bob_sid = host.create_session("test").await.unwrap();
        let bob_name = Username::new("bob").unwrap();
        register_and_login(&host, bob_sid, &bob_name, "pass1234").await;

        // Park alice in the Lobby with nothing new, and block bob there.
        host.process_command(alice_sid, Command::GoNextUnread)
            .await
            .unwrap();
        host.process_command(
            alice_sid,
            Command::ChangeRoom {
                target: "Lobby".into(),
            },
        )
        .await
        .unwrap();
        host.process_command(
            alice_sid,
            Command::BlockUser {
                target: bob_name.clone(),
                force: Some(true),
            },
        )
        .await
        .unwrap();

        let lobby_id = RoomStore::get_by_name(&host.db, "Lobby")
            .await
            .unwrap()
            .unwrap()
            .id;
        let first = host
            .db
            .post_to_room(lobby_id, &bob_name, "hidden one", Timestamp::now())
            .await
            .unwrap();
        host.db
            .post_to_room(lobby_id, &bob_name, "hidden two", Timestamp::now())
            .await
            .unwrap();

        // N shows nothing (both are blocked) but carries the pointer past them.
        let read = host
            .process_command(alice_sid, Command::ReadNew)
            .await
            .unwrap();
        assert!(
            matches!(read, Response::Text(ref t) if t.contains("No new messages")),
            "both messages are blocked, so N should show nothing: {read:?}"
        );

        let resp = host
            .process_command(
                alice_sid,
                Command::BlockUser {
                    target: bob_name.clone(),
                    force: Some(false),
                },
            )
            .await
            .unwrap();
        let text = match resp {
            Response::Text(t) => t,
            other => panic!("unexpected response: {other:?}"),
        };
        assert!(
            text.contains("no longer blocked"),
            "should confirm the unblock, got: {text:?}"
        );
        assert!(
            text.contains("2 earlier messages"),
            "should report both hidden messages, got: {text:?}"
        );
        assert!(
            text.contains(&format!("F {}", first.as_i64())),
            "should point at the oldest hidden message ({}), got: {text:?}",
            first.as_i64()
        );
    }

    /// Nothing was hidden, so the unblock says only that.
    #[tokio::test]
    async fn unblocking_stays_quiet_when_nothing_was_hidden() {
        let (host, _db) = make_host().await;

        let alice_sid = host.create_session("test").await.unwrap();
        register_and_login(
            &host,
            alice_sid,
            &Username::new("alice").unwrap(),
            "pass1234",
        )
        .await;

        let bob_sid = host.create_session("test").await.unwrap();
        let bob_name = Username::new("bob").unwrap();
        register_and_login(&host, bob_sid, &bob_name, "pass1234").await;

        host.process_command(
            alice_sid,
            Command::BlockUser {
                target: bob_name.clone(),
                force: Some(true),
            },
        )
        .await
        .unwrap();

        // Bob says nothing at all while blocked.
        let resp = host
            .process_command(
                alice_sid,
                Command::BlockUser {
                    target: bob_name.clone(),
                    force: Some(false),
                },
            )
            .await
            .unwrap();
        assert_eq!(
            resp,
            Response::Text("'bob' is no longer blocked.".into()),
            "with nothing hidden the unblock should say nothing more"
        );
    }

    /// A message sent before the block went up isn't something the block hid,
    /// so it mustn't be counted — that's why the block records where it
    /// started rather than just counting everything behind the pointer.
    #[tokio::test]
    async fn unblocking_ignores_messages_from_before_the_block() {
        let (host, _db) = make_host().await;

        let alice_sid = host.create_session("test").await.unwrap();
        let alice_name = Username::new("alice").unwrap();
        register_and_login(&host, alice_sid, &alice_name, "pass1234").await;

        let bob_sid = host.create_session("test").await.unwrap();
        let bob_name = Username::new("bob").unwrap();
        register_and_login(&host, bob_sid, &bob_name, "pass1234").await;

        host.process_command(alice_sid, Command::GoNextUnread)
            .await
            .unwrap();
        host.process_command(
            alice_sid,
            Command::ChangeRoom {
                target: "Lobby".into(),
            },
        )
        .await
        .unwrap();

        let lobby_id = RoomStore::get_by_name(&host.db, "Lobby")
            .await
            .unwrap()
            .unwrap()
            .id;

        // Bob posts and alice reads it normally, before any block exists.
        host.db
            .post_to_room(lobby_id, &bob_name, "seen normally", Timestamp::now())
            .await
            .unwrap();
        let read = host
            .process_command(alice_sid, Command::ReadNew)
            .await
            .unwrap();
        let read_text = match read {
            Response::MultiText(parts) => parts.join("\n"),
            Response::Text(t) => t,
            other => panic!("unexpected response: {other:?}"),
        };
        assert!(
            read_text.contains("seen normally"),
            "alice should read bob's message before blocking him: {read_text:?}"
        );

        host.process_command(
            alice_sid,
            Command::BlockUser {
                target: bob_name.clone(),
                force: Some(true),
            },
        )
        .await
        .unwrap();

        let resp = host
            .process_command(
                alice_sid,
                Command::BlockUser {
                    target: bob_name.clone(),
                    force: Some(false),
                },
            )
            .await
            .unwrap();
        assert_eq!(
            resp,
            Response::Text("'bob' is no longer blocked.".into()),
            "a message read before the block isn't something the block hid"
        );
    }

    /// Neither the current room nor any other room has unread: G reports
    /// there's nothing, same as before this fix.
    #[tokio::test]
    async fn go_next_unread_reports_none_when_fully_caught_up() {
        let (host, _db) = make_host().await;

        let sysop_sid = host.create_session("test").await.unwrap();
        let sysop_name = Username::new("sysop").unwrap();
        register_and_login(&host, sysop_sid, &sysop_name, "pass1234").await;

        let resp = host
            .process_command(sysop_sid, Command::GoNextUnread)
            .await
            .unwrap();
        let text = match resp {
            Response::MultiText(parts) => parts.join("\n"),
            Response::Text(t) => t,
            Response::Prompt { text, .. } => text,
            other => panic!("unexpected response: {other:?}"),
        };
        assert_eq!(text, "No unread messages in any room.");
    }

    /// Reported: G ("next unread room") says "No unread messages in any room"
    /// for a Sysop account even though N finds new messages once the user
    /// manually switches to the room. Reproduces with a Sysop who is the
    /// first registrant (auto-promoted), a custom (non-system) room, and
    /// another user's message in it — as close to the report as a unit test
    /// can get without a real mesh session.
    #[tokio::test]
    async fn go_next_unread_finds_a_custom_room_for_a_sysop() {
        let (host, _db) = make_host().await;

        let custom_id = RoomStore::create(
            &host.db,
            "Custom Room",
            None,
            false,
            PermissionLevel::User,
            Timestamp::now(),
        )
        .await
        .unwrap();

        // First registrant — auto-promoted to Sysop, same as any real deployment.
        let sysop_sid = host.create_session("test").await.unwrap();
        let sysop_name = Username::new("sysop").unwrap();
        register_and_login(&host, sysop_sid, &sysop_name, "pass1234").await;

        // A second, validated user registers (this drops a "new user registered"
        // notice into the sysop's Mail) and posts to the custom room.
        let bob_sid = host.create_session("test").await.unwrap();
        let bob_name = Username::new("bob").unwrap();
        register_and_login(&host, bob_sid, &bob_name, "pass1234").await;
        let bob_id = UserStore::get_by_username(&host.db, &bob_name)
            .await
            .unwrap()
            .unwrap()
            .id;
        UserStore::update(
            &host.db,
            bob_id,
            None,
            None,
            Some(PermissionLevel::User),
            None,
        )
        .await
        .unwrap();

        // Drain the registration notice out of Mail before the room under test
        // gets its message, so this doesn't depend on which of the two rooms
        // the room list happens to yield first.
        host.process_command(sysop_sid, Command::GoNextUnread)
            .await
            .unwrap();

        host.db
            .post_to_room(custom_id, &bob_name, "hi from bob", Timestamp::now())
            .await
            .unwrap();

        let resp = host
            .process_command(sysop_sid, Command::GoNextUnread)
            .await
            .unwrap();
        let text = match resp {
            Response::MultiText(parts) => parts.join("\n"),
            Response::Text(t) => t,
            Response::Prompt { text, .. } => text,
            other => panic!("unexpected response: {other:?}"),
        };
        assert!(
            text.contains("hi from bob"),
            "G should land on the custom room and show bob's message, got: {text:?}"
        );
    }

    /// Same setup, but the reader is a plain User (not the first registrant /
    /// Sysop), to check whether the permission level actually matters.
    #[tokio::test]
    async fn go_next_unread_finds_a_custom_room_for_a_regular_user() {
        let (host, _db) = make_host().await;

        let custom_id = RoomStore::create(
            &host.db,
            "Custom Room",
            None,
            false,
            PermissionLevel::User,
            Timestamp::now(),
        )
        .await
        .unwrap();

        // First registrant is auto-promoted to Sysop; make and validate a
        // second, ordinary User to do the reading.
        let sysop_sid = host.create_session("test").await.unwrap();
        register_and_login(
            &host,
            sysop_sid,
            &Username::new("sysop").unwrap(),
            "pass1234",
        )
        .await;

        let reader_sid = host.create_session("test").await.unwrap();
        let reader_name = Username::new("carol").unwrap();
        register_and_login(&host, reader_sid, &reader_name, "pass1234").await;
        let reader_id = UserStore::get_by_username(&host.db, &reader_name)
            .await
            .unwrap()
            .unwrap()
            .id;
        UserStore::update(
            &host.db,
            reader_id,
            None,
            None,
            Some(PermissionLevel::User),
            None,
        )
        .await
        .unwrap();

        let bob_sid = host.create_session("test").await.unwrap();
        let bob_name = Username::new("bob").unwrap();
        register_and_login(&host, bob_sid, &bob_name, "pass1234").await;
        let bob_id = UserStore::get_by_username(&host.db, &bob_name)
            .await
            .unwrap()
            .unwrap()
            .id;
        UserStore::update(
            &host.db,
            bob_id,
            None,
            None,
            Some(PermissionLevel::User),
            None,
        )
        .await
        .unwrap();
        host.db
            .post_to_room(custom_id, &bob_name, "hi from bob", Timestamp::now())
            .await
            .unwrap();

        let resp = host
            .process_command(reader_sid, Command::GoNextUnread)
            .await
            .unwrap();
        let text = match resp {
            Response::MultiText(parts) => parts.join("\n"),
            Response::Text(t) => t,
            Response::Prompt { text, .. } => text,
            other => panic!("unexpected response: {other:?}"),
        };
        assert!(
            text.contains("hi from bob"),
            "G should land on the custom room and show bob's message, got: {text:?}"
        );
    }

    // ── Issue #193: K pages a long room list instead of overflowing a frame ──

    /// A room list too long to fit one mesh frame must be paged, not
    /// silently truncated by the transport partway through a room's line —
    /// K on its own shows the first page with a "more" trailer; K again
    /// continues to the next page; every room appears exactly once across
    /// the full sequence of pages; and a room number from an earlier page
    /// is still selectable while a later page is on screen (room_ids holds
    /// every accessible id all along, independent of which page is shown).
    #[tokio::test]
    async fn list_rooms_pages_a_long_list_and_covers_every_room_once() {
        let (host, _db) = make_host().await;

        // Enough short, fixed-width custom rooms to force at least two
        // pages under the ~70-byte-per-page line budget (each line here is
        // a handful of bytes, so this comfortably forces a 3rd+ page too).
        let mut created_ids = Vec::new();
        for i in 0..15u8 {
            let id = RoomStore::create(
                &host.db,
                &format!("R{i:02}"),
                None,
                false,
                PermissionLevel::User,
                Timestamp::now(),
            )
            .await
            .unwrap();
            created_ids.push(id);
        }

        let sid = host.create_session("test").await.unwrap();
        let uname = Username::new("alice").unwrap();
        register_and_login(&host, sid, &uname, "pass1234").await;

        let mut seen_names: std::collections::HashSet<String> = std::collections::HashSet::new();
        let mut pages = 0;
        let mut first_page_ids: Vec<i64> = Vec::new();

        // First K.
        let resp = host.process_command(sid, Command::ListRooms).await.unwrap();
        let mut text = match resp {
            Response::Prompt { text, .. } => text,
            other => panic!("expected Prompt, got {other:?}"),
        };

        loop {
            pages += 1;
            for line in text.lines() {
                if let Some((num, rest)) = line.split_once(". ") {
                    if let Ok(id) = num.parse::<i64>() {
                        if pages == 1 {
                            first_page_ids.push(id);
                        }
                        if created_ids.iter().any(|r| r.as_i64() == id) {
                            // rest is "<marker> RNN[...]"; the room name has
                            // no spaces, so its own trailing token is safe
                            // to key on even with unread/[here] suffixes.
                            let name = rest.split_whitespace().next().unwrap();
                            seen_names.insert(name.to_owned());
                        }
                    }
                }
            }

            if !text.contains("more") {
                break;
            }
            assert!(
                pages < 15,
                "pagination did not terminate after {pages} pages — got: {text:?}"
            );

            let resp = host
                .process_command(sid, Command::WorkflowReply { reply: "K".into() })
                .await
                .unwrap();
            text = match resp {
                Response::Prompt { text, .. } => text,
                other => panic!("expected Prompt on continued page, got {other:?}"),
            };
        }

        assert!(
            pages >= 2,
            "expected the 15 extra rooms to force at least 2 pages, got {pages}"
        );
        assert_eq!(
            seen_names.len(),
            15,
            "every created room must appear exactly once across all pages, saw: {seen_names:?}"
        );
        assert!(
            !first_page_ids.is_empty(),
            "the first page must show at least one room (built-in or custom)"
        );

        // A room id from the FIRST page must still be selectable even though
        // the workflow has since advanced through further pages — proving
        // `room_ids` tracks every accessible id, not just the current page.
        let first_id = first_page_ids[0];
        let resp = host
            .process_command(
                sid,
                Command::WorkflowReply {
                    reply: first_id.to_string(),
                },
            )
            .await
            .unwrap();
        assert!(
            matches!(resp, Response::Text(_)),
            "a first-page room id must still be selectable from a later page, got: {resp:?}"
        );
        {
            let sessions = host.sessions.read().await;
            assert_eq!(sessions[&sid].current_room.as_i64(), first_id);
        }
    }

    // ── Bug-20: "C <name>" navigation during K room-list workflow ─────────────

    /// When the user sends "C Lobby" while in Workflow::Rooms, the BBS should
    /// cancel the workflow and navigate to the named room — not treat "C Lobby"
    /// as a literal room name.
    #[tokio::test]
    async fn rooms_workflow_c_name_navigates_directly() {
        let (host, _db) = make_host().await;
        let sid = host.create_session("test").await.unwrap();
        let uname = Username::new("alice").unwrap();
        register_and_login(&host, sid, &uname, "pass1234").await;

        // Enter room-selection workflow.
        let resp = host.process_command(sid, Command::ListRooms).await.unwrap();
        assert!(
            matches!(resp, Response::Prompt { .. }),
            "K should enter Workflow::Rooms and return Prompt"
        );

        // Verify we are in the Workflow::Rooms state.
        {
            let sessions = host.sessions.read().await;
            assert!(
                matches!(sessions[&sid].workflow, Workflow::Rooms { .. }),
                "workflow should be Workflow::Rooms after K"
            );
        }

        // Send "C Lobby" — should cancel the workflow and navigate to Lobby.
        let resp = host
            .process_command(
                sid,
                Command::WorkflowReply {
                    reply: "C Lobby".into(),
                },
            )
            .await
            .unwrap();

        // Response should not be an error about "Room 'C Lobby' not found".
        if let Response::Error(e) = &resp {
            panic!("Expected successful navigation with 'C Lobby', got error: {e:?}");
        }

        // Workflow should be cleared.
        {
            let sessions = host.sessions.read().await;
            assert!(
                matches!(sessions[&sid].workflow, Workflow::None),
                "workflow should be cleared after 'C Lobby'"
            );
        }

        // The session should now be in the Lobby room.
        {
            let sessions = host.sessions.read().await;
            assert_eq!(
                sessions[&sid].current_room, LOBBY_ROOM_ID,
                "user should be in the Lobby room after 'C Lobby'"
            );
        }
    }

    /// When the user sends bare "C" (no room name) while in Workflow::Rooms, it
    /// should cancel the workflow with a keyword-cancelled message (not error).
    /// Bare "C" (no room name) during room selection now runs the ChangeRoom
    /// command, which returns its usage hint — the selection is auto-cancelled
    /// either way. (#108)
    #[tokio::test]
    async fn rooms_workflow_bare_c_shows_usage() {
        let (host, _db) = make_host().await;
        let sid = host.create_session("test").await.unwrap();
        let uname = Username::new("alice").unwrap();
        register_and_login(&host, sid, &uname, "pass1234").await;

        // Enter room-selection workflow.
        let resp = host.process_command(sid, Command::ListRooms).await.unwrap();
        assert!(
            matches!(resp, Response::Prompt { .. }),
            "K should enter Workflow::Rooms and return Prompt"
        );

        // Send bare "C" — parses to ChangeRoom with no target.
        let resp = host
            .process_command(sid, Command::WorkflowReply { reply: "C".into() })
            .await
            .unwrap();

        let text = match resp {
            Response::Text(t) => t,
            Response::Error(e) => e,
            other => panic!("expected Text or Error for bare 'C', got {other:?}"),
        };
        assert!(
            text.to_lowercase().contains("usage"),
            "bare 'C' should show the ChangeRoom usage hint, got: {text:?}"
        );

        // Workflow should be cleared.
        {
            let sessions = host.sessions.read().await;
            assert!(
                matches!(sessions[&sid].workflow, Workflow::None),
                "workflow should be Workflow::None after bare 'C'"
            );
        }
    }

    // ── Bug-21: multi-step E command requires dot confirmation ────────────────

    /// `E` (no inline body) → body sent → BBS responds with preview + "Type . to send".
    /// Sending `.` after → "Message posted."
    #[tokio::test]
    async fn e_command_multistep_requires_dot_confirmation() {
        let (host, _db) = make_host().await;
        let sid = host.create_session("test").await.unwrap();
        let uname = Username::new("alice").unwrap();
        register_and_login(&host, sid, &uname, "pass1234").await;

        // Step 1: `E` with no body → should prompt for message body.
        let resp = host
            .process_command(sid, Command::EnterMessage { body: None })
            .await
            .unwrap();
        assert!(
            matches!(resp, Response::Prompt { .. }),
            "E with no body should return a Prompt for the message body, got: {resp:?}"
        );

        // Step 2: supply the message body → should transition to AwaitingConfirmation
        // and show a preview with "Type . to send" (not post immediately).
        let resp = host
            .process_command(
                sid,
                Command::WorkflowReply {
                    reply: "Hello BBS world".to_owned(),
                },
            )
            .await
            .unwrap();
        let Response::Prompt { text, .. } = resp else {
            panic!("after body input, expected Prompt with confirmation, got: {resp:?}");
        };
        assert!(
            text.contains("Type . to send"),
            "confirmation prompt should contain 'Type . to send', got: {text:?}"
        );
        assert!(
            text.contains("Hello BBS world"),
            "confirmation prompt should contain the message body, got: {text:?}"
        );

        // Step 3: send `.` → message should be posted.
        let resp = host
            .process_command(
                sid,
                Command::WorkflowReply {
                    reply: ".".to_owned(),
                },
            )
            .await
            .unwrap();
        let Response::Text(text) = resp else {
            panic!("after dot, expected Text 'Message posted.', got: {resp:?}");
        };
        assert!(
            text.contains("Message posted"),
            "expected 'Message posted.' after dot confirmation, got: {text:?}"
        );
    }

    /// `E` multi-step: sending non-dot reply at confirmation re-shows the preview.
    #[tokio::test]
    async fn e_command_multistep_non_dot_reshows_preview() {
        let (host, _db) = make_host().await;
        let sid = host.create_session("test").await.unwrap();
        let uname = Username::new("bob").unwrap();
        register_and_login(&host, sid, &uname, "pass5678").await;

        // Initiate compose.
        host.process_command(sid, Command::EnterMessage { body: None })
            .await
            .unwrap();

        // Provide body.
        host.process_command(
            sid,
            Command::WorkflowReply {
                reply: "Test message".to_owned(),
            },
        )
        .await
        .unwrap();

        // Send something other than "." — should re-show the preview.
        let resp = host
            .process_command(
                sid,
                Command::WorkflowReply {
                    reply: "oops wrong".to_owned(),
                },
            )
            .await
            .unwrap();
        assert!(
            matches!(resp, Response::Prompt { .. }),
            "non-dot reply at confirmation should re-show Prompt, got: {resp:?}"
        );

        // Now send "." to actually post.
        let resp = host
            .process_command(
                sid,
                Command::WorkflowReply {
                    reply: ".".to_owned(),
                },
            )
            .await
            .unwrap();
        assert!(
            matches!(resp, Response::Text(_)),
            "dot after re-shown preview should post the message, got: {resp:?}"
        );
    }

    // ── Cancelling a drafted message (#312) ───────────────────────────────────

    async fn reply(host: &BbsHost, sid: SessionId, text: &str) -> Response {
        host.process_command(
            sid,
            Command::WorkflowReply {
                reply: text.to_owned(),
            },
        )
        .await
        .unwrap()
    }

    async fn room_message_count(host: &BbsHost, room: i64) -> usize {
        crate::db::MessageStore::list_in_room(&host.db, RoomId::new(room), None, 100)
            .await
            .unwrap()
            .messages
            .len()
    }

    /// The prompt tells the user how to abandon the draft as well as how to send it.
    #[tokio::test]
    async fn the_draft_prompt_offers_cancel() {
        let (host, _db) = make_host().await;
        let sid = host.create_session("test").await.unwrap();
        let uname = Username::new("alice").unwrap();
        register_and_login(&host, sid, &uname, "pass1234").await;

        let resp = host
            .process_command(
                sid,
                Command::EnterMessage {
                    body: Some("hello there".into()),
                },
            )
            .await
            .unwrap();
        let Response::Prompt { text, .. } = resp else {
            panic!("expected the draft prompt, got {resp:?}");
        };
        assert!(
            text.contains("Type . to send, C to cancel"),
            "prompt should offer both, got {text:?}"
        );
    }

    /// `C` (either case, with stray spaces) at the send prompt discards a room
    /// post: nothing is posted, and the user is free to start another message.
    #[tokio::test]
    async fn c_cancels_a_drafted_room_post() {
        for cancel in ["C", "c", " c "] {
            let (host, _db) = make_host().await;
            let sid = host.create_session("test").await.unwrap();
            let uname = Username::new("alice").unwrap();
            register_and_login(&host, sid, &uname, "pass1234").await;

            host.process_command(
                sid,
                Command::EnterMessage {
                    body: Some("never sent".into()),
                },
            )
            .await
            .unwrap();
            let resp = reply(&host, sid, cancel).await;
            assert!(
                matches!(&resp, Response::Text(t) if t.contains("Nothing was sent")),
                "{cancel:?} should cancel, got {resp:?}"
            );
            assert_eq!(room_message_count(&host, 1).await, 0, "{cancel:?}");

            // Back at the command prompt: a new message can be started, and it
            // does not resurrect the cancelled draft.
            host.process_command(
                sid,
                Command::EnterMessage {
                    body: Some("second".into()),
                },
            )
            .await
            .unwrap();
            let resp = reply(&host, sid, ".").await;
            assert!(matches!(&resp, Response::Text(t) if t.contains("Message posted")));
            let page = crate::db::MessageStore::list_in_room(&host.db, RoomId::new(1), None, 10)
                .await
                .unwrap();
            assert_eq!(page.messages.len(), 1);
            assert_eq!(page.messages[0].content, "second");
        }
    }

    /// The same for mail, whether the draft was made step by step or inline.
    #[tokio::test]
    async fn c_cancels_a_drafted_mail() {
        let (host, _db) = make_host().await;
        let s1 = host.create_session("test").await.unwrap();
        register_and_login(&host, s1, &Username::new("alice").unwrap(), "pass1234").await;
        let s2 = host.create_session("test").await.unwrap();
        let carol = Username::new("carol").unwrap();
        register_and_login(&host, s2, &carol, "pass5678").await;

        host.process_command(s1, Command::GoMail).await.unwrap();
        // Inline: "E carol hi".
        host.process_command(
            s1,
            Command::EnterMessage {
                body: Some("carol hi".into()),
            },
        )
        .await
        .unwrap();
        let resp = reply(&host, s1, "C").await;
        assert!(
            matches!(&resp, Response::Text(t) if t.contains("Nothing was sent")),
            "{resp:?}"
        );

        // Step by step: E, recipient, body, then C.
        host.process_command(s1, Command::EnterMessage { body: None })
            .await
            .unwrap();
        reply(&host, s1, "carol").await;
        let resp = reply(&host, s1, "second try").await;
        assert!(
            matches!(&resp, Response::Prompt { text, .. } if text.contains("C to cancel")),
            "{resp:?}"
        );
        let resp = reply(&host, s1, "c").await;
        assert!(
            matches!(&resp, Response::Text(t) if t.contains("Nothing was sent")),
            "{resp:?}"
        );

        let page = MessageStore::list_direct(&host.db, &carol, None, 10)
            .await
            .unwrap();
        assert!(page.messages.is_empty(), "no mail may have been sent");
    }

    /// `C` cancels only at the send prompt. Earlier, it is just the text being
    /// entered (a message can legitimately be "C"), and any other reply at the
    /// send prompt still re-shows the draft rather than cancelling.
    #[tokio::test]
    async fn c_is_only_special_at_the_send_prompt() {
        let (host, _db) = make_host().await;
        let sid = host.create_session("test").await.unwrap();
        register_and_login(&host, sid, &Username::new("alice").unwrap(), "pass1234").await;

        host.process_command(sid, Command::EnterMessage { body: None })
            .await
            .unwrap();
        // At the body prompt "C" is the message body.
        let resp = reply(&host, sid, "C").await;
        assert!(
            matches!(&resp, Response::Prompt { text, .. } if text.starts_with("C\n")),
            "a body of C should be staged, got {resp:?}"
        );
        // Words that merely start with c are not a cancel.
        for other in ["cancel it", "cc", "yes"] {
            let resp = reply(&host, sid, other).await;
            assert!(
                matches!(&resp, Response::Prompt { text, .. } if text.contains("C to cancel")),
                "{other:?} should re-show the draft, got {resp:?}"
            );
        }
        let resp = reply(&host, sid, ".").await;
        assert!(
            matches!(&resp, Response::Text(t) if t.contains("Message posted")),
            "{resp:?}"
        );
        assert_eq!(room_message_count(&host, 1).await, 1);
    }

    /// On a lossy link the reply to `C` (or to `.`) can be lost and the user
    /// re-sends it: they must hear the same outcome again, not "Usage: C ..." or
    /// "Unknown command.". A `C` sent after the post already went through is
    /// answered with the true outcome, not silently treated as a room change.
    #[tokio::test]
    async fn a_retried_c_or_dot_repeats_the_outcome() {
        let (host, _db) = make_host().await;
        let sid = host.create_session("meshcore").await.unwrap();
        register_and_login(&host, sid, &Username::new("alice").unwrap(), "pass1234").await;
        let text = |r: Response| match r {
            Response::Text(t) => t,
            other => panic!("expected Text, got {other:?}"),
        };
        let cmd = |raw: &str| Command::parse(raw, false);

        // Cancelled, then `C` and `.` re-sent.
        host.process_command(
            sid,
            Command::EnterMessage {
                body: Some("draft".into()),
            },
        )
        .await
        .unwrap();
        assert!(text(reply(&host, sid, "C").await).contains("Nothing was sent"));
        for again in ["C", "."] {
            let r = host.process_command(sid, cmd(again)).await.unwrap();
            assert!(text(r).contains("Nothing was sent"), "{again:?}");
        }
        assert_eq!(room_message_count(&host, 1).await, 0);

        // Posted, then a stray `C` (the user thought the post had not happened).
        host.process_command(
            sid,
            Command::EnterMessage {
                body: Some("real".into()),
            },
        )
        .await
        .unwrap();
        assert!(text(reply(&host, sid, ".").await).contains("Message posted"));
        let r = host.process_command(sid, cmd("C")).await.unwrap();
        assert!(text(r).contains("Message posted"), "C after a post");
        assert_eq!(
            room_message_count(&host, 1).await,
            1,
            "nothing was re-posted"
        );

        // Once the user does something else the slot is gone and `C` is the
        // room command again.
        host.process_command(sid, Command::Whoami).await.unwrap();
        let r = host.process_command(sid, cmd("C")).await.unwrap();
        assert!(text(r).starts_with("Usage: C"));
    }

    /// Off a radio there is no lost reply to repeat: a bare `C` after a post is
    /// the room command asking for its argument, not a replay of the post.
    #[tokio::test]
    async fn a_bare_c_after_a_post_is_the_room_command_off_radio() {
        let (host, _db) = make_host().await;
        let sid = host.create_session("cli").await.unwrap();
        register_and_login(&host, sid, &Username::new("alice").unwrap(), "pass1234").await;
        host.process_command(
            sid,
            Command::EnterMessage {
                body: Some("real".into()),
            },
        )
        .await
        .unwrap();
        assert!(
            matches!(&reply(&host, sid, ".").await, Response::Text(t) if t.contains("Message posted"))
        );
        let r = host
            .process_command(sid, Command::parse("C", false))
            .await
            .unwrap();
        assert!(
            matches!(&r, Response::Text(t) if t.starts_with("Usage: C")),
            "{r:?}"
        );
        // That `C` was a command of its own, so the post's slot is gone and a
        // later `.` is not a replay of "Message posted.".
        let r = host
            .process_command(sid, Command::parse(".", false))
            .await
            .unwrap();
        assert!(
            !matches!(&r, Response::Text(t) if t.contains("Message posted")),
            "{r:?}"
        );
    }

    /// `C` typed while a draft is pending reaches the workflow on every transport
    /// (it is a reply, not a room command) and is a room command otherwise.
    #[test]
    fn bare_c_is_a_reply_only_while_awaiting_one() {
        assert!(matches!(
            Command::parse("C", true),
            Command::WorkflowReply { .. }
        ));
        assert!(matches!(
            Command::parse("C", false),
            Command::ChangeRoom { .. }
        ));
    }

    #[test]
    fn a_draft_preview_is_clipped_for_radio_but_never_loses_its_instructions() {
        const SUFFIX: &str = "\nType . to send, C to cancel";
        let short = draft_preview(None, "hello", true);
        assert_eq!(short, format!("hello{SUFFIX}"));

        let bob = Username::new("bob").unwrap();
        for body in ["x".repeat(400), "é".repeat(300), "日本語".repeat(80)] {
            for rcpt in [None, Some(&bob)] {
                let radio = draft_preview(rcpt, &body, true);
                assert!(
                    radio.len() <= RADIO_DRAFT_PREVIEW_MAX_BYTES,
                    "{}",
                    radio.len()
                );
                assert!(radio.ends_with(SUFFIX), "{radio:?}");
                assert!(radio.contains('…'), "clipped drafts say so");
                // Off radio nothing is clipped.
                let full = draft_preview(rcpt, &body, false);
                assert!(full.contains(body.as_str()) && !full.contains('…'));
            }
        }
        // A draft that just fits is left alone.
        let fits = "y".repeat(RADIO_DRAFT_PREVIEW_MAX_BYTES - SUFFIX.len());
        assert_eq!(draft_preview(None, &fits, true), format!("{fits}{SUFFIX}"));
        // Too small for the ellipsis: empty, never over the limit.
        for max in 0.."…".len() {
            assert_eq!(clip_to_bytes("abcdef", max), "", "{max}");
        }
        assert_eq!(clip_to_bytes("abcdef", "…".len()), "…");
    }

    /// End to end on a radio session: a long draft still shows how to send or cancel.
    #[tokio::test]
    async fn a_long_draft_on_a_radio_session_keeps_the_send_and_cancel_hint() {
        let (host, _db) = make_host().await;
        let sid = host.create_session("meshcore").await.unwrap();
        register_and_login(&host, sid, &Username::new("alice").unwrap(), "pass1234").await;
        let resp = host
            .process_command(
                sid,
                Command::EnterMessage {
                    body: Some("word ".repeat(60)),
                },
            )
            .await
            .unwrap();
        let Response::Prompt { text, .. } = resp else {
            panic!("expected the draft prompt, got {resp:?}");
        };
        assert!(
            text.len() <= RADIO_DRAFT_PREVIEW_MAX_BYTES,
            "{}",
            text.len()
        );
        assert!(text.ends_with("Type . to send, C to cancel"), "{text:?}");
    }

    /// Issue #107: after a post the workflow ends, but a re-sent bare `.`
    /// (the "Message posted." ack lost on a lossy link) must re-emit the
    /// confirmation idempotently — not "Unknown command" — and must not
    /// create a duplicate post. Once the user runs any other command, a stray
    /// `.` is no longer treated as a retry.
    #[tokio::test]
    async fn repost_dot_after_post_is_idempotent() {
        let (host, _db) = make_host().await;
        let sid = host.create_session("test").await.unwrap();
        let uname = Username::new("carol").unwrap();
        register_and_login(&host, sid, &uname, "pass5678").await;

        let room = {
            let s = host.sessions.read().await;
            s.get(&sid).unwrap().current_room
        };

        // Compose and confirm a post.
        host.process_command(
            sid,
            Command::EnterMessage {
                body: Some("idempotency test".to_owned()),
            },
        )
        .await
        .unwrap();
        let resp = host
            .process_command(sid, Command::WorkflowReply { reply: ".".into() })
            .await
            .unwrap();
        assert!(
            matches!(&resp, Response::Text(t) if t.contains("Message posted")),
            "first `.` should post, got: {resp:?}"
        );
        let count_after_post = MessageStore::count_in_room(&host.db, room).await.unwrap();

        // Re-send a bare `.` as a top-level command (workflow already ended).
        let resp = host
            .process_command(sid, Command::Unknown { raw: ".".into() })
            .await
            .unwrap();
        assert!(
            matches!(&resp, Response::Text(t) if t.contains("Message posted")),
            "re-sent bare `.` should re-confirm idempotently, got: {resp:?}"
        );
        let count_after_retry = MessageStore::count_in_room(&host.db, room).await.unwrap();
        assert_eq!(
            count_after_post, count_after_retry,
            "re-sent `.` must not duplicate the post"
        );

        // After any other command, a stray `.` is no longer a retry.
        host.process_command(sid, Command::Whoami).await.unwrap();
        let resp = host
            .process_command(sid, Command::Unknown { raw: ".".into() })
            .await
            .unwrap();
        assert!(
            matches!(&resp, Response::Text(t) if t.contains("Unknown command")),
            "after another command, bare `.` should be Unknown, got: {resp:?}"
        );
    }

    /// Issue #120: the PROFILE prompt must not tell mesh users to "Enter to
    /// cancel" (an empty message can't be sent over a radio). It advertises
    /// CANCEL instead, which aborts the workflow on every transport.
    #[tokio::test]
    async fn profile_prompt_is_mesh_friendly_and_cancel_aborts() {
        let (host, _db) = make_host().await;
        let sid = host.create_session("test").await.unwrap();
        register_and_login(&host, sid, &Username::new("alice").unwrap(), "pass1234").await;

        let resp = host
            .process_command(sid, Command::EditProfile)
            .await
            .unwrap();
        let prompt = match resp {
            Response::Prompt { text, .. } => text,
            other => panic!("PROFILE should prompt, got {other:?}"),
        };
        assert!(
            !prompt.to_lowercase().contains("enter to cancel"),
            "prompt must not instruct 'Enter to cancel', got: {prompt}"
        );
        assert!(
            prompt.contains("CANCEL"),
            "prompt should advertise CANCEL, got: {prompt}"
        );

        // CANCEL aborts and clears the workflow.
        let resp = host.process_command(sid, Command::Cancel).await.unwrap();
        assert!(
            matches!(&resp, Response::Text(t) if t.to_lowercase().contains("cancel")),
            "CANCEL should abort, got: {resp:?}"
        );
        let sessions = host.sessions.read().await;
        assert!(matches!(sessions[&sid].workflow, Workflow::None));
    }

    /// Issue #121: sending mail confirms with a mail-specific message
    /// ("Mail sent to <user>.") rather than the room-post "Message posted.",
    /// and a re-sent bare `.` re-emits that same confirmation (idempotent).
    #[tokio::test]
    async fn mail_send_confirmation_is_mail_specific() {
        let (host, _db) = make_host().await;
        let alice = host.create_session("test").await.unwrap();
        register_and_login(&host, alice, &Username::new("alice").unwrap(), "pass1234").await;
        // Recipient must exist.
        let bob_sid = host.create_session("test").await.unwrap();
        do_register(&host, bob_sid, "bob", "pass5678").await;

        // alice goes to Mail and sends an inline DM to bob.
        host.process_command(alice, Command::GoMail).await.unwrap();
        host.process_command(
            alice,
            Command::EnterMessage {
                body: Some("bob hi there".to_owned()),
            },
        )
        .await
        .unwrap();
        let resp = host
            .process_command(alice, Command::WorkflowReply { reply: ".".into() })
            .await
            .unwrap();
        assert!(
            matches!(&resp, Response::Text(t) if t == "Mail sent to bob."),
            "mail send should confirm 'Mail sent to bob.', got: {resp:?}"
        );

        // Re-sent bare `.` re-emits the same mail confirmation, not "Message posted."
        let resp = host
            .process_command(alice, Command::Unknown { raw: ".".into() })
            .await
            .unwrap();
        assert!(
            matches!(&resp, Response::Text(t) if t == "Mail sent to bob."),
            "re-sent `.` should re-emit the mail confirmation, got: {resp:?}"
        );
    }

    /// Issue #121 (coverage): the mail-specific confirmation also holds on the
    /// multi-step compose route (bare `E` → recipient → body → `.`), not just
    /// the inline `E <user> <text>` form.
    #[tokio::test]
    async fn mail_send_confirmation_multistep_is_mail_specific() {
        let (host, _db) = make_host().await;
        let alice = host.create_session("test").await.unwrap();
        register_and_login(&host, alice, &Username::new("alice").unwrap(), "pass1234").await;
        let bob_sid = host.create_session("test").await.unwrap();
        do_register(&host, bob_sid, "bob", "pass5678").await;

        // Mail, then the bare-E multi-step flow: recipient, body, confirm.
        host.process_command(alice, Command::GoMail).await.unwrap();
        host.process_command(alice, Command::EnterMessage { body: None })
            .await
            .unwrap();
        host.process_command(
            alice,
            Command::WorkflowReply {
                reply: "bob".into(),
            },
        )
        .await
        .unwrap();
        host.process_command(
            alice,
            Command::WorkflowReply {
                reply: "hi from the prompt flow".into(),
            },
        )
        .await
        .unwrap();
        let resp = host
            .process_command(alice, Command::WorkflowReply { reply: ".".into() })
            .await
            .unwrap();
        assert!(
            matches!(&resp, Response::Text(t) if t == "Mail sent to bob."),
            "multi-step mail send should confirm 'Mail sent to bob.', got: {resp:?}"
        );
    }

    // ── Issue #195: restore-upload staging (validate without touching live DB) ─

    /// A genuine backup of this BBS's own schema (produced the same way
    /// `admin_trigger_backup` does, via VACUUM INTO) must validate and land
    /// at `<data_dir>/pending_restore.staged.db` — the inert staged name,
    /// not the name that actually triggers a swap on next boot — without
    /// touching the live database at all.
    #[tokio::test]
    async fn stage_restore_accepts_a_genuine_backup_and_leaves_live_db_untouched() {
        let (host, live_db_file) = make_host().await;

        // Confirm the live DB has real content before staging anything, so
        // "untouched" below is a meaningful assertion, not a vacuous one.
        RoomStore::create(
            &host.db,
            "Untouched Room",
            None,
            false,
            PermissionLevel::User,
            Timestamp::now(),
        )
        .await
        .unwrap();
        let live_before = tokio::fs::read(live_db_file.path()).await.unwrap();

        let data_dir = tempfile::tempdir().unwrap();
        let backup_path = data_dir.path().join("source_backup.db");
        host.db
            .admin_backup(&backup_path.to_string_lossy())
            .await
            .expect("admin_backup should produce a valid backup file");

        host.admin_stage_restore(
            &backup_path.to_string_lossy(),
            &data_dir.path().to_string_lossy(),
        )
        .await
        .expect("a genuine backup of this schema must validate and stage");

        let staged = data_dir.path().join("pending_restore.staged.db");
        assert!(
            staged.exists(),
            "a valid upload must be staged at pending_restore.staged.db"
        );
        assert!(
            !data_dir.path().join("pending_restore.db").exists(),
            "staging alone must never create the confirmed name that \
             actually triggers a swap on next boot — only \
             admin_apply_staged_restore may do that"
        );

        let live_after = tokio::fs::read(live_db_file.path()).await.unwrap();
        assert_eq!(
            live_before, live_after,
            "staging a restore must never modify the live database file"
        );
    }

    /// `admin_backup`'s own zip-bundling caller never offers a raw `.db`
    /// for download, only a `.zip` — so restore must accept that same zip
    /// end to end, not just in the unit-level zip-extraction tests.
    #[tokio::test]
    async fn stage_restore_accepts_a_zip_wrapped_genuine_backup() {
        let (host, _live_db_file) = make_host().await;

        let data_dir = tempfile::tempdir().unwrap();
        let backup_path = data_dir.path().join("source_backup.db");
        host.db
            .admin_backup(&backup_path.to_string_lossy())
            .await
            .unwrap();

        let zip_path = data_dir.path().join("source_backup.zip");
        let db_bytes = tokio::fs::read(&backup_path).await.unwrap();
        {
            use std::io::Write as _;
            let file = std::fs::File::create(&zip_path).unwrap();
            let mut zip = zip::ZipWriter::new(file);
            let opts = zip::write::SimpleFileOptions::default();
            zip.start_file("source_backup.db", opts).unwrap();
            zip.write_all(&db_bytes).unwrap();
            zip.finish().unwrap();
        }

        host.admin_stage_restore(
            &zip_path.to_string_lossy(),
            &data_dir.path().to_string_lossy(),
        )
        .await
        .expect("a zip-wrapped genuine backup must validate and stage");

        assert!(
            data_dir.path().join("pending_restore.staged.db").exists(),
            "the extracted .db must be staged, not the zip itself"
        );
    }

    /// A file that isn't a SQLite database at all must be rejected before
    /// anything is staged or the live database is touched.
    #[tokio::test]
    async fn stage_restore_rejects_a_non_sqlite_file() {
        let (host, _live_db_file) = make_host().await;

        let data_dir = tempfile::tempdir().unwrap();
        let bogus_path = data_dir.path().join("not_a_database.db");
        tokio::fs::write(&bogus_path, b"definitely not a sqlite file")
            .await
            .unwrap();

        let result = host
            .admin_stage_restore(
                &bogus_path.to_string_lossy(),
                &data_dir.path().to_string_lossy(),
            )
            .await;
        assert!(
            result.is_err(),
            "a non-SQLite file must be rejected, not silently staged"
        );

        let staged = data_dir.path().join("pending_restore.staged.db");
        assert!(
            !staged.exists(),
            "a rejected upload must not be staged for restore"
        );
    }

    /// Every migration in crates/bbs-core/migrations is written to be safely
    /// re-runnable (CREATE TABLE IF NOT EXISTS, INSERT OR IGNORE, DROP TABLE
    /// IF EXISTS + CREATE TABLE), so running the migrator alone against a
    /// brand-new, empty-but-valid SQLite file succeeds and quietly builds a
    /// full empty schema out of it. Validation must catch this case
    /// explicitly — a file migrate! is merely *willing to adopt* is not the
    /// same as a file that is genuinely a prior backup of this application.
    #[tokio::test]
    async fn stage_restore_rejects_a_brand_new_empty_sqlite_file() {
        let (host, _live_db_file) = make_host().await;

        let data_dir = tempfile::tempdir().unwrap();
        let empty_path = data_dir.path().join("empty.db");
        {
            use sqlx::sqlite::SqliteConnectOptions;
            let opts = SqliteConnectOptions::new()
                .filename(&empty_path)
                .create_if_missing(true);
            let pool = sqlx::sqlite::SqlitePoolOptions::new()
                .max_connections(1)
                .connect_with(opts)
                .await
                .unwrap();
            // Merely opening and closing a connection does not force SQLite
            // to write its header — that only happens on the first actual
            // page write. VACUUM forces one, producing a genuinely
            // initialized, zero-table database, mimicking what
            // `sqlite3 empty.db "VACUUM;"` produces on the command line.
            sqlx::query("VACUUM").execute(&pool).await.unwrap();
            pool.close().await;
        }
        assert!(
            tokio::fs::read(&empty_path).await.unwrap().len() >= 16,
            "sanity check: SQLite must have written a real header for an \
             empty database, or this test isn't exercising the header check"
        );

        let result = host
            .admin_stage_restore(
                &empty_path.to_string_lossy(),
                &data_dir.path().to_string_lossy(),
            )
            .await;
        assert!(
            result.is_err(),
            "a brand-new empty SQLite file must be rejected — it has no \
             migration history, so migrate! alone cannot distinguish it \
             from a genuine backup that merely needs upgrading"
        );

        let staged = data_dir.path().join("pending_restore.staged.db");
        assert!(
            !staged.exists(),
            "a rejected upload must not be staged for restore"
        );
    }

    /// A candidate file that migrates cleanly (so the earlier checks all
    /// pass) but has a structurally broken room linked-list must still be
    /// rejected — otherwise this class of corruption is only discovered
    /// AFTER the destructive swap in main.rs, which has no automatic
    /// rollback to the pre-restore safety snapshot.
    #[tokio::test]
    async fn stage_restore_rejects_a_migratable_file_with_a_broken_room_walk_order() {
        let (host, _live_db_file) = make_host().await;

        let data_dir = tempfile::tempdir().unwrap();
        let backup_path = data_dir.path().join("source_backup.db");
        host.db
            .admin_backup(&backup_path.to_string_lossy())
            .await
            .unwrap();

        // Corrupt the backup directly: give a second room a NULL
        // prev_neighbor, creating two "heads" in what must be a single
        // linked list.
        {
            use sqlx::sqlite::SqliteConnectOptions;
            let opts = SqliteConnectOptions::new()
                .filename(&backup_path)
                .create_if_missing(false);
            let pool = sqlx::sqlite::SqlitePoolOptions::new()
                .max_connections(1)
                .connect_with(opts)
                .await
                .unwrap();
            sqlx::query("UPDATE rooms SET prev_neighbor = NULL WHERE id = 2")
                .execute(&pool)
                .await
                .unwrap();
            pool.close().await;
        }

        let result = host
            .admin_stage_restore(
                &backup_path.to_string_lossy(),
                &data_dir.path().to_string_lossy(),
            )
            .await;
        assert!(
            result.is_err(),
            "a schema-valid but structurally broken room list must be rejected"
        );

        let staged = data_dir.path().join("pending_restore.staged.db");
        assert!(
            !staged.exists(),
            "a rejected upload must not be staged for restore"
        );
    }

    /// `admin_stage_backup_restore` copies a backup from a directory into the
    /// data directory, stages the copy and leaves the original alone, and its
    /// errors carry the variants the web layer turns into status codes.
    #[tokio::test]
    async fn stage_backup_restore_stages_a_copy_and_maps_its_errors() {
        let (host, _live_db_file) = make_host().await;
        let backups = tempfile::tempdir().unwrap();
        let data_dir = tempfile::tempdir().unwrap();
        let data = data_dir.path().to_string_lossy().into_owned();

        let rec = host
            .admin_trigger_backup(&backups.path().to_string_lossy())
            .await
            .unwrap();
        let src = backups.path().join(&rec.filename);
        let before = std::fs::read(&src).unwrap();

        host.admin_stage_backup_restore(&src.to_string_lossy(), &data)
            .await
            .expect("a genuine backup stages");
        let left: Vec<String> = std::fs::read_dir(data_dir.path())
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(left, ["pending_restore.staged.db"]);
        assert_eq!(
            std::fs::read(&src).unwrap(),
            before,
            "the source is untouched"
        );

        let missing = backups.path().join("absent.db");
        assert!(matches!(
            host.admin_stage_backup_restore(&missing.to_string_lossy(), &data)
                .await,
            Err(HostError::NotFound(_))
        ));
        let dir = backups.path().join("looks_like.db");
        std::fs::create_dir(&dir).unwrap();
        assert!(matches!(
            host.admin_stage_backup_restore(&dir.to_string_lossy(), &data)
                .await,
            Err(HostError::PreconditionFailed(_))
        ));
        let bogus = backups.path().join("bogus.db");
        std::fs::write(&bogus, b"not a database").unwrap();
        assert!(matches!(
            host.admin_stage_backup_restore(&bogus.to_string_lossy(), &data)
                .await,
            Err(HostError::Storage(_))
        ));

        // A symlink is refused, not followed.
        #[cfg(unix)]
        {
            let link = backups.path().join("link.db");
            std::os::unix::fs::symlink(&src, &link).unwrap();
            assert!(matches!(
                host.admin_stage_backup_restore(&link.to_string_lossy(), &data)
                    .await,
                Err(HostError::PreconditionFailed(_))
            ));
        }
        // Over the web UI's limit: refused before any copy, as a storage error.
        let huge = backups.path().join("huge.db");
        std::fs::File::create(&huge)
            .unwrap()
            .set_len(crate::restore_stage::WEB_RESTORE_MAX_BYTES + 1)
            .unwrap();
        let err = host
            .admin_stage_backup_restore(&huge.to_string_lossy(), &data)
            .await
            .unwrap_err();
        assert!(
            matches!(err, HostError::Storage(ref m) if m.contains("limit")),
            "{err:?}"
        );
        let left: Vec<String> = std::fs::read_dir(data_dir.path())
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            left,
            ["pending_restore.staged.db"],
            "no temp copy may remain"
        );
    }

    // ── backup bundles carry the settings, and a restore brings them back ────

    /// A bundle of the live database with `config_text` as its config.toml.
    async fn make_bundle(
        host: &BbsHost,
        backups: &std::path::Path,
        config_text: &str,
    ) -> (String, std::path::PathBuf) {
        let cfg_dir = tempfile::tempdir().unwrap();
        let cfg = cfg_dir.path().join("config.toml");
        std::fs::write(&cfg, config_text).unwrap();
        let rec = host
            .admin_trigger_backup_bundle(&backups.to_string_lossy(), Some(&cfg.to_string_lossy()))
            .await
            .unwrap();
        assert!(rec.filename.ends_with(".zip"), "{rec:?}");
        assert_eq!(rec.config_filename.as_deref(), Some("config.toml"));
        (rec.filename.clone(), backups.join(&rec.filename))
    }

    #[tokio::test]
    async fn a_backup_bundle_is_listed_with_its_settings_and_holds_no_stray_db() {
        let (host, _live) = make_host().await;
        let backups = tempfile::tempdir().unwrap();
        let (name, _path) = make_bundle(&host, backups.path(), "[bbs]\nname = \"Mine\"\n").await;

        let listed = host
            .admin_list_backups(&backups.path().to_string_lossy())
            .await
            .unwrap();
        assert_eq!(listed.len(), 1, "{listed:?}");
        assert_eq!(listed[0].filename, name);
        assert_eq!(listed[0].config_filename.as_deref(), Some("config.toml"));
        assert_eq!(listed[0].config_size_bytes, Some(20));
        let files: Vec<String> = std::fs::read_dir(backups.path())
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(files, [name], "only the zip may be left");
    }

    #[tokio::test]
    async fn a_bundle_without_a_known_config_is_a_database_only_zip() {
        let (host, _live) = make_host().await;
        let backups = tempfile::tempdir().unwrap();
        let rec = host
            .admin_trigger_backup_bundle(&backups.path().to_string_lossy(), None)
            .await
            .unwrap();
        assert!(rec.filename.ends_with(".zip"));
        assert_eq!(rec.config_filename, None);
        let listed = host
            .admin_list_backups(&backups.path().to_string_lossy())
            .await
            .unwrap();
        assert_eq!(listed[0].config_filename, None);
    }

    // The whole path: back up with settings, restore, and the BBS name (and the
    // other settings in the file) come back, while this machine's own paths and
    // radio connection and switch stay.
    #[tokio::test]
    async fn restoring_a_bundle_brings_back_the_settings_and_keeps_machine_specific_keys() {
        use crate::restore_apply::{apply_pending_restore, ApplyOutcome, ConfigOutcome};

        let (host, _live) = make_host().await;
        let backups = tempfile::tempdir().unwrap();
        let (_name, zip) = make_bundle(
            &host,
            backups.path(),
            "[bbs]\nname = \"The Old Name\"\nwelcome_msg = \"Welcome back\"\ndata_dir = \"/old/box\"\n\
             [plugins.web]\nbind = \"0.0.0.0:9\"\n",
        )
        .await;

        // The "current" machine: a different name and paths.
        let data_dir = tempfile::tempdir().unwrap();
        let cfg_dir = tempfile::tempdir().unwrap();
        let cfg = cfg_dir.path().join("config.toml");
        std::fs::write(
            &cfg,
            "[bbs]\nname = \"The New Name\"\ndata_dir = \"/this/box\"\n\
             [plugins.web]\nbind = \"127.0.0.1:8080\"\n",
        )
        .unwrap();

        let data = data_dir.path().to_string_lossy().into_owned();
        host.admin_stage_backup_restore(&zip.to_string_lossy(), &data)
            .await
            .expect("the bundle stages");
        assert!(
            data_dir
                .path()
                .join(crate::restore_config::STAGED_CONFIG_NAME)
                .exists(),
            "the settings are staged with the database"
        );
        host.admin_apply_staged_restore_with(&data, true)
            .await
            .unwrap();
        assert!(data_dir
            .path()
            .join(crate::restore_config::PENDING_CONFIG_NAME)
            .exists());

        // "Next start": the live database is a different file.
        let live_db = data_dir.path().join("bbs.sqlite");
        let out = apply_pending_restore(data_dir.path(), &live_db, Some(&cfg)).await;
        let ApplyOutcome::Applied {
            config: ConfigOutcome::Applied(_),
            ..
        } = out
        else {
            panic!("{out:?}");
        };
        let text = std::fs::read_to_string(&cfg).unwrap();
        assert!(text.contains("name = \"The Old Name\""), "{text}");
        assert!(text.contains("welcome_msg = \"Welcome back\""), "{text}");
        assert!(text.contains("data_dir = \"/this/box\""), "{text}");
        assert!(text.contains("bind = \"127.0.0.1:8080\""), "{text}");
        assert!(!text.contains("0.0.0.0"), "{text}");
    }

    #[tokio::test]
    async fn choosing_database_only_discards_the_settings() {
        let (host, _live) = make_host().await;
        let backups = tempfile::tempdir().unwrap();
        let (_n, zip) = make_bundle(&host, backups.path(), "[bbs]\nname = \"X\"\n").await;
        let data_dir = tempfile::tempdir().unwrap();
        let data = data_dir.path().to_string_lossy().into_owned();

        host.admin_stage_backup_restore(&zip.to_string_lossy(), &data)
            .await
            .unwrap();
        host.admin_apply_staged_restore_with(&data, false)
            .await
            .unwrap();

        assert!(data_dir.path().join("pending_restore.db").exists());
        for name in [
            crate::restore_config::STAGED_CONFIG_NAME,
            crate::restore_config::PENDING_CONFIG_NAME,
        ] {
            assert!(!data_dir.path().join(name).exists(), "{name}");
        }
    }

    // A staged config always belongs to the staged database: staging a bare
    // database afterwards must not leave the earlier bundle's settings to be
    // confirmed with it.
    #[tokio::test]
    async fn staging_a_database_without_settings_clears_earlier_staged_settings() {
        let (host, _live) = make_host().await;
        let backups = tempfile::tempdir().unwrap();
        let (_n, zip) = make_bundle(&host, backups.path(), "[bbs]\nname = \"X\"\n").await;
        let bare = host
            .admin_trigger_backup(&backups.path().to_string_lossy())
            .await
            .unwrap();
        let data_dir = tempfile::tempdir().unwrap();
        let data = data_dir.path().to_string_lossy().into_owned();
        let staged_cfg = data_dir
            .path()
            .join(crate::restore_config::STAGED_CONFIG_NAME);

        host.admin_stage_backup_restore(&zip.to_string_lossy(), &data)
            .await
            .unwrap();
        assert!(staged_cfg.exists());
        host.admin_stage_backup_restore(
            &backups.path().join(&bare.filename).to_string_lossy(),
            &data,
        )
        .await
        .unwrap();
        assert!(!staged_cfg.exists(), "the bare database has no settings");
    }

    #[tokio::test]
    async fn a_bundle_with_an_unparseable_config_is_refused_at_staging() {
        let (host, _live) = make_host().await;
        let backups = tempfile::tempdir().unwrap();
        let (_n, zip) = make_bundle(&host, backups.path(), "[bbs\nname = ").await;
        let data_dir = tempfile::tempdir().unwrap();
        let err = host
            .admin_stage_backup_restore(&zip.to_string_lossy(), &data_dir.path().to_string_lossy())
            .await
            .unwrap_err();
        assert!(err.to_string().contains("not valid TOML"), "{err}");
        assert!(
            std::fs::read_dir(data_dir.path()).unwrap().next().is_none(),
            "nothing may be staged or left behind"
        );
    }

    /// A backup that migrates cleanly and has a healthy `rooms` table, but with
    /// damage in a different table. The migration and room checks never read
    /// that table, so only SQLite's own integrity check can refuse it.
    async fn backup_with_a_second_table(
        host: &BbsHost,
        dir: &std::path::Path,
        corrupt_its_root_page: bool,
    ) -> std::path::PathBuf {
        use sqlx::sqlite::SqliteConnectOptions;
        let path = dir.join("source_backup.db");
        host.db.admin_backup(&path.to_string_lossy()).await.unwrap();
        let opts = SqliteConnectOptions::new()
            .filename(&path)
            .create_if_missing(false);
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(opts)
            .await
            .unwrap();
        sqlx::query("CREATE TABLE extra_data (id INTEGER PRIMARY KEY, blob BLOB)")
            .execute(&pool)
            .await
            .unwrap();
        for _ in 0..64 {
            sqlx::query("INSERT INTO extra_data (blob) VALUES (randomblob(900))")
                .execute(&pool)
                .await
                .unwrap();
        }
        let root: i64 =
            sqlx::query_scalar("SELECT rootpage FROM sqlite_master WHERE name = 'extra_data'")
                .fetch_one(&pool)
                .await
                .unwrap();
        let page_size: i64 = sqlx::query_scalar("PRAGMA page_size")
            .fetch_one(&pool)
            .await
            .unwrap();
        pool.close().await;
        if corrupt_its_root_page {
            use std::io::{Seek, SeekFrom, Write};
            let mut f = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
            f.seek(SeekFrom::Start(((root - 1) * page_size) as u64))
                .unwrap();
            f.write_all(&vec![0xFFu8; page_size as usize]).unwrap();
        }
        path
    }

    #[tokio::test]
    async fn stage_restore_rejects_page_damage_outside_the_tables_the_other_checks_read() {
        let (host, _live_db_file) = make_host().await;

        // Control: the same extra table, undamaged, stages fine, so the
        // rejection below is down to the damage and not to the extra table.
        let ok_dir = tempfile::tempdir().unwrap();
        let ok_backup = backup_with_a_second_table(&host, ok_dir.path(), false).await;
        host.admin_stage_restore(
            &ok_backup.to_string_lossy(),
            &ok_dir.path().to_string_lossy(),
        )
        .await
        .expect("an undamaged backup with an extra table must stage");

        let bad_dir = tempfile::tempdir().unwrap();
        let bad_backup = backup_with_a_second_table(&host, bad_dir.path(), true).await;
        let err = host
            .admin_stage_restore(
                &bad_backup.to_string_lossy(),
                &bad_dir.path().to_string_lossy(),
            )
            .await
            .expect_err("a damaged backup must be rejected");
        assert!(err.to_string().contains("integrity check"), "{err}");
        assert!(
            !bad_dir.path().join("pending_restore.staged.db").exists(),
            "a rejected upload must not be staged for restore"
        );
    }

    /// Confirming a staged restore must promote it to `pending_restore.db`
    /// — the only name main.rs's startup check watches for — and must not
    /// create that name before confirmation happens (issue #195: an
    /// earlier version staged directly under that name, so ANY unrelated
    /// restart between upload and confirmation silently applied an
    /// unconfirmed restore).
    #[tokio::test]
    async fn admin_apply_staged_restore_promotes_a_staged_file_to_the_confirmed_name() {
        let (host, _live_db_file) = make_host().await;

        let data_dir = tempfile::tempdir().unwrap();
        let backup_path = data_dir.path().join("source_backup.db");
        host.db
            .admin_backup(&backup_path.to_string_lossy())
            .await
            .unwrap();
        host.admin_stage_restore(
            &backup_path.to_string_lossy(),
            &data_dir.path().to_string_lossy(),
        )
        .await
        .unwrap();
        assert!(data_dir.path().join("pending_restore.staged.db").exists());
        assert!(!data_dir.path().join("pending_restore.db").exists());

        host.admin_apply_staged_restore(&data_dir.path().to_string_lossy())
            .await
            .expect("a validly staged restore must confirm");

        assert!(
            data_dir.path().join("pending_restore.db").exists(),
            "confirming must promote the staged file to the confirmed name"
        );
        assert!(
            !data_dir.path().join("pending_restore.staged.db").exists(),
            "the inert staged name must not remain after confirmation"
        );
    }

    /// Confirming with nothing staged must error and touch nothing —
    /// otherwise a sysop hitting "apply" a second time, or by mistake,
    /// could trigger a pointless restart with no restore to apply.
    #[tokio::test]
    async fn admin_apply_staged_restore_errors_when_nothing_is_staged() {
        let (host, _live_db_file) = make_host().await;
        let data_dir = tempfile::tempdir().unwrap();

        let result = host
            .admin_apply_staged_restore(&data_dir.path().to_string_lossy())
            .await;
        assert!(result.is_err(), "nothing staged must be an error");
        assert!(!data_dir.path().join("pending_restore.db").exists());
    }

    /// A staged file left truncated by an interrupted upload must be
    /// rejected at confirm time, not blindly promoted to the name that
    /// triggers a destructive swap on next boot.
    #[tokio::test]
    async fn admin_apply_staged_restore_rejects_a_corrupt_staged_file() {
        let (host, _live_db_file) = make_host().await;
        let data_dir = tempfile::tempdir().unwrap();
        tokio::fs::write(
            data_dir.path().join("pending_restore.staged.db"),
            b"not a real sqlite file",
        )
        .await
        .unwrap();

        let result = host
            .admin_apply_staged_restore(&data_dir.path().to_string_lossy())
            .await;
        assert!(result.is_err(), "a corrupt staged file must be rejected");
        assert!(
            !data_dir.path().join("pending_restore.db").exists(),
            "a rejected confirmation must not create the confirmed name"
        );
        assert!(
            !data_dir.path().join("pending_restore.staged.db").exists(),
            "the corrupt staged file should be discarded, not left around \
             to fail confirmation again on every future attempt"
        );
    }

    /// `admin_stats`'s `discovered_contacts`/`protected_contacts` fields
    /// must reflect the same `AdvertBus` the web UI's "Discovered Contacts"
    /// and "Contacts" pages read from, not some separate count that could
    /// silently drift from what those pages actually show.
    #[tokio::test]
    async fn admin_stats_reflects_advert_bus_counts() {
        let (host, _live_db_file) = make_host().await;

        let before = host.admin_stats().await.unwrap();
        assert_eq!(before.discovered_contacts, 0);
        assert_eq!(before.protected_contacts, 0);

        let bus = host.advert_bus();
        let protected_key = [1u8; 32];
        let unprotected_key = [2u8; 32];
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

        let after = host.admin_stats().await.unwrap();
        assert_eq!(
            after.discovered_contacts, 2,
            "counts every record, protected or not"
        );
        assert_eq!(after.protected_contacts, 1, "counts only the protected one");
    }

    /// supply-drop-bbs#274: PATCH /api/config touching both `[location]`
    /// fields in one request must apply them as a single atomic update, not
    /// two independent writes — a concurrent `advert_location_state()`
    /// reader must never observe a transient combination that isn't either
    /// the pre- or post-request state. A single write's race window
    /// (nanoseconds — the gap between releasing one `RwLock::write()` guard
    /// and acquiring the next) is too narrow for even several concurrent
    /// spinning readers to reliably hit in one trial; thousands of
    /// alternating writes give many independent chances instead.
    // Needs real OS-thread parallelism, not this crate's default
    // single-threaded test runtime: the reader tasks below spin tightly
    // with no `.await` inside the loop (deliberately, to maximize the
    // chance of hitting a narrow race window), so a single-threaded runtime
    // would let the first one scheduled starve every other task forever.
    // worker_threads comfortably exceeds reader-count + 1 (the writer) so
    // every reader gets genuine concurrent execution for the whole test,
    // not just whichever few win a race for a worker thread up front.
    #[tokio::test(flavor = "multi_thread", worker_threads = 16)]
    async fn set_advert_location_state_is_atomic_with_concurrent_reads() {
        let (host, _f) = make_host().await;
        host.set_node_location(Some((1.0, 2.0)));
        host.set_share_location_in_advert(true);

        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let violation = Arc::new(std::sync::atomic::AtomicBool::new(false));

        let mut readers = Vec::new();
        for _ in 0..8 {
            let host = Arc::clone(&host);
            let stop = Arc::clone(&stop);
            let violation = Arc::clone(&violation);
            readers.push(tokio::spawn(async move {
                while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                    if let Some(state) = host.advert_location_state() {
                        let valid = state == (1.0, 2.0, true) || state == (3.0, 4.0, false);
                        if !valid {
                            violation.store(true, std::sync::atomic::Ordering::Relaxed);
                        }
                    }
                }
            }));
        }

        // Let the readers actually start spinning before the writes that
        // matter for this test.
        tokio::task::yield_now().await;
        tokio::task::yield_now().await;

        for i in 0..20_000u32 {
            if i % 2 == 0 {
                host.set_advert_location_state(Some(Some((3.0, 4.0))), Some(false));
            } else {
                host.set_advert_location_state(Some(Some((1.0, 2.0))), Some(true));
            }
        }

        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        for r in readers {
            r.await.unwrap();
        }

        assert!(
            !violation.load(std::sync::atomic::Ordering::Relaxed),
            "a concurrent reader observed a torn combination of location \
             and share_in_advert — the write wasn't atomic"
        );
    }

    // ── Parser/help hardening (#407, #408, #410, #415) ───────────────────

    /// #407: a letter that is both a command and a topic alias explains the
    /// command; the spelled-out topic names still open the topic.
    #[test]
    fn help_letter_shows_the_command_not_the_topic() {
        let lvl = Some(PermissionLevel::User);
        for (letter, cmd_text, topic_text) in [
            ("n", "N — read new", "Navigation:"),
            ("m", "M — go to Mail", "Mail (private messages):"),
            ("r", "R — reverse-read", "Reading:"),
            ("u", "U — list active", "Users:"),
        ] {
            let got = help_text(Some(letter), lvl, false);
            assert!(got.contains(cmd_text), "H {letter}: {got}");
            assert!(!got.starts_with(topic_text), "H {letter}: {got}");
        }
        for (word, topic_text) in [
            ("nav", "Navigation:"),
            ("mail", "Mail (private messages):"),
            ("reading", "Reading:"),
            ("users", "Users:"),
        ] {
            let got = help_text(Some(word), lvl, false);
            assert!(got.starts_with(topic_text), "H {word}: {got}");
        }
    }

    /// #408: S and .FF in Mail use the private-message queries.
    #[tokio::test]
    async fn scan_and_fast_forward_work_in_mail() {
        let (host, _tmp) = make_host().await;
        let pw = random_test_password();
        let sid = host.create_session("test").await.unwrap();
        let alice = Username::new("alice").unwrap();
        register_and_login(&host, sid, &alice, &pw).await;
        let bob = Username::new("bob").unwrap();
        let bob_sid = host.create_session("test").await.unwrap();
        register_and_login(&host, bob_sid, &bob, &pw).await;
        host.db
            .post_direct(&bob, &alice, "private hello", Timestamp::now())
            .await
            .unwrap();

        host.process_command(sid, Command::GoMail).await.unwrap();
        let text = shown(
            host.process_command(sid, Command::ScanMessages)
                .await
                .unwrap(),
        );
        assert!(text.contains("private hello"), "{text:?}");

        let text = shown(
            host.process_command(sid, Command::FastForward)
                .await
                .unwrap(),
        );
        assert!(text.contains("Skipped"), "{text:?}");
    }

    /// Deleting the direct message a user's Mail read pointer sits on must
    /// not reset that pointer to NULL (which reads as "all caught up" and
    /// would mark every other unread mail read).
    #[tokio::test]
    async fn deleting_the_pointed_at_direct_message_keeps_other_mail_unread() {
        let (host, _tmp) = make_host().await;
        let pw = random_test_password();
        let sid = host.create_session("test").await.unwrap();
        let alice = Username::new("alice").unwrap();
        register_and_login(&host, sid, &alice, &pw).await;
        let bob = Username::new("bob").unwrap();
        let bob_sid = host.create_session("test").await.unwrap();
        register_and_login(&host, bob_sid, &bob, &pw).await;
        let alice_id = UserStore::get_by_username(&host.db, &alice)
            .await
            .unwrap()
            .unwrap()
            .id;

        let mut ids = Vec::new();
        for body in ["one", "two", "three", "four"] {
            ids.push(
                host.db
                    .post_direct(&bob, &alice, body, Timestamp::now())
                    .await
                    .unwrap(),
            );
        }
        // Alice has read up to "one"; "two".."four" are unread.
        host.db
            .mark_read(alice_id, MAIL_ROOM_ID, ids[0])
            .await
            .unwrap();
        assert_eq!(
            host.db
                .unread_direct_count(&alice, alice_id, MAIL_ROOM_ID)
                .await
                .unwrap(),
            3
        );

        // Bob (the sender) deletes the message alice's pointer is on, which
        // is the first direct message: no earlier one to fall back to.
        assert!(MessageStore::delete(&host.db, ids[0]).await.unwrap());
        assert_eq!(
            host.db
                .unread_direct_count(&alice, alice_id, MAIL_ROOM_ID)
                .await
                .unwrap(),
            3,
            "the other unread mail must stay unread"
        );

        // Pointer on "two"; delete it: pointer falls back, "three" and
        // "four" stay unread.
        host.db
            .mark_read(alice_id, MAIL_ROOM_ID, ids[1])
            .await
            .unwrap();
        assert_eq!(
            host.db
                .unread_direct_count(&alice, alice_id, MAIL_ROOM_ID)
                .await
                .unwrap(),
            2
        );
        assert!(MessageStore::delete(&host.db, ids[1]).await.unwrap());
        assert_eq!(
            host.db
                .unread_direct_count(&alice, alice_id, MAIL_ROOM_ID)
                .await
                .unwrap(),
            2,
            "deleting the pointed-at message must not mark the rest read"
        );
    }

    /// An aide deleting someone else's private mail leaves an audit row
    /// naming both parties, committed with the delete.
    #[tokio::test]
    async fn aide_deleting_private_mail_is_audited_with_the_recipient() {
        let (host, _tmp) = make_host().await;
        let pw = random_test_password();
        let alice = Username::new("alice").unwrap();
        let bob = Username::new("bob").unwrap();
        let carol = Username::new("carol").unwrap();
        for (name, sess_name) in [(&alice, "a"), (&bob, "b"), (&carol, "c")] {
            let s = host.create_session(sess_name).await.unwrap();
            register_and_login(&host, s, name, &pw).await;
        }
        let carol_sid = {
            let sessions = host.sessions.read().await;
            *sessions
                .iter()
                .find(|(_, r)| r.username.as_ref() == Some(&carol))
                .map(|(k, _)| k)
                .unwrap()
        };
        let carol_user = UserStore::get_by_username(&host.db, &carol)
            .await
            .unwrap()
            .unwrap();
        UserStore::update(
            &host.db,
            carol_user.id,
            None,
            None,
            Some(PermissionLevel::Aide),
            None,
        )
        .await
        .unwrap();
        {
            let mut sessions = host.sessions.write().await;
            sessions.get_mut(&carol_sid).unwrap().level = PermissionLevel::Aide;
        }
        let id = host
            .db
            .post_direct(&bob, &alice, "secret", Timestamp::now())
            .await
            .unwrap();

        host.process_command(carol_sid, Command::GoMail)
            .await
            .unwrap();
        let out = shown(
            host.process_command(carol_sid, Command::DeleteMessage { id: id.as_i64() })
                .await
                .unwrap(),
        );
        assert!(out.contains("deleted"), "{out:?}");

        let log = host
            .admin_audit_log(50, 0, Some("delete_message"))
            .await
            .unwrap();
        assert_eq!(log.len(), 1, "{log:?}");
        assert_eq!(log[0].actor, "carol");
        let detail = log[0].detail.as_deref().unwrap_or_default();
        assert!(
            detail.contains("bob") && detail.contains("alice"),
            "{detail}"
        );
    }

    /// #415: `R <id>` in reading mode reads that message and stays in
    /// reading mode, mirroring `F <id>`.
    #[tokio::test]
    async fn r_with_an_id_inside_reading_mode_jumps_and_stays() {
        let (host, _tmp) = make_host().await;
        let pw = random_test_password();
        let sid = host.create_session("test").await.unwrap();
        register_and_login(&host, sid, &Username::new("alice").unwrap(), &pw).await;
        let ids = post_all(&host, sid, &["first", "second", "third"]).await;
        host.process_command(
            sid,
            Command::ReadForward {
                after: Some(ids[0]),
            },
        )
        .await
        .unwrap();

        for (id, body) in [(ids[2], "third"), (ids[1], "second")] {
            let text = shown(say(&host, sid, &format!("R {id}")).await);
            assert!(
                text.contains(body) && !text.to_lowercase().contains("exited"),
                "R {id} should show {body:?}, got: {text:?}"
            );
            let sessions = host.sessions.read().await;
            assert!(matches!(sessions[&sid].workflow, Workflow::Reading));
        }
    }

    /// #415: a non-numeric argument to R still exits reading mode.
    #[tokio::test]
    async fn r_with_something_other_than_a_number_still_exits_reading_mode() {
        let (host, _tmp) = make_host().await;
        let pw = random_test_password();
        let sid = host.create_session("test").await.unwrap();
        register_and_login(&host, sid, &Username::new("alice").unwrap(), &pw).await;
        post_all(&host, sid, &["first"]).await;
        host.process_command(sid, Command::ReadForward { after: None })
            .await
            .unwrap();
        let text = shown(say(&host, sid, "R x").await);
        assert!(text.to_lowercase().contains("exited"), "{text:?}");
    }

    /// #410: bare `E` prompts; `E <text>` stages that text as a draft. Neither
    /// exits reading mode via the catch-all.
    #[tokio::test]
    async fn e_in_reading_mode_replies_with_or_without_text() {
        let (host, _tmp) = make_host().await;
        let pw = random_test_password();
        let sid = host.create_session("test").await.unwrap();
        register_and_login(&host, sid, &Username::new("alice").unwrap(), &pw).await;
        let ids = post_all(&host, sid, &["first"]).await;

        for reply in ["E", "e"] {
            host.process_command(
                sid,
                Command::ReadForward {
                    after: Some(ids[0]),
                },
            )
            .await
            .unwrap();
            let text = shown(say(&host, sid, reply).await);
            assert!(text.contains("Post to"), "{text:?}");
            host.process_command(sid, Command::Cancel).await.unwrap();
        }

        host.process_command(
            sid,
            Command::ReadForward {
                after: Some(ids[0]),
            },
        )
        .await
        .unwrap();
        let text = shown(say(&host, sid, "E Hello There").await);
        assert!(
            text.contains("Hello There") && !text.to_lowercase().contains("exited"),
            "{text:?}"
        );
        {
            let sessions = host.sessions.read().await;
            assert!(matches!(
                sessions[&sid].workflow,
                Workflow::Compose {
                    stage: ComposeStage::AwaitingConfirmation { .. },
                    ..
                }
            ));
        }
        say(&host, sid, ".").await;
        let all = crate::db::MessageStore::list_in_room(&host.db, RoomId::new(1), None, 100)
            .await
            .unwrap();
        assert!(all.messages.iter().any(|m| m.content == "Hello There"));
    }

    // ── Audit fixes (F-004 .. F-036) ─────────────────────────────────────

    /// Log in a second, validated User-level account on a fresh session.
    async fn second_user(host: &BbsHost, name: &str) -> (SessionId, Username) {
        let pw = random_test_password();
        let sid = host.create_session("test").await.unwrap();
        let u = Username::new(name).unwrap();
        register_and_login(host, sid, &u, &pw).await;
        force_validate(host, &u).await;
        (sid, u)
    }

    async fn user_id_of(host: &BbsHost, u: &Username) -> UserId {
        UserStore::get_by_username(&host.db, u)
            .await
            .unwrap()
            .unwrap()
            .id
    }

    async fn workflow_is_reading(host: &BbsHost, sid: SessionId) -> bool {
        matches!(host.sessions.read().await[&sid].workflow, Workflow::Reading)
    }

    /// F-007: SEARCH is Aide+; Users get a denial and no SEARCH in help.
    #[tokio::test]
    async fn search_requires_aide_and_is_hidden_from_users() {
        let (host, _tmp) = make_host().await;
        let sid = host.create_session("test").await.unwrap();
        register_and_login(
            &host,
            sid,
            &Username::new("alice").unwrap(),
            &random_test_password(),
        )
        .await;
        let (bob_sid, _) = second_user(&host, "bobby").await;

        let search = |q: &str| Command::SearchUsers { query: q.into() };
        let r = host.process_command(bob_sid, search("ali")).await.unwrap();
        assert!(
            matches!(&r, Response::Error(m) if m.contains("Aide")),
            "{r:?}"
        );
        // The first account is the sysop, so it may search.
        let r = host.process_command(sid, search("bob")).await.unwrap();
        assert!(shown(r).contains("bobby"));

        let user = Some(PermissionLevel::User);
        let aide = Some(PermissionLevel::Aide);
        assert!(!help_text(Some("users"), user, false).contains("SEARCH"));
        assert!(help_text(Some("users"), aide, false).contains("SEARCH"));
        assert!(help_text(Some("search"), user, false).starts_with("No help"));
        assert!(help_text(Some("search"), aide, false).contains("SEARCH <query>"));
    }

    /// F-010: every help topic arm (and alias) opens its text; `H P`/`H A`
    /// work; the fallback hint names real topics.
    #[test]
    fn every_help_topic_arm_maps_to_its_text() {
        let sysop = Some(PermissionLevel::Sysop);
        for (topics, text) in [
            (&["mail"][..], HELP_MAIL),
            (&["read", "reading"][..], HELP_READING),
            (&["p", "post", "posting"][..], HELP_POSTING),
            (&["users"][..], HELP_USERS_AIDE),
            (&["nav", "navigation"][..], HELP_NAVIGATION),
            (&["a", "acct", "account"][..], HELP_ACCOUNT),
            (&["aide"][..], HELP_AIDE),
            (&["sysop"][..], HELP_SYSOP),
        ] {
            for t in topics {
                assert_eq!(help_text(Some(t), sysop, false), text, "H {t}");
                assert_eq!(
                    help_text(Some(&t.to_uppercase()), sysop, false),
                    text,
                    "H {t} (upper)"
                );
            }
        }
        assert_eq!(
            help_text(Some("users"), Some(PermissionLevel::User), false),
            HELP_USERS
        );
        let none = help_text(Some("zzz"), sysop, false);
        for topic in ["mail", "read", "post", "users", "nav", "acct"] {
            assert!(none.contains(topic), "{none}");
        }
        assert!(HELP_READING.contains("F/R <#>"));
        assert!(HELP_READING_MODE.contains("E <text>"));
        assert!(help_text(Some("r"), sysop, false).contains("R <id>"));
    }

    /// F-013/F-034: reading-mode keys split on any Unicode whitespace.
    #[test]
    fn reply_keyword_split_handles_unicode_whitespace() {
        assert_eq!(split_reply_keyword("r\u{a0}3"), ("R".to_owned(), "3"));
        assert_eq!(
            split_reply_keyword(" E\thi There "),
            ("E".to_owned(), "hi There")
        );
        assert_eq!(split_reply_keyword("d"), ("D".to_owned(), ""));
        assert_eq!(
            split_reply_keyword("\u{20ac}x y"),
            ("\u{20ac}X".to_owned(), "y")
        );
    }

    #[tokio::test]
    async fn reading_mode_keys_accept_nbsp_and_tab_separators() {
        let (host, _tmp) = make_host().await;
        let sid = host.create_session("test").await.unwrap();
        register_and_login(
            &host,
            sid,
            &Username::new("alice").unwrap(),
            &random_test_password(),
        )
        .await;
        let ids = post_all(&host, sid, &["first", "second", "third"]).await;

        for sep in ["\u{a0}", "\t"] {
            let start = |after: i64| Command::ReadForward { after: Some(after) };
            // F <id>
            host.process_command(sid, start(ids[0])).await.unwrap();
            let t = shown(say(&host, sid, &format!("F{sep}{}", ids[1])).await);
            assert!(t.contains("second"), "F{sep:?}: {t:?}");
            assert!(workflow_is_reading(&host, sid).await);
            // R <id>
            let t = shown(say(&host, sid, &format!("R{sep}{}", ids[2])).await);
            assert!(t.contains("third"), "R{sep:?}: {t:?}");
            assert!(workflow_is_reading(&host, sid).await);
            // E <text>
            let t = shown(say(&host, sid, &format!("E{sep}hello world")).await);
            assert!(t.contains("hello world"), "E{sep:?}: {t:?}");
            assert!(matches!(
                host.sessions.read().await[&sid].workflow,
                Workflow::Compose {
                    stage: ComposeStage::AwaitingConfirmation { .. },
                    ..
                }
            ));
            say(&host, sid, "C").await;
        }

        // D <id>
        host.process_command(
            sid,
            Command::ReadForward {
                after: Some(ids[1]),
            },
        )
        .await
        .unwrap();
        say(&host, sid, &format!("D\u{a0}{}", ids[0])).await;
        assert!(workflow_is_reading(&host, sid).await);
        assert!(MessageStore::get_by_id(&host.db, MessageId::new(ids[0]))
            .await
            .unwrap()
            .is_none());
        say(&host, sid, &format!("D\t{}", ids[2])).await;
        assert!(MessageStore::get_by_id(&host.db, MessageId::new(ids[2]))
            .await
            .unwrap()
            .is_none());
    }

    /// F-004: replying in Mail with nothing to reply to is an error, never a
    /// public post in the Mail room.
    #[tokio::test]
    async fn mail_reply_with_no_message_is_an_error() {
        let (host, _tmp) = make_host().await;
        let sid = host.create_session("test").await.unwrap();
        register_and_login(
            &host,
            sid,
            &Username::new("alice").unwrap(),
            &random_test_password(),
        )
        .await;
        host.process_command(sid, Command::GoMail).await.unwrap();
        host.process_command(sid, Command::ReadForward { after: None })
            .await
            .unwrap();
        assert!(workflow_is_reading(&host, sid).await);
        for reply in ["E", "E public-looking text"] {
            let r = say(&host, sid, reply).await;
            assert!(
                matches!(&r, Response::Error(m) if m.contains("No message to reply to")),
                "{reply:?}: {r:?}"
            );
            assert!(workflow_is_reading(&host, sid).await);
        }
        let rows = MessageStore::list_in_room(&host.db, MAIL_ROOM_ID, None, 10)
            .await
            .unwrap();
        assert!(rows.messages.is_empty());
    }

    /// F-004: the confirm step never posts into the Mail room.
    #[tokio::test]
    async fn confirming_a_recipientless_mail_draft_does_not_post() {
        let (host, _tmp) = make_host().await;
        let sid = host.create_session("test").await.unwrap();
        register_and_login(
            &host,
            sid,
            &Username::new("alice").unwrap(),
            &random_test_password(),
        )
        .await;
        host.sessions.write().await.get_mut(&sid).unwrap().workflow = Workflow::Compose {
            room_id: MAIL_ROOM_ID,
            stage: ComposeStage::AwaitingConfirmation {
                recipient: None,
                body: "x".into(),
            },
        };
        let r = say(&host, sid, ".").await;
        assert!(matches!(r, Response::Error(_)), "{r:?}");
        let rows = MessageStore::list_in_room(&host.db, MAIL_ROOM_ID, None, 10)
            .await
            .unwrap();
        assert!(rows.messages.is_empty());
    }

    /// F-004: a reply goes to the other party; for mail the user sent, that is
    /// the recipient, not the user themself.
    #[tokio::test]
    async fn mail_reply_targets_the_other_party() {
        let (host, _tmp) = make_host().await;
        let sid = host.create_session("test").await.unwrap();
        let alice = Username::new("alice").unwrap();
        register_and_login(&host, sid, &alice, &random_test_password()).await;
        let (bob_sid, bob) = second_user(&host, "bobby").await;
        let sent = host
            .db
            .post_direct(&alice, &bob, "from alice", Timestamp::now())
            .await
            .unwrap();

        let staged_recipient = |host: Arc<BbsHost>, sid: SessionId| async move {
            match &host.sessions.read().await[&sid].workflow {
                Workflow::Compose {
                    stage: ComposeStage::AwaitingConfirmation { recipient, .. },
                    ..
                } => recipient.clone(),
                other => panic!("unexpected workflow {other:?}"),
            }
        };

        // Alice reads her own sent mail and replies: it goes to bobby.
        host.process_command(sid, Command::GoMail).await.unwrap();
        host.process_command(
            sid,
            Command::ReadForward {
                after: Some(sent.as_i64()),
            },
        )
        .await
        .unwrap();
        say(&host, sid, "E again").await;
        assert_eq!(staged_recipient(host.clone(), sid).await, Some(bob.clone()));

        // Bobby replies to alice.
        host.process_command(bob_sid, Command::GoMail)
            .await
            .unwrap();
        host.process_command(
            bob_sid,
            Command::ReadForward {
                after: Some(sent.as_i64()),
            },
        )
        .await
        .unwrap();
        say(&host, bob_sid, "E thanks").await;
        assert_eq!(staged_recipient(host.clone(), bob_sid).await, Some(alice));
    }

    /// F-014: `.FF` in Mail reports the unread count it skipped and parks the
    /// pointer on the newest mail addressed to the user, not mail they sent.
    #[tokio::test]
    async fn fast_forward_in_mail_counts_and_ignores_sent_mail() {
        let (host, _tmp) = make_host().await;
        let sid = host.create_session("test").await.unwrap();
        let alice = Username::new("alice").unwrap();
        register_and_login(&host, sid, &alice, &random_test_password()).await;
        let (_, bob) = second_user(&host, "bobby").await;
        let uid = user_id_of(&host, &alice).await;
        let mut to_me = vec![];
        for body in ["one", "two", "three"] {
            to_me.push(
                host.db
                    .post_direct(&bob, &alice, body, Timestamp::now())
                    .await
                    .unwrap(),
            );
        }
        // Alice's own, newer, sent mail.
        host.db
            .post_direct(&alice, &bob, "mine", Timestamp::now())
            .await
            .unwrap();

        host.process_command(sid, Command::GoMail).await.unwrap();
        let before = host
            .db
            .unread_direct_count(&alice, uid, MAIL_ROOM_ID)
            .await
            .unwrap();
        // Three messages, alice's own sent mail, and the welcome mail.
        assert!(before >= 4, "{before}");
        let text = shown(
            host.process_command(sid, Command::FastForward)
                .await
                .unwrap(),
        );
        assert!(
            text.contains(&format!("{before} unread skipped")),
            "{text:?}"
        );
        assert_eq!(
            host.db.get_last_read(uid, MAIL_ROOM_ID).await.unwrap(),
            Some(*to_me.last().unwrap())
        );
        // Only the sent message is still "unread".
        let after = host
            .db
            .unread_direct_count(&alice, uid, MAIL_ROOM_ID)
            .await
            .unwrap();
        assert_eq!(after, 1);
    }

    /// F-015: an explicit `R <id>` never advances the read pointer.
    #[tokio::test]
    async fn r_with_an_id_does_not_advance_the_read_pointer() {
        let (host, _tmp) = make_host().await;
        let sid = host.create_session("test").await.unwrap();
        register_and_login(
            &host,
            sid,
            &Username::new("alice").unwrap(),
            &random_test_password(),
        )
        .await;
        let ids = post_all(&host, sid, &["a", "b", "c", "d"]).await;
        let (bob_sid, bob) = second_user(&host, "bobby").await;
        let uid = user_id_of(&host, &bob).await;

        host.process_command(
            bob_sid,
            Command::ReadForward {
                after: Some(ids[0]),
            },
        )
        .await
        .unwrap();
        let pointer = host.db.get_last_read(uid, RoomId::new(1)).await.unwrap();
        assert_eq!(pointer, Some(MessageId::new(ids[0])));

        let t = shown(say(&host, bob_sid, &format!("R {}", ids[3])).await);
        assert!(t.contains('d'), "{t:?}");
        assert_eq!(
            host.db.get_last_read(uid, RoomId::new(1)).await.unwrap(),
            pointer,
            "an explicit jump must not move the pointer"
        );
        // Stepping still advances it.
        say(&host, bob_sid, "F").await;
        let _ = say(&host, bob_sid, "R").await;
        assert!(host.db.get_last_read(uid, RoomId::new(1)).await.unwrap() >= pointer);
    }

    /// F-036: `R <id>` for a deleted or blocked id falls back to the nearest
    /// earlier visible message and says so.
    #[tokio::test]
    async fn r_with_an_unavailable_id_falls_back_with_a_notice() {
        let (host, _tmp) = make_host().await;
        let sid = host.create_session("test").await.unwrap();
        let alice = Username::new("alice").unwrap();
        register_and_login(&host, sid, &alice, &random_test_password()).await;
        let (_, bob) = second_user(&host, "bobby").await;
        let ids = post_all(&host, sid, &["first", "second", "third"]).await;
        let blocked_id = host
            .db
            .post_to_room(RoomId::new(1), &bob, "from bobby", Timestamp::now())
            .await
            .unwrap()
            .as_i64();
        host.process_command(
            sid,
            Command::ReadForward {
                after: Some(ids[0]),
            },
        )
        .await
        .unwrap();

        // Deleted.
        MessageStore::delete(&host.db, MessageId::new(ids[1]))
            .await
            .unwrap();
        let t = shown(say(&host, sid, &format!("R {}", ids[1])).await);
        assert!(
            t.contains(&format!("#{} is not available", ids[1])) && t.contains("first"),
            "{t:?}"
        );
        assert!(workflow_is_reading(&host, sid).await);

        // Blocked sender.
        host.process_command(
            sid,
            Command::BlockUser {
                target: bob.clone(),
                force: Some(true),
            },
        )
        .await
        .unwrap();
        let t = shown(say(&host, sid, &format!("R {blocked_id}")).await);
        assert!(
            t.contains(&format!("#{blocked_id} is not available")) && t.contains("third"),
            "{t:?}"
        );
        assert!(!t.contains("from bobby"));

        // Existing, visible id: no notice.
        let t = shown(say(&host, sid, &format!("R {}", ids[2])).await);
        assert!(t.contains("third") && !t.contains("not available"), "{t:?}");
    }

    /// F-035: every staging path rejects an empty or oversized draft the same
    /// way, and a read-only room for a plain user.
    #[tokio::test]
    async fn staging_paths_share_one_set_of_checks() {
        let (host, _tmp) = make_host().await;
        let sid = host.create_session("test").await.unwrap();
        register_and_login(
            &host,
            sid,
            &Username::new("alice").unwrap(),
            &random_test_password(),
        )
        .await;
        let big = "x".repeat(Message::CONTENT_MAX_LEN + 1);

        // Inline E.
        let r = host
            .process_command(
                sid,
                Command::EnterMessage {
                    body: Some(big.clone()),
                },
            )
            .await
            .unwrap();
        assert!(matches!(r, Response::Error(_)), "{r:?}");
        // Prompted E.
        host.process_command(sid, Command::EnterMessage { body: None })
            .await
            .unwrap();
        let r = say(&host, sid, &big).await;
        assert!(matches!(r, Response::Error(_)), "{r:?}");
        let r = say(&host, sid, "   ").await;
        assert!(shown(r).contains("cannot be empty"));
        host.process_command(sid, Command::Cancel).await.unwrap();
        // Reading-mode E <text>.
        let ids = post_all(&host, sid, &["first"]).await;
        host.process_command(
            sid,
            Command::ReadForward {
                after: Some(ids[0]),
            },
        )
        .await
        .unwrap();
        let r = say(&host, sid, &format!("E {big}")).await;
        assert!(matches!(r, Response::Error(_)), "{r:?}");
        assert!(workflow_is_reading(&host, sid).await);
    }

    /// F-016: two concurrent confirmations post exactly once.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_confirmations_post_exactly_once() {
        for round in 0..5 {
            let (host, _tmp) = make_host().await;
            let sid = host.create_session("test").await.unwrap();
            register_and_login(
                &host,
                sid,
                &Username::new("alice").unwrap(),
                &random_test_password(),
            )
            .await;
            let body = format!("once-{round}");
            host.process_command(
                sid,
                Command::EnterMessage {
                    body: Some(body.clone()),
                },
            )
            .await
            .unwrap();
            let a = tokio::spawn({
                let h = host.clone();
                async move { say(&h, sid, ".").await }
            });
            let b = tokio::spawn({
                let h = host.clone();
                async move { say(&h, sid, ".").await }
            });
            let (a, b) = (a.await.unwrap(), b.await.unwrap());
            drop((a, b));
            let all = MessageStore::list_in_room(&host.db, RoomId::new(1), None, 100)
                .await
                .unwrap();
            let n = all.messages.iter().filter(|m| m.content == body).count();
            assert_eq!(n, 1, "round {round}: posted {n} times");
        }
    }
}
