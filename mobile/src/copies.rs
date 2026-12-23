//! Copying files and folders, on top of pulsar-core's transfer engine (`pulsar_core::transfer`).
//!
//! One `Transfers` per session, for both roles: viewing a computer (`Role::Client`: send picked
//! files, fetch from its file browser) and being viewed (`Role::Host`: a guest with control may
//! send files here; nothing here can be fetched or browsed). The engine repairs, checks and
//! resumes; this module says where files go, keeps the list the UI shows and the phone awake.
//!
//! - Received: Downloads/Pulsar Received, written there directly where the phone allows it
//!   ([`received_dir`]), so a large copy needs its space once.
//! - Sent: picked documents are read where they are (`docs.rs`).
//! - A folder that exists at the target: whoever starts the copy is asked, so this phone's user for
//!   what it sends and fetches. A guest of this phone is not: it always gets a new copy, as it cannot
//!   see what it would replace.
//! - Resume state: `<app data>/transfers/<role>`. Apart, because the engine goes on with whatever
//!   it finds for a peer: with one folder a computer that connects to the phone would be asked to
//!   go on with what the phone had sent to it as a client, refuse, and end it.
//!
//! Event: `copy-status` ([`Item`]).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Emitter, Manager, Runtime};

use pulsar_core::service::DataMsg;
use pulsar_core::transfer::{self, Config, Existing, Peer, Reason, State, Status, Transfers};
use pulsar_core::Session;
use tauri_plugin_pulsar_video::PulsarVideoExt as _;

use crate::docs;

/// Unfinished copies are kept this long.
const KEPT: Duration = Duration::from_secs(14 * 24 * 3600);
/// Finished ones stay in a session's list, so many.
const FINISHED_KEPT: usize = 20;
/// A running copy asks for a phone that stays awake this often (the plugin's locks last longer).
const AWAKE_EVERY: Duration = Duration::from_secs(60);
/// A running copy may be quiet: files are compared, or the start of a large one is copied on the
/// other device, and that can take minutes. After this long the phone may sleep all the same.
const QUIET_MAX: Duration = Duration::from_secs(60 * 60);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    Client,
    Host,
}

/// A session: the client slot, or the host's session id.
type Key = (Role, u32);

/// A copy as the UI shows it: the engine's `Status` (snake_case) and what the app knows.
#[derive(Clone, Debug, Serialize)]
pub struct Item {
    role: Role,
    session: u32,
    #[serde(flatten)]
    status: Status,
    /// Paused with `relay_limit` by this very session: only a new one can go on with it.
    relay_spent: bool,
    /// Nothing could be read because this phone has no room for it (`docs.rs`, staging).
    phone_full: bool,
    /// Received and complete: for Open / Share, with a path to show.
    uri: String,
    mime: String,
    location: String,
}

impl Item {
    fn new(key: Key, status: Status) -> Self {
        Self {
            role: key.0,
            session: key.1,
            status,
            relay_spent: false,
            phone_full: false,
            uri: String::new(),
            mime: String::new(),
            location: String::new(),
        }
    }

    fn over(&self) -> bool {
        matches!(self.status.state, State::Done | State::Failed(_))
    }
}

struct Live {
    /// A reconnect takes the slot over while the old session still says its last words.
    gen: u64,
    files: Option<Transfers>,
    /// The peer's public key (hex).
    peer: String,
    items: Vec<Item>,
}

/// What a new status means for the app.
struct Update {
    item: Item,
    /// It began to run, or got further since the last one.
    moved: bool,
}

impl Live {
    fn update(&mut self, key: Key, status: Status) -> Update {
        let i = self.items.iter().position(|i| i.status.id == status.id);
        let at = |s: &Status| (s.state == State::Running, s.files, s.bytes, s.current.clone());
        let moved = status.state == State::Running && i.is_none_or(|i| at(&self.items[i].status) != at(&status));
        let limit = status.state == State::Paused(Reason::RelayLimit);
        let item = match i {
            Some(i) => {
                // It was on its way here. One that was stopped by an earlier session comes paused.
                let on = matches!(self.items[i].status.state, State::Waiting | State::Running);
                self.items[i].relay_spent = limit && (on || self.items[i].relay_spent);
                self.items[i].phone_full &= self.items[i].status.state == status.state;
                self.items[i].status = status;
                self.items[i].clone()
            }
            None => {
                self.items.push(Item::new(key, status));
                self.items[self.items.len() - 1].clone()
            }
        };
        while self.items.iter().filter(|i| i.over()).count() > FINISHED_KEPT {
            let oldest = self.items.iter().position(|i| i.over()).unwrap_or(0);
            self.items.remove(oldest);
        }
        Update { item, moved }
    }
}

/// Keeps the phone awake while a copy runs, whether it says something or not.
#[derive(Default)]
struct Awake {
    /// When a copy got further last; `None` = the phone may sleep.
    moved: Option<Instant>,
    /// Changes when it is switched on: the renewal of an earlier time ends.
    turn: u64,
}

impl Awake {
    /// Something moved. Returns the turn to renew if it was off.
    fn moved(&mut self, now: Instant) -> Option<u64> {
        let was = self.moved.replace(now);
        self.turn += was.is_none() as u64;
        was.is_none().then_some(self.turn)
    }

    /// Off. `false`: it was already.
    fn off(&mut self) -> bool {
        self.moved.take().is_some()
    }

    /// Time to renew: is it still the phone's `turn` to stay awake? `None`: that is not for this one
    /// to say.
    fn renew(&mut self, turn: u64, running: bool, now: Instant) -> Option<bool> {
        let moved = self.moved.filter(|_| self.turn == turn)?;
        let on = running && now.duration_since(moved) < QUIET_MAX;
        if !on {
            self.moved = None;
        }
        Some(on)
    }
}

/// The documents each copy sends ([`docs::Key::at`]), by its id.
type Sending = HashMap<String, Vec<String>>;

#[derive(Default)]
pub struct Copies {
    live: Mutex<HashMap<Key, Live>>,
    awake: Mutex<Awake>,
    /// Held while the list of what is being sent ([`sending`]) and the rights to read it change, and
    /// from `send` until the list has the copy: it may be over before that.
    sending: Mutex<()>,
    gens: AtomicU64,
}

impl Copies {
    fn running(&self) -> bool {
        let running = |i: &Item| i.status.state == State::Running;
        self.live.lock().unwrap().values().any(|l| l.items.iter().any(running))
    }
}

fn data_dir<R: Runtime>(app: &AppHandle<R>) -> PathBuf {
    app.path().app_data_dir().unwrap_or_else(|_| std::env::temp_dir())
}

fn state_dir<R: Runtime>(app: &AppHandle<R>, role: Role) -> PathBuf {
    data_dir(app).join("transfers").join(match role {
        Role::Client => "client",
        Role::Host => "host",
    })
}

/// App start: drop what nobody will go on with.
pub(crate) fn tidy<R: Runtime>(app: &AppHandle<R>) {
    let app = app.clone();
    std::thread::spawn(move || {
        for role in [Role::Client, Role::Host] {
            transfer::sweep(&state_dir(&app, role), KEPT);
        }
        let copies = app.state::<Copies>();
        let _g = copies.sending.lock().unwrap();
        let known = transfer::stored(&state_dir(&app, Role::Client));
        let mut list = sending(&app);
        list.retain(|id, _| known.iter().any(|s| s.id == *id));
        keep_sending(&app, &list);
    });
}

