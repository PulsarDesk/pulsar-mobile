//! Side-channel decode, reassembly, and send commands (W4-rust-data).
//!
//! ## Receive path
//!
//! `route(&app, slot, &files, &bytes)` is called from the `client.rs` read loop whenever
//! `service::media::parse` returns `None` (i.e. the frame is NOT a media/RTP
//! frame). It runs `service::decode_data` and dispatches the matching Tauri event.
//!
//! Files (`FileBegin/FileChunk/FileEnd` of an old host) go to the transfer engine, see `copies.rs`.
//!
//! ## Send commands
//!
//! - `send_clipboard` — `DataMsg::Clipboard(text)` → host.
//! - `send_chat`      — `DataMsg::Chat(text)` → host.
//! - `fs_list`        — `DataMsg::FsList{path}` → host; reply via `fs-entries`.
//!
//! All send commands look up the `SessionSender` for `slot` from the `InputSenders`
//! managed state (owned by `client.rs`) and forward via `service::send_data_via`.

use std::path::PathBuf;

use serde::Serialize;
use tauri::{AppHandle, Emitter, Manager, Runtime};

use pulsar_core::service::{decode_data, send_data_via, DataMsg};
use pulsar_core::transfer::Transfers;

use crate::client::InputSenders;

// ── Event payload types ───────────────────────────────────────────────────────

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
struct ClipboardInPayload {
    slot: u8,
    text: String,
    /// Clipboard sync is on and the text was written to the phone's clipboard already (the
    /// UI then only confirms; with sync off it offers the manual "Copy" action).
    applied: bool,
}

/// The host pushed its display name (`DataMsg::PeerName`) for this session. JS
/// caches it per connected device id so recents/LAN rows can show the name.
#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
struct PeerNamePayload {
    slot: u8,
    name: String,
}

/// The host pushed its identity image (`DataMsg::Avatar`, raw PNG/JPEG) — emitted
/// as a ready-to-use data URL so JS can cache + render it without re-encoding.
#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
struct PeerAvatarPayload {
    slot: u8,
    data_url: String,
}

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
struct ChatMsgPayload {
    slot: u8,
    text: String,
}

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
struct FsEntriesPayload {
    slot: u8,
    path: String,
    entries: Vec<FsEntryDto>,
}

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
struct FsEntryDto {
    name: String,
    dir: bool,
    size: u64,
}

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
struct HostPointerPayload {
    slot: u8,
    active: bool,
    x: f32,
    y: f32,
}

/// The host's cursor was hidden (a game grabbed the mouse, `on: true`) or shown again
/// (`DataMsg::PointerLock`). While it is on, the UI sends relative pointer deltas instead of
/// absolute positions and captures a physical mouse.
#[derive(Serialize, Clone)]
struct PointerLockPayload {
    slot: u8,
    on: bool,
}

/// The host reported that our input does not reach its desktop (`DataMsg::InputUnavailable`).
#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
struct InputUnavailablePayload {
    slot: u8,
    /// pulsar-core `InputFailure` wire token (unknown → generic text in the UI).
    reason: String,
}

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
struct RumblePayload {
    slot: u8,
    large: u8,
    small: u8,
}

/// `host-stream-error`: the host's reason for a dead stream (2.21), text or `@i18n.key`.
#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
struct HostStreamErrorPayload {
    slot: u8,
    message: String,
}

// ── This device's and the peer's images ──────────────────────────────────────

/// Encode raw image bytes as a `data:` URL (PNG default; JPEG by magic bytes).
/// Inline base64 keeps the mobile crate free of an extra dependency.
fn avatar_data_url(img: &[u8]) -> String {
    const T: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut b64 = String::with_capacity(img.len().div_ceil(3) * 4);
    for c in img.chunks(3) {
        let n = ((c[0] as u32) << 16)
            | ((*c.get(1).unwrap_or(&0) as u32) << 8)
            | (*c.get(2).unwrap_or(&0) as u32);
        b64.push(T[(n >> 18 & 63) as usize] as char);
        b64.push(T[(n >> 12 & 63) as usize] as char);
        b64.push(if c.len() > 1 { T[(n >> 6 & 63) as usize] as char } else { '=' });
        b64.push(if c.len() > 2 { T[(n & 63) as usize] as char } else { '=' });
    }
    let mime = if img.starts_with(&[0xFF, 0xD8]) { "image/jpeg" } else { "image/png" };
    format!("data:{mime};base64,{b64}")
}

