//! M4 live client: connect to a host via the relay (or direct IP) and stream its
//! video onto the native surface.
//!
//! Drives pulsar-core (register → connect → authenticate → request_stream with
//! media-over-session), reads RTP video out of the encrypted session, runs it
//! through the [`crate::rtp`] depacketizer, and hands Annex-B access units to the
//! native decoder plugin (`PulsarVideo::feed_au`). The webview UI sits on top of
//! the surface the decoder renders into (Path A).
//!
//! ## W2-rust additions
//! - `conn-phase` events emitted at each milestone (transport, auth, preparing).
//! - 45-second overall timeout + 30-second post-auth timeout → `connect-timed-out`.
//! - `target` param (renamed from `id`) branches on `DeviceId::parse` vs
//!   `SocketAddr`/`connect_direct` for IP-direct LAN connections.
//! - `mode`, `codec`, `fps`, `bitrate_kbps`, `width`, `height`, `quality` params
//!   are threaded into `StreamReq` (game mode → `QualityPref::Latency`).
//! - Read loop `select!`s on cancel `Notify` (from `session_cmds::SessionRegistry`)
//!   and a restream `mpsc` channel.
//! - Emits `play-ended { slot, reason }` on all read-loop exit paths.
//!
//! ## W3-rust additions
//! - Auth race loop: on `HostAuth::NeedPassword`, emits `auth-prompt { slot, peer }`
//!   and awaits a `submit_password` oneshot from `PwPending` (30-second timeout).
//!   On timeout emits `auth-prompt` with reason "timeout" and aborts the connect.
//! - Read loop now tracks fps/mbps over a ~1-second window and emits `play-stats`.
//! - Emits `play-firstframe { slot }` on the first decoded access unit.
//! - Emits `play-stall { slot, stalled: true }` after ~2 seconds without a
//!   `TAG_VIDEO` packet; emits `play-stall { slot, stalled: false }` on resume.
//! - Restream path: on a new `StreamReq` from the quality commands, re-calls
//!   `request_stream` + re-arms `start_stream` for the new SPS. Stores the req
//!   back into `SessionRegistry::last_req` via `update_last_req`.
//! - Calls `pulsar_video().set_aspect` on stream entry (no-op stub until
//!   W3-media-native adds the `set_aspect` method to the plugin — see cross-lane
//!   note at the call site).

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use serde::Serialize;
use tauri::{AppHandle, Emitter, Manager, Runtime};
use tauri_plugin_pulsar_video::PulsarVideoExt;
use tokio::io::AsyncWriteExt;
use tokio::sync::oneshot;
use tokio::time::timeout;

use pulsar_core::proto::DeviceId;
use pulsar_core::adapt::caps::{mobile_auto_cap_kbps, path_cap_kbps};
use pulsar_core::adapt::pong::PongMatcher;
use pulsar_core::adapt::repair::{
    decoder_sheds, rtp_timestamp, FecShare, FrameClock, KeyframePacer, RepairTracker, KF_GAP_MAX_FROZEN,
    REPAIR_SWEEP_MS,
};
use pulsar_core::adapt::{self, Controller};
use pulsar_core::service::{
    self, query_stream_caps, recv_host_auth, request_games, request_launch, request_stream,
    send_auth, send_bye, send_data_via, send_totp, AuthOutcome, ClientStats, DataMsg,
    GameInfo, HostAuth, InputEvent, LossRecovery, StreamReq,
};
use pulsar_core::{NetworkMode, QualityPref, SessionSender, Transport};

use crate::config::load_config;
use crate::rtp::{Codec, Depacketizer};
use crate::session_cmds::{ActivePane, ClaimedDisplays, PwPending, SessionRegistry};

// ── Connect / connection-phase timeouts ───────────────────────────────────────

/// Total time budget from `node.connect()` through `request_stream` (connect +
/// auth + stream-setup). Mirrors the desktop's `CONNECT_TIMEOUT_MS = 45_000`.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(45);

/// Additional time allowed AFTER authentication succeeds for `request_stream` to
/// complete. Mirrors the desktop's `POST_AUTH_TIMEOUT_MS = 30_000`.
const POST_AUTH_TIMEOUT: Duration = Duration::from_secs(30);

/// How long we wait for the user to enter a password after an `auth-prompt`.
const PW_SUBMIT_TIMEOUT: Duration = Duration::from_secs(60);

/// Reserved slot for the game-mode games FETCH (`list_remote_games`). Distinct from
/// the real stream slots (0/1) so a fetch's auth-prompt/OTP + cancel never collide
/// with a live or upcoming stream session. The auth sheet keys its DOM off the slot,
/// so any value works; `submit_password(FETCH_SLOT, …)` routes to the right pending.
const FETCH_SLOT: u8 = 200;

/// Interval for fps/mbps stats emission.
const STATS_INTERVAL: Duration = Duration::from_secs(1);

/// After this many consecutive milliseconds without a TAG_VIDEO packet, emit
/// `play-stall { stalled: true }`.
const STALL_THRESHOLD: Duration = Duration::from_millis(2000);

// ── InputSenders managed state ────────────────────────────────────────────────

/// Live per-slot input senders: each connected session's [`SessionSender`] so the
/// `send_pointer`/`send_button`/`send_scroll`/… commands can forward touch from
/// the webview to the remote host concurrently with the read loop.
#[derive(Default)]
pub struct InputSenders(pub Mutex<HashMap<u8, SessionSender>>);

// ── Per-slot reconnect generation (start_stream/register race guard) ──────────

/// Monotonic per-slot counter bumped by `connect_host` right BEFORE it arms the
/// native decoder (`start_stream`), and captured by that connect's read loop. A
/// superseded old read loop for the same slot captured an earlier value, so it
/// fails the generation check at teardown and skips its slot-keyed cleanup
/// (`stop_stream`/`remove`/`play-ended`) even in the window BEFORE the new loop's
/// `register()` installs its `is_owner` token. Without this, a reconnect whose old
/// loop finished teardown inside that window tore down the freshly-armed new
/// session (reconnect appears to succeed, then instantly goes black/ends).
/// Module-global (not Tauri managed state) so the fix stays self-contained here;
/// keyed by slot so one slot's reconnect never supersedes another's.
static SLOT_GEN: LazyLock<Mutex<HashMap<u8, u64>>> = LazyLock::new(|| Mutex::new(HashMap::new()));

/// Bump `slot`'s reconnect generation and return the new value.
fn bump_slot_gen(slot: u8) -> u64 {
    let mut g = SLOT_GEN.lock().unwrap();
    let n = g.entry(slot).or_insert(0);
    *n += 1;
    *n
}

/// The current reconnect generation for `slot` (0 if never connected).
pub(crate) fn current_slot_gen(slot: u8) -> u64 {
    *SLOT_GEN.lock().unwrap().get(&slot).unwrap_or(&0)
}

#[cfg(test)]
mod slot_gen_tests {
    use super::{bump_slot_gen, current_slot_gen};

    #[test]
    fn generation_bumps_monotonically_per_slot() {
        // High, otherwise-unused slots so this can't collide with real connect logic
        // or other tests sharing the process-global SLOT_GEN map.
        let slot = 240u8;
        let g1 = bump_slot_gen(slot);
        let g2 = bump_slot_gen(slot);
        assert_eq!(g2, g1 + 1, "same slot must advance by exactly one");
        assert_eq!(current_slot_gen(slot), g2, "current reflects the last bump");
        // A never-bumped slot reads 0 and is independent of `slot`.
        assert_eq!(current_slot_gen(241u8), 0);
    }
}

#[cfg(test)]
mod ladder_tests {
    use super::{apply_ladder, decoder_sheds_step, restream_controller};
    use pulsar_core::adapt::{self, Controller};

    fn ctl(native: (u32, u32, u32), game: bool, start_kbps: u32) -> Controller {
        let mut cfg = adapt::Config::new(adapt::codec_from_wire("h265"), 50_000);
        cfg.native = native;
        cfg.start_kbps = start_kbps;
        apply_ladder(&mut cfg, game);
        Controller::new(cfg)
    }

    #[test]
    fn no_rung_exceeds_the_decoder_capped_top() {
        for game in [false, true] {
            for native in [(1920, 1080, 120), (1920, 1080, 60), (1280, 720, 30), (2560, 1440, 90), (854, 480, 60), (1280, 720, 120)] {
                let c = ctl(native, game, 0);
                for p in c.points() {
                    assert!(p.width <= native.0 && p.height <= native.1 && p.fps <= native.2, "{p:?} over {native:?}");
                }
            }
        }
    }

    #[test]
    fn floors_fit_a_phone() {
        // Remote: 720p floor (the last-resort rung is 720p30 too); game: 720p60 + 720p30 last resort.
        let c = ctl((1920, 1080, 60), false, 0);
        assert!(c.points().iter().all(|p| p.height >= 720));
        let g = ctl((1920, 1080, 60), true, 0);
        assert!(g.points().iter().all(|p| p.height >= 720 && (p.fps >= 60 || (p.height, p.fps) == (720, 30))));
    }

    #[test]
    fn a_thin_start_picks_a_lighter_rung() {
        let top = ctl((1920, 1080, 60), true, 50_000).point();
        let thin = ctl((1920, 1080, 60), true, 1_500).point();
        assert_eq!((top.width, top.height, top.fps), (1920, 1080, 60));
        assert!(thin.height < 1080, "{thin:?}");
    }

    #[test]
    fn a_restream_on_a_phone_link_keeps_the_running_rate() {
        let mut cfg = adapt::Config::new(adapt::codec_from_wire("h265"), 50_000);
        cfg.native = (1920, 1080, 60);
        cfg.start_kbps = 20_000;
        cfg.startup_windows = 0;
        cfg.mobile = true;
        apply_ladder(&mut cfg, true);
        let c = restream_controller(cfg);
        assert!(c.target_kbps() >= 20_000, "{}", c.target_kbps());
        let p = c.point();
        assert_eq!((p.width, p.height, p.fps), (1920, 1080, 60));
    }

    #[test]
    fn a_shedding_decoder_steps_the_fps_down() {
        let mut c = ctl((1920, 1080, 120), true, 50_000);
        let before = c.point();
        let d = decoder_sheds_step(&mut c);
        let p = d.point.expect("a lower fps rung");
        assert!(p.fps < before.fps, "{before:?} -> {p:?}");
    }
}

// ── conn-phase event ─────────────────────────────────────────────────────────

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
struct ConnPhasePayload {
    slot: u8,
    phase: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    transport: Option<String>,
}

// ── relay health probe (home-screen indicator) ───────────────────────────────

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RelayHealth {
    pub healthy: bool,
    pub latency_ms: u32,
}

/// Lightweight relay reachability probe for the Connect-screen status indicator.
/// Sends a single bogus-id `Heartbeat` to the relay and waits up to 2s for ANY
/// reply: the relay always answers a heartbeat (a `HeartbeatAck` when authed, or a
/// `NotRegistered` error otherwise), so any datagram back means the relay is up.
/// No registration and no device entry — unlike `register()` it has no side
/// effects and isn't rate-limited (the relay only throttles `Register`).
///
/// JS: `invoke('relay_health', { relay })` → `{ healthy, latencyMs }`.
#[tauri::command]
pub async fn relay_health<R: Runtime>(
    app: AppHandle<R>,
    relay: String,
) -> Result<RelayHealth, String> {
    use pulsar_core::proto::{encode, ClientMsg, DeviceId, Token};
    let relay_str = if relay.is_empty() { load_config(&app).relay } else { relay };
    let addr: SocketAddr = crate::net::parse_relay(&relay_str).await?;
    let sock = tokio::net::UdpSocket::bind("0.0.0.0:0")
        .await
        .map_err(|e| e.to_string())?;
    sock.connect(addr).await.map_err(|e| e.to_string())?;
    let probe = encode(&ClientMsg::Heartbeat {
        id: DeviceId(0),
        token: Token([0u8; 16]),
    });
    let start = std::time::Instant::now();
    sock.send(&probe).await.map_err(|e| e.to_string())?;
    let mut buf = [0u8; 256];
    let ok = tokio::time::timeout(std::time::Duration::from_millis(2000), sock.recv(&mut buf))
        .await
        .map(|r| r.is_ok())
        .unwrap_or(false);
    Ok(RelayHealth {
        healthy: ok,
        latency_ms: if ok { start.elapsed().as_millis() as u32 } else { 0 },
    })
}

/// Best-effort local LAN IP of this device, shown on the host screen so peers on
/// the same network can connect by address. Opens a UDP socket toward a public
/// address (no packets are actually sent) and reads the chosen source IP.
/// JS: `invoke('local_ip')` → "192.168.x.y" (or "" if unavailable).
#[tauri::command]
pub async fn local_ip() -> Result<String, String> {
    let sock = match tokio::net::UdpSocket::bind("0.0.0.0:0").await {
        Ok(s) => s,
        Err(_) => return Ok(String::new()),
    };
    if sock.connect("8.8.8.8:80").await.is_err() {
        return Ok(String::new());
    }
    Ok(sock
        .local_addr()
        .map(|a| a.ip().to_string())
        .unwrap_or_default())
}

/// The local UDP port this device's relay node is currently bound to, or `0` if the
/// node hasn't been created yet (no connection/host session this run). The Settings
/// "local port" field shows it as the live placeholder when no port is pinned.
/// JS: `invoke('node_port')` → u16.
#[tauri::command]
pub async fn node_port<R: Runtime>(app: AppHandle<R>) -> Result<u16, String> {
    let shared = app.state::<crate::net::SharedNode>();
    let g = shared.0.lock().await;
    Ok(g.as_ref()
        .and_then(|i| i.node.local_addr().ok())
        .map(|a| a.port())
        .unwrap_or(0))
}

/// App version + whether this is a local/debug build (`cargo`/`tauri … dev`) vs a
/// CI release. The Settings "About" card shows it so a dev build is clearly marked.
/// JS: `invoke('app_build_info')` → `{ version, local }`.
///
/// The version comes from the Tauri config, not `CARGO_PKG_VERSION`: the release
/// workflow stamps the computed version only through `tauri android build --config`
/// and never rewrites Cargo.toml, so `CARGO_PKG_VERSION` is stuck at the placeholder.
/// The in-app updater (`app.getVersion()`) reads the same value.
#[derive(Serialize)]
pub struct BuildInfo {
    pub version: String,
    pub local: bool,
}

#[tauri::command]
pub async fn app_build_info<R: Runtime>(app: AppHandle<R>) -> Result<BuildInfo, String> {
    Ok(BuildInfo {
        version: app.package_info().version.to_string(),
        local: cfg!(debug_assertions),
    })
}

fn emit_phase<R: Runtime>(app: &AppHandle<R>, slot: u8, phase: &str, transport: Option<&str>) {
    let _ = app.emit(
        "conn-phase",
        ConnPhasePayload {
            slot,
            phase: phase.to_string(),
            transport: transport.map(str::to_string),
        },
    );
}

// ── play-ended event ──────────────────────────────────────────────────────────

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
struct PlayEndedPayload {
    slot: u8,
    reason: String,
}

fn emit_play_ended<R: Runtime>(app: &AppHandle<R>, slot: u8, reason: &str) {
    let _ = app.emit("play-ended", PlayEndedPayload { slot, reason: reason.to_string() });
}

// ── play-stats event ──────────────────────────────────────────────────────────

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
struct PlayStatsPayload {
    slot: u8,
    fps: f32,
    mbps: f32,
    transport: String,
}

fn emit_play_stats<R: Runtime>(
    app: &AppHandle<R>,
    slot: u8,
    fps: f32,
    mbps: f32,
    transport: &str,
) {
    let _ = app.emit(
        "play-stats",
        PlayStatsPayload { slot, fps, mbps, transport: transport.to_string() },
    );
}

// ── play-firstframe event ─────────────────────────────────────────────────────

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
struct PlayFirstFramePayload {
    slot: u8,
}

fn emit_play_firstframe<R: Runtime>(app: &AppHandle<R>, slot: u8) {
    let _ = app.emit("play-firstframe", PlayFirstFramePayload { slot });
}

// ── play-rtt event (network round-trip latency for the perf HUD) ──────────────

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
struct PlayRttPayload {
    slot: u8,
    rtt: f64, // milliseconds
}

