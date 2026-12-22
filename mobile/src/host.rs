//! Mobile host (W3-host + W5-rust-host): this device registers with the relay
//! and accepts incoming sessions, so another device can connect to THIS phone
//! and see its screen.
//!
//! ## Lifecycle (W3-host additions)
//!
//! * `go_online` — re-runnable: aborts any previous accept loop, registers a
//!   fresh Node, generates a new OTP, stores [`HostState`].
//! * `go_offline` — cancels the accept loop, drops the Node, calls `stop_host`.
//! * `new_password` — rotates the OTP in-place (`Arc<Mutex<String>>`), emits
//!   `host-password`.
//! * `respond_request` — resolves the per-incoming approval oneshot (feeds the
//!   `session-request` / `respond_request` race, `approvals.rs`). Auto-deny fires after 30 s.
//! * `disconnect_session` — kicks an active peer by `sid`.
//! * `open_a11y_settings` / `a11y_enabled` — plugin passthrough (unchanged).
//!
//! ## Codecs and stream size
//!
//! * Every session probes the phone's encoders (`PulsarVideo::host_encoder_caps`, Kotlin
//!   `HostEncoder.probeCodecs`) and advertises them in `StreamCaps` like the desktop host:
//!   `av1` / `h265` from hardware encoders, `h264` always, best first. The screen goes out
//!   as the one display (real size + refresh). `host_codecs` returns the same list to JS.
//! * The client's resolution / fps / bitrate request is honoured up to what the chosen
//!   encoder supports (`HostEncoder.plan`); a re-request changes the bitrate live and
//!   rebuilds the encoder for a new codec / size / fps (`PulsarVideoPlugin.startCapture`).
//!
//! ## Events emitted (Rust → JS)
//!
//! | Event | Payload |
//! |---|---|
//! | `host-password` | `{password:String}` |
//! | `session-request` | `{reqId:u32, peer:String, hasPassword:bool, passwordUnchecked:bool, name:String?, id:String?}` |
//! | `session-request-closed` | `{reqId:u32}`: a connect or pairing request is over |
//! | `host-peer-connected` | `{sid:u32, peer:String}` |
//! | `host-peer-disconnected` | `{sid:u32}` |

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Emitter, Manager, Runtime};
use tauri_plugin_pulsar_video::PulsarVideoExt;
use tokio::sync::{oneshot, Notify};

use pulsar_core::input::held::HeldInput;
use pulsar_core::service::{
    accept, gen_password, media, need_password, recv_auth, reject, serve_with, AuthAttempt, DataHandlers,
    DataMsg, DisplayInfo, InputEvent, StreamCaps,
};
use crate::approvals::{self, NoProof, Passwords, Proof, Verdict};
use crate::client::parse_mode;
use crate::config::load_config;
use crate::guess_limit::{self, Source};
use crate::trust::AuthVia;

// ── Session ID counter ────────────────────────────────────────────────────────

/// Monotonically-increasing session ID. Each incoming connection gets a unique u32
/// so the JS side can track / kick individual peers.
static NEXT_SID: AtomicU32 = AtomicU32::new(1);

fn next_sid() -> u32 {
    NEXT_SID.fetch_add(1, Ordering::Relaxed)
}

/// Request ids (connect and pairing) are unique for the whole process: with one counter per
/// `HostState`, an answer to a request from before going offline could hit a new one.
static NEXT_REQ: AtomicU32 = AtomicU32::new(1);

// ── Active stream counter ─────────────────────────────────────────────────────

/// How many peer sessions are currently streaming. The native capture is only
/// stopped when the last session ends, so an overlapping reconnect never kills
/// a live MediaProjection+encoder that a freshly-connected session is using.
static ACTIVE_STREAMS: AtomicUsize = AtomicUsize::new(0);

// ── Host codec capabilities ──────────────────────────────────────────────────

/// Last result of the encoder probe (`PulsarVideo::host_encoder_caps`, Kotlin
/// `HostEncoder.probeCodecs`), kept so a failed later probe still advertises what this phone
/// was found to encode. `None` = never probed: the H.264-only fallback.
#[derive(Default)]
pub struct HostCaps {
    /// Ordered codec list, best first (av1 > h265 > h264, the desktop host's order).
    pub codecs: Mutex<Option<Vec<String>>>,
}

/// `host_codecs` return type.
#[derive(Serialize, Deserialize, Clone)]
pub struct HostCodecsResult {
    pub codecs: Vec<String>,
}

/// Order a raw codec list so that higher-quality codecs appear first.
///
/// Priority: AV1 > H.265/HEVC > H.264/AVC (the desktop host's caps order).  Unknown codecs
/// are appended in their original order after the known ones.
fn prioritise_codecs(raw: &[String]) -> Vec<String> {
    let mut av1: Vec<&String> = Vec::new();
    let mut h265: Vec<&String> = Vec::new();
    let mut h264: Vec<&String> = Vec::new();
    let mut other: Vec<&String> = Vec::new();

    for c in raw {
        let lower = c.to_lowercase();
        if lower == "av1" || lower == "video/av01" {
            av1.push(c);
        } else if lower == "h265" || lower == "hevc" || lower == "video/hevc" {
            h265.push(c);
        } else if lower == "h264" || lower == "avc" || lower == "video/avc" {
            h264.push(c);
        } else {
            other.push(c);
        }
    }

    let mut result: Vec<String> = Vec::new();
    for c in av1.iter().chain(h265.iter()).chain(h264.iter()).chain(other.iter()) {
        // Normalise: always use the short names the wire protocol and the JS
        // codec segment use ("h265", "h264", "av1").
        let normalised = normalise_codec_name(c);
        if !result.contains(&normalised) {
            result.push(normalised);
        }
    }

    // Guarantee at least h264 as a universal fallback.
    if !result.iter().any(|c| c == "h264") {
        result.push("h264".to_string());
    }

    result
}

/// Convert a raw codec name (MIME or short) to the canonical short name used
/// by `StreamReq::codec` and the JS segmented control.
fn normalise_codec_name(raw: &str) -> String {
    match raw.to_lowercase().as_str() {
        "video/av01" | "av01" => "av1".to_string(),
        "video/hevc" | "hevc" => "h265".to_string(),
        "video/avc" | "avc" => "h264".to_string(),
        other => other.to_string(),
    }
}

/// Probe what this phone can encode and the screen it shares, for one session's
/// `StreamCaps`: the codec list (best first, cached in [`HostCaps`]) and the screen as the
/// single advertised display (its real size and refresh rate, so the client offers a
/// "native" size and caps its fps to the panel, as it does for a desktop host's monitor).
/// A failed probe falls back to the cached list, else H.264 only, and no display.
fn probe_host_caps<R: Runtime>(app: &AppHandle<R>) -> (Vec<String>, Option<DisplayInfo>) {
    let probe = app.pulsar_video().host_encoder_caps().ok().filter(|c| c.ok);
    let state = app.state::<HostCaps>();
    let codecs = match &probe {
        Some(c) if !c.codecs.is_empty() => {
            let ordered = prioritise_codecs(&c.codecs);
            *state.codecs.lock().unwrap() = Some(ordered.clone());
            ordered
        }
        _ => cached_codecs(&state),
    };
    let display = probe.filter(|c| c.width > 0 && c.height > 0).map(|c| DisplayInfo {
        idx: 0,
        name: "Screen".to_string(),
        width: c.width,
        height: c.height,
        primary: true,
        refresh_hz: c.refresh_hz,
        ..Default::default()
    });
    (codecs, display)
}

/// The encoder codec list this phone advertises as a host (best first: AV1 > H.265 >
/// H.264, AV1/H.265 only from hardware encoders). Every session probes on its own; this
/// command lets the UI show the list.
///
/// JS: `invoke('host_codecs', {})` → `{codecs: string[]}`
#[tauri::command]
pub async fn host_codecs<R: Runtime>(app: AppHandle<R>) -> Result<HostCodecsResult, String> {
    let (codecs, _) = probe_host_caps(&app);
    log::info!("pulsar host: codec list = {:?}", codecs);
    Ok(HostCodecsResult { codecs })
}

/// Read the cached probed codec list, or return the h264-only fallback when the
/// probe has not succeeded yet.
fn cached_codecs(caps: &HostCaps) -> Vec<String> {
    caps.codecs
        .lock()
        .unwrap()
        .clone()
        .unwrap_or_else(|| vec!["h264".to_string()])
}

/// Wire scroll (browser px, 100 per notch) → whole notches for the plugin's `hostScroll`,
/// which turns EVERY call into one ~0.6-screen accessibility swipe (and a new swipe cancels
/// the one still running). A hi-res wheel (Linux evdev `REL_WHEEL_HI_RES`, Windows
/// precision touchpad, Interception) sends ~8 × 12.5 px per notch: without this that was 8
/// overlapping swipes per notch instead of one. The sub-notch remainder carries (trunc keeps
/// the direction); a reversal drops the other direction's remainder. Both axes go to the
/// Kotlin `hostScroll`, which swipes horizontally for `dx` too.
#[derive(Default, Debug)]
struct ScrollNotches {
    x: f64,
    y: f64,
}

impl ScrollNotches {
    const NOTCH_PX: f64 = 100.0;

    /// Feed one (coalesced) wire delta; returns the whole notches to send, in wire px
    /// (multiples of 100, 0.0 = nothing yet).
    fn push(&mut self, dx: f64, dy: f64) -> (f64, f64) {
        fn axis(acc: &mut f64, d: f64) -> f64 {
            if !d.is_finite() || d == 0.0 {
                return 0.0;
            }
            if *acc != 0.0 && acc.signum() != d.signum() {
                *acc = 0.0;
            }
            *acc += d;
            // The 1e-9 nudge keeps float drift (8 × 12.5 summing to 99.999…) from holding
            // a notch back.
            let n = ((*acc + 1e-9_f64.copysign(*acc)) / ScrollNotches::NOTCH_PX).trunc();
            *acc -= n * ScrollNotches::NOTCH_PX;
            n * ScrollNotches::NOTCH_PX
        }
        (axis(&mut self.x, dx), axis(&mut self.y, dy))
    }
}

// ── Managed host state ────────────────────────────────────────────────────────

/// Per-peer kick handle. Notifying it causes the session task to exit cleanly.
pub(crate) struct PeerHandle {
    pub(crate) kick: Arc<Notify>,
    /// Control revoked: this session's input and clipboard are dropped (Settings → "Start new
    /// connections without control" seeds it; the connection list's control switch flips it).
    pub(crate) view_only: Arc<AtomicBool>,
    /// Control was just taken away: let go of the keys and buttons the session holds ([`next_input`]).
    control_lost: Arc<Notify>,
    /// The user blocked it by hand. Not set by "Start new connections without control": only this
    /// is kept when the device pairs.
    blocked: Arc<AtomicBool>,
    /// The client's static key.
    key: Option<[u8; 32]>,
    /// What the connection list shows (`PeerConnectedPayload`).
    peer: String,
    pq: bool,
}

