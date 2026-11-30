//! Test-time `Host` for plugin unit tests.
//!
//! [`MockHost`] is a minimal `Host` implementation plugin authors
//! can use to drive their plugins through deterministic scenarios
//! in unit tests. It tracks created sessions, records calls, and
//! lets tests script the responses to `process_command`.
//!
//! ## Example
//!
//! ```
//! use bbs_plugin_api::{Host, Command, Response};
//! use bbs_plugin_api::testing::MockHost;
//! use std::sync::Arc;
//!
//! # async fn example() {
//! let mock = Arc::new(MockHost::new());
//! mock.set_response_for(
//!     |c| matches!(c, Command::Logout),
//!     Response::LoggedOut,
//! );
//! let session = mock.create_session("cli").await.unwrap();
//! let resp = mock.process_command(session, Command::Logout).await.unwrap();
//! assert_eq!(resp, Response::LoggedOut);
//! # }
//! ```
//!
//! `MockHost` is intentionally simple — there's no expectation
//! framework, no fluent assertions, just a thread-safe handle that
//! plugin tests use to set up state and inspect what happened.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use tokio::sync::broadcast;

use crate::advert::AdvertBus;
use crate::command::{Command, Response};
use crate::error::HostError;
use crate::event::DomainEvent;
use crate::identity::{SessionId, Username};
use crate::permissions::{PermissionCtx, PermissionLevel};
use crate::{Host, MeshKeyRequest};

/// Type alias for a command-matcher predicate. A boxed `Fn` so
/// matchers can capture state.
type CommandMatcher = Box<dyn Fn(&Command) -> bool + Send + Sync>;

/// A scripted `Host` for plugin tests.
///
/// `MockHost` implements [`Host`] with deterministic, in-memory
/// behaviour. Use it like this:
///
/// 1. Construct: `let mock = Arc::new(MockHost::new());`
/// 2. Optionally script responses: `mock.set_response_for(...)`
/// 3. Pass `mock.clone()` (as `Arc<dyn Host>`) to your plugin's
///    `init`.
/// 4. Drive your plugin in the test.
/// 5. Inspect what happened: `mock.commands_received()`, etc.
pub struct MockHost {
    next_session_id: AtomicU64,
    state: Mutex<MockHostState>,
    events: broadcast::Sender<DomainEvent>,
    advert_bus: Arc<AdvertBus>,
    /// Call counters for the location-related `Host` accessors, exposed via
    /// [`MockHost::node_location_call_count`] /
    /// [`MockHost::share_location_in_advert_call_count`] /
    /// [`MockHost::advert_location_state_call_count`]. Lets a test prove a
    /// code path calls the single atomic `advert_location_state()` snapshot
    /// instead of the two separate, independently-lockable accessors — the
    /// distinction that closed supply-drop-bbs / #226 (a `BbsHost`-specific
    /// race; `MockHost` itself stores both fields in one already-atomic
    /// `Mutex<MockHostState>`, so these counters test *call-site discipline*,
    /// not this mock's own storage).
    node_location_calls: AtomicU64,
    share_location_in_advert_calls: AtomicU64,
    advert_location_state_calls: AtomicU64,
}

/// A Meshtastic call recorded by [`MockHost`] once
/// [`MockHost::script_meshtastic`] is used.
#[derive(Debug, Clone, PartialEq)]
pub enum MockMeshtasticCall {
    /// `admin_set_meshtastic_lora` with this config.
    SetLora(crate::admin::MeshtasticLoRaConfig),
    /// `admin_set_meshtastic_auto_apply` with this radio section.
    SetAutoApply(crate::admin::MeshtasticAutoApplyRadio),
}