fn emit_play_rtt<R: Runtime>(app: &AppHandle<R>, slot: u8, rtt: f64) {
    let _ = app.emit("play-rtt", PlayRttPayload { slot, rtt });
}

/// Connect to the native decoder's loopback AU socket (the plugin returns `port=N`
/// from `start_stream`). Streaming raw length-prefixed access units over this socket
/// bypasses the per-frame base64+JSON IPC, which marshalled at ~12 ms/call and capped
/// throughput near 84 fps (→ unbounded backlog ≈ 1 s latency at 120 fps). `None` falls
/// the read loop back to the IPC `feed_au` path (still fine up to ~60 fps).
async fn connect_au_socket(detail: &str) -> Option<tokio::net::TcpStream> {
    let port: u16 = detail.strip_prefix("port=").and_then(|s| s.trim().parse().ok())?;
    match tokio::net::TcpStream::connect(("127.0.0.1", port)).await {
        Ok(s) => {
            let _ = s.set_nodelay(true);
            log::info!("pulsar: au-socket connected :{port}");
            Some(s)
        }
        Err(e) => {
            log::warn!("pulsar: au-socket connect :{port} failed: {e:?} — falling back to IPC feed");
            None
        }
    }
}

// ── play-stall event ──────────────────────────────────────────────────────────

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
struct PlayStallPayload {
    slot: u8,
    stalled: bool,
}

fn emit_play_stall<R: Runtime>(app: &AppHandle<R>, slot: u8, stalled: bool) {
    let _ = app.emit("play-stall", PlayStallPayload { slot, stalled });
}

// ── play-decode-limit event ───────────────────────────────────────────────────

/// The phone's decoder could not keep up and the stream runs at `fps` instead of the
/// session's `user_fps` (`fps < user_fps`), or a retry put it back (`fps == user_fps`).
/// The UI shows a short note either way.
#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
struct PlayDecodeLimitPayload {
    slot: u8,
    fps: u32,
    user_fps: u32,
}

fn emit_play_decode_limit<R: Runtime>(app: &AppHandle<R>, slot: u8, fps: u32, user_fps: u32) {
    let _ = app.emit("play-decode-limit", PlayDecodeLimitPayload { slot, fps, user_fps });
}

/// What `SessionRegistry::last_req` keeps: the stream request with the SESSION's size and fps
/// (the ladder's top rung), not the rung the controller runs at now (a thin link's 720p30, a
/// decoder-forced lower fps). A session-menu restream (codec, bitrate, ...) builds on `last_req`
/// and rebuilds the controller from its size and fps: a stored lower rung would become the
/// session's new top for good.
fn user_view(req: &StreamReq, user_top: (u32, u32, u32)) -> StreamReq {
    let mut r = req.clone();
    (r.width, r.height, r.fps) = user_top;
    r
}

// ── auth-prompt event ─────────────────────────────────────────────────────────

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
struct AuthPromptPayload {
    slot: u8,
    peer: String,
    /// `"password"` (the host's one-time password) or `"totp"` (the host has 2FA on: the
    /// 6-digit authenticator code, after the password step).
    kind: &'static str,
    /// The previous answer was wrong (the sheet shows that).
    retry: bool,
}

fn emit_auth_prompt<R: Runtime>(app: &AppHandle<R>, slot: u8, peer: &str, kind: &'static str, retry: bool) {
    let _ = app.emit("auth-prompt", AuthPromptPayload { slot, peer: peer.to_string(), kind, retry });
}

// ── Adaptive streaming ──────────────────────────────────────────────────────
// The controller lives in `pulsar_core::adapt` (shared with the desktop app, Phase 1 of
// pulsar-core/docs/adaptive-streaming.md): loss + keepalive RTT + a per-frame delay-gradient
// estimator → target rate, operating point (resolution × fps ladder), encoder bitrate net
// of FEC, and the host's loss-recovery mode. This file measures and actuates only.

/// Decision cadence (the controller works on 2 s windows).
const ABR_TICK: Duration = Duration::from_millis(2000);
/// Ladder floor height on a phone, remote-desktop sessions. The desktop holds 1080 there
/// (readable text on a monitor); a phone screen shows 720p text about as legibly, the split
/// view's secondary panes already stream 720p, and a cellular link that can't carry 1080p
/// should trade resolution before it starves the encoder.
const REMOTE_MIN_HEIGHT: u32 = 720;

/// The resolution / fps ladder on a phone (desktop play.rs parity, floors sized for a phone
/// screen). The top rung is `acfg.native`: the requested size and the fps already capped to
/// what this phone's decoder declares for it (`decode_caps::effective_fps`). Every rung is at
/// most that size and that fps, so the ladder never asks the host for more than the decoder
/// can take.
/// * Remote desktop: hold 720p ([`REMOTE_MIN_HEIGHT`]), adapt fps + bitrate; desktop content
///   needs fewer bits than the game-content table assumes (`min_kbps_scale` 0.5, as desktop).
/// * Game: keep 60 fps, give up resolution down to 720p (desktop's floor, maintainer decision
///   2026-11-09); 720p60 is the bottom of the normal ladder.
/// * Both: a last-resort 720p30 rung under the floors, for a path that can't carry the floor
///   rung (desktop 2026-11-13 hotspot).
fn apply_ladder(acfg: &mut adapt::Config, game_mode: bool) {
    acfg.ladder = true;
    if game_mode {
        acfg.min_fps = 60;
        acfg.min_height = 720;
    } else {
        acfg.min_height = REMOTE_MIN_HEIGHT;
        acfg.min_kbps_scale = 0.5;
    }
    acfg.last_resort = Some((720, 30));
}

/// The phone's decoder sheds frames (`decoder_sheds`, several windows running). With the
/// ladder on, `Controller::client_decoder_sheds` (the ladder-off step) does nothing; the
/// controller's ladder-on step is `client_decode_bound`, which wants the decoder's time per
/// frame, and MediaCodec does not report one. A decoder that sheds what it is fed is one whose
/// time per frame fills the frame budget, so the budget itself is passed: the controller then
/// steps to the best lighter rung with a lower fps whose pixel-scaled estimate fits (one fps
/// rung at the same size when there is one) and caps the ladder there, retried later.
fn decoder_sheds_step(ctl: &mut Controller) -> adapt::Decision {
    let fps = ctl.point().fps.max(1);
    ctl.client_decode_bound(1000.0 / fps as f32)
}
/// The controller a session-menu restream rebuilds: it starts at `acfg.start_kbps` (the
/// picked bitrate, or the rate the link was just running at). On a phone link the core caps a
/// new controller's start at `MOBILE_START_KBPS` (a session's first seconds, where the probe
/// reads a cellular link's burst); mid-session that would throw away a rate the link has
/// already proven and step the ladder down for nothing, so the start is restored and the
/// rung re-picked for it.
fn restream_controller(acfg: adapt::Config) -> Controller {
    let start = acfg.start_kbps;
    let mut ctl = Controller::new(acfg);
    if start > 0 && ctl.target_kbps() < start.min(ctl.cap()) {
        ctl.set_target(start);
        ctl.set_manual_point(false);
    }
    ctl
}

/// "Auto" audio quality (the desktop client's `auto_audio_quality`): Raw (~1.6 Mbit/s,
/// uncompressed) only on a LAN the probe measured with plenty of room and a host that can send
/// it; High Opus (320 kb/s) once the probe saw a few Mbit/s, or on a LAN without a probe;
/// Standard (128 kb/s) otherwise.
///
/// `pulsar_core::audio::auto_quality` without the Wi-Fi guard (the app has no Wi-Fi flag
/// from Android yet): Raw is still picked on a roomy Wi-Fi LAN.
fn auto_audio_quality(
    probe_kbps: Option<u32>,
    path: pulsar_core::netpath::PathClass,
    host_raw: bool,
) -> pulsar_core::audio::AudioQuality {
    pulsar_core::audio::auto_quality(probe_kbps, path, host_raw, false)
}

// A Settings pick: what to ask the host for (shared with the desktop client).
// `raw` falls back to High on a host that can't send it; anything else (incl. `auto`) takes
// the `auto_audio_quality` pick.
use pulsar_core::audio::quality_for as audio_quality_for;

// Halve an L16 payload (16-bit big-endian samples) in place: the concealment of a lost packet.
use pulsar_core::audio::halve_l16;
/// After a stream re-request that rebuilds the host's encoder (a new size / fps), the next
/// windows' loss is that rebuild gap, not congestion: the controller skips them (desktop
/// hold.rs does the same).
const SWITCH_QUIET: Duration = Duration::from_millis(2500);
/// Consecutive decoder-stat windows (~2 s each) a decoder must shed frames before the fps
/// steps down one rung for it (`Controller::client_decoder_sheds`, retried upward later).
const DECODE_OVER_WINDOWS: u32 = 3;
/// More access units than this handed to the decoder in one drain of the reorder buffer is a
/// network burst (the frames held behind a repaired hole, a Wi-Fi power-save batch): the
/// Kotlin backlog guard (16 AUs) may drop some of them however fast the decoder is, so that
/// stat window says nothing about the decoder (`decoder_sheds`).
const DECODE_BURST_AUS: u32 = 8;
/// Decoder counters are compared over at least this long.
const DECODE_STAT_WINDOW: Duration = Duration::from_secs(2);

#[tauri::command]
pub async fn send_pointer<R: Runtime>(
    app: AppHandle<R>,
    slot: u8,
    x: f64,
    y: f64,
) -> Result<(), String> {
    let s = app.state::<InputSenders>().0.lock().unwrap().get(&slot).cloned();
    if let Some(s) = s {
        let _ = crate::watch::send(slot, &s, &InputEvent::PointerMotion { x, y }).await;
    }
    Ok(())
}

/// Forward a pointer button (0=left/tap, 1=right, 2=middle) press/release to
/// session `slot`'s host.
#[tauri::command]
pub async fn send_button<R: Runtime>(
    app: AppHandle<R>,
    slot: u8,
    button: u8,
    down: bool,
) -> Result<(), String> {
    let s = app.state::<InputSenders>().0.lock().unwrap().get(&slot).cloned();
    if let Some(s) = s {
        let _ = crate::watch::send(slot, &s, &InputEvent::PointerButton { button, down }).await;
    }
    Ok(())
}

/// Apply a local pinch-zoom/pan transform to slot `slot`'s native video surface.
/// `x,y,w,h` are the video's destination rect on screen, NORMALIZED to the surface
/// [0..1] (`w`/`h` > 1 = zoomed in). Local-only: the host stream is untouched; the
/// client magnifies the decoded surface and maps touches back to frame coords. The
/// JS layer computes the rect aspect-correctly from the `video-size` event.
///
/// JS: `invoke('set_video_transform', { slot, x, y, w, h })`
#[tauri::command]
pub async fn set_video_transform<R: Runtime>(
    app: AppHandle<R>,
    slot: u8,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
) -> Result<(), String> {
    #[cfg(mobile)]
    {
        let _ = app.pulsar_video().set_video_transform(slot, x, y, w, h);
    }
    #[cfg(not(mobile))]
    {
        let _ = (&app, slot, x, y, w, h);
    }
    Ok(())
}

// ── W4-rust-client commands ───────────────────────────────────────────────────

/// Ask the host to reverse the connection direction: the host will connect back
/// to *us* as a client (sending our relay-assigned ID so the host can find us).
///
/// Sends `DataMsg::ReverseRequest(myId)` over the active session for `slot`.
/// The local device ID is read from [`SessionRegistry`] where it was stored by
/// `connect_host` after registration.
///
/// JS: `invoke('reverse_play', { slot: 0 })`
#[tauri::command]
pub async fn reverse_play<R: Runtime>(app: AppHandle<R>, slot: u8) -> Result<(), String> {
    let sender = app.state::<InputSenders>().0.lock().unwrap().get(&slot).cloned();
    let my_id = app
        .state::<crate::session_cmds::SessionRegistry>()
        .my_id(slot)
        .ok_or_else(|| format!("no active session on slot {slot}"))?;

    if let Some(s) = sender {
        // Format the device ID as a 9-digit string (the relay canonical form).
        let id_str = format!("{:09}", my_id);
        send_data_via(&s, &DataMsg::ReverseRequest(id_str))
            .await
            .map_err(|e| format!("reverse_play send failed: {e:?}"))?;
    }
    Ok(())
}

/// Begin capturing this device's microphone and streaming raw s16le PCM to the
/// host as `DataMsg::Audio` frames (~20 ms per frame = 960 samples at 48 kHz).
///
/// The mic capture is performed by the native plugin (`micStart` Kotlin command,
/// added by the W4-mic lane). This command spawns a background task that:
/// 1. Calls `plugin:pulsar-video|micStart` (via `app.pulsar_video().mic_start()`).
/// 2. Polls `app.pulsar_video().mic_pcm()` every ~20 ms, reading raw s16le PCM.
/// 3. Wraps each chunk in `DataMsg::Audio(pcm)` and forwards via `send_data_via`.
/// 4. Stops when `mic_stop` is called (which notifies the per-slot `mic_cancel`).
///
/// # Cross-lane note
/// The plugin methods `mic_start()`, `mic_stop()`, and `mic_pcm()` on
/// `PulsarVideo<R>` are added by the W4-mic lane (in `crates/tauri-plugin-pulsar-
/// video/src/mobile.rs` and `desktop.rs`). Until W4-mic lands, those calls are
/// stubbed below with a `TODO` comment and the function degrades gracefully
/// (returns `Ok(())` without capturing anything).
///
/// JS: `invoke('mic_start', { slot: 0 })`
#[tauri::command]
pub async fn mic_start<R: Runtime>(app: AppHandle<R>, slot: u8) -> Result<(), String> {
    // Guard: slot must have an active session (we need its sender).
    let sender = {
        let senders = app.state::<InputSenders>();
        let guard = senders.0.lock().unwrap();
        guard.get(&slot).cloned()
    };
    let sender = match sender {
        Some(s) => s,
        None => return Err(format!("no active session on slot {slot}")),
    };

    // Retrieve the mic_cancel Notify so mic_stop can abort the loop.
    let mic_cancel = app
        .state::<crate::session_cmds::SessionRegistry>()
        .mic_cancel(slot)
        .ok_or_else(|| format!("no active session on slot {slot}"))?;

    // Start the native AudioRecord capture (Kotlin fills an internal PCM buffer that
    // the pump loop below drains via `poll_mic_frame`). No-op on desktop.
    if let Err(e) = app.pulsar_video().mic_start() {
        log::warn!("pulsar: mic_start plugin call failed slot={slot}: {e:?}");
    }
    log::info!("pulsar: mic_start slot={slot}");

    // Spawn the PCM-pump loop.
    let app_mic = app.clone();
    tauri::async_runtime::spawn(async move {
        // The native buffer fills at ~20 ms per frame; poll on the same cadence but
        // drain every ready frame each tick so mic latency can't accumulate if a tick
        // slips (Kotlin drops the oldest frame at its buffer cap either way).
        const FRAME_INTERVAL: Duration = Duration::from_millis(20);

        'pump: loop {
            tokio::select! {
                biased;
                _ = mic_cancel.notified() => {
                    // mic_stop was called — send AudioEnd to signal end of mic to host.
                    log::info!("pulsar: mic loop cancelled slot={slot}");
                    let _ = send_data_via(&sender, &DataMsg::AudioEnd).await;
                    break 'pump;
                }
                _ = tokio::time::sleep(FRAME_INTERVAL) => {
                    // Drain every PCM frame the native mic buffer has ready this tick
                    // and forward each as real s16le audio to the host.
                    loop {
                        let pcm = match app_mic.pulsar_video().poll_mic_frame() {
                            Ok(pcm) => pcm,
                            Err(_) => break, // transient plugin/JNI error — retry next tick
                        };
                        if pcm.is_empty() {
                            break; // buffer drained for this tick
                        }
                        if let Err(e) = send_data_via(&sender, &DataMsg::Audio(pcm)).await {
                            log::warn!("pulsar: mic_start send failed slot={slot}: {e:?}");
                            break 'pump;
                        }
                    }
                }
            }
        }
    });

    Ok(())
}