/// How a new session of the device `key` starts: `(view_only, blocked)`. `by_user`: the user
/// blocked this paired device. A device with a live session that only watches must not get control
/// by opening one more, unless the user tapped Allow for the new one.
fn start_control(
    peers: &HashMap<u32, PeerHandle>,
    key: Option<&[u8; 32]>,
    via: AuthVia,
    by_user: bool,
    start_view_only: bool,
) -> (bool, bool) {
    let live = |flag: fn(&PeerHandle) -> &AtomicBool| {
        via != AuthVia::Operator
            && key.is_some_and(|k| peers.values().any(|p| p.key.as_ref() == Some(k) && flag(p).load(Ordering::Relaxed)))
    };
    (by_user || start_view_only || live(|p| &p.view_only), by_user || live(|p| &p.blocked))
}

/// The device `key` pairs: a block the user set by hand on any of its sessions (`own`: on the one
/// that asks) covers all of them from now on. `None` = no block, else the sessions changed.
fn spread_block(peers: &HashMap<u32, PeerHandle>, key: &[u8; 32], own: bool) -> Option<Vec<u32>> {
    let blocked = |p: &PeerHandle| p.key.as_ref() == Some(key) && p.blocked.load(Ordering::Relaxed);
    (own || peers.values().any(blocked)).then(|| set_control(peers, None, Some(key), false))
}

/// Allow or block the control of the session `sid`, and of every session of the device `key`.
/// The ones changed.
fn set_control(
    peers: &HashMap<u32, PeerHandle>,
    sid: Option<u32>,
    key: Option<&[u8; 32]>,
    allow: bool,
) -> Vec<u32> {
    peers
        .iter()
        .filter(|(s, p)| Some(**s) == sid || key.is_some_and(|k| p.key.as_ref() == Some(k)))
        .map(|(s, p)| {
            p.view_only.store(!allow, Ordering::Relaxed);
            p.blocked.store(!allow, Ordering::Relaxed);
            if !allow {
                p.control_lost.notify_one();
            }
            *s
        })
        .collect()
}

/// The keys and buttons each session (by `sid`) holds down on this phone.
type HeldBySession = Mutex<HashMap<u32, (Vec<u32>, Vec<u8>)>>;
static HELD: std::sync::LazyLock<HeldBySession> = std::sync::LazyLock::new(Default::default);

/// What one session holds down.
struct SessionHeld<'a> {
    sid: u32,
    own: HeldInput,
    all: &'a HeldBySession,
}

impl<'a> SessionHeld<'a> {
    fn new(sid: u32, all: &'a HeldBySession) -> Self {
        Self { sid, own: HeldInput::new(), all }
    }

    /// Note an event that is injected.
    fn observe(&mut self, ev: &InputEvent) {
        if matches!(ev, InputEvent::Key { .. } | InputEvent::PointerButton { .. }) {
            self.own.observe(ev);
            self.all.lock().unwrap().insert(self.sid, self.own.snapshot());
        }
    }

    /// The ups for everything it holds, except what another session holds too: a client that
    /// reconnected must not lose a key or its drag when its old session times out. A Meta (Win)
    /// key let go here must not count as tapped alone, which opens the home screen: a key without
    /// a function goes first.
    fn let_go(&mut self) -> Vec<InputEvent> {
        const META: [u32; 2] = [125, 126];
        const NO_KEY: u32 = 0;
        let mut ups = self.own.release();
        let mut all = self.all.lock().unwrap();
        all.remove(&self.sid);
        ups.retain(|up| {
            !all.values().any(|(keys, buttons)| match up {
                InputEvent::Key { code, .. } => keys.contains(code),
                InputEvent::PointerButton { button, .. } => buttons.contains(button),
                _ => false,
            })
        });
        if ups.iter().any(|e| matches!(e, InputEvent::Key { code, .. } if META.contains(code))) {
            ups.insert(0, InputEvent::Key { code: NO_KEY, down: true });
        }
        ups
    }
}

/// The next input event of a session that may control this phone; the events of one that may not
/// are dropped. What it holds is let go through `inject` as soon as it loses control, and when it
/// ends (`None`).
async fn next_input(
    events: &mut tokio::sync::mpsc::UnboundedReceiver<InputEvent>,
    control_lost: &Notify,
    view_only: &AtomicBool,
    held: &mut SessionHeld<'_>,
    inject: impl Fn(InputEvent),
) -> Option<InputEvent> {
    loop {
        let (ev, ended) = tokio::select! {
            biased;
            _ = control_lost.notified() => (None, false),
            ev = events.recv() => (ev, ev.is_none()),
        };
        let watching = view_only.load(Ordering::Relaxed);
        if ended || watching {
            held.let_go().into_iter().for_each(&inject);
        }
        if ended {
            return None;
        }
        if ev.is_some() && !watching {
            return ev;
        }
    }
}

/// A request that waits for Allow / Deny or a password.
pub(crate) struct PendingRequest {
    answer: oneshot::Sender<bool>,
    /// On the sheet; else over the limit of open requests (`approvals::Asked`).
    shown: bool,
}

/// Managed state for the host accept loop. A fresh `Arc<HostState>` is created
/// (and stored via the `Mutex<Arc<HostState>>` managed type) each time `go_online`
/// is called, cancelling the previous loop.
pub struct HostState {
    /// Cancel the current accept loop (notifying it exits the accept `select!`).
    pub cancel: Arc<Notify>,
    /// The rotating one-time password shown on the My Device screen.
    pub otp: Arc<Mutex<String>>,
    /// Active peer sessions: sid → kick handle. Handed on to the next `HostState`: they stay
    /// connected when hosting starts again.
    pub(crate) peers: Arc<Mutex<HashMap<u32, PeerHandle>>>,
    /// Open requests by reqId. Dropping one refuses it.
    pub(crate) pending: Mutex<HashMap<u32, PendingRequest>>,
    /// Went offline, or hosting started again: a session still being let in must not come in.
    over: AtomicBool,
}

impl HostState {
    /// No request and no session gets in through this state any more.
    fn retire(&self) {
        let mut pending = self.pending.lock().unwrap();
        self.over.store(true, Ordering::SeqCst);
        // Dropping the answers refuses the requests still open.
        pending.clear();
    }
}

impl Default for HostState {
    fn default() -> Self {
        Self {
            cancel: Arc::new(Notify::new()),
            otp: Arc::new(Mutex::new(String::new())),
            peers: Arc::new(Mutex::new(HashMap::new())),
            pending: Mutex::new(HashMap::new()),
            over: AtomicBool::new(false),
        }
    }
}

// ── Event payloads ─────────────────────────────────────────────────────────────

#[derive(Serialize, Clone)]
struct HostPasswordPayload {
    password: String,
}

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
struct SessionRequestPayload {
    req_id: u32,
    peer: String,
    has_password: bool,
    /// Over the guess limit: the password sent was not checked, so do not call it wrong.
    password_unchecked: bool,
    /// The connecting device's beacon name, shown only when its VERIFIED session pubkey
    /// matches a LAN beacon we've heard (so it's trustworthy for THIS peer). None otherwise.
    name: Option<String>,
    /// Its relay id (9-digit) from that same matched beacon, when it's relay-registered.
    id: Option<String>,
}

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
struct RequestClosedPayload {
    req_id: u32,
}

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
struct PeerConnectedPayload {
    sid: u32,
    peer: String,
    /// The session starts without control (Settings → "Start new connections without control").
    view_only: bool,
    /// The session was upgraded to post-quantum encryption (pulsar-core `Session::is_pq`);
    /// `false` = the client runs an older Pulsar, the UI warns.
    pq: bool,
}

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
struct PeerControlPayload {
    sid: u32,
    view_only: bool,
}

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
struct PeerDisconnectedPayload {
    sid: u32,
}

// ── go_online result ──────────────────────────────────────────────────────────

#[derive(Serialize)]
pub struct OnlineResult {
    pub ok: bool,
    pub id: u32,
    pub password: String,
    /// Offline mode (relay unreachable): our LAN direct-connect address `ip:port`, which
    /// peers can still reach without the relay. Empty when registered online (the 9-digit
    /// `id` is the identifier then). `id` is 0 (< `DeviceId::MIN`) whenever this is set.
    pub addr: String,
    /// Offline although the relay answered: `RELAY_FULL` or `RELAY_AUTH_THROTTLED`, else empty.
    pub relay: &'static str,
}

// ── Auth approval race (30-second auto-deny) ──────────────────────────────────

/// Host-side auth race for one incoming session:
///
/// 1. Take the client's first `Auth` message (`first`; `None` = garbage / hang-up, treated as
///    "no password").
/// 2. If it matches the OTP or standing connect-password → accept immediately
///    (`guess_limit` bounds the guesses at the connect password; one over the limit goes on
///    to 3).
/// 3. Otherwise send `NeedPassword` (so the client prompts), emit `session-request`,
///    then race: UI `respond_request` **vs.** the password the client types **vs.** 30-second
///    auto-deny. Over the limit of open requests (`approvals::Asked`) nothing is shown and only
///    the password counts.
///
/// Returns `true` if the session should proceed.
/// Resolve the connecting peer's (name, relay id) for the approval sheet by matching the
/// session's VERIFIED pubkey against a LAN beacon we've heard. The beacon's name/id are
/// UNVERIFIED claims, but the session handshake verified the peer's key, so a pubkey match
/// makes them trustworthy for THIS peer. Returns (None, None) when nothing matches.
async fn peer_identity<R: Runtime>(
    app: &AppHandle<R>,
    sess: &pulsar_core::Session,
) -> (Option<String>, Option<String>) {
    let Some(pk) = sess.peer_pubkey().await else {
        return (None, None);
    };
    // `pk` is already the raw [u8; 32] key — compare directly to the beacon's.
    let disc = app
        .state::<crate::net::SharedDiscovery>()
        .0
        .lock()
        .await
        .clone();
    let Some(disc) = disc else { return (None, None) };
    for p in disc.peers().await {
        if p.pubkey == pk {
            let name = Some(p.name).filter(|n| !n.is_empty());
            let id = p.id.map(|d| format!("{:09}", d.0));
            return (name, id);
        }
    }
    (None, None)
}