struct MockHostState {
    /// Live sessions and their bound usernames (if any).
    sessions: Vec<MockSession>,
    /// Scripted responses, evaluated in order; first match wins.
    responses: Vec<(CommandMatcher, Response)>,
    /// Default response when no scripted matcher matches.
    default_response: Response,
    /// Every command that has been dispatched, in order.
    commands_received: Vec<(SessionId, Command)>,
    /// Artificial delay applied inside `process_command` before recording and
    /// responding, to exercise slow-host / backpressure paths. Zero by default.
    process_delay: Duration,
    /// Every `admin_remove_meshcore_contact` call, in order — lets tests
    /// verify the *correct* pubkey was passed, not just that a removal
    /// error was swallowed (both the argument and whether it was called at
    /// all are otherwise invisible to a caller that only inspects the HTTP
    /// response, since this feature's own admin actions are best-effort).
    removed_meshcore_contacts: Vec<[u8; 32]>,
    /// Every `admin_remove_meshtastic_favorite` call, in order — same
    /// rationale as `removed_meshcore_contacts`.
    removed_meshtastic_favorites: Vec<u32>,
    /// `Some` once a test calls [`MockHost::script_meshtastic`]: the mock then
    /// acts as a connected Meshtastic transport whose snapshot reports this
    /// LoRa config (`None` inside = not reported yet). `None` (the default)
    /// answers the Meshtastic admin calls with `NotSupported`, as before.
    meshtastic_snapshot_lora: Option<Option<crate::admin::MeshtasticLoRaConfig>>,
    /// Every Meshtastic LoRa write and auto-apply update, in call order.
    meshtastic_calls: Vec<MockMeshtasticCall>,
    /// What `admin_account_level` answers per username, set with
    /// [`MockHost::set_account_level`]. An unscripted username answers
    /// `None`, as a real host does for an account it doesn't have.
    account_levels: std::collections::HashMap<String, Option<PermissionLevel>>,
    /// The MeshCore transport's key-ops channel, captured by
    /// `register_mesh_key_ops` when a real transport (e.g. `MeshTransport`)
    /// registers itself against this mock during a test. `None` until then.
    /// Exposed via [`MockHost::mesh_key_tx`] so a test can send a
    /// `MeshKeyRequest` (e.g. `RemoveContact`) directly into the transport's
    /// own `key_rx` handler — the same channel `BbsHost::admin_remove_meshcore_contact`
    /// routes through in production, unlike this mock's own short-circuiting
    /// override of that method (which never touches this channel at all).
    mesh_key_tx: Option<tokio::sync::mpsc::Sender<MeshKeyRequest>>,
    /// GPS coordinates returned by `node_location()`. Set via
    /// [`MockHost::set_location`]. `None` by default, matching the trait's
    /// own default.
    location: Option<(f64, f64)>,
    /// Value returned by `share_location_in_advert()`. Set via
    /// [`MockHost::set_location`] or [`MockHost::set_share_location_in_advert`].
    /// `true` by default, matching the trait's own default.
    share_location_in_advert: bool,
    /// Value returned by `mesh_node_name()`. Set via
    /// [`MockHost::set_node_name`]. `None` by default, matching the trait's
    /// own default.
    node_name: Option<String>,
}

#[derive(Debug, Clone)]
struct MockSession {
    id: SessionId,
    /// Recorded for future inspection helpers (e.g., a
    /// `session_transport(id)` accessor for tests verifying
    /// transport routing). Not currently read; the dead-code
    /// allow is intentional to keep the test fixture's surface
    /// stable across additions.
    #[allow(dead_code)]
    transport: &'static str,
    user: Option<Username>,
    level: PermissionLevel,
    alive: bool,
}

impl Default for MockHost {
    fn default() -> Self {
        Self::new()
    }
}

impl MockHost {
    /// Construct a fresh mock with no sessions and a default
    /// response of `Response::Text("(unscripted)")`.
    #[must_use]
    pub fn new() -> Self {
        // Capacity 64 is enough for any reasonable test; tests
        // doing high-volume event work can construct their own
        // channel and assert on lag explicitly.
        let (tx, _rx) = broadcast::channel(64);
        Self {
            next_session_id: AtomicU64::new(1),
            state: Mutex::new(MockHostState {
                sessions: Vec::new(),
                responses: Vec::new(),
                default_response: Response::Text("(unscripted)".to_owned()),
                commands_received: Vec::new(),
                process_delay: Duration::ZERO,
                removed_meshcore_contacts: Vec::new(),
                removed_meshtastic_favorites: Vec::new(),
                meshtastic_snapshot_lora: None,
                meshtastic_calls: Vec::new(),
                account_levels: std::collections::HashMap::new(),
                mesh_key_tx: None,
                location: None,
                share_location_in_advert: true,
                node_name: None,
            }),
            events: tx,
            advert_bus: Arc::new(AdvertBus::new()),
            node_location_calls: AtomicU64::new(0),
            share_location_in_advert_calls: AtomicU64::new(0),
            advert_location_state_calls: AtomicU64::new(0),
        }
    }