/// Stop the microphone capture started by `mic_start` for `slot`.
///
/// Notifies the per-slot `mic_cancel` so the PCM-pump loop sends
/// `DataMsg::AudioEnd` and exits.
///
/// JS: `invoke('mic_stop', { slot: 0 })`
#[tauri::command]
pub async fn mic_stop<R: Runtime>(app: AppHandle<R>, slot: u8) -> Result<(), String> {
    if let Some(cancel) = app
        .state::<crate::session_cmds::SessionRegistry>()
        .mic_cancel(slot)
    {
        cancel.notify_one();
    }
    // Stop the native AudioRecord capture. Any PCM still buffered is left for the
    // pump loop to drain before it exits on the cancel above. No-op on desktop.
    if let Err(e) = app.pulsar_video().mic_stop() {
        log::warn!("pulsar: mic_stop plugin call failed slot={slot}: {e:?}");
    }
    log::info!("pulsar: mic_stop slot={slot}");
    Ok(())
}

// ── W5: lan_devices command (best-effort stub) ────────────────────────────────

/// Return the list of Pulsar devices discovered on the local network via the
/// UDP multicast beacon ([`pulsar_core::Discovery`]).
///
/// **STATUS: STUB (returns `[]`) — FLAG W5-lan-presence**
///
/// `Discovery::start` requires an `async` context and several arguments
/// (device name, node port, public key, relay id) that are only available
/// after a Node has been bound and registered. On a cellular-only Android
/// device multicast may be unavailable entirely. Given these constraints and
/// the low priority of this feature (prio 5 in the roadmap), this command
/// returns an empty array. The JS layer (`devices.js`) gracefully degrades
/// by showing no "online" dots.
///
/// When this is fully implemented, the caller should:
/// 1. Start `Discovery::start(name, port, pubkey, id)` once after `go_online`
///    or the first `connect_host` registration and store the handle in managed
///    state (the W5-native or a dedicated W5-lan lane).
/// 2. Return `discovery.peers().await` mapped to `[{id, name, addr}]`.
///
/// JS: `invoke('lan_devices', {})` → `[{ id: string|null, name: string, addr: string }]`
#[derive(serde::Serialize)]
pub struct LanDevice {
    /// The beacon's *claimed* relay id string (e.g. `"123456789"`), or `null`.
    pub id: Option<String>,
    pub name: String,
    /// `IP:port` of the peer's node socket (as observed from our multicast receive).
    pub addr: String,
}

#[tauri::command]
pub async fn lan_devices<R: Runtime>(app: tauri::AppHandle<R>) -> Result<Vec<LanDevice>, String> {
    // Start (or reuse) the multicast discovery beacon and return the peers it has
    // heard. Requires the Android MulticastLock (acquired in the pulsar-video
    // plugin's load() — tracked code, not the gitignored gen/ MainActivity) to
    // receive announces; without it this returns an empty list (graceful degrade).
    let disc = crate::net::get_or_create_discovery(&app).await?;
    let our_pubkey = crate::identity::load_identity(&app).public_bytes();
    // Collapse a device seen under several beacon nonces (a restart/reconnect mints a
    // fresh nonce; the stale beacons linger until TTL) into ONE row per identity pubkey,
    // keeping the freshest — otherwise the same device shows as duplicate rows sharing
    // its relay id. Drop our own beacon in the same pass.
    let mut by_key: std::collections::HashMap<[u8; 32], pulsar_core::discovery::DiscoveredPeer> =
        std::collections::HashMap::new();
    for p in disc.peers().await {
        if p.pubkey == our_pubkey {
            continue;
        }
        match by_key.get(&p.pubkey) {
            Some(kept) if kept.last_seen >= p.last_seen => {}
            _ => {
                by_key.insert(p.pubkey, p);
            }
        }
    }
    let mut list: Vec<LanDevice> = by_key
        .into_values()
        .map(|p| LanDevice {
            id: p.id.map(|d| d.0.to_string()),
            name: p.name,
            addr: p.addr.to_string(),
        })
        .collect();
    list.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));
    Ok(list)
}

// ── ConnectResult ─────────────────────────────────────────────────────────────

#[derive(Serialize)]
pub struct ConnectResult {
    pub ok: bool,
    pub my_id: u32,
    pub codec: String,
    pub mos: bool,
    /// `"direct"` or `"relay"` — the actual transport used for this session.
    pub transport: String,
    pub detail: String,
    /// The session is post-quantum (hybrid X25519 + ML-KEM-1024, see pulsar-core `pq`);
    /// `false` = the host runs an older Pulsar, the UI warns.
    pub pq: bool,
}

// ── Helpers ───────────────────────────────────────────────────────────────────

/// The stream runs with reference-frame invalidation: the host offers it (`host_rfi`) and the
/// codec carries the recovery tag (an SEI — H.264 / HEVC; AV1 has none). Desktop parity:
/// play/hold.rs `rfi_reach`.
fn rfi_reach(host_rfi: bool, codec: &str) -> bool {
    host_rfi && codec_enum(codec) != Codec::Av1
}

fn mime_for(codec: &str) -> &'static str {
    match codec {
        "h265" | "hevc" => "video/hevc",
        "av1" => "video/av01",
        _ => "video/avc",
    }
}

/// Map the UI's network-mode string (Settings) to a `NetworkMode`.
pub(crate) fn parse_mode(s: &str) -> NetworkMode {
    match s {
        "p2p-only" => NetworkMode::P2pOnly,
        "relay-only" => NetworkMode::RelayOnly,
        _ => NetworkMode::Auto,
    }
}

fn codec_enum(codec: &str) -> Codec {
    match codec {
        "h265" | "hevc" => Codec::H265,
        // AV1 had no arm and fell to H.264, so an AV1 stream was depacketized as H.264
        // (FU-A parsing of OBUs = garbage) while the decoder was armed for video/av01. Auto
        // now picks AV1 only with a hardware AV1 decoder, so it must depacketize right.
        "av1" => Codec::Av1,
        _ => Codec::H264,
    }
}

fn transport_str(t: Transport) -> &'static str {
    match t {
        Transport::Direct => "direct",
        Transport::Relay => "relay",
    }
}

fn parse_quality(s: &str) -> QualityPref {
    match s {
        "latency" => QualityPref::Latency,
        "quality" => QualityPref::Quality,
        _ => QualityPref::Balanced,
    }
}

// ── Auth race loop ────────────────────────────────────────────────────────────

/// Run the client-side auth race loop per §2 of the implementation plan.
///
/// 1. Send the initial `Auth(password)` to the host.
/// 2. Poll `recv_host_auth` in a loop:
///    - `Ok` → return `Accepted`.
///    - `Denied` → return `Denied`.
///    - `NeedPassword` → emit `auth-prompt { slot, peer }`, store a oneshot
///      sender in `PwPending`, await `submit_password` (up to 60 s), then
///      re-send `Auth(new_password)` and continue polling.
///    - `Gone` → return `Denied` (session closed during auth).
///    - `Other` → ignore and continue polling.
///
/// This replaces the old single-shot `authenticate()` call.
/// Error text for a failed auth send. `peer-outdated` is mapped to localised copy by the
/// connect screen: a password is never sent to an old host (see `ConnError::PeerOutdated`).
fn auth_send_err(e: pulsar_core::ConnError) -> String {
    match e {
        pulsar_core::ConnError::PeerOutdated => "peer-outdated".into(),
        e => format!("auth send failed: {e:?}"),
    }
}

async fn auth_race<R: Runtime>(
    app: &AppHandle<R>,
    slot: u8,
    sess: &mut pulsar_core::Session,
    initial_password: &str,
    peer: &str,
) -> Result<AuthOutcome, String> {
    // Send the initial auth message (possibly empty if unattended).
    send_auth(sess, initial_password)
        .await
        .map_err(auth_send_err)?;

    loop {
        let verdict = timeout(POST_AUTH_TIMEOUT, recv_host_auth(sess))
            .await
            .map_err(|_| "connect-timed-out".to_string())?;

        match verdict {
            HostAuth::Ok => return Ok(AuthOutcome::Accepted),
            HostAuth::Denied => return Ok(AuthOutcome::Denied),
            HostAuth::Gone => return Ok(AuthOutcome::Denied),
            HostAuth::Other => {
                // Non-auth message (keepalive etc.) — keep waiting.
                continue;
            }
            HostAuth::NeedPassword => match prompt_and_wait(app, slot, sess, peer, "password", false).await? {
                // Re-send the password and loop back to poll.
                Prompted::Answer(pw) => send_auth(sess, &pw).await.map_err(auth_send_err)?,
                Prompted::Done(out) => return Ok(out),
            },
            // The password passed (or unattended access let us in) and the host has 2FA on:
            // the same sheet asks for the authenticator code.
            HostAuth::NeedTotp(retry) => match prompt_and_wait(app, slot, sess, peer, "totp", retry).await? {
                Prompted::Answer(code) => send_totp(sess, &code).await.map_err(auth_send_err)?,
                Prompted::Done(out) => return Ok(out),
            },
        }
    }
}

/// What came of an auth prompt: the user's answer, or the host decided meanwhile.
enum Prompted {
    Answer(String),
    Done(AuthOutcome),
}

/// Show the auth sheet (`kind` = "password" | "totp") and wait for EITHER the user's answer
/// OR the host deciding without one — the desktop's "Allow" sends `Ok`. (Only awaiting the
/// answer once missed a host-side approval: the prompt stayed open although the host had
/// accepted.)
async fn prompt_and_wait<R: Runtime>(
    app: &AppHandle<R>,
    slot: u8,
    sess: &mut pulsar_core::Session,
    peer: &str,
    kind: &'static str,
    retry: bool,
) -> Result<Prompted, String> {
    emit_auth_prompt(app, slot, peer, kind, retry);
    let (tx, rx) = oneshot::channel::<String>();
    app.state::<PwPending>().0.lock().unwrap().insert(slot, tx);
    tokio::pin!(rx);
    let deadline = tokio::time::Instant::now() + PW_SUBMIT_TIMEOUT;
    loop {
        tokio::select! {
            biased;
            host = recv_host_auth(sess) => match host {
                HostAuth::Ok => {
                    // Host approved (Allow). Tell the UI to dismiss the prompt.
                    let _ = app.emit("auth-ok", AuthPromptPayload {
                        slot, peer: peer.to_string(), kind, retry: false,
                    });
                    return Ok(Prompted::Done(AuthOutcome::Accepted));
                }
                HostAuth::Denied | HostAuth::Gone => return Ok(Prompted::Done(AuthOutcome::Denied)),
                // A repeated ask / keepalive while we wait — keep waiting.
                _ => continue,
            },
            r = tokio::time::timeout_at(deadline, &mut rx) => return match r {
                Ok(Ok(answer)) => Ok(Prompted::Answer(answer)),
                Ok(Err(_)) => Err("auth cancelled".into()),
                Err(_) => Err("connect-timed-out".into()),
            },
        }
    }
}

// ── Connect a target (TOFU-pinned) ───────────────────────────────────────────

/// Open a session to `target`. An IP / IP:port / host[:port] connects directly (no relay
/// rendezvous; the address IS the identity, so no pin — desktop parity). A relay id
/// rendezvous via the relay with the host key PINNED on the first connect to this
/// `(relay, id)` (`trust.rs`, `known_peers.json`). A later answer with a different key fails
/// with `IDENTITY_CHANGED:<id>` and is never trusted silently: only the user's explicit
/// "trust the new key" (`forget_peer`) clears the pin.
async fn connect_target<R: Runtime>(
    app: &AppHandle<R>,
    node: &std::sync::Arc<pulsar_core::Node>,
    relay: &str,
    target: &str,
) -> Result<pulsar_core::Session, String> {
    if let Some(addr) = crate::net::resolve_target(target).await {
        return node
            .connect_direct(addr, None)
            .await
            .map_err(|e| format!("connect-direct failed: {e:?}"));
    }
    let dev_id = DeviceId::parse(target)
        .ok_or_else(|| format!("bad target (not a device id, IP, or host): {target}"))?;
    let pinned = crate::trust::known_peer_key(app, relay, &dev_id);
    let connected = node.connect_pinned(dev_id, pinned).await;
    if let Err(pulsar_core::ConnError::NotRegistered) = connected {
        // Not known to the relay, because it did not take this device: say why.
        if let Some(why) = crate::net::relay_refusal(app).await {
            return Err(why.into());
        }
    }
    let sess = connected.map_err(|e| {
        if matches!(e, pulsar_core::ConnError::IdentityChanged(_)) {
            log::warn!("pulsar: host key for {} differs from the pinned one — refusing", dev_id.grouped());
            crate::trust::identity_changed_err(&dev_id)
        } else {
            format!("connect failed: {e:?}")
        }
    })?;
    if let Some(k) = sess.peer_pubkey().await {
        crate::trust::pin_peer_key(app, relay, &dev_id, &k);
    }
    Ok(sess)
}

// ── Pairing (client side) ─────────────────────────────────────────────────────

/// The answer to a pairing request (desktop `PairOutcome`). `reason`: `""` on success,
/// `"denied"` (the host's user said no / the password was refused), `"timeout"`, or
/// `"unsupported"` (a host without pairing).
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PairOutcome {
    paired: bool,
    reason: String,
}

/// Connect + authenticate a short control session on the reserved fetch slot (the same
/// `auth-prompt` sheet as any connect). `Ok(None)` = the host refused us.
async fn open_authed<R: Runtime>(
    app: &AppHandle<R>,
    relay: &str,
    target: &str,
    netmode: &str,
    name: &str,
    relay_password: Option<String>,
    relay_totp: Option<String>,
) -> Result<Option<pulsar_core::Session>, String> {
    if let Some(old_cancel) = app.state::<SessionRegistry>().cancel_for(FETCH_SLOT) {
        old_cancel.notify_one();
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    let cfg = load_config(app);
    let relay_addr: SocketAddr = crate::net::parse_relay(relay).await?;
    let dev_name = if name.is_empty() {
        if cfg.device_name.is_empty() { "Pulsar Mobile".to_string() } else { cfg.device_name.clone() }
    } else {
        name.to_string()
    };
    let net_mode = if netmode.is_empty() { cfg.network_mode } else { parse_mode(netmode) };
    let creds = crate::net::relay_creds(&cfg, relay, relay_password, relay_totp);
    let (node, _my_id) = crate::net::get_or_create_node(app, relay_addr, relay, net_mode, dev_name, creds).await?;
    let mut sess = timeout(CONNECT_TIMEOUT, connect_target(app, &node, relay, target))
        .await
        .map_err(|_| "connect-timed-out".to_string())??;
    match auth_race(app, FETCH_SLOT, &mut sess, "", target).await? {
        AuthOutcome::Accepted => Ok(Some(sess)),
        _ => Ok(None),
    }
}

/// Pair with `target`: connect, authenticate (the host's password / Allow, as on any
/// connect) and ask the host to trust this phone's key, so later connects skip the
/// password and the host's approval. The host decides — it may ask its user first.
///
/// JS: `invoke('pair_device', { relay, target, netmode, name, relayPassword?, relayTotp? })`
/// → `PairOutcome`.
#[tauri::command]
pub async fn pair_device<R: Runtime>(
    app: AppHandle<R>,
    relay: String,
    target: String,
    netmode: String,
    name: String,
    relay_password: Option<String>,
    relay_totp: Option<String>,
) -> Result<PairOutcome, String> {
    let relay = crate::trust::relay_or_config(&app, &relay);
    let Some(mut sess) = open_authed(&app, &relay, &target, &netmode, &name, relay_password, relay_totp).await? else {
        return Ok(PairOutcome { paired: false, reason: "denied".into() });
    };
    let cfg = load_config(&app);
    let announce = if name.trim().is_empty() { cfg.device_name.clone() } else { name };
    let res = pulsar_core::service::pair_exchange(
        &mut sess,
        DataMsg::PairRequest { name: announce },
        pulsar_core::service::PAIR_WAIT,
    )
    .await
    .map_err(|e| format!("pair failed: {e:?}"))?;
    let _ = send_bye(&mut sess).await;
    let out = match res {
        Some((paired, reason)) => PairOutcome { paired, reason },
        None => PairOutcome { paired: false, reason: "unsupported".into() },
    };
    if out.paired {
        crate::trust::set_paired_flag(&app, &relay, &target, true);
    }
    log::info!("pulsar: pair request to {target} finished: paired={} reason={}", out.paired, out.reason);
    Ok(out)
}

/// Forget the pairing: always here, and on the host too when it can be reached now
/// (`true` = the host confirmed). An unreachable host keeps trusting this key until its
/// user revokes it there.
///
/// JS: `invoke('unpair_device', { relay, target, netmode, name })` → bool.
#[tauri::command]
pub async fn unpair_device<R: Runtime>(
    app: AppHandle<R>,
    relay: String,
    target: String,
    netmode: String,
    name: String,
) -> Result<bool, String> {
    let relay = crate::trust::relay_or_config(&app, &relay);
    crate::trust::set_paired_flag(&app, &relay, &target, false);
    let id = pulsar_core::proto::DeviceId::parse(&target);
    if let Some(key) = id.and_then(|id| crate::trust::known_peer_key(&app, &relay, &id)) {
        crate::copies::forget(&app, crate::copies::Role::Client, &key);
    }
    let remote = async {
        let mut sess = open_authed(&app, &relay, &target, &netmode, &name, None, None).await.ok()??;
        let r = pulsar_core::service::pair_exchange(&mut sess, DataMsg::Unpair, Duration::from_secs(6))
            .await
            .ok()?;
        let _ = send_bye(&mut sess).await;
        r.map(|(paired, _)| !paired)
    };
    Ok(timeout(Duration::from_secs(45), remote).await.ok().flatten().unwrap_or(false))
}

// ── list_remote_games command (game-mode fetch) ───────────────────────────────

/// One game/app the host publishes, serialized to JS for the game-mode picker.
/// Mirrors the desktop `GameInfo` (id / title / kind / cover image).
#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct GameDto {
    pub id: String,
    pub title: String,
    pub kind: String,
    pub image: String,
}