async fn approval_race<R: Runtime>(
    app: &AppHandle<R>,
    sess: &mut pulsar_core::Session,
    host_state: &Arc<HostState>,
    peer: &str,
    connect_password: &str,
    first: Option<AuthAttempt>,
) -> Option<AuthVia> {
    let has_pw = first.as_ref().is_some_and(|a| !a.is_empty());

    // Guesses at the connect password are limited (`guess_limit`).
    let pubkey = sess.peer_pubkey().await;
    let source = request_source(app, sess).await;
    let passwords = Passwords {
        limiter: &guess_limit::LIMITER,
        source,
        otp: &host_state.otp,
        fixed: connect_password,
    };
    // PAKE for new clients (the password never travels), plaintext compare for old ones.
    let first = match first {
        Some(a) => passwords.check(sess, a).await,
        None => Err(NoProof::Wrong),
    };
    let verdict = match first {
        Ok(proof) => Verdict::Proved(proof),
        // Slow path: tell the client a password is required, show the approval sheet, then race
        // the UI vs. a password vs. auto-deny.
        Err(why) => {
            let _ = need_password(sess).await;
            let req_id = NEXT_REQ.fetch_add(1, Ordering::Relaxed);
            let shown = approvals::ASKED.lock().unwrap().begin(req_id, source, std::time::Instant::now());
            let rx = add_request(host_state, req_id, shown);
            if shown {
                let (name, id) = peer_identity(app, sess).await;
                let payload = SessionRequestPayload {
                    req_id,
                    peer: peer.to_string(),
                    has_password: has_pw,
                    password_unchecked: why == NoProof::NotChecked,
                    name,
                    id,
                };
                show_request(app, "session-request", payload, peer);
            } else {
                log::warn!("pulsar host: too many open requests — {peer} gets no approval sheet, only a password lets it in");
            }
            let verdict = approvals::race(sess, rx, shown, &passwords).await;
            close_request(app, host_state, req_id, verdict != Verdict::Refused);
            verdict
        }
    };

    if verdict == Verdict::Refused {
        let _ = reject(sess).await;
        return None;
    }
    let _ = accept(sess).await;
    match verdict {
        Verdict::Proved(Proof::OneTime { fresh }) => {
            let _ = app.emit("host-password", HostPasswordPayload { password: fresh });
            Some(AuthVia::Password)
        }
        Verdict::Proved(Proof::Fixed) => {
            if let Some(k) = pubkey {
                crate::trust::note_password_client(app, &k, peer);
            }
            Some(AuthVia::Password)
        }
        _ => Some(AuthVia::Operator),
    }
}

/// Whom a session's guesses and requests count against: a client that proved the connect
/// password before by its key (verified by the session handshake), anyone else by address.
async fn request_source<R: Runtime>(app: &AppHandle<R>, sess: &pulsar_core::Session) -> Source {
    match sess.peer_pubkey().await {
        Some(k) if crate::trust::knows_password(app, &k) => Source::Known(k),
        _ => Source::net(sess.peer_addr().await.map(|a| a.ip())),
    }
}

/// Register an open request; the answer arrives on the returned channel (closed at once when
/// `host_state` is over). [`close_request`] must follow.
fn add_request(host_state: &HostState, req_id: u32, shown: bool) -> oneshot::Receiver<bool> {
    let (answer, rx) = oneshot::channel::<bool>();
    let mut pending = host_state.pending.lock().unwrap();
    if !host_state.over.load(Ordering::SeqCst) {
        pending.insert(req_id, PendingRequest { answer, shown });
    }
    rx
}

/// Put a registered request (`event` with `payload`) on the approval sheet.
fn show_request<R: Runtime>(app: &AppHandle<R>, event: &str, payload: impl Serialize + Clone, peer: &str) {
    let _ = app.emit(event, payload);
    // Also raise a high-priority Android notification: the JS approval sheet is
    // invisible when the app is backgrounded or the screen is off, so a host phone
    // sitting idle would otherwise give the user no alert. Tapping it relaunches the
    // app to the still-pending sheet (30 s window). No-op on desktop.
    let _ = app.pulsar_video().notify_request(peer);
}

/// The request is over: take it off the sheet. `settled` = it was allowed or proved a password.
fn close_request<R: Runtime>(app: &AppHandle<R>, host_state: &HostState, req_id: u32, settled: bool) {
    if settled {
        approvals::ASKED.lock().unwrap().settled(req_id);
    }
    let last = {
        let mut pending = host_state.pending.lock().unwrap();
        pending.remove(&req_id);
        !pending.values().any(|p| p.shown)
    };
    let _ = app.emit("session-request-closed", RequestClosedPayload { req_id });
    // The heads-up notification stands for every open request.
    if last {
        let _ = app.pulsar_video().cancel_notify_request();
    }
}

// ── Pairing (host side) ───────────────────────────────────────────────────────

/// Payload of `pair-request`: a connected client asks to be trusted permanently.
#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
struct PairRequestPayload {
    req_id: u32,
    /// The connected session that asks; its end takes the request off the sheet.
    sid: u32,
    peer: String,
    /// The name the client announced (or its verified beacon name).
    name: String,
    /// Its relay id when known (verified beacon match).
    id: Option<String>,
    /// Short fingerprint of the client's static key.
    fingerprint: String,
}

/// Ask the phone's user on the pairing sheet (30 s, as the sheet counts; the client waits
/// `PAIR_WAIT` = 45 s). `Some(allow)`, or `None` on timeout or with too many requests open.
#[allow(clippy::too_many_arguments)]
async fn ask_operator_pair<R: Runtime>(
    app: &AppHandle<R>,
    sid: u32,
    source: Source,
    peer: &str,
    key: &[u8; 32],
    name: &str,
    id: Option<String>,
) -> Option<bool> {
    let req_id = NEXT_REQ.fetch_add(1, Ordering::Relaxed);
    if !approvals::ASKED.lock().unwrap().begin(req_id, source, std::time::Instant::now()) {
        log::warn!("pulsar host: too many open requests — not asking about pairing {peer}");
        return None;
    }
    let payload = PairRequestPayload {
        req_id,
        sid,
        peer: peer.to_string(),
        name: name.to_string(),
        id,
        fingerprint: crate::trust::fingerprint(&crate::trust::key_hex(key)),
    };
    // The state of now: hosting may have started again since the session came in, and the answer
    // is looked up there (`respond_request`).
    let host_state = app.state::<Mutex<Arc<HostState>>>().lock().unwrap().clone();
    let rx = add_request(&host_state, req_id, true);
    show_request(app, "pair-request", payload, peer);
    let out = tokio::time::timeout(approvals::ASK_TIME, rx).await.ok().and_then(|r| r.ok());
    close_request(app, &host_state, req_id, out == Some(true));
    log::info!("pulsar host: pairing — operator decision for {peer}: {out:?}");
    out
}

/// [`spread_block`], telling the UI. Whether the block is to be stored with the pairing.
fn keep_block<R: Runtime>(
    app: &AppHandle<R>,
    peers: &Mutex<HashMap<u32, PeerHandle>>,
    key: &[u8; 32],
    own: &AtomicBool,
) -> bool {
    let changed = spread_block(&peers.lock().unwrap(), key, own.load(Ordering::Relaxed));
    for sid in changed.iter().flatten() {
        let _ = app.emit("host-peer-control", PeerControlPayload { sid: *sid, view_only: true });
    }
    changed.is_some()
}

/// One session's pairing state: one decision per session; repeated requests re-send it.
enum PairState {
    Idle,
    Pending,
    Done(bool, String),
}

/// Build the session's `DataHandlers::on_pair` (desktop `pairing::make_on_pair`). A session
/// that proved a password and has control (or is still paired) pairs at once; one without
/// control, or let in by the user's Allow or by unattended access, first gets the pairing
/// sheet — pairing is never silent. `view_only` is read when the client asks, `blocked` (the
/// user blocked it by hand) when it pairs.
#[allow(clippy::too_many_arguments)]
fn make_on_pair<R: Runtime>(
    app: AppHandle<R>,
    peers: Arc<Mutex<HashMap<u32, PeerHandle>>>,
    sender: pulsar_core::SessionSender,
    peer: String,
    peer_id: Option<String>,
    fallback_name: Option<String>,
    pubkey: Option<[u8; 32]>,
    pq: Option<[u8; 32]>,
    via: AuthVia,
    view_only: Arc<AtomicBool>,
    blocked: Arc<AtomicBool>,
    sid: u32,
    source: Source,
) -> impl FnMut(DataMsg) + Send + 'static {
    let state = Arc::new(Mutex::new(PairState::Idle));
    move |m: DataMsg| {
        let reply = |sender: &pulsar_core::SessionSender, paired: bool, reason: String| {
            let sender = sender.clone();
            tauri::async_runtime::spawn(async move {
                let _ = pulsar_core::service::send_data_via(&sender, &DataMsg::PairResult { paired, reason }).await;
            });
        };
        let Some(key) = pubkey else {
            reply(&sender, false, "unsupported".into());
            return;
        };
        let label = peer_id.clone().unwrap_or_else(|| peer.clone());
        match m {
            DataMsg::Unpair => {
                // Not saved = still paired: the client then tells its user to remove it here.
                let paired = crate::trust::leave_paired(&app, &key).is_err();
                if !paired {
                    crate::copies::forget(&app, crate::copies::Role::Host, &key);
                }
                *state.lock().unwrap() = PairState::Done(paired, String::new());
                reply(&sender, paired, String::new());
            }
            DataMsg::PairRequest { name } => {
                let mut st = state.lock().unwrap();
                match &*st {
                    PairState::Pending => return,
                    PairState::Done(p, r) => {
                        reply(&sender, *p, r.clone());
                        return;
                    }
                    PairState::Idle => {}
                }
                let name = if name.trim().is_empty() {
                    fallback_name.clone().unwrap_or_else(|| label.clone())
                } else {
                    name
                };
                let control = || !view_only.load(Ordering::Relaxed);
                let by_user = || keep_block(&app, &peers, &key, &blocked);
                match crate::trust::add_unasked(&app, &key, pq.as_ref(), &name, &label, via, control, by_user) {
                    true => {
                        *st = PairState::Done(true, String::new());
                        reply(&sender, true, String::new());
                    }
                    false => {
                        *st = PairState::Pending;
                        drop(st);
                        let (app, peers, sender, state) =
                            (app.clone(), peers.clone(), sender.clone(), state.clone());
                        let (peer, peer_id, blocked) = (peer.clone(), peer_id.clone(), blocked.clone());
                        tauri::async_runtime::spawn(async move {
                            let (paired, reason) =
                                match ask_operator_pair(&app, sid, source, &peer, &key, &name, peer_id).await {
                                    Some(true) => {
                                        crate::trust::add_paired(&app, &key, pq.as_ref(), &name, &label, || {
                                            keep_block(&app, &peers, &key, &blocked)
                                        });
                                        (true, "")
                                    }
                                    Some(false) => (false, "denied"),
                                    None => (false, "timeout"),
                                };
                            *state.lock().unwrap() = PairState::Done(paired, reason.into());
                            let _ = pulsar_core::service::send_data_via(
                                &sender,
                                &DataMsg::PairResult { paired, reason: reason.into() },
                            )
                            .await;
                        });
                    }
                }
            }
            _ => {}
        }
    }
}

// ── go_online ─────────────────────────────────────────────────────────────────