// ── What is being sent ───────────────────────────────────────────────────────

fn sending_file<R: Runtime>(app: &AppHandle<R>) -> PathBuf {
    data_dir(app).join("transfers").join("sending.json")
}

fn sending<R: Runtime>(app: &AppHandle<R>) -> Sending {
    std::fs::read(sending_file(app)).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
}

/// Store the list. The rights to read any other document are given back.
fn keep_sending<R: Runtime>(app: &AppHandle<R>, list: &Sending) {
    // (Flushed: an empty list after a power loss would give all rights back at the next start.)
    if let Ok(json) = serde_json::to_string(list) {
        crate::trust::atomic_write_json(&sending_file(app), &json);
    }
    let at: Vec<_> = list.values().flatten().cloned().collect();
    docs::reach(app, &at, true);
}

/// These copies are over.
fn sent<R: Runtime>(app: &AppHandle<R>, ids: &[String]) {
    let copies = app.state::<Copies>();
    let _g = copies.sending.lock().unwrap();
    let mut list = sending(app);
    let before = list.len();
    list.retain(|id, _| !ids.contains(id));
    if list.len() != before {
        keep_sending(app, &list);
    }
}

// ── Where received files go ──────────────────────────────────────────────────

/// Everything the engine does to a folder, tried out: Android's scoped storage may allow one
/// thing and not the next.
fn usable(dir: &Path) -> bool {
    let part = dir.join(format!(".pulsar-{:x}.part", std::process::id()));
    let named = dir.join(format!("pulsar-{:x}.test", std::process::id()));
    let works = || -> std::io::Result<()> {
        std::fs::create_dir_all(dir)?;
        std::fs::write(&part, b"x")?;
        std::fs::rename(&part, &named)
    };
    let ok = works();
    let _ = std::fs::remove_file(&part);
    let _ = std::fs::remove_file(&named);
    if let Err(e) = &ok {
        log::warn!("copies: cannot save to {}: {e}", dir.display());
    }
    ok.is_ok()
}

/// Android: the public Downloads/Pulsar Received, else the app's external files folder. iOS: the
/// app's folder in the Files app. Blocking.
fn received_dir<R: Runtime>(app: &AppHandle<R>) -> PathBuf {
    const NAME: &str = "Pulsar Received";
    #[cfg(target_os = "ios")]
    let dirs: Vec<PathBuf> = app.path().document_dir().map(|d| d.join(NAME)).into_iter().collect();
    #[cfg(not(target_os = "ios"))]
    let dirs: Vec<PathBuf> =
        app.pulsar_video().received_dirs().unwrap_or_default().dirs.into_iter().map(PathBuf::from).collect();
    dirs.into_iter().find(|d| usable(d)).unwrap_or_else(|| data_dir(app).join(NAME))
}

// ── Sessions ─────────────────────────────────────────────────────────────────

/// Viewing a computer: call it once the session runs, and [`down`] when it is over.
pub(crate) async fn client_up<R: Runtime>(app: &AppHandle<R>, slot: u8, session: &Session) -> Transfers {
    let mut config = Config::new(state_dir(app, Role::Client));
    config.existing = Existing::Ask;
    let app2 = app.clone();
    config.restore = Arc::new(move |key| docs::restore(&app2, key));
    up(app, (Role::Client, slot as u32), session, config).await
}

/// Being viewed: the guest's files are taken while it has control (`view_only` off), which is also
/// what a removed pairing takes away first.
pub(crate) async fn host_up<R: Runtime>(
    app: &AppHandle<R>,
    sid: u32,
    session: &Session,
    view_only: Arc<AtomicBool>,
) -> Transfers {
    let mut config = Config::new(state_dir(app, Role::Host));
    config.allowed = Arc::new(move || !view_only.load(Ordering::Relaxed));
    let app2 = app.clone();
    // Always the one folder, whatever the guest would like: it cannot browse this phone. What goes on
    // stays where it began. (`overwrite` is not set: a guest never changes what is there.)
    config.accept = Arc::new(move |o| match &o.target {
        Some(t) if o.going_on => Ok(t.clone()),
        _ => Ok(received_dir(&app2).into()),
    });
    up(app, (Role::Host, sid), session, config).await
}

async fn up<R: Runtime>(app: &AppHandle<R>, key: Key, session: &Session, mut config: Config) -> Transfers {
    let copies = app.state::<Copies>();
    let gen = copies.gens.fetch_add(1, Ordering::Relaxed);
    let peer = session.peer_pubkey().await.map(|k| crate::trust::key_hex(&k)).unwrap_or_default();
    // Before the engine starts: it tells at once what it goes on with.
    let live = Live { gen, files: None, peer, items: Vec::new() };
    copies.live.lock().unwrap().insert(key, live);
    let app2 = app.clone();
    config.on_status = Arc::new(move |s| on_status(&app2, key, gen, s));
    let files = Transfers::start(session, config).await;
    if let Some(l) = copies.live.lock().unwrap().get_mut(&key).filter(|l| l.gen == gen) {
        l.files = Some(files.clone());
    }
    files
}

/// The session is over. What ran is paused, and goes on by itself with the next one.
pub(crate) fn down<R: Runtime>(app: &AppHandle<R>, role: Role, session: u32) {
    app.state::<Copies>().live.lock().unwrap().remove(&(role, session));
}

/// The pairing with `key` was removed: its copies stop, and nothing of them goes on.
pub(crate) fn forget<R: Runtime>(app: &AppHandle<R>, role: Role, key: &[u8; 32]) {
    let peer = crate::trust::key_hex(key);
    for ((r, _), l) in app.state::<Copies>().live.lock().unwrap().iter() {
        if let Some(files) = l.files.as_ref().filter(|_| *r == role && l.peer == peer) {
            l.items.iter().filter(|i| !i.over()).for_each(|i| files.cancel(&i.status.id));
        }
    }
    let dir = state_dir(app, role);
    let left = transfer::stored(&dir);
    transfer::forget_peer(&dir, key);
    if role == Role::Client {
        let ids: Vec<_> = left.into_iter().filter(|s| s.peer == peer).map(|s| s.id).collect();
        let app = app.clone();
        std::thread::spawn(move || sent(&app, &ids));
    }
}

/// Runs on the engine's threads, also on the one that sends: never blocks.
fn on_status<R: Runtime>(app: &AppHandle<R>, key: Key, gen: u64, status: Status) {
    // A file of an older computer that has no control: nothing came in, so the list stays as it is.
    let refused = key.0 == Role::Host && !status.outgoing && status.state == State::Failed(Reason::NoControl);
    let copies = app.state::<Copies>();
    let update = {
        let mut live = copies.live.lock().unwrap();
        match live.get_mut(&key) {
            Some(l) if l.gen != gen => return,
            Some(l) if refused && l.items.iter().all(|i| i.status.id != status.id) => return,
            Some(l) => l.update(key, status),
            // The session just ended: its last words.
            None => Update { item: Item::new(key, status), moved: false },
        }
    };
    let Update { item, moved } = update;
    keep_awake(app, moved);
    if item.status.outgoing && unread(&item.status.state).is_some() {
        let app = app.clone();
        std::thread::spawn(move || not_read(&app, key, item));
        return;
    }
    let _ = app.emit("copy-status", &item);
    if !item.over() {
        return;
    }
    let app = app.clone();
    std::thread::spawn(move || {
        if item.status.outgoing {
            sent(&app, &[item.status.id]);
        } else if item.status.state == State::Done {
            finish_received(&app, key, item);
        }
    });
}

