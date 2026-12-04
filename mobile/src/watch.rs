//! "Only watch" (client side, pulsar-desktop#19): while a session's watch flag is on, none
//! of its input (touch / pointer, keys, scroll, on-screen and physical pads) reaches the host.
//!
//! Every input path (`client.rs` send_pointer / send_button, `input_cmds.rs`, `pad_feed.rs`)
//! sends through [`send`], the one shared gate. The flag is per session slot, seeded from
//! `Config::watch_only` when the session connects ([`begin`]) and flipped live from the
//! overlay's "Only watch" switch ([`set_watch_only`]) — that changes only this session.
//!
//! Turning it ON mid-session first lets go of whatever is held on the host (keys down, mouse
//! buttons down, pads → neutral, a raw DualSense → released), because the matching up events
//! are about to be dropped. One async lock covers the check, the send and the bookkeeping, so
//! a press can't slip out after the release went.
//!
//! While watching, each pad's latest state is kept; turning it OFF re-sends it at once, so a
//! button held through the toggle reaches the host without waiting for a change or keepalive.

use std::collections::HashMap;
use std::sync::LazyLock;

use tauri::{AppHandle, Manager, Runtime};
use tokio::sync::Mutex;

use pulsar_core::input::ds5::wire::Ds5Report;
use pulsar_core::input::held::HeldInput;
use pulsar_core::service::{send_input_via, InputEvent};
use pulsar_core::SessionSender;

#[derive(Default)]
struct SlotWatch {
    /// No input goes to the host.
    on: bool,
    /// Keys, buttons and pads this session has down on the host.
    held: HeldInput,
    /// The last raw DualSense report sent per pad index (HeldInput tracks only `GamepadSlot`).
    ds5: HashMap<u8, Ds5Report>,
    /// Per pad index, its latest state (`GamepadSlot` / `Ds5Input`) dropped while watching.
    pads_seen: HashMap<u8, InputEvent>,
}

static WATCH: LazyLock<Mutex<HashMap<u8, SlotWatch>>> = LazyLock::new(|| Mutex::new(HashMap::new()));

/// A session connected on `slot`: start it watch-only or not (`Config::watch_only`), with
/// nothing held.
pub(crate) async fn begin(slot: u8, on: bool) {
    WATCH.lock().await.insert(slot, SlotWatch { on, ..Default::default() });
}

/// Send `ev` to `slot`'s host unless the session is watch-only. `Ok(false)` = dropped.
pub(crate) async fn send(slot: u8, sender: &SessionSender, ev: &InputEvent) -> Result<bool, String> {
    let mut g = WATCH.lock().await;
    // No entry: the session was never begun or has ended (a late pad release to an old
    // session) — not watch-only, nothing to track.
    let Some(w) = g.get_mut(&slot) else {
        send_input_via(sender, ev).await.map_err(|e| e.to_string())?;
        return Ok(true);
    };
    if w.on {
        match ev {
            InputEvent::GamepadSlot { slot: pad, .. } | InputEvent::Ds5Input { slot: pad, .. } => {
                w.pads_seen.insert(*pad, *ev);
            }
            InputEvent::GamepadDisconnect { slot: pad } => {
                w.pads_seen.remove(pad);
            }
            _ => {}
        }
        return Ok(false);
    }
    send_input_via(sender, ev).await.map_err(|e| e.to_string())?;
    note_sent(w, ev);
    Ok(true)
}

/// Bookkeeping for an event that went to the host.
fn note_sent(w: &mut SlotWatch, ev: &InputEvent) {
    w.held.observe(ev);
    match ev {
        InputEvent::Ds5Input { slot: pad, report } => {
            w.ds5.insert(*pad, *report);
        }
        InputEvent::GamepadDisconnect { slot: pad } => {
            w.ds5.remove(pad);
        }
        _ => {}
    }
}

/// Whether `slot`'s session is watch-only now.
pub(crate) async fn is_on(slot: u8) -> bool {
    WATCH.lock().await.get(&slot).is_some_and(|w| w.on)
}

/// Turn watch-only on / off for `slot`. On the ON edge the held input is released first
/// (through `sender`, when the session is still up); on the OFF edge each pad's latest state
/// seen while watching is sent at once.
pub(crate) async fn set(slot: u8, sender: Option<&SessionSender>, on: bool) {
    let mut g = WATCH.lock().await;
    let w = g.entry(slot).or_default();
    if on && !w.on {
        let mut out = w.held.release();
        out.extend(w.ds5.drain().map(|(pad, r)| InputEvent::Ds5Input { slot: pad, report: crate::ds5::released(r) }));
        if let Some(s) = sender {
            for ev in &out {
                let _ = send_input_via(s, ev).await;
            }
        }
        w.pads_seen.clear();
    } else if !on && w.on {
        let seen: Vec<InputEvent> = w.pads_seen.drain().map(|(_, ev)| ev).collect();
        if let Some(s) = sender {
            for ev in &seen {
                if send_input_via(s, ev).await.is_ok() {
                    note_sent(w, ev);
                }
            }
        }
    }
    w.on = on;
}

/// The session on `slot` ended: forget its state.
pub(crate) async fn end(slot: u8) {
    WATCH.lock().await.remove(&slot);
}

/// The overlay's "Only watch" switch: only this session (`slot`), not the setting.
///
/// JS: `invoke('set_watch_only', { slot, on })`
#[tauri::command]
pub async fn set_watch_only<R: Runtime>(app: AppHandle<R>, slot: u8, on: bool) -> Result<(), String> {
    let sender = app.state::<crate::client::InputSenders>().0.lock().unwrap().get(&slot).cloned();
    set(slot, sender.as_ref(), on).await;
    Ok(())
}

/// Whether session `slot` is watch-only (the overlay switch's state).
///
/// JS: `invoke('get_watch_only', { slot })` → bool
#[tauri::command]
pub async fn get_watch_only(slot: u8) -> Result<bool, String> {
    Ok(is_on(slot).await)
}