/// Register this device with the relay and start accepting incoming sessions.
///
/// Re-runnable: calling `go_online` while already online cancels the previous
/// accept loop and starts a fresh one with a new OTP.
///
/// `relay`, `name`, and `netmode` fall back to the persisted [`Config`] when empty.
///
/// JS: `invoke('go_online', { relay, name, netmode, relayPassword, relayTotp })` →
/// `OnlineResult`. The two credential args are ONE-SHOT values from the relay-auth
/// prompt; they are never stored (the relay's access key is, see `net::relay_creds`).
#[tauri::command]
pub async fn go_online<R: Runtime>(
    app: AppHandle<R>,
    relay: String,
    name: String,
    netmode: String,
    relay_password: Option<String>,
    relay_totp: Option<String>,
) -> Result<OnlineResult, String> {
    // ── Config fallback ───────────────────────────────────────────────────────
    let cfg = load_config(&app);

    let relay_str = if relay.is_empty() { cfg.relay.clone() } else { relay };
    let relay_addr: SocketAddr = crate::net::parse_relay(&relay_str).await?;

    let dev_name = if name.is_empty() {
        if cfg.device_name.is_empty() { "Pulsar Phone".to_string() } else { cfg.device_name.clone() }
    } else {
        name
    };
    let mode = if netmode.is_empty() { cfg.network_mode } else { parse_mode(&netmode) };

    // ── Cancel any previous accept loop ──────────────────────────────────────
    let peers = {
        let prev = app.state::<Mutex<Arc<HostState>>>().lock().unwrap().clone();
        prev.cancel.notify_one();
        // Its open requests can no longer be answered: refuse them now.
        prev.retire();
        prev.peers.clone()
    };

    // ── Build fresh OTP / HostState ───────────────────────────────────────────
    // Unattended access means NO authentication at all — no approval prompt and no
    // password — matching the desktop app and what this screen already shows (the OTP row
    // is replaced by a warning banner while it's on). The stored connect password is
    // deliberately NOT used as a standing credential here: the two apps disagreed, the
    // setting's own description promises "without approval", and a password the UI never
    // displays is one nobody can actually use.
    // The one-time password can also be switched off (Settings, only while a connect
    // password is set): none is issued then and clients use the connect password, the
    // approval sheet or a pairing.
    let password = if cfg.otp_active() {
        gen_password()
    } else {
        String::new()
    };

    let new_state = Arc::new(HostState {
        cancel: Arc::new(Notify::new()),
        otp: Arc::new(Mutex::new(password.clone())),
        peers,
        pending: Mutex::new(HashMap::new()),
        over: AtomicBool::new(false),
    });
    *app.state::<Mutex<Arc<HostState>>>().lock().unwrap() = new_state.clone();

    // ── Shared node (bound + registered once; reused by client connects too) ──
    // Accept incoming on the SAME node the client role dials out on. A separate
    // host node would register a second socket under our identity and let the relay
    // misroute inbound connections to a client node with no accept loop — the
    // incoming-request popup then never fired. See `net.rs`. Re-running go_online
    // reuses this node (only the OTP + accept loop are refreshed).
    let creds = crate::net::relay_creds(&cfg, &relay_str, relay_password, relay_totp);
    let (node, id) =
        crate::net::get_or_create_node(&app, relay_addr, &relay_str, mode, dev_name, creds).await?;
    // Capture the bound port now — `node` is moved into the accept loop below, so grab it
    // here for the offline-mode `ip:port` we return at the end.
    let node_port = node.local_addr().map(|a| a.port()).unwrap_or(0);

    // Emit the initial password so the UI can display it immediately.
    let _ = app.emit("host-password", HostPasswordPayload { password: password.clone() });

    // Sessions that stayed connected: a reloaded UI does not know them, and could not block or
    // disconnect them (one that does ignores the repeated sid).
    let live: Vec<PeerConnectedPayload> = {
        let peers = new_state.peers.lock().unwrap();
        peers
            .iter()
            .map(|(sid, p)| PeerConnectedPayload {
                sid: *sid,
                peer: p.peer.clone(),
                view_only: p.view_only.load(Ordering::Relaxed),
                pq: p.pq,
            })
            .collect()
    };
    for p in live {
        let _ = app.emit("host-peer-connected", p);
    }

    // ── Spawn accept loop ─────────────────────────────────────────────────────
    let app2 = app.clone();
    let cancel = new_state.cancel.clone();
    let state2 = new_state.clone();

    tauri::async_runtime::spawn(async move {
        loop {
            tokio::select! {
                biased;
                _ = cancel.notified() => {
                    log::info!("pulsar host: accept loop cancelled");
                    break;
                }
                incoming = node.next_incoming() => {
                    let Some(mut sess) = incoming else {
                        log::info!("pulsar host: node closed, accept loop ending");
                        break;
                    };
                    let app3 = app2.clone();
                    let state3 = state2.clone();

                    tauri::async_runtime::spawn(async move {
                        let began = std::time::Instant::now();
                        // The client's access request. It sends it once the post-quantum upgrade is
                        // done, so its post-quantum identity is known only from here on.
                        let first = recv_auth(&mut sess).await;
                        // Read per connection, like the connect password below: switching it off
                        // in Settings must close the door at once.
                        let unatt = load_config(&app3).unattended_access;
                        // Identify the peer by their UDP address.
                        let peer = sess.peer_addr()
                            .await
                            .map(|a| a.to_string())
                            .unwrap_or_else(|| "?.?.?.?".to_string());

                        // The client's STATIC key (verified by the session handshake) —
                        // what a pairing is keyed on, never the spoofable relay id.
                        let peer_pubkey = sess.peer_pubkey().await;
                        // Its verified post-quantum identity: the pairing is bound to it too.
                        let peer_pq = sess.peer_pq_key().await;
                        let paired = !unatt
                            && peer_pubkey
                                .as_ref()
                                .is_some_and(|k| crate::trust::admit_paired(&app3, k, peer_pq.as_ref()));

                        // ── Auth ──────────────────────────────────────────────
                        let auth_via = if unatt {
                            // Unattended: auto-accept, skip both the OTP and the approval
                            // prompt. Unconditional — a stored connect password does not
                            // turn this back into a gated path (see the note above).
                            let _ = accept(&mut sess).await;
                            Some(AuthVia::Unattended)
                        } else if paired {
                            // Paired device (Settings → Paired devices): no password, no
                            // approval sheet (desktop `Gate::Paired`).
                            log::info!("pulsar host: paired device {peer} — skipping password + approval");
                            let _ = accept(&mut sess).await;
                            Some(AuthVia::Paired)
                        } else {
                            // The connect password is read per connection (like the desktop
                            // host), so a password set or removed in Settings applies without
                            // going offline and back — the one-time-password switch depends on
                            // it (off only while a password exists).
                            let cpw = load_config(&app3).connect_password;
                            approval_race(&app3, &mut sess, &state3, &peer, &cpw, first).await
                        };

                        let Some(auth_via) = auth_via else {
                            log::info!("pulsar host: peer {peer} denied");
                            return;
                        };

                        // ── Assign a session ID ───────────────────────────────
                        let sid = next_sid();
                        let kick = Arc::new(Notify::new());
                        // "Start new connections without control" (Settings): the session's
                        // input is dropped until the host user allows control (connection list).
                        // So does every session of a paired device whose control the user
                        // blocked, however it got in, and a further one of a device that only
                        // watches (`start_control`).
                        let start_view_only = load_config(&app3).start_view_only;
                        let pq = sess.is_pq().await;
                        let listed =
                            crate::trust::list_session(&app3, peer_pubkey.as_ref(), began, |by_user| {
                                let mut peers = state3.peers.lock().unwrap();
                                if state3.over.load(Ordering::SeqCst) {
                                    return None;
                                }
                                let (view_only, blocked) =
                                    start_control(&peers, peer_pubkey.as_ref(), auth_via, by_user, start_view_only);
                                let view_only = Arc::new(AtomicBool::new(view_only));
                                let control_lost = Arc::new(Notify::new());
                                let blocked = Arc::new(AtomicBool::new(blocked));
                                peers.insert(
                                    sid,
                                    PeerHandle {
                                        kick: kick.clone(),
                                        view_only: view_only.clone(),
                                        control_lost: control_lost.clone(),
                                        blocked: blocked.clone(),
                                        key: peer_pubkey,
                                        peer: peer.clone(),
                                        pq,
                                    },
                                );
                                Some((view_only, control_lost, blocked))
                            });
                        let Some((view_only, control_lost, blocked)) = listed.flatten() else {
                            log::info!("pulsar host: peer {peer} refused: its pairing was removed or hosting stopped meanwhile");
                            let _ = pulsar_core::service::send_bye_via(&sess.sender()).await;
                            return;
                        };

                        // Emit connected event (name not available from serve_with).
                        if !pq {
                            log::warn!("pulsar: incoming session from {peer} is not post-quantum (older Pulsar)");
                        }
                        let _ = app3.emit(
                            "host-peer-connected",
                            PeerConnectedPayload {
                                sid,
                                peer: peer.clone(),
                                view_only: view_only.load(Ordering::Relaxed),
                                pq,
                            },
                        );

                        // ── Media: loopback UDP → session ─────────────────────
                        let sender = sess.sender();
                        let (vsock, asock) = match (
                            tokio::net::UdpSocket::bind("127.0.0.1:0").await,
                            tokio::net::UdpSocket::bind("127.0.0.1:0").await,
                        ) {
                            (Ok(v), Ok(a)) => (v, a),
                            _ => {
                                state3.peers.lock().unwrap().remove(&sid);
                                let _ = app3.emit("host-peer-disconnected", PeerDisconnectedPayload { sid });
                                return;
                            }
                        };
                        let video_port = vsock.local_addr().map(|a| a.port()).unwrap_or(0);
                        let audio_port = asock.local_addr().map(|a| a.port()).unwrap_or(0);

                        let vsender = sender.clone();
                        // Kept for the kick branch below (the video/audio forwarders move
                        // their own clones): a kicked client is told with an explicit Bye.
                        let bye_sender = sender.clone();
                        // PairResult replies of the pairing handler (`make_on_pair`).
                        let pair_sender = sender.clone();
                        // Remote control needs the control AccessibilityService. When it is
                        // off (or this build has none) the client's taps and keys vanish: tell
                        // it on a press (ControlNotice; at most once a minute). Not at accept
                        // time: the client is then still in its caps / probe exchange, which
                        // drops every other message, and a metadata-only connection (the game
                        // library fetch) never sends input at all.
                        let notice_sender = sender.clone();
                        // NACK retransmit: the client re-requests lost RTP seqs. Without this a
                        // single dropped packet corrupted the frame's trailing slices (bottom
                        // rows) until the next keyframe. Keep a small seq→datagram ring and resend
                        // requested seqs. FEAT_NACK is advertised in StreamCaps below.
                        let (nack_tx, mut nack_rx) =
                            tokio::sync::mpsc::unbounded_channel::<Vec<u16>>();
                        // FEC (adaptive streaming Phase 2.1): parity ratio in ‰ sized from the
                        // client's reported loss (`on_stats`), sent only when the client asked
                        // (`StreamReq::fec` / `fec_rs`, learned in `on_stream`). 0 = off.
                        let fec_ratio = Arc::new(std::sync::atomic::AtomicU16::new(0));
                        // 0 = none, 1 = XOR groups, 2 = Reed-Solomon per frame.
                        let fec_kind = Arc::new(std::sync::atomic::AtomicU8::new(0));
                        let fec_ratio_fwd = fec_ratio.clone();
                        let fec_kind_fwd = fec_kind.clone();
                        let vfwd = tauri::async_runtime::spawn(async move {
                            const NACK_RING: usize = 512;
                            let mut ring: std::collections::VecDeque<(u16, Vec<u8>)> =
                                std::collections::VecDeque::with_capacity(NACK_RING);
                            let mut fec_xor = media::FecEncoder::new(0);
                            let mut fec_rs = media::RsFecEncoder::new(0.0);
                            let mut fec_logged: u16 = 0;
                            let mut buf = vec![0u8; 4096];
                            loop {
                                tokio::select! {
                                    r = vsock.recv_from(&mut buf) => {
                                        let Ok((n, _)) = r else { break };
                                        if n < 13 || buf[0] >> 6 != 2 {
                                            continue; // not plausible RTP v2
                                        }
                                        let rtp = &buf[..n];
                                        if let Some(seq) = media::rtp_seq(rtp) {
                                            if ring.len() == NACK_RING {
                                                ring.pop_front();
                                            }
                                            ring.push_back((seq, rtp.to_vec()));
                                        }
                                        if vsender
                                            .send(&media::frame(media::TAG_VIDEO, rtp))
                                            .await
                                            .is_err()
                                        {
                                            break; // session gone
                                        }
                                        // FEC parity behind the frame / group (zero-RTT repair).
                                        let kind = fec_kind_fwd.load(Ordering::Relaxed);
                                        let milli = fec_ratio_fwd.load(Ordering::Relaxed);
                                        if kind != 0 {
                                            if milli != fec_logged {
                                                fec_logged = milli;
                                                log::info!("pulsar host: fec parity {}% (kind {kind})", milli as f32 / 10.0);
                                            }
                                            if let Some(seq) = media::rtp_seq(rtp) {
                                                if kind == 2 {
                                                    let want = milli as f32 / 1000.0;
                                                    if (want - fec_rs.ratio()).abs() > 1e-4 {
                                                        fec_rs.set_ratio(want);
                                                    }
                                                    for parity in fec_rs.push(seq, rtp) {
                                                        if vsender.send(&parity).await.is_err() {
                                                            break;
                                                        }
                                                    }
                                                } else {
                                                    let n: u8 = if milli == 0 { 0 } else { (1000 / milli.max(1)).clamp(5, 32) as u8 };
                                                    if n != fec_xor.n() {
                                                        fec_xor.set_n(n);
                                                    }
                                                    if let Some(parity) = fec_xor.push(seq, rtp) {
                                                        if vsender.send(&parity).await.is_err() {
                                                            break;
                                                        }
                                                    }
                                                }
                                            }
                                        }
                                    }
                                    q = nack_rx.recv() => {
                                        let Some(seqs) = q else { break };
                                        // Peer controls `seqs` — de-dup into a set capped at the
                                        // ring depth, then scan the ring ONCE (bounds CPU per NACK).
                                        let mut want: std::collections::HashSet<u16> =
                                            std::collections::HashSet::with_capacity(NACK_RING);
                                        for s in seqs {
                                            if want.len() >= NACK_RING {
                                                break;
                                            }
                                            want.insert(s);
                                        }
                                        for (s, pkt) in ring.iter() {
                                            if want.contains(s) {
                                                let _ = vsender
                                                    .send(&media::frame(media::TAG_VIDEO, pkt))
                                                    .await;
                                            }
                                        }
                                    }
                                }
                            }
                        });
                        let afwd = tauri::async_runtime::spawn(async move {
                            let mut buf = vec![0u8; 4096];
                            while let Ok((n, _)) = asock.recv_from(&mut buf).await {
                                if n > 0 {
                                    let _ = sender.send(&media::frame(media::TAG_AUDIO, &buf[..n])).await;
                                }
                            }
                        });

                        // ── Stream handler ────────────────────────────────────
                        let app4 = app3.clone();
                        let started = Arc::new(AtomicBool::new(false));
                        let started_s = started.clone();
                        let fec_kind_stream = fec_kind.clone();
                        let on_stream = move |req: pulsar_core::service::StreamReq, _addr: SocketAddr| {
                            if !started_s.swap(true, Ordering::SeqCst) {
                                ACTIVE_STREAMS.fetch_add(1, Ordering::SeqCst);
                            }
                            // What parity the client can decode (Reed-Solomon preferred).
                            fec_kind_stream.store(
                                if req.fec_rs { 2 } else if req.fec { 1 } else { 0 },
                                Ordering::Relaxed,
                            );
                            let app5 = app4.clone();
                            let codec = req.codec.clone();
                            let (w, h, fps, kbps) = (req.width, req.height, req.fps, req.bitrate_kbps);
                            let aport = if req.transmit_audio { audio_port } else { 0 };
                            // Loss-recovery mode for the encoder (applied when the encoder is
                            // (re)created; a running MediaCodec keeps its GOP — see the plugin).
                            // Read NOW, not in the spawned task: a teardown that stops the host
                            // after this request makes this start stale (see host_epoch).
                            let epoch = tauri_plugin_pulsar_video::host_epoch();
                            let recovery = match req.loss_recovery {
                                pulsar_core::service::LossRecovery::Normal => "normal",
                                pulsar_core::service::LossRecovery::ShortGop => "short_gop",
                                pulsar_core::service::LossRecovery::IntraRefresh => "intra_refresh",
                            };
                            tauri::async_runtime::spawn(async move {
                                let _ = app5
                                    .pulsar_video()
                                    .start_host(video_port, aport, &codec, w, h, fps, kbps, recovery, epoch);
                            });
                        };

                        // ── Input handler ─────────────────────────────────────
                        // Drive a virtual cursor on this phone: absolute moves (PointerMotion,
                        // sent once on the client's click-in) and relative deltas (the desktop's
                        // evdev-grab capture — its NATIVE renderer covers the canvas, so it can
                        // only send relative motion) both accumulate into the cursor the plugin
                        // renders as a system overlay + injects taps/swipes at. The old handler
                        // ignored PointerRelative entirely, so after the first click the cursor
                        // was stuck and nothing else could be tapped.
                        //
                        // Events go through a channel to a consumer task so the serve loop never
                        // blocks on a JNI round-trip, and a burst of relative motion is coalesced
                        // into one call to keep the JNI rate bounded.
                        let app_in = app3.clone();
                        let (in_tx, mut in_rx) =
                            tokio::sync::mpsc::unbounded_channel::<InputEvent>();
                        let view_in = view_only.clone();
                        tauri::async_runtime::spawn(async move {
                            let mut control = ControlNotice::default();
                            let mut scroll_notches = ScrollNotches::default();
                            // Keys / buttons injected and still down, released when control
                            // is revoked mid-press or the session ends: their ups never come.
                            let mut held = SessionHeld::new(sid, &HELD);
                            let release = |up: InputEvent| match up {
                                InputEvent::PointerButton { button, .. } => {
                                    let _ = app_in.pulsar_video().host_pointer_let_go(button);
                                }
                                InputEvent::Key { code, down } => {
                                    let _ = app_in.pulsar_video().host_key(code, down);
                                }
                                _ => {}
                            };
                            // View-only: every input event of this session is dropped there.
                            while let Some(mut ev) =
                                next_input(&mut in_rx, &control_lost, &view_in, &mut held, &release).await
                            {
                                if matches!(
                                    ev,
                                    InputEvent::PointerButton { down: true, .. } | InputEvent::Key { down: true, .. }
                                ) && control.due(std::time::Instant::now())
                                {
                                    if let Some(f) = control_failure(&app_in) {
                                        control.told(std::time::Instant::now());
                                        tell_control_off(&notice_sender, f).await;
                                    }
                                }
                                loop {
                                    held.observe(&ev);
                                    match ev {
                                        InputEvent::PointerMotion { x, y } => {
                                            let _ = app_in.pulsar_video().host_pointer_abs(x, y);
                                        }
                                        InputEvent::PointerRelative { dx, dy } => {
                                            // Coalesce a run of relative deltas into one move.
                                            let (mut ax, mut ay) = (dx, dy);
                                            let mut next = None;
                                            while let Ok(p) = in_rx.try_recv() {
                                                if let InputEvent::PointerRelative { dx, dy } = p {
                                                    ax += dx;
                                                    ay += dy;
                                                } else {
                                                    next = Some(p);
                                                    break;
                                                }
                                            }
                                            let _ = app_in.pulsar_video().host_pointer_rel(ax, ay);
                                            if let Some(n) = next {
                                                ev = n;
                                                continue;
                                            }
                                        }
                                        // Android has one touch "button": left and middle
                                        // press the tap / drag finger, right is a long-press
                                        // (Android's context menu), back (3, sent because we
                                        // advertise FEAT_MOUSE_X) is the Back action. Forward
                                        // (4) has no Android equivalent and is dropped in the
                                        // plugin; unknown ids are ignored, never a tap.
                                        InputEvent::PointerButton { button, down }
                                            if pulsar_core::input::mouse_button::is_known(button) =>
                                        {
                                            let _ = app_in.pulsar_video().host_pointer_button(button, down);
                                        }
                                        InputEvent::PointerButton { .. } => {}
                                        InputEvent::Scroll { dx, dy } => {
                                            // Coalesce a run of scroll deltas, then send whole
                                            // notches only (see `ScrollNotches`): one swipe per
                                            // notch, whatever the client's wheel resolution.
                                            let (mut sx, mut sy) = (dx, dy);
                                            let mut next = None;
                                            while let Ok(p) = in_rx.try_recv() {
                                                if let InputEvent::Scroll { dx, dy } = p {
                                                    sx += dx;
                                                    sy += dy;
                                                } else {
                                                    next = Some(p);
                                                    break;
                                                }
                                            }
                                            let (nx, ny) = scroll_notches.push(sx, sy);
                                            if nx != 0.0 || ny != 0.0 {
                                                let _ = app_in.pulsar_video().host_scroll(nx, ny);
                                            }
                                            if let Some(n) = next {
                                                ev = n;
                                                continue;
                                            }
                                        }
                                        // Keyboard: special keys map to Android navigation
                                        // (Win→Home, Alt+Tab→Recents, Esc→Back) and editing keys
                                        // (Backspace/Enter/arrows) act on the focused text field;
                                        // resolved characters are typed verbatim. Both were
                                        // silently dropped before, so the client keyboard did
                                        // nothing on a phone host.
                                        InputEvent::Key { code, down } => {
                                            let _ = app_in.pulsar_video().host_key(code, down);
                                        }
                                        InputEvent::Char(c) => {
                                            let _ = app_in
                                                .pulsar_video()
                                                .host_char(c.encode_utf8(&mut [0u8; 4]));
                                        }
                                        _ => {}
                                    }
                                    break;
                                }
                            }
                        });
                        let on_input = move |ev: InputEvent| {
                            let _ = in_tx.send(ev);
                        };

                        // ── Stream caps: the probed encoder codecs + the screen ──
                        //
                        // Probed per session (`probe_host_caps`): AV1 / H.265 when a
                        // hardware encoder has them, H.264 always, best first like the
                        // desktop host, so the client negotiates the best codec its
                        // decoder takes. The screen is the one display (size + refresh).
                        let (probed_codecs, screen) = probe_host_caps(&app3);

                        let mut data = DataHandlers::default();
                        // Two-way clipboard sync (clipsync.rs): the client's copies land on
                        // this phone's clipboard; the phone's own copies (read only while
                        // Pulsar is focused) go out through this outbound channel. Neither while
                        // the session is view-only.
                        let (clip_tx, clip_rx) = tokio::sync::mpsc::channel::<DataMsg>(8);
                        data.outbound = Some(clip_rx);
                        crate::clipsync::register_host(sid, clip_tx, view_only.clone());
                        let app_clip = app3.clone();
                        let view_clip = view_only.clone();
                        data.on_clipboard = Box::new(move |text| {
                            if view_clip.load(Ordering::Relaxed) {
                                return;
                            }
                            crate::clipsync::apply_remote(&app_clip, &text, |_| {});
                        });
                        // Files from a guest with control (copies.rs).
                        data.transfers = Some(crate::copies::host_up(&app3, sid, &sess, view_only.clone()).await);
                        // Pairing (PairRequest / Unpair): trust this session's key — at once
                        // when it proved a password and has control, after the sheet otherwise.
                        let (beacon_name, beacon_id) = peer_identity(&app3, &sess).await;
                        let source = request_source(&app3, &sess).await;
                        // Voice calls (call.rs): signalling, the client's mic played here, and
                        // the client's display name for the call card.
                        crate::call::register_host(
                            sid as u64,
                            sess.sender(),
                            beacon_name.as_deref().unwrap_or(&peer),
                        );
                        crate::call::host_up(&app3, sid as u64);
                        let app_call = app3.clone();
                        data.on_call = Box::new(move |sig| {
                            crate::call::on_signal(&app_call, crate::call::CallKey::Host(sid as u64), sig)
                        });
                        let app_voice = app3.clone();
                        data.on_audio = Box::new(move |m| crate::call::on_voice(&app_voice, &m));
                        data.on_peer_name = Box::new(move |name| {
                            crate::call::set_peer_name(crate::call::CallKey::Host(sid as u64), &name)
                        });
                        data.on_pair = Box::new(make_on_pair(
                            app3.clone(),
                            state3.peers.clone(),
                            pair_sender,
                            peer.clone(),
                            beacon_id,
                            beacon_name,
                            peer_pubkey,
                            peer_pq,
                            auth_via,
                            view_only.clone(),
                            blocked,
                            sid,
                            source,
                        ));
                        // Feed client NACKs to the retransmit ring in the video forwarder above.
                        // MediaNack([0]) is the KEYFRAME-REQUEST sentinel (mirrors the desktop
                        // host): the client's retransmit repair failed, its reference chain is
                        // broken — force an immediate IDR so the picture recovers now instead
                        // of smearing until the scheduled keyframe (5 s GOP).
                        let app_sync = app3.clone();
                        data.on_nack = Box::new(move |seqs| {
                            if seqs.contains(&0) {
                                let _ = app_sync.pulsar_video().host_request_sync();
                            }
                            let _ = nack_tx.send(seqs);
                        });
                        data.stream_caps = Box::new(move || StreamCaps {
                            codecs: probed_codecs.clone(),
                            encoders: vec!["mediacodec".to_string()],
                            features: vec![
                                media::FEAT_MOS.to_string(),
                                media::FEAT_NACK.to_string(),
                                media::FEAT_FEC.to_string(),
                                media::FEAT_FEC_RS.to_string(),
                                // Side buttons: back maps to the Android Back action.
                                media::FEAT_MOUSE_X.to_string(),
                            ],
                            displays: screen.clone().into_iter().collect(),
                        });
                        // The client's per-window feedback sizes the parity (Phase 2.4).
                        data.on_stats = {
                            let fec_ratio = fec_ratio.clone();
                            let mut clean_windows = 0u32;
                            Box::new(move |cs| {
                                let prev = fec_ratio.load(Ordering::Relaxed) as f32 / 1000.0;
                                if cs.loss < pulsar_core::adapt::fec_policy::OFF_BELOW {
                                    clean_windows += 1;
                                } else {
                                    clean_windows = 0;
                                }
                                let ratio = pulsar_core::adapt::fec_policy::parity_ratio(cs.loss, prev, clean_windows);
                                fec_ratio.store((ratio * 1000.0).round() as u16, Ordering::Relaxed);
                                log::info!(
                                    "pulsar host: client stats loss={:.1}% rtt={:.0} kbps={} point={} recovery={:?} fec_ok={} → parity {:.0}%",
                                    cs.loss * 100.0, cs.rtt_ms, cs.kbps, cs.point, cs.recovery, cs.fec_ok, ratio * 100.0
                                );
                            })
                        };

                        // ── Serve (race against kick) ──────────────────────────
                        let kick2 = kick.clone();
                        tokio::select! {
                            _ = serve_with(
                                sess,
                                || Vec::<pulsar_core::service::GameInfo>::new(),
                                |_game_id: String| {},
                                on_stream,
                                on_input,
                                data,
                            ) => {}
                            // Screen sharing was stopped outside Pulsar (system "Stop sharing",
                            // another app took the projection): the picture can't continue.
                            // Tell the viewer why (a "!" stats line = stream error on the
                            // desktop client), give it a moment on screen, then end cleanly.
                            msg = projection_stopped(&app3) => {
                                log::info!("pulsar host: screen projection stopped - ending sid={sid} peer={peer}");
                                let reason = DataMsg::Stats(format!("!{msg}"));
                                let _ = pulsar_core::service::send_data_via(&bye_sender, &reason).await;
                                tokio::time::sleep(Duration::from_millis(1500)).await;
                                let _ = pulsar_core::service::send_data_via(&bye_sender, &reason).await;
                                tokio::time::sleep(Duration::from_millis(1500)).await;
                                let _ = pulsar_core::service::send_bye_via(&bye_sender).await;
                            }
                            _ = kick2.notified() => {
                                // Tell the client it was kicked so it tears down INSTANTLY
                                // (a clean disconnect) instead of hanging on the frozen last
                                // frame until its stall watchdog — over a relay the client's
                                // recv never returns None when we vanish. serve_with (and the
                                // Session) is still alive in this select branch, so the Bye
                                // goes out. Mirrors the desktop host.
                                let _ = pulsar_core::service::send_bye_via(&bye_sender).await;
                                log::info!("pulsar host: kicked peer sid={sid} peer={peer}");
                            }
                        }

                        // ── Teardown ──────────────────────────────────────────
                        crate::call::session_gone(&app3, crate::call::CallKey::Host(sid as u64));
                        crate::clipsync::unregister_host(sid);
                        crate::copies::down(&app3, crate::copies::Role::Host, sid);
                        state3.peers.lock().unwrap().remove(&sid);
                        let _ = app3.emit("host-peer-disconnected", PeerDisconnectedPayload { sid });

                        if started.load(Ordering::SeqCst)
                            && ACTIVE_STREAMS.fetch_sub(1, Ordering::SeqCst) == 1
                        {
                            let _ = app3.pulsar_video().stop_host();
                        }
                        vfwd.abort();
                        afwd.abort();
                    });
                }
            }
        }
    });

    // Advertise on the LAN now that we're actually a host: (re)start the beacon with the
    // real bound port + our id (if registered), announcing. Merely opening the connect
    // screen keeps the beacon receive-only (net.rs), so this is what makes us discoverable
    // + directly reachable AFTER go_online — and only then.
    let disc_id = if id.0 >= pulsar_core::proto::DeviceId::MIN { Some(id) } else { None };
    crate::net::announce_as_host(&app, node_port, disc_id).await;

    // Offline (relay unreachable): the node is bound + its accept loop is live, so LAN
    // peers can still reach us DIRECTLY — surface that ip:port so the UI shows it in place
    // of the relay-only 9-digit id.
    let addr = if id.0 < pulsar_core::proto::DeviceId::MIN {
        let ip = crate::client::local_ip().await.unwrap_or_default();
        if !ip.is_empty() && node_port != 0 {
            format!("{ip}:{node_port}")
        } else {
            String::new()
        }
    } else {
        String::new()
    };
    let relay = crate::net::relay_refusal(&app).await.unwrap_or_default();
    Ok(OnlineResult { ok: true, id: id.0, password, addr, relay })
}