/// Did it stop because nothing could be read? Then the state to show when the reason is that the
/// app may not read it any more.
fn unread(state: &State) -> Option<State> {
    match state {
        State::Paused(Reason::Unreadable | Reason::NotFound) => Some(State::Paused(Reason::SourceLost)),
        State::Failed(Reason::Unreadable | Reason::NotFound) => Some(State::Failed(Reason::SourceLost)),
        _ => None,
    }
}

/// The picked files could not be read: find out whether there was no room for it or the right to is
/// gone, then tell the UI.
fn not_read<R: Runtime>(app: &AppHandle<R>, key: Key, mut item: Item) {
    let copies = app.state::<Copies>();
    let at = {
        let _g = copies.sending.lock().unwrap();
        sending(app).remove(&item.status.id).unwrap_or_default()
    };
    let was = item.status.state.clone();
    item.phone_full |= docs::was_full(&at);
    let lost = !item.phone_full && docs::reach(app, &at, false).len() < at.len();
    if let Some(state) = unread(&was).filter(|_| lost) {
        item.status.state = state;
    }
    if let Some(l) = copies.live.lock().unwrap().get_mut(&key) {
        match l.items.iter_mut().find(|i| i.status.id == item.status.id) {
            Some(i) if i.status.state == was => *i = item.clone(),
            // It went on meanwhile, and said so.
            Some(_) => return,
            None => {}
        }
    }
    let _ = app.emit("copy-status", &item);
    if item.over() {
        sent(app, &[item.status.id]);
    }
}

/// What a received copy is called here: a single file or folder may have got another name, as nothing
/// is overwritten.
fn received_name(s: &Status) -> String {
    match &s.saved[..] {
        [one] => one.file_name().map_or_else(|| s.name.clone(), |n| n.to_string_lossy().into_owned()),
        _ => s.name.clone(),
    }
}

/// A received copy is complete: post the notification, and tell the UI how to open it.
fn finish_received<R: Runtime>(app: &AppHandle<R>, key: Key, mut item: Item) {
    if item.status.saved.is_empty() {
        return;
    }
    let p = match app.pulsar_video().finish_received(&item.status.saved, &received_name(&item.status)) {
        Ok(p) if p.ok => p,
        Ok(p) => return log::warn!("copies: received, but not announced: {}", p.error),
        Err(e) => return log::warn!("copies: received, but not announced: {e}"),
    };
    (item.uri, item.mime, item.location) = (p.uri, p.mime, p.location);
    if let Some(l) = app.state::<Copies>().live.lock().unwrap().get_mut(&key) {
        if let Some(i) = l.items.iter_mut().find(|i| i.status.id == item.status.id) {
            *i = item.clone();
        }
    }
    let _ = app.emit("copy-status", &item);
}

/// CPU and Wi-Fi stay on while a copy runs, also with the screen off. The plugin lets go by itself
/// when nobody asks again.
fn keep_awake<R: Runtime>(app: &AppHandle<R>, moved: bool) {
    let copies = app.state::<Copies>();
    if moved {
        let Some(turn) = copies.awake.lock().unwrap().moved(Instant::now()) else {
            return;
        };
        stay_awake(app, true);
        let app = app.clone();
        // By the clock: a sender hears nothing while the other device is busy with a large file.
        tauri::async_runtime::spawn(async move {
            loop {
                tokio::time::sleep(AWAKE_EVERY).await;
                let copies = app.state::<Copies>();
                let running = copies.running();
                let Some(on) = copies.awake.lock().unwrap().renew(turn, running, Instant::now()) else {
                    return;
                };
                stay_awake(&app, on);
                if !on {
                    return;
                }
            }
        });
    } else if !copies.running() && copies.awake.lock().unwrap().off() {
        stay_awake(app, false);
    }
}

fn stay_awake<R: Runtime>(app: &AppHandle<R>, on: bool) {
    let app = app.clone();
    std::thread::spawn(move || {
        if let Err(e) = app.pulsar_video().copy_awake(on) {
            log::warn!("copies: keep awake ({on}): {e}");
        }
    });
}

// ── Sending picked files ─────────────────────────────────────────────────────

fn transfers<R: Runtime>(app: &AppHandle<R>, key: Key) -> Result<(Transfers, String), String> {
    let copies = app.state::<Copies>();
    let live = copies.live.lock().unwrap();
    let l = live.get(&key).ok_or("no active session")?;
    Ok((l.files.clone().ok_or("no active session")?, l.peer.clone()))
}

/// Let the user pick files, or a folder, and send them to the computer on session `slot`.
/// Resolves when the picker is closed (`false` = nothing picked); the copy reports by events.
///
/// JS: `invoke('copy_pick', { slot, folder })`; rejects with `peer_too_old`, `no_app` (no picker
/// on this device) or a text.
#[tauri::command]
pub async fn copy_pick<R: Runtime>(app: AppHandle<R>, slot: u8, folder: bool) -> Result<bool, String> {
    let key = (Role::Client, slot as u32);
    let (files, peer) = transfers(&app, key)?;
    if folder && files.peer() == Peer::Old {
        return Err("peer_too_old".into());
    }
    let picked = tauri::async_runtime::spawn_blocking(move || {
        let picked = docs::pick(&app, folder)?;
        if picked.is_empty() {
            return Ok(false);
        }
        send(&app, key, &peer, picked).map(|_| true)
    });
    picked.await.map_err(|e| e.to_string())?
}

/// The session `key`, if it is still one with the computer `peer`: it may have been replaced while
/// the user or the system was busy, by one with the same computer or another.
fn still<R: Runtime>(app: &AppHandle<R>, key: Key, peer: &str) -> Result<Transfers, String> {
    match transfers(app, key)? {
        (files, p) if p == peer => Ok(files),
        _ => Err("no active session".into()),
    }
}

/// Send what was picked to the computer `peer`. Blocking.
fn send<R: Runtime>(app: &AppHandle<R>, key: Key, peer: &str, picked: Vec<docs::Key>) -> Result<String, String> {
    let files = still(app, key, peer)?;
    let sources: Vec<_> = picked.iter().filter_map(|k| docs::source(app, k)).collect();
    if sources.is_empty() {
        return Err("unreadable".into());
    }
    let copies = app.state::<Copies>();
    let _g = copies.sending.lock().unwrap();
    let id = files.send(sources, "");
    let mut list = sending(app);
    list.insert(id.clone(), picked.into_iter().map(|k| k.at).collect());
    keep_sending(app, &list);
    Ok(id)
}

// ── Commands ─────────────────────────────────────────────────────────────────