// ── Self-avatar (this device's identity image) ───────────────────────────────

/// Where a user-picked avatar photo is stored: `<app_data_dir>/avatar.jpg`.
pub(crate) fn avatar_file_path<R: Runtime>(app: &AppHandle<R>) -> PathBuf {
    app.path()
        .app_data_dir()
        .unwrap_or_else(|_| std::env::temp_dir())
        .join("avatar.jpg")
}

/// Resolve THIS device's avatar as raw image bytes, honoring `mode`:
/// - `"anonymous"` → `None` (no image).
/// - `"photo"`     → the user-picked image saved by `set_avatar_image`.
/// - else (`"wallpaper"`, legacy `"user"`) → a gradient built from the
///   wallpaper's dominant colors via the plugin (`get_wallpaper_avatar`, no
///   permission). Returns `None` on any failure so callers fall back to none.
pub(crate) fn resolve_self_avatar_png<R: Runtime>(app: &AppHandle<R>, mode: &str) -> Option<Vec<u8>> {
    use tauri_plugin_pulsar_video::PulsarVideoExt as _;
    match mode {
        "anonymous" => None,
        "photo" => std::fs::read(avatar_file_path(app))
            .ok()
            .filter(|b| !b.is_empty()),
        _ => {
            let resp = app.pulsar_video().get_wallpaper_avatar().ok()?;
            if !resp.ok || resp.detail.is_empty() {
                return None;
            }
            base64_decode(&resp.detail)
        }
    }
}

/// Persist a user-picked avatar image to `<app_data_dir>/avatar.jpg` so the
/// connect-time push (`avatar_mode="photo"`) and the Settings preview can read
/// it. `data` is base64 (a `data:` URL prefix, if present, is stripped). An empty
/// `data` deletes the stored image.
///
/// JS: `invoke('set_avatar_image', { data: '<base64>' })`
#[tauri::command]
pub async fn set_avatar_image<R: Runtime>(app: AppHandle<R>, data: String) -> Result<(), String> {
    let path = avatar_file_path(&app);
    if data.trim().is_empty() {
        let _ = std::fs::remove_file(&path);
        return Ok(());
    }
    // Accept either raw base64 or a full `data:image/...;base64,XXXX` URL.
    let b64 = data.rsplit(',').next().unwrap_or(&data);
    let bytes = base64_decode(b64).ok_or_else(|| "invalid base64 image".to_string())?;
    if bytes.is_empty() {
        return Err("empty image".to_string());
    }
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    std::fs::write(&path, &bytes).map_err(|e| format!("write avatar failed: {e}"))
}

/// Return THIS device's avatar as a ready-to-render `data:` URL for the Settings
/// preview, or `""` when there is none (anonymous, or wallpaper unreadable).
///
/// `mode` overrides the persisted `avatar_mode` so the picker can preview a
/// choice before it is saved; omit it to use the stored config.
///
/// JS: `invoke('self_avatar', { mode: 'wallpaper' })` → `"data:image/jpeg;base64,…"` | `""`
#[tauri::command]
pub async fn self_avatar<R: Runtime>(app: AppHandle<R>, mode: Option<String>) -> Result<String, String> {
    let m = mode
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| crate::config::load_config(&app).avatar_mode);
    Ok(resolve_self_avatar_png(&app, &m)
        .map(|png| avatar_data_url(&png))
        .unwrap_or_default())
}

// ── Route function ────────────────────────────────────────────────────────────