/// Resolves (with the viewer-facing reason) once the plugin reports that the screen
/// projection was stopped outside Pulsar after this call began (audit 2.21); pending forever
/// where there is no projection to lose (non-Android builds, a failed first poll).
async fn projection_stopped<R: Runtime>(app: &AppHandle<R>) -> String {
    #[cfg(mobile)]
    {
        use tauri_plugin_pulsar_video::PulsarVideoW5Ext as _;
        if let Ok(first) = app.pulsar_video().host_status() {
            loop {
                tokio::time::sleep(Duration::from_secs(1)).await;
                if let Ok(s) = app.pulsar_video().host_status() {
                    if s.stop_gen != first.stop_gen {
                        return s.message;
                    }
                }
            }
        }
    }
    let _ = app;
    std::future::pending::<String>().await
}

// ── go_offline ────────────────────────────────────────────────────────────────

/// Stop accepting new sessions and kick all active peers.
///
/// JS: `invoke('go_offline', {})`
#[tauri::command]
pub async fn go_offline<R: Runtime>(app: AppHandle<R>) -> Result<(), String> {
    let hs = app.state::<Mutex<Arc<HostState>>>().lock().unwrap().clone();
    hs.cancel.notify_one();
    // Before the kicks: a session that is not listed yet finds this and stays out.
    hs.retire();

    // Kick all active peers.
    let kick_handles: Vec<Arc<Notify>> = hs
        .peers
        .lock()
        .unwrap()
        .values()
        .map(|p| p.kick.clone())
        .collect();
    for kick in kick_handles {
        kick.notify_one();
    }

    // Stop native host capture.
    let _ = app.pulsar_video().stop_host();
    // Stop advertising on the LAN (back to receive-only) so we no longer appear/reachable.
    crate::net::stop_announcing(&app).await;
    log::info!("pulsar host: went offline");
    Ok(())
}