/// Copy a file or folder of the computer on session `slot` to this phone. `path` as its file
/// browser names it. Returns the copy's id.
///
/// JS: `invoke('copy_fetch', { slot, path, folder })`
#[tauri::command]
pub async fn copy_fetch<R: Runtime>(app: AppHandle<R>, slot: u8, path: String, folder: bool) -> Result<String, String> {
    let key = (Role::Client, slot as u32);
    let (_, peer) = transfers(&app, key)?;
    let app2 = app.clone();
    let into = tauri::async_runtime::spawn_blocking(move || received_dir(&app2)).await.map_err(|e| e.to_string())?;
    // (The path is one of that computer.)
    Ok(still(&app, key, &peer)?.fetch(&path, folder, into))
}

#[derive(Clone, Copy, Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Action {
    Pause,
    Resume,
    Cancel,
    /// The answers when a folder exists at the target: bring it up to date, or make another one.
    Update,
    NewCopy,
    /// Take a finished one off the list.
    Dismiss,
}

/// JS: `invoke('copy_control', { role, session, id, action })`
#[tauri::command]
pub fn copy_control<R: Runtime>(
    app: AppHandle<R>,
    role: Role,
    session: u32,
    id: String,
    action: Action,
) -> Result<(), String> {
    if let Action::Dismiss = action {
        if let Some(l) = app.state::<Copies>().live.lock().unwrap().get_mut(&(role, session)) {
            l.items.retain(|i| i.status.id != id || !i.over());
        }
        return Ok(());
    }
    // (Not under the lock of the list: the engine reports to it.)
    let (files, _) = transfers(&app, (role, session))?;
    match action {
        Action::Pause => files.pause(&id),
        Action::Resume => files.resume(&id),
        Action::Cancel => files.cancel(&id),
        // `false`: it is not asked any more, and the list will say what became of it.
        Action::Update => drop(files.answer(&id, Existing::Update)),
        Action::NewCopy => drop(files.answer(&id, Existing::NewCopy)),
        Action::Dismiss => {}
    }
    Ok(())
}

#[derive(Serialize)]
pub struct CopyList {
    /// A folder can be picked on this device.
    folders: bool,
    /// The other device takes single files only.
    old_peer: bool,
    items: Vec<Item>,
}

/// The copies of a session, unfinished ones of earlier sessions included (the engine tells them when
/// the session starts).
///
/// JS: `invoke('copy_list', { role, session })`
#[tauri::command]
pub fn copy_list<R: Runtime>(app: AppHandle<R>, role: Role, session: u32) -> CopyList {
    let key = (role, session);
    let copies = app.state::<Copies>();
    let live = copies.live.lock().unwrap();
    let Some(l) = live.get(&key) else {
        return CopyList { folders: docs::FOLDERS, old_peer: false, items: Vec::new() };
    };
    CopyList {
        folders: docs::FOLDERS,
        old_peer: l.files.as_ref().is_some_and(|f| f.peer() == Peer::Old),
        items: l.items.clone(),
    }
}