    /// Number of times `node_location()` has been called on this mock.
    #[must_use]
    pub fn node_location_call_count(&self) -> u64 {
        self.node_location_calls.load(Ordering::Relaxed)
    }

    /// Number of times `share_location_in_advert()` has been called on this mock.
    #[must_use]
    pub fn share_location_in_advert_call_count(&self) -> u64 {
        self.share_location_in_advert_calls.load(Ordering::Relaxed)
    }

    /// Number of times `advert_location_state()` has been called on this mock.
    #[must_use]
    pub fn advert_location_state_call_count(&self) -> u64 {
        self.advert_location_state_calls.load(Ordering::Relaxed)
    }

    /// Pre-create a session with a bound user at a specific
    /// permission level. Useful for tests that want to skip the
    /// login flow.
    pub fn with_authenticated_session(
        &self,
        transport: &'static str,
        user: Username,
        level: PermissionLevel,
    ) -> SessionId {
        let id = SessionId::__internal_new(self.next_session_id.fetch_add(1, Ordering::SeqCst));
        let mut state = self.state.lock().expect("mock poisoned");
        state.sessions.push(MockSession {
            id,
            transport,
            user: Some(user),
            level,
            alive: true,
        });
        id
    }

    /// Script what [`Host::admin_account_level`] answers for `username`:
    /// `Some(level)` for an account in good standing, `None` for one that
    /// may not hold a session.
    pub fn set_account_level(&self, username: &str, level: Option<PermissionLevel>) {
        self.state
            .lock()
            .expect("mock poisoned")
            .account_levels
            .insert(username.to_owned(), level);
    }

    /// Script a response for any command matching `matcher`.
    /// Matchers are evaluated in the order they were added; the
    /// first match wins. If no matcher matches, the
    /// `default_response` is used.
    pub fn set_response_for<F>(&self, matcher: F, response: Response)
    where
        F: Fn(&Command) -> bool + Send + Sync + 'static,
    {
        let mut state = self.state.lock().expect("mock poisoned");
        state.responses.push((Box::new(matcher), response));
    }

    /// Replace the default response (used when no scripted matcher
    /// matches).
    pub fn set_default_response(&self, response: Response) {
        let mut state = self.state.lock().expect("mock poisoned");
        state.default_response = response;
    }

    /// Make `process_command` sleep `delay` before recording and responding.
    /// Lets tests model a slow host to exercise the transport's command-queue
    /// backpressure without dropping or reordering. Defaults to zero (no delay).
    pub fn set_process_delay(&self, delay: Duration) {
        self.state.lock().expect("mock poisoned").process_delay = delay;
    }

    /// Configure the coordinates `node_location()` returns and whether
    /// `share_location_in_advert()` reports them as shareable — the two
    /// settings a transport reads together to decide what (if anything) to
    /// push to the radio/device on connect.
    pub fn set_location(&self, location: Option<(f64, f64)>, share_in_advert: bool) {
        let mut state = self.state.lock().expect("mock poisoned");
        state.location = location;
        state.share_location_in_advert = share_in_advert;
    }

    /// Flip the advert-sharing preference without changing the configured
    /// coordinates. The `Host` trait impl below delegates to this so the
    /// two can't drift.
    pub fn set_share_location_in_advert(&self, share: bool) {
        self.state
            .lock()
            .expect("mock poisoned")
            .share_location_in_advert = share;
    }

    /// Configure the value `mesh_node_name()` returns — the name the mesh
    /// transport pushes to the radio via `SetAdvertName` on connect.
    ///
    /// Unlike the real `Host` trait's documented contract ("already
    /// truncated to a MeshCore-safe length"), this echoes `name` back
    /// verbatim, untruncated — deliberately, so a test can inject an
    /// over-length name to exercise the transport's own defensive
    /// re-truncation at the actual advert-send call sites, rather than
    /// having the mock silently pre-truncate and mask a regression there.
    pub fn set_node_name(&self, name: Option<String>) {
        self.state.lock().expect("mock poisoned").node_name = name;
    }

    /// Inspect the commands that have been dispatched, in order.
    /// Returns owned clones — the mock keeps its own record.
    #[must_use]
    pub fn commands_received(&self) -> Vec<(SessionId, Command)> {
        self.state
            .lock()
            .expect("mock poisoned")
            .commands_received
            .clone()
    }