/// Decode `bytes` as a side-channel `DataMsg` and dispatch the matching event.
///
/// Called from the `client.rs` read loop after `media::parse` returns `None`.
pub fn route<R: Runtime>(app: &AppHandle<R>, slot: u8, files: &Transfers, bytes: &[u8]) {
    let msg = match decode_data(bytes) {
        Some(m) => m,
        None => return,
    };

    match msg {
        DataMsg::Clipboard(text) => {
            // Emitted once the sync write finished, so `applied` is only true when the text
            // really is on the phone's clipboard (else the UI offers the manual "Copy").
            let app2 = app.clone();
            let text2 = text.clone();
            crate::clipsync::apply_remote(app, &text, move |applied| {
                let _ = app2.emit("clipboard-in", ClipboardInPayload { slot, text: text2, applied });
            });
        }
        DataMsg::Chat(text) => {
            let _ = app.emit("chat-msg", ChatMsgPayload { slot, text });
        }
        // Voice call (call.rs): signalling, and the host's mic while the call is up.
        DataMsg::Call(sig) => crate::call::on_signal(app, crate::call::CallKey::Client(slot as u64), sig),
        m @ (DataMsg::Audio(_) | DataMsg::AudioEnd) => crate::call::on_voice(app, &m),
        DataMsg::PeerName(name) => {
            crate::call::set_peer_name(crate::call::CallKey::Client(slot as u64), &name);
            // The HOST's display name for this session (host→client push).
            let _ = app.emit("peer-name", PeerNamePayload { slot, name });
        }
        DataMsg::Avatar(png) => {
            // The HOST's identity image (host→client push). Base64 → data URL here.
            let _ = app.emit(
                "peer-avatar",
                PeerAvatarPayload { slot, data_url: avatar_data_url(&png) },
            );
        }
        DataMsg::FsEntries { path, entries } => {
            let dtos = entries
                .into_iter()
                .map(|e| FsEntryDto { name: e.name, dir: e.dir, size: e.size })
                .collect();
            let _ = app.emit("fs-entries", FsEntriesPayload { slot, path, entries: dtos });
        }
        m if crate::copies::is_file_msg(&m) => files.on_legacy(m),
        DataMsg::Rumble { slot: pad, large, small } => {
            // The `slot` field in `Rumble` is the GAMEPAD slot on the host; the
            // outer `slot` arg is the SESSION slot — use the session slot for the
            // event so JS knows which session it came from.
            let _ = app.emit("rumble", RumblePayload { slot, large, small });
            // The physical pad at that gamepad slot (pad_feed.rs numbers pads the same
            // way the host does) gets the motors natively.
            crate::pad_feed::rumble(app, pad, large, small);
        }
        // DualSense raw passthrough: the host's virtual pad state (triggers, lightbar,
        // LEDs, rumble) for the USB pad driven at that gamepad slot (ds5.rs).
        DataMsg::Ds5Output { slot: pad, report } => crate::ds5::on_output(slot, pad, &report),
        DataMsg::HostPointer { active, x, y } => {
            // The person at the host is on their own mouse (remote mode, issue #7): the UI
            // marks the host pointer ("Host") and says why input is held back. x/y < 0 =
            // position unknown (notice only).
            let _ = app.emit("host-pointer", HostPointerPayload { slot, active, x, y });
        }
        DataMsg::PointerLock(on) => {
            // The host hid its cursor (a game grabbed the mouse): send relative motion while
            // it lasts, absolute again once it shows (desktop `play/hold.rs` does the same).
            // Sent only on change, so the UI keeps the last state per slot.
            log::info!("host pointer lock (slot={slot}): {on}");
            let _ = app.emit("pointer-lock", PointerLockPayload { slot, on });
        }
        DataMsg::InputUnavailable { reason } => {
            // The host cannot pass our touches / keys to its desktop (no /dev/uinput access,
            // no Accessibility grant, an elevated window in front of a non-elevated Windows
            // host, the Android control service off). `reason` is a pulsar-core
            // `InputFailure` wire token; the UI shows a localized notice (rate-limited by
            // the host).
            log::warn!("host reports remote input does not reach its desktop: {reason}");
            let _ = app.emit("input-unavailable", InputUnavailablePayload { slot, reason });
        }
        // A "!" stats line is the host's stream error (2.21: encoder died, screen sharing
        // stopped on a phone host); the desktop client shows it the same way. Plain stats
        // labels are the desktop HUD's and are not used here.
        DataMsg::Stats(s) if s.starts_with('!') => {
            let message = s[1..].to_string();
            log::warn!("pulsar: host stream error (slot={slot}): {message}");
            let _ = app.emit("host-stream-error", HostStreamErrorPayload { slot, message });
        }
        // All other variants are host-only or handled by another wave.
        _ => {}
    }
}

// ── Received files ──────────────────────────────────────────────────────────