impl From<GameInfo> for GameDto {
    fn from(g: GameInfo) -> Self {
        GameDto { id: g.id, title: g.title, kind: g.kind, image: g.image }
    }
}

/// Game-mode FETCH (desktop parity): connect + authenticate to `target`, ask the
/// host for its published game/app library, and return it — WITHOUT starting a
/// stream. The session is dropped on return; the caller then picks an entry and
/// calls `connect_host` with that `game_id` to actually stream (which launches it).
///
/// Auth runs on the reserved fetch slot ([`FETCH_SLOT`]); if the host needs a
/// password the same `auth-prompt`/`submit_password` OTP flow fires as for a normal
/// connect. The host's OTP is stable within a `go_online`, so the password the user
/// enters here also unlocks the follow-up stream connect (JS reuses it → no second
/// prompt).
///
/// JS: `invoke('list_remote_games', { relay, target, password, netmode, name })`
#[tauri::command]
pub async fn list_remote_games<R: Runtime>(
    app: AppHandle<R>,
    relay: String,
    target: String,
    password: String,
    netmode: String,
    name: String,
    relay_password: Option<String>,
    relay_totp: Option<String>,
) -> Result<Vec<GameDto>, String> {
    // Cancel any stale read loop on the fetch slot before binding.
    if let Some(old_cancel) = app.state::<SessionRegistry>().cancel_for(FETCH_SLOT) {
        old_cancel.notify_one();
        tokio::time::sleep(Duration::from_millis(200)).await;
    }

    let cfg = load_config(&app);
    let relay_str = if relay.is_empty() { cfg.relay.clone() } else { relay };
    let relay_addr: SocketAddr = crate::net::parse_relay(&relay_str).await?;
    let dev_name = if name.is_empty() {
        if cfg.device_name.is_empty() { "Pulsar Mobile".to_string() } else { cfg.device_name.clone() }
    } else {
        name
    };
    let net_mode = if netmode.is_empty() { cfg.network_mode } else { parse_mode(&netmode) };

    let creds = crate::net::relay_creds(&cfg, &relay_str, relay_password, relay_totp);
    let (node, _my_id) =
        crate::net::get_or_create_node(&app, relay_addr, &relay_str, net_mode, dev_name, creds).await?;

    // Connect (relay ID or IP:port), inside the overall connect budget.
    let mut sess = timeout(CONNECT_TIMEOUT, connect_target(&app, &node, &relay_str, &target))
        .await
        .map_err(|_| "connect-timed-out".to_string())??;

    match auth_race(&app, FETCH_SLOT, &mut sess, &password, &target).await? {
        AuthOutcome::Accepted => {}
        AuthOutcome::Denied => return Err("auth denied (wrong password?)".into()),
        AuthOutcome::NeedPassword | AuthOutcome::NeedTotp(_) => return Err("host requires a password".into()),
    }

    let games = timeout(POST_AUTH_TIMEOUT, request_games(&mut sess))
        .await
        .map_err(|_| "connect-timed-out".to_string())?
        .map_err(|e| format!("request_games failed: {e:?}"))?;

    // Politely close the fetch session (best-effort); the host frees the slot.
    let _ = send_bye(&mut sess).await;
    Ok(games.into_iter().map(GameDto::from).collect())
}

// ── connect_host command ──────────────────────────────────────────────────────