    /// Emit a domain event to subscribers. Tests use this to
    /// drive event-consumer plugins.
    ///
    /// # Errors
    ///
    /// Propagates the broadcast send error if there are no
    /// subscribers (`broadcast::error::SendError`). For tests
    /// where you don't care, ignore the result.
    pub fn emit_event(
        &self,
        event: DomainEvent,
    ) -> Result<usize, broadcast::error::SendError<DomainEvent>> {
        self.events.send(event)
    }

    /// Every `admin_remove_meshcore_contact` pubkey passed so far, in order.
    #[must_use]
    pub fn removed_meshcore_contacts(&self) -> Vec<[u8; 32]> {
        self.state
            .lock()
            .expect("mock poisoned")
            .removed_meshcore_contacts
            .clone()
    }

    /// Every `admin_remove_meshtastic_favorite` node_num passed so far, in order.
    #[must_use]
    pub fn removed_meshtastic_favorites(&self) -> Vec<u32> {
        self.state
            .lock()
            .expect("mock poisoned")
            .removed_meshtastic_favorites
            .clone()
    }

    /// Act as a connected Meshtastic transport: the snapshot reports `lora`
    /// (`None` = the radio hasn't reported its LoRa config yet), and LoRa
    /// writes and auto-apply updates succeed and are recorded for
    /// [`MockHost::meshtastic_calls`].
    pub fn script_meshtastic(&self, lora: Option<crate::admin::MeshtasticLoRaConfig>) {
        self.state
            .lock()
            .expect("mock poisoned")
            .meshtastic_snapshot_lora = Some(lora);
    }

    /// Every Meshtastic LoRa write and auto-apply update so far, in order.
    #[must_use]
    pub fn meshtastic_calls(&self) -> Vec<MockMeshtasticCall> {
        self.state
            .lock()
            .expect("mock poisoned")
            .meshtastic_calls
            .clone()
    }

    /// The MeshCore transport's key-ops channel, if a real transport has
    /// called `register_mesh_key_ops` against this mock (e.g. after
    /// `MeshTransport::start`). Lets a test drive `key_rx`'s handler
    /// directly — send a `MeshKeyRequest` here and await its `reply` —
    /// exercising the real transport-level TOCTOU re-checks that this
    /// mock's own `admin_remove_meshcore_contact` override bypasses
    /// entirely (it short-circuits and never touches this channel).
    #[must_use]
    pub fn mesh_key_tx(&self) -> Option<tokio::sync::mpsc::Sender<MeshKeyRequest>> {
        self.state
            .lock()
            .expect("mock poisoned")
            .mesh_key_tx
            .clone()
    }
}

#[async_trait]
impl Host for MockHost {
    async fn process_command(
        &self,
        session: SessionId,
        cmd: Command,
    ) -> Result<Response, HostError> {
        // Read the configured delay without holding the lock across the await,
        // then sleep to model a slow host (used by backpressure tests).
        let delay = self.state.lock().expect("mock poisoned").process_delay;
        if !delay.is_zero() {
            tokio::time::sleep(delay).await;
        }

        let mut state = self.state.lock().expect("mock poisoned");

        // Verify the session is known.
        if !state.sessions.iter().any(|s| s.id == session && s.alive) {
            return Err(HostError::UnknownSession(session));
        }

        state.commands_received.push((session, cmd.clone()));

        for (matcher, response) in &state.responses {
            if matcher(&cmd) {
                return Ok(response.clone());
            }
        }
        Ok(state.default_response.clone())
    }

    async fn create_session(&self, transport: &'static str) -> Result<SessionId, HostError> {
        let id = SessionId::__internal_new(self.next_session_id.fetch_add(1, Ordering::SeqCst));
        let mut state = self.state.lock().expect("mock poisoned");
        state.sessions.push(MockSession {
            id,
            transport,
            user: None,
            level: PermissionLevel::Unvalidated,
            alive: true,
        });
        let _ = self.events.send(DomainEvent::SessionCreated {
            session: id,
            transport: transport.to_owned(),
        });
        Ok(id)
    }

    async fn end_session(&self, session: SessionId) -> Result<(), HostError> {
        let mut state = self.state.lock().expect("mock poisoned");
        for s in &mut state.sessions {
            if s.id == session {
                s.alive = false;
            }
        }
        let _ = self.events.send(DomainEvent::SessionEnded {
            session,
            reason: "test mock end_session".to_owned(),
        });
        Ok(())
    }