/// Open a received file (`uri` from `copy-status`) in another app.
///
/// JS: `invoke('open_received', { uri, mime })` → `{ ok, detail }` (`detail: "no_app"` when
/// nothing on the phone opens this type).
#[tauri::command]
pub async fn open_received<R: Runtime>(
    app: AppHandle<R>,
    uri: String,
    mime: Option<String>,
) -> Result<tauri_plugin_pulsar_video::AttachResponse, String> {
    use tauri_plugin_pulsar_video::PulsarVideoExt;
    tauri::async_runtime::spawn_blocking(move || {
        app.pulsar_video().open_download(&uri, mime.as_deref().unwrap_or("")).map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| e.to_string())?
}

/// Share a received file (`uri` from `copy-status`) through the system share sheet.
///
/// JS: `invoke('share_received', { uri, mime })`
#[tauri::command]
pub async fn share_received<R: Runtime>(
    app: AppHandle<R>,
    uri: String,
    mime: Option<String>,
) -> Result<tauri_plugin_pulsar_video::AttachResponse, String> {
    use tauri_plugin_pulsar_video::PulsarVideoExt;
    tauri::async_runtime::spawn_blocking(move || {
        app.pulsar_video().share_download(&uri, mime.as_deref().unwrap_or("")).map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| e.to_string())?
}

// ── Helper: get SessionSender for a slot ────────────────────────────────────

/// Look up the `SessionSender` for an active session `slot`.
///
/// Returns `Err` (surfaced to JS) if no session is active on `slot`.
fn get_sender<R: Runtime>(
    app: &AppHandle<R>,
    slot: u8,
) -> Result<pulsar_core::SessionSender, String> {
    app.state::<InputSenders>()
        .0
        .lock()
        .unwrap()
        .get(&slot)
        .cloned()
        .ok_or_else(|| format!("no active session on slot {slot}"))
}

// ── Commands ──────────────────────────────────────────────────────────────────

/// Send the local clipboard text to the host on session `slot`.
///
/// JS: `invoke('send_clipboard', { slot: 0, text: '…' })`
#[tauri::command]
pub async fn send_clipboard<R: Runtime>(
    app: AppHandle<R>,
    slot: u8,
    text: String,
) -> Result<(), String> {
    let sender = get_sender(&app, slot)?;
    send_data_via(&sender, &DataMsg::Clipboard(text))
        .await
        .map_err(|e| format!("send_clipboard failed: {e:?}"))
}

/// Send a chat message to the host on session `slot`.
///
/// JS: `invoke('send_chat', { slot: 0, text: 'Merhaba!' })`
#[tauri::command]
pub async fn send_chat<R: Runtime>(
    app: AppHandle<R>,
    slot: u8,
    text: String,
) -> Result<(), String> {
    let sender = get_sender(&app, slot)?;
    send_data_via(&sender, &DataMsg::Chat(text))
        .await
        .map_err(|e| format!("send_chat failed: {e:?}"))
}

/// Ask the host to list a remote directory. The reply arrives asynchronously as
/// an `fs-entries` event.
///
/// JS: `invoke('fs_list', { slot: 0, path: 'C:\\Users\\' })`
#[tauri::command]
pub async fn fs_list<R: Runtime>(
    app: AppHandle<R>,
    slot: u8,
    path: String,
) -> Result<(), String> {
    let sender = get_sender(&app, slot)?;
    send_data_via(&sender, &DataMsg::FsList { path })
        .await
        .map_err(|e| format!("fs_list failed: {e:?}"))
}

// ── Base64 decoder (no external dep — base64 is not yet in Cargo.toml) ───────

/// Decode standard Base64 (RFC 4648) without depending on an external crate.
/// Returns `None` on invalid input.
fn base64_decode(s: &str) -> Option<Vec<u8>> {
    let s = s.trim();
    // Strip padding; we'll handle trailing bytes manually.
    let clean: Vec<u8> = s.bytes().filter(|&b| b != b'=').collect();
    let mut out = Vec::with_capacity(clean.len() * 3 / 4 + 3);
    let mut acc: u32 = 0;
    let mut bits: u32 = 0;
    for &b in &clean {
        let v: u32 = match b {
            b'A'..=b'Z' => (b - b'A') as u32,
            b'a'..=b'z' => (b - b'a') as u32 + 26,
            b'0'..=b'9' => (b - b'0') as u32 + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None, // invalid character
        };
        acc = (acc << 6) | v;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push(((acc >> bits) & 0xff) as u8);
        }
    }
    Some(out)
}