/// Connect to `target` (9-digit relay ID **or** `IP:port` for LAN direct) on
/// `relay`, request the video stream, and start feeding decoded frames to the
/// native surface.
///
/// Falls back to the persisted [`Config`] when `relay`, `name`, and `netmode`
/// are empty strings.  After this command returns the read loop runs in the
/// background; the caller should listen for `play-ended` to know when the
/// session ends.
///
/// JS: `invoke('connect_host', { relay, target, password, slot, netmode, name,
///       mode, codec, fps, bitrateKbps, width, height, quality })`
#[tauri::command]
pub async fn connect_host<R: Runtime>(
    app: AppHandle<R>,
    relay: String,
    target: String,
    password: String,
    slot: u8,
    netmode: String,
    name: String,
    // W2-gamemode additions
    mode: String,          // "remote" | "game"
    codec: String,         // "auto" | "h264" | "h265"
    fps: u32,              // 0 = host default
    bitrate_kbps: u32,     // 0 = host default
    width: u32,            // 0 = host default
    height: u32,           // 0 = host default
    quality: String,       // "latency" | "balanced" | "quality"
    hdr: bool,             // request HDR (HEVC Main10 / PQ) from the host
    // game-mode: host-side id to launch before streaming ("" / "desktop" = whole
    // screen). Option so an older JS caller omitting it still deserializes.
    game_id: Option<String>,
    // v5 relay auth: ONE-SHOT credentials from the connect-time prompt, used for this
    // registration only and never stored — the relay's durable access key (kept in the
    // core config) is what authenticates later connects. Option so an older JS caller
    // omitting them still decodes.
    relay_password: Option<String>,
    relay_totp: Option<String>,
    // Settings -> audio quality: "auto" | "standard" | "high" | "raw" (None = auto).
    audio_quality: Option<String>,
) -> Result<ConnectResult, String> {
    let game_id = game_id.unwrap_or_default();
    // Tear down any still-running read loop on this slot BEFORE binding a new Node.
    // Each connect binds a FRESH Node that registers with the relay under our
    // (identity-derived, shared) device id; if the previous slot's loop is still
    // alive its Node keeps re-registering too, so the relay's device address flaps
    // between the two ports for the whole duration of THIS connect's setup —
    // disrupting auth/caps/keepalive and making the new session die at the host's
    // 6 s PEER_TIMEOUT. Cancelling HERE (not only in `register()`, which runs after
    // setup) lets the old Node drop first. Best-effort settle delay so its relay
    // de-registration lands before the new Node registers. (`register()` keeps its
    // own cancel as a backstop for two connects racing into the same slot.)
    if let Some(old_cancel) = app.state::<SessionRegistry>().cancel_for(slot) {
        old_cancel.notify_one();
        tokio::time::sleep(Duration::from_millis(400)).await;
    }

    // ── Config fallback ───────────────────────────────────────────────────────
    let cfg = load_config(&app);

    let relay_str = if relay.is_empty() { cfg.relay.clone() } else { relay };
    let relay_addr: SocketAddr = crate::net::parse_relay(&relay_str).await?;

    let dev_name = if name.is_empty() {
        if cfg.device_name.is_empty() { "Pulsar Mobile".to_string() } else { cfg.device_name.clone() }
    } else {
        name
    };

    let net_mode = if netmode.is_empty() { cfg.network_mode } else { parse_mode(&netmode) };

    let game_mode = mode == "game";

    // Quality: game mode always prefers latency (Moonlight-style).
    let quality_pref = if game_mode {
        QualityPref::Latency
    } else {
        parse_quality(&quality)
    };

    // ── Phase: "reaching" ────────────────────────────────────────────────────
    emit_phase(&app, slot, "reaching", None);

    // ── Shared node + connect (inside the 45-second overall budget) ──────────
    // Dial out on the ONE shared relay Node (see net.rs) — the SAME node go_online
    // accepts incoming on. Binding a fresh per-connect node here would register a
    // SECOND socket under our identity, so the relay's device address would flap
    // and route INBOUND (host) connections to a node with no accept loop → the
    // incoming-request popup never fired. `get_or_create_node` binds+registers once
    // and is reused by both roles.
    let (node, my_id) =
        crate::net::get_or_create_node(
            &app,
            relay_addr,
            &relay_str,
            net_mode,
            dev_name.clone(),
            crate::net::relay_creds(&cfg, &relay_str, relay_password, relay_totp),
        )
        .await?;

    // W2-ipconnect: a relay ID or an IP:port (LAN direct); the ID path is pinned (TOFU).
    let connect_result = timeout(CONNECT_TIMEOUT, connect_target(&app, &node, &relay_str, &target))
        .await
        .map_err(|_| "connect-timed-out".to_string())?;

    let mut sess = connect_result?;
    let pq = sess.is_pq().await;

    // ── Phase: "transport" (real P2P / relay feedback) ───────────────────────
    let transport = sess.transport();
    let transport_s = transport_str(transport);
    emit_phase(&app, slot, "transport", Some(transport_s));

    // ── Phase: "auth" ─────────────────────────────────────────────────────────
    emit_phase(&app, slot, "auth", Some(transport_s));

    // W3: use the auth race loop so we can handle NeedPassword via auth-prompt.
    // The peer string uses the target as the display name.
    let auth_outcome = auth_race(&app, slot, &mut sess, &password, &target).await?;

    match auth_outcome {
        AuthOutcome::Accepted => {}
        AuthOutcome::Denied => return Err("auth denied (wrong password?)".into()),
        AuthOutcome::NeedPassword | AuthOutcome::NeedTotp(_) => {
            // Should not reach here — auth_race only returns NeedPassword if the
            // loop above somehow exits (it loops internally on NeedPassword). Guard
            // for completeness.
            return Err("host requires a password".into());
        }
    }

    // ── Game-mode launch (desktop parity) ─────────────────────────────────────
    // If the game-mode picker chose a specific game/app (not the built-in Desktop
    // entry), ask the host to launch it BEFORE requesting the stream, so the
    // captured screen already shows the game. "" and "desktop" both mean "stream
    // the whole screen" (no launch). A launch failure is non-fatal — fall through
    // to streaming the desktop rather than aborting the whole connect.
    if !game_id.is_empty() && game_id != "desktop" {
        if let Err(e) = request_launch(&mut sess, &game_id).await {
            log::warn!("pulsar: request_launch({game_id}) failed, streaming desktop: {e:?}");
        }
    }

    // ── Query caps + pick codec ───────────────────────────────────────────────
    // SECURITY: no answer is NOT "empty caps", and a host without media-over-session would
    // stream plain (unencrypted) RTP. Defaulting turned a caps exchange an on-path attacker
    // dropped for ~3 s into a plaintext stream; refuse instead (desktop parity, play.rs).
    let caps = match query_stream_caps(&mut sess).await {
        Ok(caps) => caps,
        Err(e) => {
            log::warn!("pulsar: host caps query failed ({e}) — refusing to stream without them");
            return Err("host-caps-missing".into());
        }
    };
    if !service::media::encrypted_media(&caps.features) {
        log::warn!("pulsar: host offers no encrypted media (features {:?}) — refusing a plaintext stream", caps.features);
        return Err("host-no-encrypted-media".into());
    }
    let mos = true;
    // W5: detect FEAT_NACK support so request_keyframe knows whether MediaNack works.
    let feat_nack = caps.features.iter().any(|f| f == service::media::FEAT_NACK);
    // Reference-frame invalidation (desktop parity, play.rs `host_rfi`): the client reports a
    // lost frame's packets and resumes at the host's tagged recovery frame instead of waiting
    // for a keyframe (H.264 / HEVC; the recovery tag is an SEI). Needs the NACK path.
    let host_rfi = mos && feat_nack && caps.features.iter().any(|f| f == service::media::FEAT_RFI);

    // Emit host displays for the multi-monitor picker (W4-multimonitor).
    if !caps.displays.is_empty() {
        #[derive(Serialize, Clone)]
        #[serde(rename_all = "camelCase")]
        struct HostDisplaysPayload {
            slot: u8,
            displays: Vec<DisplayDto>,
        }
        #[derive(Serialize, Clone)]
        #[serde(rename_all = "camelCase")]
        struct DisplayDto {
            idx: u32,
            name: String,
            width: u32,
            height: u32,
            primary: bool,
        }
        let displays: Vec<DisplayDto> = caps
            .displays
            .iter()
            .map(|d| DisplayDto {
                idx: d.idx,
                name: d.name.clone(),
                width: d.width,
                height: d.height,
                primary: d.primary,
            })
            .collect();
        let _ = app.emit("host-displays", HostDisplaysPayload { slot, displays });
    }

    // ── W5: per-cell reduced resolution for secondary panes ─────────────────
    // A 2nd (or higher) slot in a split view streams 720p to save bandwidth and
    // decode load on the phone. The 1st slot (slot 0) keeps whatever the caller
    // asked for (or host default if 0×0). This mirrors the desktop
    // `paneResolution` logic: 2-up → 720p, 4-up → 540p.
    //
    // Only applied when the caller did NOT explicitly request a resolution
    // (width == 0 means "host default") — if the JS layer already specified
    // a size (e.g. from the quality card), we honour that instead.
    let (eff_width, eff_height) = if slot > 0 && width == 0 && height == 0 {
        (1280u32, 720u32)
    } else if width == 0 && height == 0 {
        // Mobile default: 1080p, NOT the host's native resolution. A 1440p+ desktop
        // encoded for a phone screen spends the (ABR-limited) bitrate on pixels the
        // phone can't show — at the same kbps, 1080p is visibly cleaner (more bits
        // per pixel). An explicit user pick (quality preset / restream) still wins.
        (1920u32, 1080u32)
    } else {
        (width, height)
    };

    // Codec (audit 1.1): the host's best codec this phone decodes in HARDWARE (or the
    // caller's explicit pick). `decode_codecs` on the wire is just this codec: the decoder
    // and depacketizer are armed for it, and the host never says if it fell back.
    let dcaps = {
        let app = app.clone();
        tauri::async_runtime::spawn_blocking(move || crate::decode_caps::query(&app, eff_width, eff_height))
            .await
            .unwrap_or_default()
    };
    let resolved_codec = crate::decode_caps::pick_codec(&caps.codecs, &codec, &dcaps);
    let mime = mime_for(&resolved_codec);
    let cenum = codec_enum(&resolved_codec);

    // ── Phase: "preparing" ────────────────────────────────────────────────────
    emit_phase(&app, slot, "preparing", Some(transport_s));

    // Claim a new session generation for this slot BEFORE arming the decoder below.
    // A superseded old read loop for this slot (cancelled at the top of this connect)
    // that hasn't finished tearing down yet will see this newer generation at its
    // own teardown and skip its slot-keyed cleanup — so it cannot `stop_stream` /
    // remove the decoder + input sender we arm here in the window before `register()`
    // (further down) installs this loop's `is_owner` token. See the teardown guard.
    let my_gen = bump_slot_gen(slot);

    // Arm the native decoder for this slot before asking the host for frames. The
    // plugin returns "port=N" — a loopback socket we stream raw AUs to (desktop-style),
    // bypassing the per-frame IPC. `None` → fall back to the IPC feed_au path.
    let au_stream = match app.pulsar_video().start_stream(mime, slot) {
        Ok(r) => connect_au_socket(&r.detail).await,
        Err(_) => None,
    };

    // HDR: set the SurfaceView color mode + MediaFormat HDR hints BEFORE the decoder
    // configures on the first AU (PQ/HDR10 is the common host case). No-op when the
    // host streams SDR — the hints only take effect if the bitstream is actually HDR.
    // set_hdr_mode lives on the mobile-only PulsarVideoW5Ext, so gate it to mobile.
    #[cfg(mobile)]
    if hdr {
        use tauri_plugin_pulsar_video::PulsarVideoW5Ext as _;
        let _ = app.pulsar_video().set_hdr_mode(slot, "hdr10");
    }
    #[cfg(not(mobile))]
    let _ = hdr;

    // W3: call setAspect on stream entry.
    // NOTE: `set_aspect` is added to the plugin by the W3-media-native lane; it is
    // not yet present in `mobile.rs` / `desktop.rs`. This call is intentionally
    // left as a no-op comment until that lane lands its changes. When W3-media-native
    // ships, add:
    //   let _ = app.pulsar_video().set_aspect(slot, "fit");
    // (cross-lane assumption: W3-media-native adds `set_aspect(&self, slot: u8, mode: &str)`
    // to both `mobile.rs` and `desktop.rs`.)

    // ── W5: claimed-display map — pick a free display_idx for this slot ──────
    // When two split panes target the same host, each must request a distinct
    // display. `ClaimedDisplays::claim` finds the lowest unclaimed index and
    // atomically reserves it for this slot. If this is the only pane to this
    // host (or it has no competing sibling), it gets idx 0 (the primary display).
    // The caller may still override via `set_play_monitor` after connect.
    let claimed_display = app
        .state::<ClaimedDisplays>()
        .claim(slot, &target);

    // Auto bitrate: NEVER send 0 to the host — 0 means "host default" (30 Mbit CBR),
    // which blasts the wifi downlink for the first ~1-2 s until the ABR's first
    // request lands (observed live: 20% loss + RTT panic within 2 s of connect →
    // ABR pinned at the floor → blocky picture for the whole session). Open at the
    // ABR's own starting point instead; the auto ramp ceiling stays higher.
    // (The request's `bitrate_kbps` below is the controller's start, never 0.)
    let auto_rate = bitrate_kbps == 0;

    // ── W5: audio routing — transmit audio only on the active pane slot ──────
    // Previously, audio was always transmitted for slot 0 only. Now it follows
    // the `ActivePane` state: the active pane gets audio; all others are muted.
    // On the first connect (usually slot 0), `ActivePane` defaults to 0, so
    // behaviour is unchanged for single-session usage.
    let active_slot = app.state::<ActivePane>().get();
    let transmit_audio = slot == active_slot;

    // fps (audit 1.3): never 0 on the wire — 0 would be the host's own default (its panel
    // Hz, 120+ on a gaming PC, with no mobile cap). "Unlimited" (0) means this phone's
    // highest panel refresh; every value is capped by what the decoder declares for this
    // codec and size, instead of the old fixed 60 that kept 90/120/144 Hz phones at 60.
    // The asked-for value is kept (stream_ctx) so a later codec/size change re-caps from it.
    let want_fps = fps;
    let fps = crate::decode_caps::effective_fps(fps, &resolved_codec, &dcaps);

    // The shared adaptive controller: the phone's requested size is the ladder's top rung
    // (the host scales its capture down to it); the mobile depacketizer waits for an IDR
    // after a loss, so it asks for the short-GOP recovery (not intra refresh).
    // The ceiling: the user's pick, else what a clean picture of this point needs (scaled by
    // pixels, fps and codec, at most 50 Mbit on a phone) — and while relayed, the relay's
    // per-session forwarding cap (10 % headroom), so the encoder starts inside the pipe. A
    // relayed session that upgrades to a direct path goes back to `direct_cap` (read loop).
    let direct_cap = if auto_rate {
        mobile_auto_cap_kbps(&resolved_codec, (eff_width, eff_height, fps), game_mode)
    } else {
        bitrate_kbps
    };
    let start_relay = matches!(sess.transport(), Transport::Relay);
    let cap_kbps = path_cap_kbps(start_relay, sess.rate_cap_kbps(), direct_cap);
    let mut acfg = adapt::Config::new(adapt::codec_from_wire(&resolved_codec), cap_kbps);
    acfg.native = (eff_width, eff_height, fps);
    // Start near the peer's last known-good rate ON THIS KIND OF PATH (60 % of it, never under
    // ~2 Mbit — one bad session must not start every later one at the floor), else the auto
    // start.
    // The memory is per peer AND per kind of path (pulsar-core `netpath`, shared with the
    // desktop): the same host over the home LAN, over a ZeroTier / WireGuard / Tailscale overlay
    // (private address, internet underneath) and through the relay are different paths, and a
    // LAN rate must not seed an overlay session.
    let path_class = {
        let rtt = match sess.path_latency().await {
            Some((d, r)) => match sess.transport() {
                Transport::Direct => d,
                Transport::Relay => r,
            },
            None => None,
        };
        let peer_ip = sess.peer_addr().await.map(|a| a.ip());
        let transport = sess.transport();
        tauri::async_runtime::spawn_blocking(move || pulsar_core::netpath::classify(transport, peer_ip, rtt))
            .await
            .unwrap_or(pulsar_core::netpath::PathClass::Wan)
    };
    log::info!("pulsar: path class {}", path_class.as_str());
    let peer_key = target.clone();
    // The session-start path and its verdict (judged with the round trip too): a relay <->
    // direct move mid-session re-classifies (see the stats tick), and a move back to this
    // path keeps this verdict.
    let start_path = (
        sess.transport(),
        if matches!(sess.transport(), Transport::Direct) {
            sess.peer_addr().await.map(|a| a.ip())
        } else {
            None
        },
    );
    let hint = crate::adapt_memory::hint(&app, &peer_key, path_class)
        .map(|k| (k * 3 / 5).max(2_000).clamp(adapt::FLOOR_KBPS, cap_kbps));
    // Session-start bandwidth probe (pulsar-core `adapt::probe`, hosts advertising FEAT_PROBE):
    // ~1 s of packet trains measured before the stream starts, so an auto-rate session opens at
    // what this path carries now instead of a remembered or fixed guess.
    // The raw probe estimate (the audio-quality pick reads it; `probed` is the start rate).
    let mut probe_kbps: Option<u32> = None;
    let probed = if auto_rate && caps.features.iter().any(|f| f == service::media::FEAT_PROBE) {
        let rtt = match sess.path_latency().await {
            Some((d, r)) => match sess.transport() {
                Transport::Direct => d.or(r),
                Transport::Relay => r.or(d),
            },
            None => None,
        }
        .unwrap_or(100.0);
        let rates = adapt::probe::plan_rates(cap_kbps);
        match service::run_probe(&mut sess, rates, adapt::probe::TRAIN_MS, rtt).await {
            Ok(Some(e)) => {
                log::info!("pulsar: bandwidth probe {} kbps (at least: {})", e.kbps, e.at_least);
                probe_kbps = Some(e.kbps);
                Some((e.kbps as u64 * 4 / 5).clamp(adapt::FLOOR_KBPS as u64, cap_kbps as u64) as u32)
            }
            _ => None,
        }
    } else {
        None
    };
    // Auto: the probe, else the peer's memory, else 0 = the controller's cautious no-memory
    // start (min(cap, ~4 Mbit), at most ~6 Mbit on a phone link) that the startup ramp climbs
    // from; desktop play.rs parity (was a fixed 8 Mbit, above what a thin cellular link
    // carries). A picked bitrate starts AT the pick.
    acfg.start_kbps = if auto_rate { probed.or(hint).unwrap_or(0) } else { bitrate_kbps };
    if probed.is_some() {
        // The probe did the startup ramp's job.
        acfg.startup_windows = 0;
    }
    // Audio quality: the Settings pick, "auto" resolved from the probe and the path class the
    // same way as the desktop client (`auto_audio_quality`); Raw only to a host advertising it.
    let host_audio_raw = caps.features.iter().any(|f| f == service::media::FEAT_AUDIO_RAW);
    let audio_quality = audio_quality_for(
        audio_quality.as_deref().unwrap_or("auto"),
        auto_audio_quality(probe_kbps, path_class, host_audio_raw),
        host_audio_raw,
    );
    log::info!("pulsar: audio quality {audio_quality:?} (host raw: {host_audio_raw})");
    acfg.ir_capable = false;
    // Is the phone on a cellular link (or another phone's hotspot)? It then starts lower and
    // climbs gently (desktop: mobile_link.rs, once per session start).
    let link = {
        let app = app.clone();
        tauri::async_runtime::spawn_blocking(move || crate::mobile_link::detect(&app))
            .await
            .unwrap_or(crate::mobile_link::LinkKind::Unknown)
    };
    log::info!("pulsar: link kind {}", link.label());
    let link_mobile = link.is_mobile();
    acfg.mobile = link_mobile;
    // The resolution/fps ladder is ON (desktop parity): when the budget no longer buys a clean
    // picture at the current point, the controller steps to a lighter one instead of starving
    // the encoder. A decoder that sheds frames caps the ladder at a lower fps
    // (`decoder_sheds_step`), retried upward after a while, and the UI is told
    // (`play-decode-limit`).
    apply_ladder(&mut acfg, game_mode);
    let ctl = Controller::new(acfg);
    let start_point = ctl.point();
    let req = StreamReq {
        port: 0, // unused with media-over-session
        codec: resolved_codec.clone(),
        encoder: "auto".into(),
        width: start_point.width,
        height: start_point.height,
        fps: start_point.fps,
        audio_port: if transmit_audio { 1 } else { 0 },
        transmit_audio,
        mute_host: false,
        game_mode,
        bitrate_kbps: ctl.encoder_kbps(),
        quality: quality_pref,
        hdr,
        // Real HDR10 / 4:4:4 need a mobile renderer probe first: SDR 4:2:0 for now.
        hdr10: false,
        yuv444: false,
        decode_yuv444: Vec::new(),
        decode_codecs: vec![resolved_codec.clone()],
        media_over_session: mos,
        cursor_external: false,
        // W5: use the claimed display index (freeDisplayFor logic).
        display_idx: claimed_display,
        window_hwnd: None,
        adapt: None,
        audio_layout: pulsar_core::audio::ChannelLayout::Stereo,
        loss_recovery: LossRecovery::Normal,
        // FEC parity (Phase 2.1): the host sends it only once we report loss — Reed-Solomon
        // (several losses per frame) preferred, XOR for older hosts.
        fec: mos,
        fec_rs: mos,
        // Reference-frame invalidation recovery (deep reference buffer on the host); AV1 has no
        // recovery tag.
        rfi: rfi_reach(host_rfi, &resolved_codec),
        // Standard / High Opus or raw L16, resolved from the Settings pick (desktop rules).
        audio_quality,
        // Audio parity (rides the session); the feeder rebuilds lost packets from it.
        audio_fec: mos,
        // The decoder is fixed before the stream starts: the host's error, not another codec.
        follows_codec: false,
    };

    timeout(POST_AUTH_TIMEOUT, request_stream(&mut sess, &req))
        .await
        .map_err(|_| "connect-timed-out".to_string())?
        .map_err(|e| format!("request_stream failed: {e:?}"))?;
    // Run the display at a refresh that matches the stream (Surface.setFrameRate).
    crate::decode_caps::vote_refresh(&app, slot, req.fps);

    let detail = format!(
        "connected; codec={resolved_codec} mos={mos} transport={transport_s} game={game_mode} \
         display_idx={claimed_display} active_audio={transmit_audio}"
    );

    // ── Register cancel + restream handles ───────────────────────────────────
    // Must happen before the read loop spawns so `end_session` can cancel it.
    // W4: register also receives `my_id` (for `reverse_play`) and returns
    // `mic_cancel` (for `mic_stop`). The mic_cancel is stored in `SessionRegistry`
    // and retrieved by `mic_stop`; we don't need it locally here.
    // W5: also passes `target` (for ClaimedDisplays) and `feat_nack`.
    let (cancel_notify, mut restream_rx, _mic_cancel) = app
        .state::<SessionRegistry>()
        .register(slot, my_id.0, target.clone(), feat_nack);

    // Store the initial req so quality patch commands can build from it: at the session's
    // size and fps (the ladder's top), not the start rung.
    let user_top0 = (eff_width, eff_height, fps);
    app.state::<SessionRegistry>().update_last_req(slot, user_view(&req, user_top0));
    // What set_play_codec / _fps / _resolution re-resolve from: the host's codecs, the fps
    // the user asked for, and the decoder caps already probed for this size.
    app.state::<SessionRegistry>().set_stream_ctx(slot, caps.codecs.clone(), want_fps, (eff_width, eff_height, dcaps));
    // Physical controllers -> this session's host (once started, the feed follows the
    // active pane).
    crate::pad_feed::ensure_started(&app);
    // Baseline StreamReq for the adaptive-bitrate controller (read loop). Cloned
    // before the spawn; the loop steps its `bitrate_kbps` up/down on measured loss.
    let abr_req0 = req.clone();

    // ── Expose the input sender for this slot ────────────────────────────────
    // DualSense raw passthrough: does this host take `Ds5Input` (FEAT_DS5)? Set before the
    // sender is visible, so pad_feed never sees the session without its answer.
    crate::ds5::set_host_features(slot, &caps.features);
    // "Only watch when I connect" (Settings): this session starts sending no input; the
    // overlay switch changes it for this session only (watch.rs). Seeded before the sender
    // is visible, so no input slips out first.
    crate::watch::begin(slot, crate::config::load_config(&app).watch_only).await;
    app.state::<InputSenders>().0.lock().unwrap().insert(slot, sess.sender());

    // ── Push our identity to the host (name + id + avatar) ───────────────────
    // Mirrors desktop `play.rs`: right after the session is up, send our display
    // name, relay id, and identity image over the side-channel so the host's
    // connections list shows the phone (name + avatar) instead of just ip:port.
    // Best-effort on a detached task; honors `avatar_mode` (anonymous = no image).
    // The avatar resolve is a (blocking) plugin/JNI call, hence its own task.
    {
        let sender = sess.sender();
        let app_av = app.clone();
        let name_for_push = dev_name.clone();
        let id_str = format!("{:09}", my_id.0);
        // Voice calls: say we take them (the host offers calling only then).
        crate::call::session_up(&app, crate::call::CallKey::Client(slot as u64));
        let avatar_mode = load_config(&app).avatar_mode;
        tauri::async_runtime::spawn(async move {
            let _ = send_data_via(&sender, &DataMsg::PeerName(name_for_push)).await;
            let _ = send_data_via(&sender, &DataMsg::PeerId(id_str)).await;
            if avatar_mode != "anonymous" {
                if let Some(png) = crate::datachan::resolve_self_avatar_png(&app_av, &avatar_mode) {
                    let _ = send_data_via(&sender, &DataMsg::Avatar(png)).await;
                }
            }
        });
    }

    // File copies with this host (copies.rs); goes on with what an earlier session left.
    let files = crate::copies::client_up(&app, slot, &sess).await;

    let app2 = app.clone();
    let mut transport_owned = transport_s.to_string();
    let codec_owned = resolved_codec.clone();

    tauri::async_runtime::spawn(async move {
        let _node = node; // keep the node (and its recv loop) alive
        let mut au_stream = au_stream; // raw AU socket (None = IPC fallback)
        // Active codec for depacketization AND the keyframe gate (au_is_keyframe). Made
        // mutable so a mid-session codec change (restream branch) re-seats it — the gate
        // must test the NEW codec's NAL types, not the connect-time codec's.
        let mut cenum = cenum;
        let mut depack = Depacketizer::new(cenum);
        // Audio feeder thread: `feed_audio` is a BLOCKING main-thread JNI hop (~ms per
        // call at ~100 opus packets/s). Inline in this read loop it stalled the loop
        // long enough to back up the UDP socket during video bursts — kernel-dropped
        // packets that looked like "wifi loss" (torn frames → IDR churn). The loop now
        // just hands packets to a bounded channel; a full channel drops the packet
        // (a stale-audio glitch beats stalling video).
        //
        // The feeder also repairs the stream first (pulsar-core `audio::AudioRepair`, the same
        // as the desktop player): RTP sequence order, lost packets rebuilt from the host's
        // audio parity (`TAG_AUDIO_FEC`), a hole held up to `AUDIO_HOLD` for a reordered
        // packet before it is given up (MediaCodec has no PLC: a lost packet is a short gap).
        // The channel carries whole RTP datagrams, and parity frames WITH their tag byte (never
        // the first byte of an RTP v2 datagram). 64 items ≈ 0.4 s of audio + parity: a deeper
        // backlog (it was 256 ≈ 2.5 s) is only stale audio (hidden-gaps 1.11d).
        let (audio_tx, audio_rx) = std::sync::mpsc::sync_channel::<Vec<u8>>(64);
        {
            let app3 = app2.clone();
            std::thread::spawn(move || {
                use pulsar_core::audio::{AudioRepair, Repaired, L16_PAYLOAD_TYPE};
                const AUDIO_HOLD: Duration = Duration::from_millis(20);
                // Lost L16 packets in a row worth concealing (5 ms each); a longer gap is an
                // outage and stays silent.
                const MAX_L16_CONCEAL: u16 = 10;
                let mut repair = AudioRepair::new();
                // The last uncompressed (L16) payload, replayed (faded) for a lost one.
                let mut last_l16: Vec<u8> = Vec::new();
                loop {
                    let wait = repair
                        .deadline(AUDIO_HOLD)
                        .map(|d| d.saturating_duration_since(Instant::now()))
                        .unwrap_or(Duration::from_millis(500));
                    match audio_rx.recv_timeout(wait) {
                        Ok(p) if p.first() == Some(&service::media::TAG_AUDIO_FEC) => {
                            repair.push_parity(&p[1..], Instant::now());
                        }
                        Ok(p) => repair.push(p, Instant::now()),
                        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
                    }
                    while let Some(step) = repair.pop(Instant::now(), AUDIO_HOLD) {
                        match step {
                            Repaired::Packet(pkt) => {
                                let pt = pkt.get(1).map_or(0, |b| b & 0x7f);
                                if let Some(op) = crate::rtp::rtp_payload(&pkt) {
                                    if pt == L16_PAYLOAD_TYPE {
                                        last_l16.clear();
                                        last_l16.extend_from_slice(op);
                                    }
                                    let _ = app3.pulsar_video().feed_audio(op, pt);
                                }
                            }
                            // Uncompressed audio has no codec PLC: replay the last packet,
                            // halved each time, so a lost one is a dip rather than a hard gap
                            // (the desktop player's L16 concealment). Opus losses stay gaps:
                            // MediaCodec has no PLC entry point, and the playout queue absorbs
                            // them.
                            Repaired::Lost(n) if !last_l16.is_empty() && n <= MAX_L16_CONCEAL => {
                                for _ in 0..n {
                                    halve_l16(&mut last_l16);
                                    let _ = app3.pulsar_video().feed_audio(&last_l16, L16_PAYLOAD_TYPE);
                                }
                            }
                            Repaired::Lost(_) => {}
                            Repaired::Restart => last_l16.clear(),
                        }
                    }
                }
                let st = repair.stats();
                log::info!(
                    "pulsar: audio feeder ended (recovered {}, lost {}, late {})",
                    st.recovered,
                    st.lost,
                    st.late
                );
            });
        }
        // Keepalive Pings at uneven 350-650 ms gaps; `PongMatcher` times the host's Pongs
        // (which carry no id) against them — a Pong that arrives after the next Ping went out,
        // or after a lost one, is still read right (shared with the desktop client).
        let mut pings = PongMatcher::new();
        let _ = service::send_keepalive(&mut sess).await;
        let mut next_ping = Instant::now() + pings.on_ping(Instant::now());

        // ── Adaptive bitrate + loss tracking (ported from desktop play/hold.rs) ──
        // Measure video RTP sequence-gap loss; every ~2 s step the host's encode
        // bitrate DOWN on congestion (halve on >15% loss, ×0.7 on >3%) / UP after a
        // clean stretch, and NACK missing seqs for retransmit. Plus a burst-backlog
        // drop in the recv arm (feed only the newest frame + request an IDR) so a
        // queue spike can't make us decode stale frames forever.
        let data_sender = sess.sender();
        let host_nack = feat_nack;
        let mut cur_req = abr_req0;
        let adapt_enabled = cur_req.media_over_session;
        let mut ctl = ctl;
        let mut reorder = crate::rtp::ReorderBuffer::new();
        // The shared repair loop (pulsar-core `adapt::repair`, the desktop client's): seq-gap
        // tracking with the reorder / FEC waits before a NACK, one re-NACK ~1 RTT later, the
        // write-off after the RTT-derived repair window; the FEC decoders; the window counters
        // the controller runs on (loss, NACK repairs, goodput, the parity share); the RTT.
        let mut repair_st = RepairTracker::new();
        let mut last_sweep = Instant::now();
        let mut nack_seqs: Vec<u16> = Vec::new();
        let mut loss_corrupt = false;
        let mut waiting_idr = false;
        // RFI (see `rfi_reach`): the reorder buffer reports holes to the host early
        // (`DataMsg::MediaRfi`) and `RfiGate` resumes decoding at the host's recovery frame;
        // `None` = the plain wait-for-keyframe gate below. Rebuilt on every restream.
        let mut rfi_gate = rfi_reach(host_rfi, &cur_req.codec).then(crate::rtp::RfiGate::new);
        reorder.set_rfi(rfi_gate.is_some());
        // A keyframe is wanted (a torn / reference-less AU was dropped, the decoder lost one):
        // asked for as soon as the shared keyframe pacing allows (gaps double during a loss
        // streak — the old fixed 400 ms re-ask was a keyframe storm on a lossy link).
        let mut want_idr = false;
        // Capped at 1 s: this client freezes until the keyframe (no intra refresh; with RFI only
        // after a recovery wait ran out), so the desktop's back-off to 4 s would freeze it up to
        // 4 s per loss.
        let mut kf_pacer = KeyframePacer::with_max(Instant::now(), KF_GAP_MAX_FROZEN);
        let mut total_lost: u64 = 0;
        let mut framed: Vec<u8> = Vec::new();
        let mut last_abr = Instant::now();
        let mut remembered_kbps: u32 = 0;
        // Per-frame delay sampling (Phase 3): only a NEWER RTP timestamp closes a frame.
        let epoch = Instant::now();
        let mono_ms = move || epoch.elapsed().as_secs_f64() * 1000.0;
        let mut frame_clock = FrameClock::default();
        // The path the media runs on now: a relay ↔ direct change restarts the controller on
        // the new path under its own cap (`path_changed`), and the memory is kept per class.
        let mut on_relay = matches!(sess.transport(), Transport::Relay);
        let mut direct_cap = direct_cap;
        let mut cur_class = path_class;
        // When a re-request rebuilt the host's encoder (the next windows are skipped).
        let mut last_switch_at: Option<Instant> = None;
        // Decoder load: AUs fed vs pictures out / input-buffer stalls over ~2 s
        // (`decoder_sheds`). A window with a network burst, a declared gap, a rebuilt or absent
        // decoder (`dec_disturbed`) gives no verdict; one with nothing decoded (surface gone,
        // app in the background) resets the count and disturbs the next (partial) one too.
        let mut aus_fed: u64 = 0;
        let mut dec_base: Option<(Instant, u64, u64, u64)> = None;
        let mut dec_verdict: Option<bool> = None;
        let mut dec_over_windows: u32 = 0;
        let mut dec_disturbed = false;
        // The session's own size and fps (the controller's top rung): what `last_req` keeps.
        let mut user_top = user_top0;
        // The fps a decoder-forced step left the stream at (`decoder_sheds_step`), until the
        // ladder lifts it again.
        let mut dec_forced_fps: Option<u32> = None;

        // ── W3: stats tracking ───────────────────────────────────────────────
        let mut frames: u64 = 0;
        let mut aus: u64 = 0;
        let mut audio_pkts: u64 = 0;
        // Visibility for audio decoder trouble on the Kotlin side (feedAudio returns
        // ok=false while its decoder is being rebuilt / is disabled).
        let mut audio_feed_fails: u64 = 0;
        let mut cancelled = false;
        // Host said Bye (kicked us / went offline). Over a relay `recv` never returns
        // `None` when the peer vanishes, so this explicit signal is what ends the session
        // AT ONCE instead of waiting out HOST_SILENCE_TIMEOUT (the "video froze, then it
        // disconnected seconds later" the user saw).
        let mut host_bye = false;

        // Stats window counters (reset each STATS_INTERVAL).
        let mut stats_window_frames: u64 = 0;
        let mut stats_window_bytes: u64 = 0;
        let mut last_stats = Instant::now();

        // Firstframe flag — emitted once on the first decoded AU.
        let mut first_frame_emitted = false;

        // Stall tracking.
        let mut last_video_pkt = Instant::now();
        let mut stalled = false;

        // Host-liveness watchdog. A relay session's `recv` never returns `None` when
        // the host vanishes — it only 400 ms-times-out — so without this the loop runs
        // forever as a zombie, keeping its `Node` registered and flapping the relay's
        // device address against any later reconnect (the reconnect then dies at the
        // host's 6 s PEER_TIMEOUT). ANY inbound frame (video/audio/side-channel, and
        // the Pong the host replies to every keepalive) refreshes this, so a live host
        // keeps it fresh even on a static screen. Silence past the host's own
        // PEER_TIMEOUT (6 s) means the host is gone → end the session.
        let mut last_inbound = Instant::now();
        const HOST_SILENCE_TIMEOUT: Duration = Duration::from_secs(8);

        'read: loop {
            tokio::select! {
                biased;

                // ── Cancel path: end_session was called ──────────────────────
                _ = cancel_notify.notified() => {
                    cancelled = true;
                    break 'read;
                }

                // ── Restream path: quality/codec change requested (W3-quality)
                Some(mut new_req) = restream_rx.recv() => {
                    // RFI follows the (possibly new) codec: AV1 has no recovery tag.
                    new_req.rfi = rfi_reach(host_rfi, &new_req.codec);
                    // Re-arm the native decoder with the new mime type.
                    let new_mime = mime_for(&new_req.codec);
                    let new_cenum = codec_enum(&new_req.codec);

                    // Stop the current decoder slot then start with new params.
                    // stop_stream closes the old AU socket; reconnect to the new one.
                    let _ = app2.pulsar_video().stop_stream(slot);
                    au_stream = match app2.pulsar_video().start_stream(new_mime, slot) {
                        Ok(r) => connect_au_socket(&r.detail).await,
                        Err(_) => None,
                    };

                    // A user pick is a new top rung + cap: rebuild the controller around it first,
                    // so the host is asked for the rung the rebuilt ladder starts on (the top
                    // when the rate carries it), not blindly for the top. It starts at the picked
                    // bitrate, or (auto) at the rate the link was just running at; a 0 start
                    // would mean the core's cautious no-memory start (~4 Mbit), a needless drop
                    // mid-session.
                    let running_kbps = ctl.target_kbps();
                    let new_direct_cap = if new_req.bitrate_kbps > 0 {
                        new_req.bitrate_kbps
                    } else {
                        mobile_auto_cap_kbps(&new_req.codec, (new_req.width, new_req.height, new_req.fps), new_req.game_mode)
                    };
                    let cap = path_cap_kbps(on_relay, sess.rate_cap_kbps(), new_direct_cap);
                    let mut acfg = adapt::Config::new(adapt::codec_from_wire(&new_req.codec), cap);
                    acfg.start_kbps = if new_req.bitrate_kbps > 0 {
                        new_req.bitrate_kbps
                    } else {
                        running_kbps.clamp(adapt::FLOOR_KBPS, cap)
                    };
                    acfg.startup_windows = 0;
                    acfg.native = (new_req.width, new_req.height, new_req.fps);
                    acfg.ir_capable = false;
                    acfg.mobile = link_mobile;
                    apply_ladder(&mut acfg, new_req.game_mode);
                    let new_ctl = restream_controller(acfg);
                    let new_top = (new_req.width, new_req.height, new_req.fps);
                    let mut send_req = new_req.clone();
                    let p = new_ctl.point();
                    (send_req.width, send_req.height, send_req.fps) = (p.width, p.height, p.fps);
                    if new_req.bitrate_kbps == 0 {
                        send_req.bitrate_kbps = new_ctl.encoder_kbps();
                    }

                    // Re-request the stream from the host.
                    if let Err(e) = request_stream(&mut sess, &send_req).await {
                        log::warn!("pulsar: restream request_stream failed: {e:?}");
                    } else {
                        // stop_stream dropped the pane's refresh vote; re-vote at the new fps.
                        crate::decode_caps::vote_refresh(&app2, slot, send_req.fps);
                        // Reset depacketizer for potentially new codec.
                        depack = Depacketizer::new(new_cenum);
                        // Re-seat the active codec so the keyframe gate (au_is_keyframe)
                        // tests the NEW codec's IDR NAL types after a codec switch
                        // (e.g. h264→h265) — otherwise HEVC keyframes never satisfy the
                        // stale H.264 predicate and every AU is dropped forever.
                        cenum = new_cenum;
                        // Start the new stream clean: the host restarts its GOP with a
                        // fresh IDR, so clear any pending wait-for-keyframe / torn-AU
                        // state left over from the old codec (matches a fresh connect).
                        waiting_idr = false;
                        loss_corrupt = false;
                        // The host restarts its RTP sequence base on a restream → reset the
                        // reorder buffer so the discontinuity isn't counted as loss.
                        reorder.reset();
                        rfi_gate = new_req.rfi.then(crate::rtp::RfiGate::new);
                        reorder.set_rfi(rfi_gate.is_some());
                        repair_st.reset_stream();
                        nack_seqs.clear();
                        want_idr = false;

                        // Re-seat the adaptive-bitrate baseline to the user's new pick
                        // so ABR ramps relative to it (and doesn't fight a manual change).
                        cur_req = send_req;
                        direct_cap = new_direct_cap;
                        ctl = new_ctl;
                        frame_clock.reset();
                        last_abr = Instant::now();
                        last_switch_at = Some(Instant::now());
                        dec_base = None;
                        dec_verdict = None;
                        dec_over_windows = 0;
                        dec_disturbed = true;
                        dec_forced_fps = None;
                        user_top = new_top;
                        let new_codec = new_req.codec.clone();
                        app2.state::<SessionRegistry>().update_last_req(slot, user_view(&new_req, user_top));
                        log::info!("pulsar: restream applied slot={slot} codec={new_codec}");
                    }
                }

                // ── Normal recv path ─────────────────────────────────────────
                // Times out every repair sweep (50 ms, was 400): the sweep, the reorder
                // buffer's flush past a hole and the uneven Pings run on time even while no
                // packet arrives.
                // RFI: sooner when a hole is due to be reported (`rfi_report_due`, ≥ 1 ms).
                result = tokio::time::timeout(
                    reorder
                        .rfi_report_due(Instant::now())
                        .map_or(Duration::from_millis(REPAIR_SWEEP_MS), |d| {
                            d.clamp(Duration::from_millis(1), Duration::from_millis(REPAIR_SWEEP_MS))
                        }),
                    sess.recv(),
                ) => {
                    // B13: read the clock ONCE per recv-arm iteration and thread it
                    // through the batch + maintenance below (was sprinkled per packet).
                    let now = Instant::now();
                    match result {
                        Ok(Some(first)) => {
                            last_inbound = now;
                            // Drain already-queued datagrams too so a burst can't build a FIFO
                            // backlog we'd decode stale forever. Every packet is processed (loss
                            // tracking / audio / side-channel); only the NEWEST video frame is fed,
                            // older queued frames dropped + an IDR requested so decode resyncs.
                            let mut batch: Vec<Vec<u8>> = Vec::with_capacity(8);
                            batch.push(first);
                            while batch.len() < 512 {
                                match sess.try_recv() { Some(m) => batch.push(m), None => break }
                            }
                            for bytes in &batch {
                                if files.on_payload(bytes) {
                                    continue;
                                }
                                let byte_len = bytes.len() as u64;
                                if let Some((tag, rtp)) = service::media::parse(bytes) {
                                    if tag == service::media::TAG_FEC_RS || tag == service::media::TAG_FEC {
                                        // FEC parity (Phase 2.1): Reed-Solomon rebuilds a frame's
                                        // missing packets with zero round-trips (XOR, older hosts:
                                        // one per group); they are fed like late arrivals. What the
                                        // block's parity can't rebuild is NACKed now. The parity
                                        // share is deducted from the encoder rate per window
                                        // (`update_fec_share`, released when parity stops).
                                        let po = if tag == service::media::TAG_FEC_RS {
                                            repair_st.on_rs_parity(rtp, now, host_nack)
                                        } else {
                                            repair_st.on_xor_parity(rtp, now, host_nack)
                                        };
                                        for (seq, pkt) in &po.rebuilt {
                                            reorder.push_at(*seq, pkt, now);
                                        }
                                        nack_seqs.extend(po.nacks);
                                    } else if tag == service::media::TAG_VIDEO {
                                        frames += 1;
                                        stats_window_bytes += byte_len;
                                        last_video_pkt = now;
                                        if stalled { stalled = false; emit_play_stall(&app2, slot, false); }
                                        // Reorder buffer (re-enabled — this link REORDERS heavily).
                                        // Measured live: "late" backward arrivals EXCEEDED counted
                                        // gaps, i.e. the "lost" packets were arriving a few ms late
                                        // and every one was a fake gap → torn frames, IDR churn,
                                        // ABR crash. Packets are released in seq order after a
                                        // short RTT-sized hold; NACK retransmits usually land
                                        // WITHIN the hold window, so a real single-packet loss
                                        // heals with no gap at all. NACKs and the ABR's loss come
                                        // from the shared repair loop (`repair_st`); the buffer
                                        // only orders. Draining happens after the batch loop (and
                                        // on idle ticks, so a blocked head can't stall past its
                                        // hold window).
                                        if let Some(seq) = service::media::rtp_seq(rtp) {
                                            if let Some(ts) = rtp_timestamp(rtp) {
                                                if let Some((prev, arr)) = frame_clock.on_packet(ts, mono_ms()) {
                                                    ctl.on_frame(prev, arr);
                                                }
                                            }
                                            let vo = repair_st.on_video(seq, rtp, now, host_nack, cur_req.fps);
                                            if vo.restart {
                                                // A fresh RTP base (the host rebuilt its encoder).
                                                ctl.on_stream_restart();
                                                frame_clock.reset();
                                            }
                                            nack_seqs.extend(vo.nacks);
                                            reorder.push_at(seq, rtp, now);
                                        }
                                    } else if tag == service::media::TAG_DS5 {
                                        // DualSense haptics slot for a raw-driven pad (ds5.rs).
                                        crate::ds5::on_media(slot, bytes);
                                    } else if tag == service::media::TAG_AUDIO || tag == service::media::TAG_AUDIO_FEC {
                                        if tag == service::media::TAG_AUDIO {
                                            audio_pkts += 1;
                                        }
                                        let is_active = app2.state::<ActivePane>().get() == slot;
                                        // RTP as is; parity with its tag (the feeder tells them apart).
                                        let item: &[u8] = if tag == service::media::TAG_AUDIO { rtp } else { &bytes[..] };
                                        if is_active && (tag != service::media::TAG_AUDIO || crate::rtp::rtp_payload(rtp).is_some()) {
                                            // Hand off to the audio feeder thread — NEVER block
                                            // the read loop on the main-thread plugin invoke.
                                            if audio_tx.try_send(item.to_vec()).is_err() {
                                                audio_feed_fails += 1;
                                                if audio_feed_fails == 1 || audio_feed_fails % 500 == 0 {
                                                    log::warn!("pulsar: audio feeder backlogged ({audio_feed_fails} drops)");
                                                }
                                            }
                                        }
                                    }
                                } else if service::is_pong(bytes) {
                                    // Keepalive Pong → network round-trip latency. Feeds the HUD,
                                    // the delay-aware ABR (bufferbloat shows here as RTT climbing
                                    // over the baseline, with ~zero packet loss; a far sample is a
                                    // stall the fast reflex holds off for), and the repair window
                                    // — which also sizes the reorder buffer's hold (its wait is
                                    // one sweep longer, so the write-off reaches it first).
                                    if let Some(rtt) = pings.on_pong(Instant::now()) {
                                        repair_st.on_rtt(rtt);
                                        ctl.on_rtt(rtt, mono_ms());
                                        reorder.set_max_delay_ms(repair_st.renderer_wait_ms(now, cur_req.fps, false));
                                        emit_play_rtt(&app2, slot, rtt as f64);
                                    }
                                } else if service::is_bye(bytes) {
                                    // Host kicked us / went offline — tear down immediately
                                    // (handled right after the batch so the loop's Node drops
                                    // now, not after the silence watchdog).
                                    host_bye = true;
                                } else {
                                    crate::datachan::route(&app2, slot, &files, bytes);
                                }
                            }
                            if host_bye {
                                log::info!("pulsar: host sent Bye (slot={slot}) — ending session now");
                                break 'read;
                            }
                            // A23: ONE coalesced retransmit NACK for every hole found
                            // across the whole batch (was one send per gap).
                            if host_nack {
                                // Seq 0 is the host's keyframe-request sentinel
                                // (`MediaNack([0])`, sent deliberately below on real loss
                                // / decoder-failure). It must NEVER ride in a retransmit
                                // list, or a genuine loss/reorder on the ~1/65536 packet
                                // whose 16-bit RTP seq wrapped to 0 would double as a
                                // spurious full-IDR request. Drop it — the reorder buffer
                                // already flags that hole as a declared gap, so the
                                // drop-until-keyframe path pulls an IDR in when it's truly
                                // lost; only the single-packet retransmit is skipped.
                                nack_seqs.retain(|&s| s != 0);
                                if !nack_seqs.is_empty() {
                                    let _ = send_data_via(
                                        &data_sender,
                                        &DataMsg::MediaNack(std::mem::take(&mut nack_seqs)),
                                    )
                                    .await;
                                }
                            }
                            nack_seqs.clear(); // no FEAT_NACK → don't accumulate forever
                        }
                        Ok(None) => {
                            // Session closed by the peer.
                            log::info!(
                                "pulsar: session closed (rtp_frames={frames} aus={aus} audio={audio_pkts})"
                            );
                            break 'read;
                        }
                        Err(_) => {
                            // recv timeout — drain + keepalive tick + stall check below.
                        }
                    }

                    // ── Drain reorder buffer → depacketize → gate → feed ─────────
                    // Runs EVERY loop iteration (arrivals AND the 50 ms recv timeout)
                    // so a blocked head-of-line hole is flushed once its RTT-sized
                    // hold window expires even when no new packets arrive.
                    let mut fed_this_drain: u32 = 0;
                    let rtt_now = Some(repair_st.rtt().ema())
                        .filter(|&ms| ms > 0.0)
                        .map(|ms| Duration::from_secs_f32(ms / 1000.0));
                    // RFI: report the holes that persisted past the path's reordering, while the
                    // host can still reach the lost frame (the NACK repair keeps running).
                    reorder.poll_rfi(Instant::now());
                    while let Some(pkt) = reorder.pop_ready(Instant::now()) {
                        if reorder.take_gap_declared() {
                            // Everything held behind it goes out at once (decoder stats: a burst).
                            dec_disturbed = true;
                            let resync = reorder.take_resynced();
                            if let Some(g) = rfi_gate.as_mut() {
                                // The AU in progress is torn: drop it; the gate then waits for the
                                // recovery frame (a hole) or the keyframe (a stream restart).
                                depack.drop_partial();
                                if resync {
                                    g.on_resync(&pkt);
                                } else {
                                    g.on_hole(&pkt, Instant::now());
                                }
                            } else {
                                // A real (post-hold) gap: whatever AU it lands in is torn.
                                loss_corrupt = true;
                            }
                        }
                        if let Some(au) = depack.push(&pkt) {
                            aus += 1;
                            // Drop-until-keyframe after loss: never feed a torn AU or a
                            // P-frame whose reference is gone — the decoder would paint
                            // corruption until the next IDR (safety GOP: 10 s). Freeze on
                            // the last good picture and pull an IDR in instead.
                            //
                            // ORDER MATTERS: the AU the gap landed in is torn even when it
                            // contains SPS/IDR NALs — a torn IDR passed the keyframe check
                            // and got fed ("half the screen is corrupt"). A gap-flagged AU
                            // is NEVER fed; only a CLEAN keyframe clears the gate.
                            let feed = if let Some(g) = rfi_gate.as_mut() {
                                // RFI: drop until the recovery frame (or a keyframe); a keyframe is
                                // asked for only once the recovery wait ran out.
                                let ok = g.admit(cenum, &au, depack.au_ts(), Instant::now(), rtt_now);
                                if !ok && g.wants_keyframe() {
                                    want_idr = true;
                                }
                                ok
                            } else if std::mem::take(&mut loss_corrupt) {
                                waiting_idr = true;
                                false
                            } else if waiting_idr {
                                if crate::rtp::au_is_keyframe(cenum, &au) {
                                    waiting_idr = false;
                                    true
                                } else {
                                    false
                                }
                            } else {
                                true
                            };
                            if !feed {
                                if rfi_gate.is_none() {
                                    want_idr = true;
                                }
                                depack.recycle_au(au);
                            } else {
                                // A clean keyframe goes to the decoder: nothing more to ask for.
                                if want_idr && crate::rtp::au_is_keyframe(cenum, &au) {
                                    want_idr = false;
                                }
                                stats_window_frames += 1;
                                aus_fed += 1;
                                fed_this_drain += 1;
                                let mut sent = false;
                                if let Some(stream) = au_stream.as_mut() {
                                    framed.clear();
                                    framed.extend_from_slice(&(au.len() as u32).to_be_bytes());
                                    framed.extend_from_slice(&au);
                                    sent = stream.write_all(&framed).await.is_ok();
                                }
                                if !sent {
                                    au_stream = None;
                                    let _ = app2.pulsar_video().feed_au(&au, slot);
                                }
                                if !first_frame_emitted {
                                    first_frame_emitted = true;
                                    emit_play_firstframe(&app2, slot);
                                }
                                depack.recycle_au(au);
                            }
                        }
                        reorder.recycle(pkt);
                    }
                    if fed_this_drain > DECODE_BURST_AUS {
                        dec_disturbed = true;
                    }
                    if let Some(g) = rfi_gate.as_mut() {
                        // RFI: tell the host about the lost packets at once, while it can still
                        // reach the lost frame — it invalidates it and tags its recovery frame
                        // (desktop parity, play/hold.rs). The NACK repair keeps running.
                        if let Some((first, last)) = reorder.take_rfi_request() {
                            log::debug!("pulsar: video hole slot={slot} seq {first}..={last} — reference-frame invalidation request");
                            let _ = send_data_via(&data_sender, &DataMsg::MediaRfi { first, last }).await;
                        }
                        // No recovery frame in time (the host could not reach the lost frame, or
                        // it was lost too): the keyframe request after all.
                        if g.poll(Instant::now(), rtt_now) {
                            log::info!("pulsar: no RFI recovery frame in time slot={slot} — requesting IDR");
                            want_idr = true;
                        }
                    }

                    // ── Repair sweep (every REPAIR_SWEEP_MS) ─────────────────────
                    // Held-back NACKs whose wait ran out with no packet to carry them, one
                    // re-NACK ~1 RTT after a NACK, and the write-offs: a written-off packet is a
                    // failed repair — the reference chain is broken until a keyframe (asked for
                    // at most once a second from here; the gate below asks too). With RFI no
                    // keyframe: the hole was already reported and the gate resumes at the host's
                    // recovery frame (or asks for one itself when none comes).
                    let now_s = Instant::now();
                    if now_s.saturating_duration_since(last_sweep) >= Duration::from_millis(REPAIR_SWEEP_MS) {
                        last_sweep = now_s;
                        let sw = repair_st.sweep(now_s, cur_req.fps, false, host_nack);
                        nack_seqs.extend(sw.nacks);
                        if sw.expired > 0
                            && host_nack
                            && rfi_gate.is_none()
                            && cur_req.loss_recovery != LossRecovery::IntraRefresh
                            && kf_pacer.try_request(now_s, Duration::from_secs(1), repair_st.rtt().ema())
                        {
                            want_idr = false;
                            log::info!("pulsar: unrepaired video loss slot={slot} ({} written off) — requesting IDR", sw.expired);
                            let _ = send_data_via(&data_sender, &DataMsg::MediaNack(vec![0])).await;
                        }
                        if host_nack {
                            nack_seqs.retain(|&s| s != 0);
                            if !nack_seqs.is_empty() {
                                let _ = send_data_via(&data_sender, &DataMsg::MediaNack(std::mem::take(&mut nack_seqs))).await;
                            }
                        }
                        nack_seqs.clear();
                    }
                    // A keyframe is wanted (the gate dropped a torn / reference-less AU, or the
                    // decoder lost its reference): ask when the pacing allows.
                    if want_idr {
                        if !host_nack {
                            want_idr = false;
                        } else if kf_pacer.try_request(now_s, Duration::ZERO, repair_st.rtt().ema()) {
                            want_idr = false;
                            log::info!("pulsar: loss detected slot={slot} — requesting IDR");
                            let _ = send_data_via(&data_sender, &DataMsg::MediaNack(vec![0])).await;
                        }
                    }

                    // ── Stats emission every STATS_INTERVAL ──────────────────
                    let stats_elapsed = now.duration_since(last_stats);
                    if stats_elapsed >= STATS_INTERVAL {
                        let secs = stats_elapsed.as_secs_f32();
                        let fps_val = stats_window_frames as f32 / secs;
                        // bytes → megabits/s
                        let mbps_val = (stats_window_bytes as f32 * 8.0) / (secs * 1_000_000.0);
                        // The connect-time transport snapshot goes stale when a late
                        // hole-punch ack upgrades the session relay→direct mid-stream.
                        // Poll the live value once per stats tick (one mutex lock/s) so
                        // the HUD badge, bar meta and session cards track reality.
                        let live_t = sess.live_transport().await;
                        // Relay → direct upgrade, or a direct path that fell back to the relay:
                        // what the controller learned on the old path does not describe the new
                        // one — it starts over under the new path's own cap (the relay's only
                        // while relayed). Onto the relay: come under its cap now, not at the
                        // next window's decision (a rate above it is dropped there).
                        let now_relay = matches!(live_t, Transport::Relay);
                        if adapt_enabled && now_relay != on_relay {
                            on_relay = now_relay;
                            ctl.path_changed(path_cap_kbps(on_relay, sess.rate_cap_kbps(), direct_cap));
                            log::info!(
                                "pulsar: media path changed slot={slot} to {} cap={} kbps={} — the adaptive rate starts over",
                                if on_relay { "relay" } else { "direct" },
                                ctl.cap(),
                                ctl.target_kbps()
                            );
                            let under = ctl.encoder_kbps();
                            if on_relay && under < cur_req.bitrate_kbps {
                                cur_req.bitrate_kbps = under;
                                if request_stream(&mut sess, &cur_req).await.is_err() {
                                    break 'read;
                                }
                                app2.state::<SessionRegistry>().update_last_req(slot, user_view(&cur_req, user_top));
                            }
                        }
                        let live = transport_str(live_t);
                        if live != transport_owned {
                            log::info!("pulsar: transport changed {transport_owned} -> {live} slot={slot}");
                            transport_owned = live.to_string();
                            // The rate memory is per kind of path: re-classify the new one, and
                            // treat the last good rate learned so far as the OLD path's (already
                            // remembered), so only a rate found clean on the new path is stored
                            // under the new key. Desktop parity: play/hold.rs.
                            let ip = if matches!(live_t, Transport::Direct) {
                                sess.peer_addr().await.map(|a| a.ip())
                            } else {
                                None
                            };
                            let class = if (live_t, ip) == start_path {
                                path_class
                            } else {
                                let rtt = match sess.path_latency().await {
                                    Some((d, r)) => match live_t {
                                        Transport::Direct => d,
                                        Transport::Relay => r,
                                    },
                                    None => None,
                                };
                                tauri::async_runtime::spawn_blocking(move || {
                                    pulsar_core::netpath::classify(live_t, ip, rtt)
                                })
                                .await
                                .unwrap_or(pulsar_core::netpath::PathClass::Wan)
                            };
                            if class != cur_class {
                                log::info!("pulsar: media path class {} -> {} slot={slot}", cur_class.as_str(), class.as_str());
                                cur_class = class;
                                remembered_kbps = ctl.last_good_kbps();
                            }
                            // NOT phase "transport": connecting.js maps that to a handshake
                            // step and would drag a still-open overlay's indicator backwards.
                            emit_phase(&app2, slot, "transport-changed", Some(live));
                        }
                        emit_play_stats(&app2, slot, fps_val, mbps_val, &transport_owned);

                        stats_window_frames = 0;
                        stats_window_bytes = 0;
                        last_stats = now;
                    }

                    // ── Stall detection ───────────────────────────────────────
                    if !stalled && now.saturating_duration_since(last_video_pkt) >= STALL_THRESHOLD {
                        stalled = true;
                        emit_play_stall(&app2, slot, true);
                    }

                    // ── FAST congestion reflex (sub-tick) ─────────────────────
                    // The AP wifi-downlink queue bloats in <1 s under motion; the 1 s AIMD
                    // tick reacts only after the spike is already felt. This runs every loop
                    // iteration off the freshest keepalive RTT (~350 ms cadence) and cuts the
                    // bitrate HARD the instant RTT jumps over baseline — straight to the floor
                    // on a big spike — so we stop feeding the queue before it deepens.
                    // Fast reflex (Phase 3): a queue that keeps filling cuts the rate between
                    // windows — the controller's delay-gradient estimator decides.
                    if adapt_enabled {
                        if let Some(d) = ctl.poll_fast(mono_ms()) {
                            let mut changed = false;
                            if let Some(kbps) = d.bitrate {
                                cur_req.bitrate_kbps = kbps;
                                changed = true;
                            }
                            if let Some(p) = d.point {
                                cur_req.width = p.width;
                                cur_req.height = p.height;
                                cur_req.fps = p.fps;
                                // The host rebuilds its encoder for a size / fps change (as the
                                // tick below; desktop hold.rs does the same on its fast step): the
                                // gap is not congestion, nor the decoder shedding frames.
                                last_switch_at = Some(now);
                                dec_base = None;
                                dec_verdict = None;
                                changed = true;
                            }
                            if changed {
                                log::info!(
                                    "pulsar: ABR fast slot={slot} {} → {} kbps {} ({})",
                                    d.reason, cur_req.bitrate_kbps, ctl.point().label(), ctl.target_kbps()
                                );
                                if request_stream(&mut sess, &cur_req).await.is_err() {
                                    break 'read;
                                }
                                app2.state::<SessionRegistry>().update_last_req(slot, user_view(&cur_req, user_top));
                            }
                        }
                    }

                    if adapt_enabled && now.saturating_duration_since(last_abr) >= ABR_TICK {
                        // The real window length: the controller turns the bytes into goodput.
                        let window_ms = now.saturating_duration_since(last_abr).as_millis().min(u32::MAX as u128) as u32;
                        last_abr = now;
                        let _ = reorder.take_loss_window();
                        // The window's loss (gaps not repaired), NACK repairs, FEC rebuilds,
                        // first-copy bytes and RTT samples (the desktop client's measurement).
                        let win = repair_st.take_window();
                        total_lost += win.lost as u64;
                        if repair_st.update_fec_share(&mut ctl, now, &win) == FecShare::Released {
                            log::info!("pulsar: no parity from the host lately slot={slot} — FEC share released");
                        }
                        let sample = win.sample(window_ms);
                        // The decoder's verdict for the last stat window (see the keepalive poll).
                        if let Some(sheds) = dec_verdict.take() {
                            dec_over_windows = if sheds { dec_over_windows + 1 } else { 0 };
                        }
                        let quiet = last_switch_at.is_some_and(|t| now.saturating_duration_since(t) < SWITCH_QUIET);
                        let mut d = if quiet {
                            // A re-request rebuilt the host's encoder: that gap is not congestion.
                            adapt::Decision::default()
                        } else {
                            ctl.tick(&sample)
                        };
                        // The phone's decoder can't keep up (it puts out far fewer pictures than it
                        // is fed, or finds no input buffer, 3 windows running; a window with a
                        // network burst does not count): one fps rung lower, as the desktop does
                        // for its decoder; no bitrate fixes a decoder limit. The rung it left is
                        // retried later (the controller).
                        if !quiet && d.point.is_none() && dec_over_windows >= DECODE_OVER_WINDOWS {
                            let cb = decoder_sheds_step(&mut ctl);
                            if let Some(p) = cb.point {
                                log::info!("pulsar: decoder can't keep up slot={slot} — {}", p.label());
                                d.point = Some(p);
                                d.reason = cb.reason;
                                dec_forced_fps = Some(p.fps);
                                emit_play_decode_limit(&app2, slot, p.fps, user_top.2);
                            }
                            dec_over_windows = 0;
                        } else if let (Some(forced), Some(p)) = (dec_forced_fps, d.point) {
                            // The ladder lifted the fps over the decoder-forced one (its retry):
                            // the toast says so once the session's own fps is back.
                            if p.fps > forced {
                                dec_forced_fps = None;
                                if p.fps >= user_top.2 {
                                    log::info!("pulsar: decoder retry slot={slot} — back to {}", p.label());
                                    emit_play_decode_limit(&app2, slot, p.fps, user_top.2);
                                }
                            }
                        }
                        let sig = ctl.last();
                        let mut changed = false;
                        if let Some(r) = d.recovery {
                            cur_req.loss_recovery = r;
                            changed = true;
                        }
                        if let Some(kbps) = d.bitrate {
                            cur_req.bitrate_kbps = kbps;
                            changed = true;
                        }
                        if let Some(p) = d.point {
                            cur_req.width = p.width;
                            cur_req.height = p.height;
                            cur_req.fps = p.fps;
                            // The host rebuilds its encoder for a size / fps change.
                            last_switch_at = Some(now);
                            dec_base = None;
                            dec_verdict = None;
                            changed = true;
                        }
                        if d.is_change() {
                            log::info!(
                                "pulsar: ABR slot={slot} loss={:.1}% rtt={:.0}ms(+{:.0}) delay={:?} target={} kbps={} point={} ceiling={} fec={:.0}% recovery={:?}: {}",
                                sig.loss * 100.0, sig.rtt_ms, sig.excess_ms, sig.delay, ctl.target_kbps(),
                                cur_req.bitrate_kbps, ctl.point().label(), ctl.ceiling(), ctl.fec_overhead() * 100.0,
                                cur_req.loss_recovery, d.reason
                            );
                        }
                        // Per-peer memory: the rate that stayed clean 30 s seeds the next session.
                        let good = ctl.last_good_kbps();
                        if good > 0 && good != remembered_kbps {
                            remembered_kbps = good;
                            crate::adapt_memory::remember(&app2, &peer_key, cur_class, good);
                        }
                        // Client → host feedback (the host sizes its FEC parity from the loss).
                        let stats = ClientStats {
                            v: ClientStats::VERSION,
                            loss: sig.loss,
                            rtt_ms: sig.rtt_ms,
                            jitter_ms: sig.jitter_ms,
                            kbps: cur_req.bitrate_kbps,
                            recovery: cur_req.loss_recovery,
                            nack_sent: sample.nack_sent,
                            nack_ok: sample.nack_ok,
                            fec_ok: sample.fec_ok,
                            point: ctl.point().label(),
                        };
                        let _ = send_data_via(&data_sender, &DataMsg::Stats(stats.to_json())).await;
                        if changed {
                            if request_stream(&mut sess, &cur_req).await.is_err() {
                                break 'read;
                            }
                            app2.state::<SessionRegistry>().update_last_req(slot, user_view(&cur_req, user_top));
                        }
                    }

                    if now >= next_ping {
                        let _ = service::send_keepalive(&mut sess).await;
                        next_ping = now + pings.on_ping(now);
                        log::info!(
                            "pulsar: keepalive slot={slot} rtp={frames} aus={aus} audio={audio_pkts} \
                             lost={total_lost} transport={transport_owned} codec={codec_owned}"
                        );
                        // Decoder-failure recovery: the Kotlin decode path sets a failed flag
                        // when it threw and rebuilt the codec (its trigger() events never reach
                        // JS, so we PULL here). The fresh decoder reconfigures from retained
                        // parameter sets but needs an IDR to resume — nudge the host now
                        // (MediaNack([0]) keyframe sentinel) instead of freezing until the
                        // 10 s safety GOP.
                        // The same poll says when an AU was thrown away before decode (input
                        // backlog over its cap, no input buffer in time): the reference chain is
                        // broken → an IDR too. Those drops used to be silent.
                        match app2.pulsar_video().decoder_status(slot) {
                            Ok(st) => {
                                if st.failed() || st.need_idr {
                                    log::warn!(
                                        "pulsar: decoder {} slot={slot} — requesting IDR",
                                        if st.failed() { "failed" } else { "dropped an AU" }
                                    );
                                    want_idr = true;
                                }
                                // Decoder load over ~2 s: AUs fed vs pictures out / input-buffer
                                // stalls. A rebuilt codec (failed, or a counter that went
                                // backwards) starts the window over.
                                match dec_base {
                                    Some((t0, fed0, dec0, stall0))
                                        if !st.failed() && st.decoded >= dec0 && st.stalled >= stall0 && aus_fed >= fed0 =>
                                    {
                                        if now.saturating_duration_since(t0) >= DECODE_STAT_WINDOW {
                                            let (fed, dec, stalled) = (aus_fed - fed0, st.decoded - dec0, st.stalled - stall0);
                                            if dec == 0 {
                                                // Nothing decoded: the surface is gone (background,
                                                // hidden pane), not a verdict on the decoder; and
                                                // the next window starts part-way through it.
                                                dec_verdict = None;
                                                dec_over_windows = 0;
                                                dec_disturbed = true;
                                            } else if std::mem::take(&mut dec_disturbed) {
                                                dec_verdict = None;
                                            } else {
                                                dec_verdict = Some(decoder_sheds(fed, dec, stalled));
                                            }
                                            dec_base = Some((now, aus_fed, st.decoded, st.stalled));
                                        }
                                    }
                                    _ => {
                                        dec_base = Some((now, aus_fed, st.decoded, st.stalled));
                                        dec_disturbed = false;
                                    }
                                }
                            }
                            Err(_) => {
                                // No status (an older plugin, iOS): no verdict.
                                dec_base = None;
                                dec_verdict = None;
                                dec_over_windows = 0;
                            }
                        }
                    }

                    // Host-gone watchdog: no inbound (not even a keepalive Pong) for
                    // longer than the host's PEER_TIMEOUT means the session is dead.
                    // Break so this loop's `Node` drops instead of zombie-registering.
                    if now.saturating_duration_since(last_inbound) >= HOST_SILENCE_TIMEOUT {
                        log::warn!(
                            "pulsar: host silent >{}s (slot={slot}) — ending dead session",
                            HOST_SILENCE_TIMEOUT.as_secs()
                        );
                        break 'read;
                    }
                }
            }
        }

        // ── Graceful teardown ─────────────────────────────────────────────────
        let reason = if cancelled { "cancelled" } else { "closed" };
        if cancelled {
            // Send `Bye` so the host tears down immediately (not after 6s).
            let _ = send_bye(&mut sess).await;
        }
        // Ownership guard: if a reconnect already re-registered this slot under a NEW
        // read loop, THIS loop was superseded (the registry entry now holds a different
        // cancel token). Skip ALL slot-keyed cleanup so we don't tear down the LIVE
        // session that replaced us — removing its registry entry, stopping its decoder,
        // resetting its active pane, or emitting a spurious play-ended would clobber it.
        // Our own `sess`/`_node` still drop when this task ends, which is what stops the
        // relay re-registration that caused the address flap in the first place.
        //
        // The generation check covers the earlier window too: a reconnect bumps the
        // slot generation before it arms its decoder, well before its `register()`
        // swaps the cancel token — so `is_owner` alone would still say true and let a
        // slow-tearing-down old loop clobber the new decoder. A mismatch here means a
        // newer connect owns this slot, so we skip cleanup.
        let owns = app2
            .state::<SessionRegistry>()
            .is_owner(slot, &cancel_notify)
            && current_slot_gen(slot) == my_gen;
        if owns {
            // Clear any pending password oneshot so the UI doesn't hang.
            app2.state::<PwPending>().0.lock().unwrap().remove(&slot);

            let _ = app2.pulsar_video().stop_stream(slot);
            crate::call::session_gone(&app2, crate::call::CallKey::Client(slot as u64));
            crate::copies::down(&app2, crate::copies::Role::Client, slot as u32);
            app2.state::<InputSenders>().0.lock().unwrap().remove(&slot);
            // "Only watch" state of this session (watch.rs) goes with it.
            crate::watch::end(slot).await;
            crate::ds5::clear_host(slot);
            app2.state::<SessionRegistry>().remove(slot);
            // W5: release the claimed display so a future reconnect can reclaim it.
            app2.state::<ClaimedDisplays>().release(slot);
            // W5: if the ending slot was the active pane, reset to slot 0 so audio
            // does not stay orphaned.
            {
                let active = app2.state::<ActivePane>();
                if active.get() == slot {
                    active.set(0);
                    let _ = app2.emit(
                        "active-pane-changed",
                        crate::session_cmds::ActivePaneChangedPayload { slot: 0 },
                    );
                }
            }
            emit_play_ended(&app2, slot, reason);
        } else {
            log::info!(
                "pulsar: superseded read loop slot={slot} exited (a reconnect owns it) — skipping slot cleanup"
            );
        }
    });

    Ok(ConnectResult {
        ok: true,
        my_id: my_id.0,
        codec: resolved_codec,
        mos,
        transport: transport_s.to_string(),
        detail,
        pq,
    })
}