    async fn permission_ctx(&self, session: SessionId) -> Result<PermissionCtx, HostError> {
        let state = self.state.lock().expect("mock poisoned");
        let s = state
            .sessions
            .iter()
            .find(|s| s.id == session && s.alive)
            .ok_or(HostError::UnknownSession(session))?;
        Ok(PermissionCtx::__internal_new(s.id, s.user.clone(), s.level))
    }

    fn events(&self) -> broadcast::Receiver<DomainEvent> {
        self.events.subscribe()
    }

    fn advert_bus(&self) -> Arc<AdvertBus> {
        Arc::clone(&self.advert_bus)
    }

    fn node_location(&self) -> Option<(f64, f64)> {
        self.node_location_calls.fetch_add(1, Ordering::Relaxed);
        self.state.lock().expect("mock poisoned").location
    }

    fn set_node_location(&self, location: Option<(f64, f64)>) {
        self.state.lock().expect("mock poisoned").location = location;
    }

    fn share_location_in_advert(&self) -> bool {
        self.share_location_in_advert_calls
            .fetch_add(1, Ordering::Relaxed);
        self.state
            .lock()
            .expect("mock poisoned")
            .share_location_in_advert
    }

    fn set_share_location_in_advert(&self, share: bool) {
        // Inherent methods take priority over trait methods in Rust's method
        // resolution, so this calls MockHost::set_share_location_in_advert
        // (above), not itself — no recursion.
        self.set_share_location_in_advert(share);
    }

    fn advert_location_state(&self) -> Option<(f64, f64, bool)> {
        self.advert_location_state_calls
            .fetch_add(1, Ordering::Relaxed);
        let guard = self.state.lock().expect("mock poisoned");
        let (lat, lon) = guard.location?;
        Some((lat, lon, guard.share_location_in_advert))
    }

    fn mesh_node_name(&self) -> Option<String> {
        self.state.lock().expect("mock poisoned").node_name.clone()
    }

    /// Stores the sender, unlike the trait's default no-op body — so a test
    /// starting a real transport (e.g. `MeshTransport::start`) against this
    /// mock can retrieve it via [`MockHost::mesh_key_tx`] and drive the
    /// transport's `key_rx` handler directly.
    fn register_mesh_key_ops(&self, sender: tokio::sync::mpsc::Sender<MeshKeyRequest>) {
        self.state.lock().expect("mock poisoned").mesh_key_tx = Some(sender);
    }

    /// Records the pubkey and succeeds, unlike the trait's default
    /// `NotSupported` body — so tests exercising a delete/removal flow can
    /// assert the *correct* pubkey was actually passed via
    /// [`MockHost::removed_meshcore_contacts`], not just that a removal
    /// error was silently swallowed by a caller that only inspects the
    /// HTTP-visible outcome (found by the Phase 6 hostile audit's Hostile
    /// QA persona: the default `NotSupported` body made two removal tests
    /// pass for the wrong reason).
    async fn admin_remove_meshcore_contact(&self, pubkey: [u8; 32]) -> Result<(), HostError> {
        self.state
            .lock()
            .expect("mock poisoned")
            .removed_meshcore_contacts
            .push(pubkey);
        Ok(())
    }

    /// Scripted by [`MockHost::script_meshtastic`]; `NotSupported` otherwise.
    async fn admin_get_meshtastic_snapshot(
        &self,
    ) -> Result<crate::admin::MeshtasticDeviceSnapshot, HostError> {
        match &self
            .state
            .lock()
            .expect("mock poisoned")
            .meshtastic_snapshot_lora
        {
            Some(lora) => Ok(crate::admin::MeshtasticDeviceSnapshot {
                lora: lora.clone(),
                ..Default::default()
            }),
            None => Err(HostError::NotSupported(
                "admin_get_meshtastic_snapshot".into(),
            )),
        }
    }

    /// Recorded once scripted by [`MockHost::script_meshtastic`].
    async fn admin_set_meshtastic_lora(
        &self,
        config: crate::admin::MeshtasticLoRaConfig,
    ) -> Result<(), HostError> {
        let mut st = self.state.lock().expect("mock poisoned");
        if st.meshtastic_snapshot_lora.is_none() {
            return Err(HostError::NotSupported("admin_set_meshtastic_lora".into()));
        }
        st.meshtastic_calls
            .push(MockMeshtasticCall::SetLora(config));
        Ok(())
    }