// ── new_password ──────────────────────────────────────────────────────────────

#[derive(Serialize)]
pub struct NewPasswordResult {
    pub password: String,
}

/// Rotate the OTP and emit `host-password` with the new value. Keeps it empty while no
/// one-time password is in use (unattended access, or the one-time password switched off).
///
/// JS: `invoke('new_password', {})` → `{password:String}`
#[tauri::command]
pub async fn new_password<R: Runtime>(app: AppHandle<R>) -> Result<NewPasswordResult, String> {
    let pw = if load_config(&app).otp_active() { gen_password() } else { String::new() };
    {
        let hs = app.state::<Mutex<Arc<HostState>>>().lock().unwrap().clone();
        *hs.otp.lock().unwrap() = pw.clone();
    }
    let _ = app.emit("host-password", HostPasswordPayload { password: pw.clone() });
    Ok(NewPasswordResult { password: pw })
}

/// Bring the live one-time password in line with the config after a settings change:
/// clear it while none is in use (`active` = core `Config::otp_active`), mint a fresh one
/// when it comes back while hosting. Emits `host-password` so the host screen follows.
pub(crate) fn sync_otp<R: Runtime>(app: &AppHandle<R>, active: bool) {
    let hs = app.state::<Mutex<Arc<HostState>>>().lock().unwrap().clone();
    let fresh = {
        let mut g = hs.otp.lock().unwrap();
        match pulsar_core::config::otp_store_action(active, crate::net::is_hosting(), g.is_empty()) {
            Some(mint) => {
                *g = if mint { gen_password() } else { String::new() };
                g.clone()
            }
            None => return,
        }
    };
    let _ = app.emit("host-password", HostPasswordPayload { password: fresh });
}