/// Old computers send files as `File*` messages; everything else is not for the engine.
pub(crate) fn is_file_msg(m: &DataMsg) -> bool {
    matches!(m, DataMsg::FileBegin { .. } | DataMsg::FileChunk { .. } | DataMsg::FileEnd { .. })
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: Key = (Role::Client, 0);

    fn live() -> Live {
        Live { gen: 0, files: None, peer: "aa".into(), items: Vec::new() }
    }

    fn status(id: &str, state: State, bytes: u64) -> Status {
        Status { id: id.into(), peer: "aa".into(), name: "x".into(), state, bytes, ..Status::default() }
    }

    #[test]
    fn a_copy_that_gets_further_keeps_the_phone_awake() {
        let mut l = live();
        assert!(!l.update(KEY, status("a", State::Waiting, 0)).moved);
        assert!(l.update(KEY, status("a", State::Running, 10)).moved);
        assert!(!l.update(KEY, status("a", State::Running, 10)).moved);
        assert!(l.update(KEY, status("a", State::Running, 11)).moved);
        // Files that are compared one after the other: no byte is counted yet.
        let looking = |at: &str| Status { current: at.into(), ..status("a", State::Running, 11) };
        assert!(l.update(KEY, looking("save1")).moved);
        assert!(l.update(KEY, looking("save2")).moved);
        assert!(!l.update(KEY, looking("save2")).moved);
        assert!(!l.update(KEY, status("a", State::Paused(Reason::NoSpace), 12)).moved);
        assert_eq!(l.items.len(), 1);
        // It began to run, with nothing copied yet.
        l.update(KEY, status("b", State::Waiting, 0));
        assert!(l.update(KEY, status("b", State::Running, 0)).moved);
    }

    #[test]
    fn the_phone_stays_awake_while_a_copy_is_quiet() {
        let (mut a, t0) = (Awake::default(), Instant::now());
        let after = |min: u64| t0 + Duration::from_secs(min * 60);
        let first = a.moved(t0).expect("it was off");
        assert_eq!(a.moved(t0), None, "renewed by one only");
        // Nothing is said for 40 minutes, but it runs.
        assert_eq!(a.renew(first, true, after(40)), Some(true));
        // Nor for ever, and not when it stands still.
        assert_eq!(a.renew(first, true, after(61)), Some(false));
        assert!(!a.off());
        let second = a.moved(after(62)).expect("it was off");
        assert_eq!(a.renew(first, true, after(63)), None, "of an earlier time");
        assert_eq!(a.renew(second, false, after(63)), Some(false));
        assert_eq!(a.renew(second, true, after(64)), None);
    }

    #[test]
    fn what_the_app_knows_survives_a_status() {
        let mut l = live();
        l.update(KEY, status("a", State::Running, 1));
        l.items[0].location = "Download/x".into();
        assert_eq!(l.update(KEY, status("a", State::Done, 2)).item.location, "Download/x");
    }

    #[test]
    fn the_list_stays_short_and_keeps_what_runs() {
        let mut l = live();
        l.update(KEY, status("runs", State::Running, 1));
        for n in 0..100 {
            l.update(KEY, status(&n.to_string(), State::Done, 1));
        }
        assert_eq!(l.items.len(), FINISHED_KEPT + 1);
        assert_eq!(l.items[0].status.id, "runs");
        assert_eq!(l.items[1].status.id, "80");
    }

    #[test]
    fn the_relay_limit_of_this_session_is_told_from_that_of_an_earlier_one() {
        let limit = || State::Paused(Reason::RelayLimit);
        let mut l = live();
        assert!(!l.update(KEY, status("old", limit(), 1)).item.relay_spent);
        l.update(KEY, status("new", State::Running, 1));
        assert!(l.update(KEY, status("new", limit(), 1)).item.relay_spent);
        assert!(l.update(KEY, status("new", limit(), 1)).item.relay_spent);
        // "Continue" where it cannot: it waits for a moment.
        l.update(KEY, status("old", State::Waiting, 1));
        assert!(l.update(KEY, status("old", limit(), 1)).item.relay_spent);
        assert!(!l.update(KEY, status("old", State::Running, 1)).item.relay_spent);
    }

    #[test]
    fn the_ui_gets_flat_items() {
        let v = serde_json::to_value(Item::new(KEY, status("a", State::Failed(Reason::NoSpace), 1))).unwrap();
        assert_eq!(v["role"], "client");
        assert_eq!((&v["state"], &v["reason"]), (&"failed".into(), &"no_space".into()));
        assert_eq!((&v["relay_spent"], &v["bytes"]), (&false.into(), &1.into()));
        assert!(v["question"].is_null());
        assert_eq!(serde_json::from_str::<Role>(r#""host""#).unwrap(), Role::Host);
        assert!(matches!(serde_json::from_str::<Action>(r#""new_copy""#).unwrap(), Action::NewCopy));
    }

    #[test]
    fn a_received_file_is_announced_by_the_name_it_got() {
        let saved = |all: &[&str]| Status {
            name: "photo.jpg".into(),
            saved: all.iter().map(PathBuf::from).collect(),
            ..Status::default()
        };
        assert_eq!(received_name(&saved(&["/dl/photo (1).jpg"])), "photo (1).jpg");
        assert_eq!(received_name(&saved(&["/dl/a", "/dl/b"])), "photo.jpg");
    }

    #[test]
    fn a_folder_that_takes_files_is_usable_and_left_clean() {
        let dir = std::env::temp_dir().join(format!("pulsar-usable-{}", std::process::id()));
        assert!(usable(&dir));
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0);
        std::fs::remove_dir_all(&dir).unwrap();
        std::fs::write(&dir, "a file, not a folder").unwrap();
        assert!(!usable(&dir));
        std::fs::remove_file(&dir).unwrap();
    }
}

/// Both ends of a session in one headless app: this phone as the viewer, and as the viewed.
#[cfg(test)]
mod session_tests {
    use super::*;
    use pulsar_core::service::{accept, authenticate, recv_auth, serve_with, DataHandlers};
    use pulsar_core::{NetworkMode, Node};
    use tauri::test::{mock_builder, mock_context, noop_assets, MockRuntime};

    const CLIENT: Key = (Role::Client, 0);
    const HOST: Key = (Role::Host, 1);

    struct Phone(tauri::App<MockRuntime>);

    impl Phone {
        fn new(name: &str) -> Self {
            let mut context = mock_context(noop_assets());
            context.config_mut().identifier = format!("pulsar-test-{name}-{}", std::process::id());
            let app = mock_builder()
                .plugin(tauri_plugin_pulsar_video::init())
                .manage(Copies::default())
                .build(context)
                .unwrap();
            let _ = std::fs::remove_dir_all(data_dir(app.handle()));
            Self(app)
        }

        /// Every state and folder of the app is under its data folder.
        fn dir(&self) -> PathBuf {
            data_dir(self.0.handle())
        }

        fn received(&self, name: &str) -> PathBuf {
            self.dir().join("Pulsar Received").join(name)
        }

        fn item(&self, key: Key) -> Option<Item> {
            self.0.state::<Copies>().live.lock().unwrap().get(&key)?.items.last().cloned()
        }

        async fn nothing_is_sent(&self) {
            for _ in 0..200 {
                if sending(self.0.handle()).is_empty() {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            panic!("still listed: {:?}", sending(self.0.handle()));
        }

        /// Wait for a state of the latest copy, as long as that copy moves: a busy CI machine
        /// takes minutes for what is done in seconds elsewhere.
        async fn until(&self, key: Key, what: impl Fn(&Item) -> bool) -> Item {
            let (mut still, mut last) = (0, None);
            while still < 1500 {
                let item = self.item(key);
                let now = item.as_ref().map(|i| (i.status.id.clone(), i.status.bytes));
                if let Some(i) = item.filter(&what) {
                    return i;
                }
                still = if now == last { still + 1 } else { 0 };
                last = now;
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            panic!("not reached: {:?}", self.item(key));
        }

        fn send(&self, path: &Path) -> String {
            let peer = self.0.state::<Copies>().live.lock().unwrap()[&CLIENT].peer.clone();
            send(self.0.handle(), CLIENT, &peer, vec![docs::key(path)]).unwrap()
        }

        fn act(&self, id: &str, action: Action) {
            copy_control(self.0.handle().clone(), Role::Client, 0, id.into(), action).unwrap();
        }
    }

    impl Drop for Phone {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(self.dir());
        }
    }

    /// The two devices; they keep their identities from session to session.
    struct Pair {
        host: Arc<Node>,
        client: Arc<Node>,
    }

    impl Pair {
        async fn new() -> Self {
            let any = "127.0.0.1:0".parse().unwrap();
            let host = Node::bind(any, any, NetworkMode::P2pOnly).await.unwrap();
            let client = Node::bind(any, any, NetworkMode::P2pOnly).await.unwrap();
            Self { host, client }
        }

        /// A session, run as client.rs and host.rs do. Abort the tasks to end it.
        async fn connect(&self, phone: &Phone, view_only: &Arc<AtomicBool>) -> Vec<tokio::task::JoinHandle<()>> {
            self.connect_to(phone, view_only, None).await
        }

        /// `computer`: what is viewed is not this phone too, but a computer with this folder: it shows
        /// it, saves there, and lets it be updated.
        async fn connect_to(
            &self,
            phone: &Phone,
            view_only: &Arc<AtomicBool>,
            computer: Option<PathBuf>,
        ) -> Vec<tokio::task::JoinHandle<()>> {
            let app = phone.0.handle();
            let mut c = self.client.connect_direct(self.host.local_addr().unwrap(), None).await.unwrap();
            let mut h = self.host.next_incoming().await.unwrap();
            let ask = authenticate(&mut c, "");
            let answer = async {
                recv_auth(&mut h).await.unwrap();
                accept(&mut h).await.unwrap();
            };
            let _ = tokio::join!(ask, answer);
            let transfers = match computer {
                None => host_up(app, HOST.1, &h, view_only.clone()).await,
                Some(dir) => {
                    let mut config = Config::new(dir.join("state"));
                    let (saved, shown) = (dir.join("saved"), dir.clone());
                    config.accept = Arc::new(move |o| Ok(o.target_or(&saved)));
                    config.resolve = Arc::new(move |p| Some(transfer::Source::path(shown.join(p))));
                    config.overwrite = Some(Arc::new(|_| true));
                    Transfers::start(&h, config).await
                }
            };
            let data = DataHandlers { transfers: Some(transfers), ..Default::default() };
            let files = client_up(app, 0, &c).await;
            vec![
                tokio::spawn(serve_with(h, Vec::new, |_| {}, |_, _| {}, |_| {}, data)),
                tokio::spawn(async move {
                    let mut ping = tokio::time::interval(Duration::from_millis(500));
                    loop {
                        tokio::select! {
                            _ = ping.tick() => { let _ = pulsar_core::service::send_keepalive(&mut c).await; }
                            m = c.recv() => match m {
                                Some(m) => { files.on_payload(&m); }
                                None => return,
                            }
                        }
                    }
                }),
            ]
        }
    }

    fn game(at: &Path, big: usize) -> PathBuf {
        let game = at.join("Game");
        std::fs::create_dir_all(game.join("data/empty")).unwrap();
        std::fs::write(game.join("readme.txt"), "hello").unwrap();
        std::fs::write(game.join("data/big.pak"), (0..big).map(|i| (i / 7) as u8).collect::<Vec<_>>()).unwrap();
        game
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_picked_folder_arrives_and_leaves_nothing_behind() {
        let (phone, pair) = (Phone::new("folder"), Pair::new().await);
        let tasks = pair.connect(&phone, &Arc::default()).await;
        let from = game(&phone.dir().join("src"), 9 << 20);
        phone.send(&from);
        phone.until(CLIENT, |i| i.status.state == State::Done).await;
        phone.until(HOST, |i| i.status.state == State::Done).await;
        let big = std::fs::read(phone.received("Game/data/big.pak")).unwrap();
        assert!(big == std::fs::read(from.join("data/big.pak")).unwrap());
        assert_eq!(std::fs::read(phone.received("Game/readme.txt")).unwrap(), b"hello");
        assert!(phone.received("Game/data/empty").is_dir());
        // Nothing is copied on the way, and the list of what is sent is empty again.
        phone.nothing_is_sent().await;
        assert!(!phone.0.path().app_cache_dir().unwrap().join("to-send").exists());
        assert!(from.join("readme.txt").exists());
        tasks.iter().for_each(|t| t.abort());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn without_control_nothing_is_saved_until_it_is_back() {
        let (phone, pair) = (Phone::new("control"), Pair::new().await);
        let view_only = Arc::new(AtomicBool::new(true));
        let tasks = pair.connect(&phone, &view_only).await;
        let from = game(&phone.dir().join("src"), 1000);
        phone.send(&from);
        let held = phone.until(CLIENT, |i| i.status.state == State::Paused(Reason::NoControl)).await;
        assert!(!phone.received("Game").exists());
        view_only.store(false, Ordering::Relaxed);
        let app = phone.0.handle().clone();
        copy_control(app, Role::Client, 0, held.status.id, Action::Resume).unwrap();
        phone.until(CLIENT, |i| i.status.state == State::Done).await;
        assert!(phone.received("Game/readme.txt").exists());
        tasks.iter().for_each(|t| t.abort());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_new_session_goes_on_where_the_last_one_stopped() {
        let (phone, pair) = (Phone::new("again"), Pair::new().await);
        let view_only = Arc::new(AtomicBool::new(false));
        let tasks = pair.connect(&phone, &view_only).await;
        let from = game(&phone.dir().join("src"), 100 << 20);
        phone.send(&from);
        let first = phone.until(CLIENT, |i| i.status.bytes > 20 << 20).await;
        tasks.iter().for_each(|t| t.abort());
        down(phone.0.handle(), Role::Client, 0);
        down(phone.0.handle(), Role::Host, HOST.1);
        assert!(!phone.received("Game/data/big.pak").exists(), "too fast to interrupt");

        let tasks = pair.connect(&phone, &view_only).await;
        let again = phone.until(CLIENT, |i| i.status.state == State::Running && i.status.bytes > 0).await;
        assert_eq!(again.status.id, first.status.id);
        assert!(again.status.bytes >= 4 << 20, "started over: {}", again.status.bytes);
        phone.until(CLIENT, |i| i.status.state == State::Done).await;
        assert_eq!(std::fs::metadata(phone.received("Game/data/big.pak")).unwrap().len(), 100 << 20);
        assert!(!phone.received("Game (1)").exists());
        tasks.iter().for_each(|t| t.abort());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_removed_pairing_takes_its_copies_along() {
        let (phone, pair) = (Phone::new("unpair"), Pair::new().await);
        let view_only = Arc::new(AtomicBool::new(false));
        let tasks = pair.connect(&phone, &view_only).await;
        let from = game(&phone.dir().join("src"), 100 << 20);
        phone.send(&from);
        phone.until(HOST, |i| i.status.bytes > 5 << 20).await;
        let app = phone.0.handle();
        let guest = crate::trust::parse_key(&phone.item(HOST).unwrap().status.peer).unwrap();
        // host.rs `end_sessions` takes control first.
        view_only.store(true, Ordering::Relaxed);
        forget(app, Role::Host, &guest);
        phone.until(HOST, |i| i.status.state != State::Running).await;
        tasks.iter().for_each(|t| t.abort());
        assert!(transfer::stored(&state_dir(app, Role::Host)).is_empty());
        assert!(!phone.received("Game/data/big.pak").exists());
        let parts = std::fs::read_dir(phone.dir().join("Pulsar Received")).unwrap();
        let left: Vec<_> = parts.flatten().map(|e| e.file_name()).filter(|n| n.to_string_lossy().starts_with('.')).collect();
        assert!(left.is_empty(), "{left:?}");
    }
    fn asks(i: &Item) -> bool {
        i.status.question.as_ref().is_some_and(|q| q.answer_here && q.folders == ["Game"])
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_folder_that_exists_over_there_is_asked_about() {
        let (phone, pair) = (Phone::new("ask"), Pair::new().await);
        let computer = phone.dir().join("computer");
        let tasks = pair.connect_to(&phone, &Arc::default(), Some(computer.clone())).await;
        let there = game(&computer.join("saved"), 1000);
        std::fs::write(there.join("readme.txt"), "a newer save over there").unwrap();
        std::fs::write(there.join("only there"), "x").unwrap();
        let from = game(&phone.dir().join("src"), 1000);

        // Nothing happens until there is an answer, and "cancel" is one.
        let id = phone.send(&from);
        phone.until(CLIENT, asks).await;
        phone.act(&id, Action::Cancel);
        phone.until(CLIENT, |i| i.status.state == State::Failed(Reason::Cancelled)).await;
        assert_eq!(std::fs::read(there.join("readme.txt")).unwrap(), b"a newer save over there");

        let id = phone.send(&from);
        phone.until(CLIENT, |i| i.status.id == id && asks(i)).await;
        phone.act(&id, Action::NewCopy);
        phone.until(CLIENT, |i| i.status.id == id && i.status.state == State::Done).await;
        assert_eq!(std::fs::read(there.join("readme.txt")).unwrap(), b"a newer save over there");
        assert_eq!(std::fs::read(computer.join("saved/Game (1)/readme.txt")).unwrap(), b"hello");

        let id = phone.send(&from);
        phone.until(CLIENT, |i| i.status.id == id && asks(i)).await;
        phone.act(&id, Action::Update);
        phone.until(CLIENT, |i| i.status.id == id && i.status.state == State::Done).await;
        assert_eq!(std::fs::read(there.join("readme.txt")).unwrap(), b"hello");
        assert!(there.join("only there").exists());
        phone.nothing_is_sent().await;
        tasks.iter().for_each(|t| t.abort());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn sent_again_right_after_a_cancel_is_another_copy() {
        let (phone, pair) = (Phone::new("anew"), Pair::new().await);
        let computer = phone.dir().join("computer");
        let tasks = pair.connect_to(&phone, &Arc::default(), Some(computer.clone())).await;
        let from = game(&phone.dir().join("src"), 100 << 20);
        let first = phone.send(&from);
        phone.until(CLIENT, |i| i.status.bytes > 5 << 20).await;
        phone.act(&first, Action::Cancel);
        let second = phone.send(&from);
        assert_ne!(first, second);
        // What the first one completed is there, so this is asked about.
        phone.until(CLIENT, |i| i.status.id == second && asks(i)).await;
        phone.act(&second, Action::Update);
        // Each has its own line, and what the first one says last changes nothing for the second.
        phone.until(CLIENT, |i| i.status.id == second && i.status.state == State::Done).await;
        let states: Vec<_> = copy_list(phone.0.handle().clone(), Role::Client, 0)
            .items
            .into_iter()
            .map(|i| (i.status.id, i.status.state))
            .collect();
        assert_eq!(states, [(first, State::Failed(Reason::Cancelled)), (second, State::Done)]);
        let big = std::fs::read(computer.join("saved/Game/data/big.pak")).unwrap();
        assert!(big == std::fs::read(from.join("data/big.pak")).unwrap());
        phone.nothing_is_sent().await;
        tasks.iter().for_each(|t| t.abort());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_folder_that_exists_here_is_asked_about_when_it_is_fetched() {
        let (phone, pair) = (Phone::new("fetch"), Pair::new().await);
        let computer = phone.dir().join("computer");
        let tasks = pair.connect_to(&phone, &Arc::default(), Some(computer.clone())).await;
        game(&computer, 1000);
        let here = game(&phone.dir().join("Pulsar Received"), 1000);
        std::fs::write(here.join("readme.txt"), "older").unwrap();
        // Same size: without this both may have the very same time, and so count as the same file.
        let hour_ago = std::time::SystemTime::now() - Duration::from_secs(3600);
        let file = std::fs::File::options().write(true).open(here.join("readme.txt")).unwrap();
        file.set_modified(hour_ago).unwrap();
        let app = phone.0.handle().clone();
        let id = copy_fetch(app, 0, "Game".into(), true).await.unwrap();
        phone.until(CLIENT, asks).await;
        assert_eq!(std::fs::read(here.join("readme.txt")).unwrap(), b"older");
        phone.act(&id, Action::Update);
        phone.until(CLIENT, |i| i.status.state == State::Done).await;
        assert_eq!(std::fs::read(here.join("readme.txt")).unwrap(), b"hello");
        assert!(!phone.received("Game (1)").exists());
        tasks.iter().for_each(|t| t.abort());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn nothing_goes_to_another_computer_that_took_the_slot() {
        let (phone, pair, other) = (Phone::new("slot"), Pair::new().await, Pair::new().await);
        let app = phone.0.handle();
        let mut tasks = pair.connect(&phone, &Arc::default()).await;
        let (_, first) = transfers(app, CLIENT).unwrap();
        assert!(still(app, CLIENT, &first).is_ok());
        tasks.extend(other.connect(&phone, &Arc::default()).await);
        assert!(still(app, CLIENT, &first).is_err());
        let file = phone.dir().join("letter.txt");
        std::fs::create_dir_all(phone.dir()).unwrap();
        std::fs::write(&file, "x").unwrap();
        assert!(send(app, CLIENT, &first, vec![docs::key(&file)]).is_err());
        assert!(sending(app).is_empty());
        tasks.iter().for_each(|t| t.abort());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_guest_gets_a_new_copy_and_changes_nothing_on_the_phone() {
        let (phone, pair) = (Phone::new("guest"), Pair::new().await);
        let tasks = pair.connect(&phone, &Arc::default()).await;
        let from = game(&phone.dir().join("src"), 1000);
        game(&phone.dir().join("Pulsar Received"), 1000);
        std::fs::write(phone.received("Game/readme.txt"), "mine").unwrap();
        let id = phone.send(&from);
        let done = phone.until(CLIENT, |i| i.status.id == id && i.over()).await;
        assert_eq!(done.status.state, State::Done);
        assert_eq!(std::fs::read(phone.received("Game/readme.txt")).unwrap(), b"mine");
        assert_eq!(std::fs::read(phone.received("Game (1)/readme.txt")).unwrap(), b"hello");
        tasks.iter().for_each(|t| t.abort());
    }

    /// The app's state in a new app: to the engine that is a restart, as it knows what it was given
    /// to send by the state folder.
    fn restarted(old: &Phone, name: &str) -> Phone {
        let new = Phone::new(name);
        let (from, to) = (old.dir().join("transfers"), new.dir().join("transfers"));
        std::fs::create_dir_all(to.join("client")).unwrap();
        let _ = std::fs::copy(from.join("sending.json"), to.join("sending.json"));
        for e in std::fs::read_dir(from.join("client")).unwrap().flatten() {
            std::fs::copy(e.path(), to.join("client").join(e.file_name())).unwrap();
        }
        new
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn after_a_restart_the_picked_files_are_found_again_or_said_to_be_lost() {
        let (phone, pair) = (Phone::new("before"), Pair::new().await);
        let computer = phone.dir().join("computer");
        let tasks = pair.connect_to(&phone, &Arc::default(), Some(computer.clone())).await;
        let from = game(&phone.dir().join("src"), 100 << 20);
        let id = phone.send(&from);
        phone.until(CLIENT, |i| i.status.bytes > 20 << 20).await;
        tasks.iter().for_each(|t| t.abort());
        down(phone.0.handle(), Role::Client, 0);
        assert!(!computer.join("saved/Game/data/big.pak").exists(), "too fast to interrupt");

        // The right to read them is gone.
        let hidden = phone.dir().join("elsewhere");
        std::fs::rename(&from, &hidden).unwrap();
        let second = restarted(&phone, "second");
        let tasks = pair.connect_to(&second, &Arc::default(), Some(computer.clone())).await;
        let lost = second.until(CLIENT, |i| i.status.state == State::Paused(Reason::SourceLost)).await;
        assert_eq!(lost.status.id, id);
        tasks.iter().for_each(|t| t.abort());
        down(second.0.handle(), Role::Client, 0);

        // And back.
        std::fs::rename(&hidden, &from).unwrap();
        let third = restarted(&second, "third");
        let tasks = pair.connect_to(&third, &Arc::default(), Some(computer.clone())).await;
        let on = third.until(CLIENT, |i| i.status.state == State::Running && i.status.bytes > 0).await;
        assert_eq!(on.status.id, id);
        assert!(on.status.bytes >= 4 << 20, "started over: {}", on.status.bytes);
        third.until(CLIENT, |i| i.status.state == State::Done).await;
        let big = std::fs::read(computer.join("saved/Game/data/big.pak")).unwrap();
        assert!(big == std::fs::read(from.join("data/big.pak")).unwrap());
        third.nothing_is_sent().await;
        tasks.iter().for_each(|t| t.abort());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn files_that_go_away_during_a_copy_are_said_to_be_lost() {
        let (phone, pair) = (Phone::new("gone"), Pair::new().await);
        let computer = phone.dir().join("computer");
        let view_only = Arc::new(AtomicBool::new(false));
        let tasks = pair.connect_to(&phone, &view_only, Some(computer)).await;
        let from = game(&phone.dir().join("src"), 100 << 20);
        let id = phone.send(&from);
        phone.until(CLIENT, |i| i.status.bytes > 5 << 20).await;
        phone.act(&id, Action::Pause);
        phone.until(CLIENT, |i| i.status.state == State::Paused(Reason::Paused)).await;
        std::fs::rename(&from, phone.dir().join("elsewhere")).unwrap();
        phone.act(&id, Action::Resume);
        phone.until(CLIENT, |i| i.status.state == State::Paused(Reason::SourceLost)).await;
        tasks.iter().for_each(|t| t.abort());
    }

    fn told(phone: &Phone) -> Arc<Mutex<Vec<serde_json::Value>>> {
        use tauri::Listener as _;
        let told: Arc<Mutex<Vec<serde_json::Value>>> = Arc::default();
        let t = told.clone();
        phone.0.listen_any("copy-status", move |e| t.lock().unwrap().push(serde_json::from_str(e.payload()).unwrap()));
        told
    }

    #[test]
    fn unread_files_are_not_reported_once_the_copy_went_on() {
        let phone = Phone::new("late");
        let app = phone.0.handle();
        let status = |state| Status { id: "a".into(), outgoing: true, state, ..Status::default() };
        let mut live = Live { gen: 0, files: None, peer: "aa".into(), items: Vec::new() };
        live.update(CLIENT, status(State::Running));
        app.state::<Copies>().live.lock().unwrap().insert(CLIENT, live);
        let told = told(&phone);
        not_read(app, CLIENT, Item::new(CLIENT, status(State::Paused(Reason::Unreadable))));
        assert!(told.lock().unwrap().is_empty(), "an old state replaced a newer one");
        assert_eq!(phone.item(CLIENT).unwrap().status.state, State::Running);
    }

    /// A provider that answers with a pipe, and knows neither the size nor the time.
    #[cfg(unix)]
    struct Pipe(Arc<Vec<u8>>);

    #[cfg(unix)]
    impl docs::Provider for Pipe {
        fn describe(&self, uri: &str) -> std::io::Result<tauri_plugin_pulsar_video::Doc> {
            Ok(tauri_plugin_pulsar_video::Doc { uri: uri.into(), size: -1, ..Default::default() })
        }

        fn list(&self, _: &str) -> std::io::Result<Vec<tauri_plugin_pulsar_video::Doc>> {
            Ok(Vec::new())
        }

        fn open(&self, _: &str) -> std::io::Result<std::fs::File> {
            let (from, mut to) = std::io::pipe()?;
            let bytes = self.0.clone();
            std::thread::spawn(move || std::io::Write::write_all(&mut to, &bytes));
            Ok(std::os::fd::OwnedFd::from(from).into())
        }
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread")]
    async fn no_room_for_a_pipe_is_said_so() {
        let (phone, pair) = (Phone::new("noroom"), Pair::new().await);
        let tasks = pair.connect(&phone, &Arc::default()).await;
        let told = told(&phone);
        let mut tree = docs::DocTree::new(Box::new(Pipe(Arc::new(vec![1; 1000]))), "cloud:full".into(), phone.dir());
        tree.free = |_| Some(0);
        let (files, _) = transfers(phone.0.handle(), CLIENT).unwrap();
        {
            // As `send` does.
            let copies = phone.0.state::<Copies>();
            let _g = copies.sending.lock().unwrap();
            let id = files.send(vec![transfer::Source::tree("cloud.bin", Arc::new(tree))], "");
            keep_sending(phone.0.handle(), &Sending::from([(id, vec!["cloud:full".to_string()])]));
        }
        phone.until(CLIENT, |i| i.over() && i.phone_full).await;
        let said = told.lock().unwrap().iter().filter(|i| i["state"] == "failed" && i["role"] == "client").cloned().collect::<Vec<_>>();
        assert!(!said.is_empty() && said.iter().all(|i| i["phone_full"] == true), "{said:?}");
        tasks.iter().for_each(|t| t.abort());
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread")]
    async fn a_file_that_is_only_a_pipe_arrives_whole() {
        let (phone, pair) = (Phone::new("pipe"), Pair::new().await);
        let tasks = pair.connect(&phone, &Arc::default()).await;
        let bytes: Arc<Vec<u8>> = Arc::new((0..11 << 20).map(|i| (i / 7) as u8).collect());
        let temp = phone.dir().join("to-send");
        let tree = docs::DocTree::new(Box::new(Pipe(bytes.clone())), "cloud:1".into(), temp.clone());
        let (files, _) = transfers(phone.0.handle(), CLIENT).unwrap();
        files.send(vec![transfer::Source::tree("cloud.bin", Arc::new(tree))], "");
        phone.until(CLIENT, |i| i.status.state == State::Done).await;
        phone.until(HOST, |i| i.status.state == State::Done).await;
        assert!(std::fs::read(phone.received("cloud.bin")).unwrap() == *bytes);
        assert_eq!(std::fs::read_dir(temp).unwrap().count(), 0);
        tasks.iter().for_each(|t| t.abort());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_question_outlives_a_restart_and_takes_one_answer() {
        let (phone, pair) = (Phone::new("asked"), Pair::new().await);
        let computer = phone.dir().join("computer");
        let tasks = pair.connect_to(&phone, &Arc::default(), Some(computer.clone())).await;
        let there = game(&computer.join("saved"), 1000);
        std::fs::write(there.join("readme.txt"), "a newer save over there").unwrap();
        let from = game(&phone.dir().join("src"), 1000);
        let id = phone.send(&from);
        phone.until(CLIENT, asks).await;
        tasks.iter().for_each(|t| t.abort());
        down(phone.0.handle(), Role::Client, 0);
        // Too late: the session is over.
        assert!(copy_control(phone.0.handle().clone(), Role::Client, 0, id.clone(), Action::Update).is_err());
        // The right to read the files is still needed.
        assert!(sending(phone.0.handle()).contains_key(&id));

        let second = restarted(&phone, "asked-again");
        let tasks = pair.connect_to(&second, &Arc::default(), Some(computer.clone())).await;
        second.until(CLIENT, |i| i.status.id == id && asks(i)).await;
        assert_eq!(std::fs::read(there.join("readme.txt")).unwrap(), b"a newer save over there");
        second.act(&id, Action::NewCopy);
        second.act(&id, Action::Update);
        second.until(CLIENT, |i| i.status.state == State::Done).await;
        assert_eq!(std::fs::read(there.join("readme.txt")).unwrap(), b"a newer save over there");
        assert_eq!(std::fs::read(computer.join("saved/Game (1)/readme.txt")).unwrap(), b"hello");
        second.nothing_is_sent().await;
        tasks.iter().for_each(|t| t.abort());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_fetch_goes_on_in_the_folder_it_began_in() {
        let (phone, pair) = (Phone::new("fetching"), Pair::new().await);
        let computer = phone.dir().join("computer");
        let tasks = pair.connect_to(&phone, &Arc::default(), Some(computer.clone())).await;
        game(&computer, 100 << 20);
        let id = copy_fetch(phone.0.handle().clone(), 0, "Game".into(), true).await.unwrap();
        phone.until(CLIENT, |i| i.status.bytes > 20 << 20).await;
        tasks.iter().for_each(|t| t.abort());
        down(phone.0.handle(), Role::Client, 0);
        assert!(!phone.received("Game/data/big.pak").exists(), "too fast to interrupt");

        let second = restarted(&phone, "fetching-again");
        let tasks = pair.connect_to(&second, &Arc::default(), Some(computer.clone())).await;
        second.until(CLIENT, |i| i.status.id == id && i.status.state == State::Done).await;
        assert_eq!(std::fs::metadata(phone.received("Game/data/big.pak")).unwrap().len(), 100 << 20);
        assert!(!second.received("Game").exists() && !phone.received("Game (1)").exists());
        tasks.iter().for_each(|t| t.abort());
    }
}