    /// Recorded once scripted by [`MockHost::script_meshtastic`].
    async fn admin_set_meshtastic_auto_apply(
        &self,
        radio: crate::admin::MeshtasticAutoApplyRadio,
    ) -> Result<(), HostError> {
        let mut st = self.state.lock().expect("mock poisoned");
        if st.meshtastic_snapshot_lora.is_none() {
            return Err(HostError::NotSupported(
                "admin_set_meshtastic_auto_apply".into(),
            ));
        }
        st.meshtastic_calls
            .push(MockMeshtasticCall::SetAutoApply(radio));
        Ok(())
    }

    /// [`admin_remove_meshcore_contact`](Self::admin_remove_meshcore_contact)'s
    /// Meshtastic sibling.
    async fn admin_remove_meshtastic_favorite(&self, node_num: u32) -> Result<(), HostError> {
        self.state
            .lock()
            .expect("mock poisoned")
            .removed_meshtastic_favorites
            .push(node_num);
        Ok(())
    }

    /// Answers from [`MockHost::set_account_level`]; `None` when unscripted.
    async fn admin_account_level(
        &self,
        username: &str,
    ) -> Result<Option<PermissionLevel>, HostError> {
        Ok(self
            .state
            .lock()
            .expect("mock poisoned")
            .account_levels
            .get(username)
            .copied()
            .flatten())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn create_and_end_session_round_trip() {
        let mock = MockHost::new();
        let id = mock.create_session("cli").await.unwrap();
        // session known → permission ctx works
        let ctx = mock.permission_ctx(id).await.unwrap();
        assert_eq!(ctx.session(), id);
        assert_eq!(ctx.level(), PermissionLevel::Unvalidated);
        assert!(ctx.username().is_none());

        mock.end_session(id).await.unwrap();
        // session ended → permission ctx errors
        let err = mock.permission_ctx(id).await.unwrap_err();
        assert!(matches!(err, HostError::UnknownSession(_)));
    }

    #[tokio::test]
    async fn unknown_session_errors_on_command() {
        let mock = MockHost::new();
        let bogus = SessionId::__internal_new(99_999);
        let err = mock
            .process_command(bogus, Command::Logout)
            .await
            .unwrap_err();
        assert!(matches!(err, HostError::UnknownSession(_)));
    }

    #[tokio::test]
    async fn scripted_response_matches() {
        let mock = MockHost::new();
        let id = mock.create_session("cli").await.unwrap();

        mock.set_response_for(|c| matches!(c, Command::Logout), Response::LoggedOut);

        let resp = mock.process_command(id, Command::Logout).await.unwrap();
        assert_eq!(resp, Response::LoggedOut);

        // Unmatched falls through to default.
        let resp = mock
            .process_command(id, Command::Help { topic: None })
            .await
            .unwrap();
        assert!(matches!(resp, Response::Text(_)));

        // The mock recorded both commands.
        let received = mock.commands_received();
        assert_eq!(received.len(), 2);
        assert_eq!(received[0].0, id);
        assert!(matches!(received[0].1, Command::Logout));
    }

    #[tokio::test]
    async fn pre_authenticated_session_helper() {
        let mock = MockHost::new();
        let user = Username::new("alice").unwrap();
        let id = mock.with_authenticated_session("test", user.clone(), PermissionLevel::Sysop);
        let ctx = mock.permission_ctx(id).await.unwrap();
        assert_eq!(ctx.username(), Some(&user));
        assert_eq!(ctx.level(), PermissionLevel::Sysop);
    }

    #[tokio::test]
    async fn events_fan_out_to_subscribers() {
        let mock = MockHost::new();
        let mut rx1 = mock.events();
        let mut rx2 = mock.events();

        let id = mock.create_session("cli").await.unwrap();

        // create_session emits a SessionCreated event.
        let ev = rx1.recv().await.unwrap();
        assert!(matches!(
            ev,
            DomainEvent::SessionCreated { session, .. } if session == id
        ));
        let ev = rx2.recv().await.unwrap();
        assert!(matches!(
            ev,
            DomainEvent::SessionCreated { session, .. } if session == id
        ));
    }
}