// ── respond_request ───────────────────────────────────────────────────────────

/// Resolve a pending incoming-connection approval request (from the JS sheet).
///
/// JS: `invoke('respond_request', { reqId, allow })`
#[tauri::command]
pub async fn respond_request<R: Runtime>(
    app: AppHandle<R>,
    req_id: u32,
    allow: bool,
) -> Result<(), String> {
    let hs = app.state::<Mutex<Arc<HostState>>>().lock().unwrap().clone();
    if let Some(req) = hs.pending.lock().unwrap().remove(&req_id) {
        let _ = req.answer.send(allow);
    }
    Ok(())
}

// ── disconnect_session ────────────────────────────────────────────────────────

/// Kick an active peer session by its `sid`.
///
/// JS: `invoke('disconnect_session', { sid })`
#[tauri::command]
pub async fn disconnect_session<R: Runtime>(app: AppHandle<R>, sid: u32) -> Result<(), String> {
    let hs = app.state::<Mutex<Arc<HostState>>>().lock().unwrap().clone();
    if let Some(peer) = hs.peers.lock().unwrap().get(&sid) {
        peer.kick.notify_one();
    }
    Ok(())
}

// ── revoke_paired_device ──────────────────────────────────────────────────────

/// End every live session of the device `key`, control first: nothing it still sends counts. Off
/// the list at once, so that a new one does not follow them (`start_control`).
fn end_sessions(peers: &mut HashMap<u32, PeerHandle>, key: &[u8; 32]) {
    peers.retain(|_, p| {
        let ends = p.key.as_ref() == Some(key);
        if ends {
            p.view_only.store(true, Ordering::Relaxed);
            p.control_lost.notify_one();
            p.kick.notify_one();
        }
        !ends
    });
}

/// Settings → Paired devices: remove a device. Its live sessions end.
///
/// JS: `invoke('revoke_paired_device', { key })` → whether an entry was removed; rejects when the
/// removal could not be saved (the sessions end, but the device is still paired).
#[tauri::command]
pub async fn revoke_paired_device<R: Runtime>(app: AppHandle<R>, key: String) -> Result<bool, String> {
    let Some(key) = crate::trust::parse_key(&key) else { return Ok(false) };
    let hs = app.state::<Mutex<Arc<HostState>>>().lock().unwrap().clone();
    let removed = crate::trust::remove_paired(&app, &key, || end_sessions(&mut hs.peers.lock().unwrap(), &key));
    if removed != Ok(false) {
        crate::copies::forget(&app, crate::copies::Role::Host, &key);
    }
    removed
}

// ── set_peer_control ──────────────────────────────────────────────────────────

/// Allow or block remote control for one connected session (`sid`). Blocked = view-only:
/// its input is dropped (anything it held is let go) and its clipboard is not synced. Emits
/// `host-peer-control`. For a paired device it covers all its sessions, and a block stays until
/// the user allows control again, here or in Settings → Paired devices (`trust::set_block`).
///
/// JS: `invoke('set_peer_control', { sid, allow })`
#[tauri::command]
pub async fn set_peer_control<R: Runtime>(app: AppHandle<R>, sid: u32, allow: bool) -> Result<(), String> {
    let hs = app.state::<Mutex<Arc<HostState>>>().lock().unwrap().clone();
    let found = hs.peers.lock().unwrap().get(&sid).map(|p| p.key);
    let Some(key) = found else {
        return Err(format!("no session {sid}"));
    };
    change_control(&app, Some(sid), key.as_ref(), allow)
}

/// Settings → Paired devices: give a blocked device its control back.
///
/// JS: `invoke('allow_paired_device', { key })`
#[tauri::command]
pub async fn allow_paired_device<R: Runtime>(app: AppHandle<R>, key: String) -> Result<(), String> {
    match crate::trust::parse_key(&key) {
        Some(k) => change_control(&app, None, Some(&k), true),
        None => Err("bad key".into()),
    }
}

fn change_control<R: Runtime>(
    app: &AppHandle<R>,
    sid: Option<u32>,
    key: Option<&[u8; 32]>,
    allow: bool,
) -> Result<(), String> {
    let hs = app.state::<Mutex<Arc<HostState>>>().lock().unwrap().clone();
    let mut changed = Vec::new();
    let saved = crate::trust::set_block(app, key, !allow, |whole_device| {
        changed = set_control(&hs.peers.lock().unwrap(), sid, key.filter(|_| whole_device), allow);
    });
    for sid in changed {
        let _ = app.emit("host-peer-control", PeerControlPayload { sid, view_only: !allow });
    }
    saved
}

// ── Control-service notice (DataMsg::InputUnavailable) ──────────────────────

/// Why remote control cannot reach this phone, if it cannot: this build has no control
/// AccessibilityService (the default release APK; only the host-control build has it, so
/// "switch it on" would not help), or it is there but off. `None` = control works.
fn control_failure<R: Runtime>(app: &AppHandle<R>) -> Option<pulsar_core::input::InputFailure> {
    use pulsar_core::input::InputFailure;
    let v = app.pulsar_video();
    if !v.a11y_available().map(|r| r.ok).unwrap_or(false) {
        Some(InputFailure::AndroidControlMissing)
    } else if !v.a11y_enabled().map(|r| r.ok).unwrap_or(false) {
        Some(InputFailure::AndroidControlOff)
    } else {
        None
    }
}

/// Tell the client its input does not reach this phone, and why (it shows a localized notice;
/// an old client shows its generic text for a token it does not know).
async fn tell_control_off(sender: &pulsar_core::SessionSender, f: pulsar_core::input::InputFailure) {
    log::warn!("pulsar host: remote control unavailable ({}) → client notice", f.as_wire());
    let reason = f.as_wire().to_string();
    let _ = pulsar_core::service::send_data_via(sender, &pulsar_core::service::DataMsg::InputUnavailable { reason }).await;
}

/// Rate limit for the mid-session check: look at the service at most every
/// [`ControlNotice::CHECK`] (a JNI call per press would be wasteful) and tell the client at
/// most every [`ControlNotice::REPEAT`].
#[derive(Default)]
struct ControlNotice {
    checked: Option<std::time::Instant>,
    told: Option<std::time::Instant>,
}

impl ControlNotice {
    const CHECK: std::time::Duration = std::time::Duration::from_secs(5);
    const REPEAT: std::time::Duration = std::time::Duration::from_secs(60);

    /// Whether to look at the service now (and records the look).
    fn due(&mut self, now: std::time::Instant) -> bool {
        if self.told.is_some_and(|t| now.duration_since(t) < Self::REPEAT)
            || self.checked.is_some_and(|t| now.duration_since(t) < Self::CHECK)
        {
            return false;
        }
        self.checked = Some(now);
        true
    }

    fn told(&mut self, now: std::time::Instant) {
        self.told = Some(now);
    }
}

#[cfg(test)]
mod control_notice_tests {
    use super::ControlNotice;
    use std::time::{Duration, Instant};

    #[test]
    fn checks_sparsely_and_repeats_once_a_minute() {
        let mut c = ControlNotice::default();
        let t0 = Instant::now();
        assert!(c.due(t0));
        assert!(!c.due(t0 + Duration::from_secs(1)), "checked a moment ago");
        assert!(c.due(t0 + ControlNotice::CHECK));
        c.told(t0 + ControlNotice::CHECK);
        assert!(!c.due(t0 + ControlNotice::CHECK + Duration::from_secs(30)), "told recently");
        assert!(c.due(t0 + ControlNotice::CHECK + ControlNotice::REPEAT));
    }
}

// ── open_a11y_settings / a11y_enabled ────────────────────────────────────────

/// Open Android's Accessibility settings (My Device → "Enable remote control").
#[tauri::command]
pub async fn open_a11y_settings<R: Runtime>(app: AppHandle<R>) -> Result<bool, String> {
    Ok(app.pulsar_video().open_a11y_settings().map(|r| r.ok).unwrap_or(false))
}

/// Whether the control AccessibilityService is currently enabled.
#[tauri::command]
pub async fn a11y_enabled<R: Runtime>(app: AppHandle<R>) -> Result<bool, String> {
    Ok(app.pulsar_video().a11y_enabled().map(|r| r.ok).unwrap_or(false))
}

/// Whether the control AccessibilityService exists in this build at all. `false` in the
/// default release APK, which strips it so Play Protect lets the app install from a
/// browser; the host screen then offers screen sharing only and says why.
#[tauri::command]
pub async fn a11y_available<R: Runtime>(app: AppHandle<R>) -> Result<bool, String> {
    Ok(app.pulsar_video().a11y_available().map(|r| r.ok).unwrap_or(false))
}

/// Whether Android 13+ will show "Restricted setting" for the accessibility service until
/// the user allows restricted settings in App info (the app was not installed by a store).
#[tauri::command]
pub async fn a11y_restricted<R: Runtime>(app: AppHandle<R>) -> Result<bool, String> {
    Ok(app.pulsar_video().a11y_restricted().map(|r| r.ok).unwrap_or(false))
}

/// Open this app's App info page (⋮ → "Allow restricted settings").
#[tauri::command]
pub async fn open_app_info<R: Runtime>(app: AppHandle<R>) -> Result<bool, String> {
    Ok(app.pulsar_video().open_app_info().map(|r| r.ok).unwrap_or(false))
}

/// Whether the "draw over other apps" overlay permission is granted — gates the
/// visible remote-control cursor (injection works without it, just no pointer shown).
#[tauri::command]
pub async fn overlay_granted<R: Runtime>(app: AppHandle<R>) -> Result<bool, String> {
    Ok(app.pulsar_video().overlay_granted().map(|r| r.ok).unwrap_or(false))
}

/// Open the system settings to grant the overlay ("draw over other apps") permission.
#[tauri::command]
pub async fn request_overlay<R: Runtime>(app: AppHandle<R>) -> Result<bool, String> {
    Ok(app.pulsar_video().request_overlay().map(|r| r.ok).unwrap_or(false))
}

/// Push the app-UI language (tr/en/ru/kk/zh) down to the Android layer so notification
/// strings match the in-app language instead of the device locale.
#[tauri::command]
pub async fn set_notif_lang<R: Runtime>(app: AppHandle<R>, lang: String) -> Result<bool, String> {
    Ok(app.pulsar_video().set_notif_lang(&lang).map(|r| r.ok).unwrap_or(false))
}