#[cfg(test)]
mod audio_quality_tests {
    use super::*;
    use pulsar_core::audio::AudioQuality;
    use pulsar_core::netpath::PathClass;

    #[test]
    fn auto_picks_match_the_desktop_rules() {
        assert_eq!(auto_audio_quality(Some(20_000), PathClass::Lan, true), AudioQuality::Raw);
        assert_eq!(auto_audio_quality(Some(20_000), PathClass::Lan, false), AudioQuality::High);
        assert_eq!(auto_audio_quality(Some(20_000), PathClass::Wan, true), AudioQuality::High);
        assert_eq!(auto_audio_quality(Some(2_000), PathClass::Lan, true), AudioQuality::Standard);
        assert_eq!(auto_audio_quality(None, PathClass::Lan, true), AudioQuality::High);
        assert_eq!(auto_audio_quality(None, PathClass::Relay, true), AudioQuality::Standard);
    }

    #[test]
    fn picks_override_auto_and_raw_needs_the_host() {
        let auto = AudioQuality::Standard;
        assert_eq!(audio_quality_for("high", auto, false), AudioQuality::High);
        assert_eq!(audio_quality_for("standard", AudioQuality::Raw, true), AudioQuality::Standard);
        assert_eq!(audio_quality_for("raw", auto, true), AudioQuality::Raw);
        assert_eq!(audio_quality_for("raw", auto, false), AudioQuality::High);
        assert_eq!(audio_quality_for("auto", auto, true), auto);
        assert_eq!(audio_quality_for("bogus", AudioQuality::High, true), AudioQuality::High);
    }

    #[test]
    fn l16_concealment_halves_big_endian_samples() {
        let mut p = Vec::new();
        for v in [1000i16, -1000, i16::MIN, 1] {
            p.extend_from_slice(&v.to_be_bytes());
        }
        halve_l16(&mut p);
        let got: Vec<i16> = p.chunks_exact(2).map(|b| i16::from_be_bytes([b[0], b[1]])).collect();
        assert_eq!(got, vec![500, -500, i16::MIN / 2, 0]);
    }
}