/// Ensure the POST_NOTIFICATIONS runtime permission (Android 13+): without it the
/// incoming-connection heads-up from `notify_request` is silently dropped. Fires the
/// system dialog when missing; returns whether it was already granted.
#[tauri::command]
pub async fn notif_permission<R: Runtime>(app: AppHandle<R>) -> Result<bool, String> {
    Ok(app.pulsar_video().notif_permission().map(|r| r.ok).unwrap_or(false))
}

#[cfg(test)]
mod scroll_tests {
    use super::ScrollNotches;

    #[test]
    fn a_hi_res_notch_is_one_swipe() {
        let mut s = ScrollNotches::default();
        let sent: Vec<_> = (0..8).map(|_| s.push(0.0, 12.5)).collect();
        assert_eq!(sent.iter().filter(|(_, y)| *y != 0.0).count(), 1);
        assert_eq!(sent[7], (0.0, 100.0));
        assert_eq!(s.push(0.0, 300.0), (0.0, 300.0)); // plain notches pass straight through
    }

    #[test]
    fn a_reversal_drops_the_old_remainder() {
        let mut s = ScrollNotches::default();
        assert_eq!(s.push(0.0, 60.0), (0.0, 0.0));
        assert_eq!(s.push(0.0, -60.0), (0.0, 0.0)); // not +60 - 60 = nothing forever
        assert_eq!(s.push(0.0, -40.0), (0.0, -100.0));
        assert_eq!(s.push(-100.0, f64::NAN), (-100.0, 0.0));
    }
}

#[cfg(test)]
mod codec_tests {
    use super::prioritise_codecs;

    fn v(s: &[&str]) -> Vec<String> {
        s.iter().map(|c| c.to_string()).collect()
    }

    #[test]
    fn probe_order_matches_the_desktop_host() {
        assert_eq!(prioritise_codecs(&v(&["h264", "h265", "av1"])), v(&["av1", "h265", "h264"]));
        assert_eq!(prioritise_codecs(&v(&["video/hevc", "video/avc"])), v(&["h265", "h264"]));
    }

    #[test]
    fn h264_is_always_advertised() {
        assert_eq!(prioritise_codecs(&v(&["h265"])), v(&["h265", "h264"]));
        assert_eq!(prioritise_codecs(&[]), v(&["h264"]));
    }
}

#[cfg(test)]
mod control_tests {
    use super::*;

    fn peer(key: Option<u8>) -> PeerHandle {
        PeerHandle {
            kick: Arc::new(Notify::new()),
            view_only: Arc::new(false.into()),
            control_lost: Arc::new(Notify::new()),
            blocked: Arc::new(false.into()),
            key: key.map(|k| [k; 32]),
            peer: String::new(),
            pq: true,
        }
    }

    #[test]
    fn a_further_session_of_a_watching_device_only_watches() {
        use AuthVia::*;
        let peers = HashMap::from([(1, peer(Some(7))), (2, peer(None))]);
        let start = |via, by_user, setting| start_control(&peers, Some(&[7; 32]), via, by_user, setting);
        assert_eq!(start(Password, false, false), (false, false));
        assert_eq!(start(Password, false, true), (true, false));
        // Started without control: passed on, but not as a block by hand.
        peers[&1].view_only.store(true, Ordering::Relaxed);
        assert_eq!(start(Password, false, false), (true, false));
        set_control(&peers, Some(1), None, false);
        for via in [Password, Unattended, Paired] {
            assert_eq!(start(via, false, false), (true, true));
        }
        // The user tapped Allow for the new one; a stored block still holds.
        assert_eq!(start(Operator, false, false), (false, false));
        assert_eq!(start(Operator, true, false), (true, true));
        // Other devices, and one without a key, are not concerned.
        set_control(&peers, Some(2), None, false);
        assert_eq!(start_control(&peers, Some(&[8; 32]), Password, false, false), (false, false));
        assert_eq!(start_control(&peers, None, Password, false, false), (false, false));
    }

    #[test]
    fn a_block_by_hand_covers_the_device_when_it_pairs() {
        let peers = HashMap::from([(1, peer(Some(7))), (2, peer(Some(7))), (3, peer(Some(8)))]);
        assert_eq!(spread_block(&peers, &[7; 32], false), None);
        peers[&1].view_only.store(true, Ordering::Relaxed);
        assert_eq!(spread_block(&peers, &[7; 32], false), None, "only started without control");
        // Blocked on one session, pairing asked on the other.
        set_control(&peers, Some(1), None, false);
        assert_eq!(spread_block(&peers, &[7; 32], false).map(|v| v.len()), Some(2));
        assert!(peers[&2].view_only.load(Ordering::Relaxed) && !peers[&3].view_only.load(Ordering::Relaxed));
        // The blocked session itself is gone from the list already.
        assert_eq!(spread_block(&peers, &[9; 32], true), Some(vec![]));
    }

    /// Runs `next_input` until the session ends or nothing comes for a moment: the events passed
    /// on and the ones that let go.
    async fn drain(
        rx: &mut tokio::sync::mpsc::UnboundedReceiver<InputEvent>,
        p: &PeerHandle,
        held: &mut SessionHeld<'_>,
    ) -> (Vec<InputEvent>, Vec<InputEvent>) {
        let (mut passed, ups) = (Vec::new(), Mutex::new(Vec::new()));
        let inject = |e| ups.lock().unwrap().push(e);
        while let Ok(Some(ev)) = tokio::time::timeout(
            Duration::from_millis(50),
            next_input(rx, &p.control_lost, &p.view_only, held, &inject),
        )
        .await
        {
            held.observe(&ev);
            passed.push(ev);
        }
        (passed, ups.into_inner().unwrap())
    }

    #[tokio::test]
    async fn held_input_is_let_go_when_control_or_the_session_ends() {
        const ALT: u32 = 56;
        const CTRL: u32 = 29;
        let key = |code, down| InputEvent::Key { code, down };
        let click = |down| InputEvent::PointerButton { button: 0, down };
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let peers = HashMap::from([(1, peer(Some(7)))]);
        let p = &peers[&1];
        let all = HeldBySession::default();
        let mut held = SessionHeld::new(1, &all);
        for ev in [key(ALT, true), key(CTRL, true), key(CTRL, false), click(true)] {
            tx.send(ev).unwrap();
        }
        let (passed, ups) = drain(&mut rx, p, &mut held).await;
        assert!(passed.len() == 4 && ups.is_empty());
        // Blocked: at once, without waiting for the client's next event. That one is dropped.
        set_control(&peers, Some(1), None, false);
        assert_eq!(drain(&mut rx, p, &mut held).await, (vec![], vec![key(ALT, false), click(false)]));
        tx.send(key(CTRL, true)).unwrap();
        assert_eq!(drain(&mut rx, p, &mut held).await, (vec![], vec![]), "nothing held, nothing twice");
        // Allowed again, then the client is gone with a key down.
        set_control(&peers, Some(1), None, true);
        tx.send(key(CTRL, true)).unwrap();
        assert_eq!(drain(&mut rx, p, &mut held).await, (vec![key(CTRL, true)], vec![]));
        drop(tx);
        assert_eq!(drain(&mut rx, p, &mut held).await, (vec![], vec![key(CTRL, false)]));
        assert!(all.lock().unwrap().is_empty());
    }

    #[test]
    fn letting_go_of_meta_is_not_a_tap() {
        let key = |code, down| InputEvent::Key { code, down };
        let all = HeldBySession::default();
        let mut held = SessionHeld::new(1, &all);
        held.observe(&key(56, true));
        held.observe(&key(125, true));
        assert_eq!(held.let_go(), [key(0, true), key(56, false), key(125, false)]);
        assert!(held.let_go().is_empty());
    }

    /// The client reconnected while its old session was still timing out.
    #[test]
    fn an_old_session_does_not_lift_what_the_new_one_holds() {
        let key = |code, down| InputEvent::Key { code, down };
        let click = |down| InputEvent::PointerButton { button: 0, down };
        let all = HeldBySession::default();
        let (mut old, mut new) = (SessionHeld::new(1, &all), SessionHeld::new(2, &all));
        for ev in [key(29, true), key(56, true), key(125, true), click(true)] {
            old.observe(&ev);
        }
        for ev in [key(29, true), key(125, true), click(true), key(42, true), key(42, false)] {
            new.observe(&ev);
        }
        assert_eq!(old.let_go(), [key(56, false)]);
        assert_eq!(new.let_go(), [key(0, true), key(29, false), key(125, false), click(false)]);
        assert!(all.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn nothing_is_asked_once_hosting_is_over() {
        let hs = HostState::default();
        let open = add_request(&hs, 1, true);
        hs.retire();
        assert!(open.await.is_err(), "an open request is refused");
        // One that was still on its way to the sheet.
        assert!(add_request(&hs, 2, true).await.is_err());
        assert!(hs.pending.lock().unwrap().is_empty());
    }

    #[test]
    fn a_block_covers_the_session_or_the_whole_device() {
        let peers = HashMap::from([(1, peer(Some(7))), (2, peer(Some(7))), (3, peer(Some(8)))]);
        let watching = || {
            let mut v: Vec<u32> =
                peers.iter().filter(|(_, p)| p.view_only.load(Ordering::Relaxed)).map(|(s, _)| *s).collect();
            v.sort();
            v
        };
        set_control(&peers, Some(1), None, false);
        assert_eq!(watching(), [1]);
        assert_eq!(set_control(&peers, Some(1), Some(&[7; 32]), false).len(), 2);
        assert_eq!(watching(), [1, 2]);
        assert!(peers[&2].blocked.load(Ordering::Relaxed));
        // From Settings: by the key alone.
        assert_eq!(set_control(&peers, None, Some(&[7; 32]), true).len(), 2);
        assert!(watching().is_empty());
        assert!(set_control(&peers, None, Some(&[9; 32]), true).is_empty());
    }

    #[tokio::test]
    async fn a_removed_device_loses_control_and_every_session() {
        let mut peers = HashMap::from([(1, peer(Some(7))), (2, peer(Some(7))), (3, peer(Some(8))), (4, peer(None))]);
        // As the session tasks hold them.
        let held: Vec<_> = peers.iter().map(|(s, p)| (*s, p.kick.clone(), p.view_only.clone(), p.blocked.clone())).collect();
        end_sessions(&mut peers, &[7; 32]);
        assert!(peers.len() == 2 && peers.contains_key(&3) && peers.contains_key(&4));
        assert_eq!(start_control(&peers, Some(&[7; 32]), AuthVia::Password, false, false), (false, false), "it may log in again");
        for (sid, kick, view_only, blocked) in held {
            let ends = sid < 3;
            assert_eq!(view_only.load(Ordering::Relaxed), ends);
            // The kick waits for a session that is not listening yet.
            let kicked = tokio::time::timeout(std::time::Duration::from_millis(20), kick.notified()).await.is_ok();
            assert_eq!(kicked, ends, "session {sid}");
            assert!(!blocked.load(Ordering::Relaxed), "not a block by hand");
        }
    }
}
