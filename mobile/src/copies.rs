//! Copying files and folders, on top of pulsar-core's transfer engine (`pulsar_core::transfer`).
//!
//! One `Transfers` per session, for both roles: viewing a computer (`Role::Client`: send picked
//! files, fetch from its file browser) and being viewed (`Role::Host`: a guest with control may
//! send files here; nothing here can be fetched or browsed). The engine repairs, checks and
//! resumes; this module says where files go, keeps the list the UI shows and the phone awake.
//!
//! - Received: Downloads/Pulsar Received, written there directly where the phone allows it
//!   ([`received_dir`]), so a large copy needs its space once.
//! - Sent: picked documents are copied to the app's storage first (`outbox.rs`).
//! - Resume state: `<app data>/transfers/<role>`. Apart, because the engine goes on with whatever
//!   it finds for a peer: with one folder a computer that connects to the phone would be asked to
//!   go on with what the phone had sent to it as a client, refuse, and end it.
//!
//! Events: `copy-status` ([`Item`]), `copy-removed` `{ role, session, id }`.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Emitter, Manager, Runtime};

use pulsar_core::service::DataMsg;
use pulsar_core::transfer::{self, Config, Peer, Reason, Source, State, Status, Transfers};
use pulsar_core::Session;
use tauri_plugin_pulsar_video::{Doc, PulsarVideoExt as _};

use crate::outbox::{self, Fail};

/// Unfinished copies are kept this long.
const KEPT: Duration = Duration::from_secs(14 * 24 * 3600);
/// Finished ones stay in a session's list, so many.
const FINISHED_KEPT: usize = 20;
/// A running copy asks for a phone that stays awake this often (the plugin's locks last longer).
const AWAKE_EVERY: Duration = Duration::from_secs(60);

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
    /// Picked files are being copied to the app's storage; `id` is ours, not the engine's.
    preparing: bool,
    /// Received and complete: for Open / Share, with a path to show.
    uri: String,
    mime: String,
    location: String,
    /// Picked files that could not be read, so they were never offered to the engine.
    left_out: Vec<String>,
}

impl Item {
    fn new(key: Key, status: Status) -> Self {
        Self {
            role: key.0,
            session: key.1,
            status,
            preparing: false,
            uri: String::new(),
            mime: String::new(),
            location: String::new(),
            left_out: Vec::new(),
        }
    }

    fn over(&self) -> bool {
        matches!(self.status.state, State::Done | State::Failed(_))
    }
}

fn blank(id: String, peer: String, outgoing: bool, name: String, state: State) -> Status {
    Status {
        id,
        peer,
        outgoing,
        name,
        state,
        files: 0,
        bytes: 0,
        files_total: None,
        bytes_total: None,
        bytes_per_s: 0,
        current: String::new(),
        problems: Vec::new(),
        problem_count: 0,
        links: 0,
        saved_as: None,
        confirmed: true,
    }
}

struct Live {
    /// A reconnect takes the slot over while the old session still says its last words.
    gen: u64,
    files: Option<Transfers>,
    /// The peer's public key (hex).
    peer: String,
    items: Vec<Item>,
    /// Fetches of folders (see [`Live::update`]).
    folders: HashSet<String>,
}

/// What a new status means for the app.
struct Update {
    item: Item,
    /// Bytes arrived since the last one.
    moved: bool,
}

impl Live {
    fn update(&mut self, key: Key, mut status: Status) -> Update {
        let old_peer = self.files.as_ref().is_some_and(|f| f.peer() == Peer::Old);
        if status.state == State::Failed(Reason::NotFound) && old_peer && self.folders.contains(&status.id) {
            // An old host answers for a folder as for a file that is not there.
            status.state = State::Failed(Reason::PeerTooOld);
        }
        let i = self.items.iter().position(|i| i.status.id == status.id);
        let moved = status.state == State::Running && i.is_none_or(|i| self.items[i].status.bytes != status.bytes);
        let item = match i {
            Some(i) => {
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

#[derive(Default)]
pub struct Copies {
    live: Mutex<HashMap<Key, Live>>,
    /// Being prepared, and given up by the user.
    cancelled: Mutex<HashSet<String>>,
    awake: Mutex<Option<Instant>>,
    /// Held from `send` until the outbox knows the transfer's id: it may be over before that.
    outbox: Mutex<()>,
    gens: AtomicU64,
    prepared: AtomicU64,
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

fn outbox_dir<R: Runtime>(app: &AppHandle<R>) -> PathBuf {
    data_dir(app).join("outbox")
}

/// App start: drop what nobody will go on with.
pub(crate) fn tidy<R: Runtime>(app: &AppHandle<R>) {
    // Listed now: what is prepared from here on is not a leftover.
    let leftovers = outbox::all(&outbox_dir(app));
    let app = app.clone();
    std::thread::spawn(move || {
        for role in [Role::Client, Role::Host] {
            transfer::sweep(&state_dir(&app, role), KEPT);
        }
        let known = transfer::stored(&state_dir(&app, Role::Client));
        outbox::clean(&leftovers, |id| known.iter().any(|s| s.id == id));
    });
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
    let config = Config::new(state_dir(app, Role::Client));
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
    // Always the one folder, whatever the guest would like: it cannot browse this phone.
    config.accept = Arc::new(move |_| Ok(received_dir(&app2)));
    up(app, (Role::Host, sid), session, config).await
}

async fn up<R: Runtime>(app: &AppHandle<R>, key: Key, session: &Session, mut config: Config) -> Transfers {
    let copies = app.state::<Copies>();
    let gen = copies.gens.fetch_add(1, Ordering::Relaxed);
    let peer = session.peer_pubkey().await.map(|k| crate::trust::key_hex(&k)).unwrap_or_default();
    // Before the engine starts: it tells at once what it goes on with.
    let live = Live { gen, files: None, peer, items: Vec::new(), folders: HashSet::new() };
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
            l.items.iter().filter(|i| !i.over() && !i.preparing).for_each(|i| files.cancel(&i.status.id));
        }
    }
    let dir = state_dir(app, role);
    let left = transfer::stored(&dir);
    transfer::forget_peer(&dir, key);
    if role == Role::Client {
        left.iter().filter(|s| s.peer == peer).for_each(|s| outbox::release(&outbox_dir(app), &s.id));
    }
}

/// Runs on the engine's threads, also on the one that sends: never blocks.
fn on_status<R: Runtime>(app: &AppHandle<R>, key: Key, gen: u64, status: Status) {
    let copies = app.state::<Copies>();
    let update = {
        let mut live = copies.live.lock().unwrap();
        match live.get_mut(&key) {
            Some(l) if l.gen != gen => return,
            Some(l) => l.update(key, status),
            // The session just ended: its last words.
            None => Update { item: Item::new(key, status), moved: false },
        }
    };
    let Update { item, moved } = update;
    let _ = app.emit("copy-status", &item);
    keep_awake(app, moved);
    if !item.over() {
        return;
    }
    let app = app.clone();
    std::thread::spawn(move || {
        if item.status.outgoing {
            let copies = app.state::<Copies>();
            let _g = copies.outbox.lock().unwrap();
            outbox::release(&outbox_dir(&app), &item.status.id);
        } else if item.status.state == State::Done {
            finish_received(&app, key, item);
        }
    });
}

/// A received copy is complete: post the notification, and tell the UI how to open it.
fn finish_received<R: Runtime>(app: &AppHandle<R>, key: Key, mut item: Item) {
    let Some(path) = item.status.saved_as.clone() else { return };
    let p = match app.pulsar_video().finish_received(&path.to_string_lossy()) {
        Ok(p) if p.ok => p,
        Ok(p) => return log::warn!("copies: received, but not announced: {}", p.error),
        Err(e) => return log::warn!("copies: received, but not announced: {e}"),
    };
    if p.copied {
        let _ = std::fs::remove_file(&path);
    }
    (item.uri, item.mime, item.location) = (p.uri, p.mime, p.location);
    if let Some(l) = app.state::<Copies>().live.lock().unwrap().get_mut(&key) {
        if let Some(i) = l.items.iter_mut().find(|i| i.status.id == item.status.id) {
            *i = item.clone();
        }
    }
    let _ = app.emit("copy-status", &item);
}

/// CPU and Wi-Fi stay on while bytes move, also with the screen off. The plugin lets go by itself
/// when nobody asks again.
fn keep_awake<R: Runtime>(app: &AppHandle<R>, moved: bool) {
    let copies = app.state::<Copies>();
    let on = {
        let mut awake = copies.awake.lock().unwrap();
        if moved {
            if awake.is_some_and(|t| t.elapsed() < AWAKE_EVERY) {
                return;
            }
            *awake = Some(Instant::now());
            true
        } else {
            let running = |i: &Item| i.preparing || i.status.state == State::Running;
            let live = copies.live.lock().unwrap();
            if awake.is_none() || live.values().any(|l| l.items.iter().any(running)) {
                return;
            }
            *awake = None;
            false
        }
    };
    let app = app.clone();
    std::thread::spawn(move || {
        if let Err(e) = app.pulsar_video().copy_awake(on) {
            log::warn!("copies: keep awake ({on}): {e}");
        }
    });
}

// ── Sending picked files ─────────────────────────────────────────────────────

#[cfg(target_os = "android")]
struct Picked<R: Runtime>(AppHandle<R>);

#[cfg(target_os = "android")]
impl<R: Runtime> outbox::Tree for Picked<R> {
    fn list(&self, folder: &Doc) -> Result<Vec<Doc>, String> {
        self.0.pulsar_video().list_docs(&folder.uri).map_err(|e| e.to_string())
    }

    fn open(&self, file: &Doc) -> Result<std::fs::File, String> {
        use std::os::fd::FromRawFd as _;
        let fd = self.0.pulsar_video().open_doc(&file.uri).map_err(|e| e.to_string())?;
        if fd < 0 {
            return Err("no descriptor".into());
        }
        // SAFETY: the plugin detached it from its owner, so it is ours to close.
        Ok(unsafe { std::fs::File::from_raw_fd(fd) })
    }
}

/// The system's picker. Blocks until the user is done; empty = dismissed.
#[cfg(target_os = "android")]
fn pick<R: Runtime>(app: &AppHandle<R>, folder: bool) -> Result<Vec<Doc>, String> {
    app.pulsar_video().pick_docs(folder).map_err(|e| e.to_string())
}

/// iOS (`UIDocumentPicker`, which hands over copies) and desktop runs of this shell.
#[cfg(not(target_os = "android"))]
fn pick<R: Runtime>(app: &AppHandle<R>, folder: bool) -> Result<Vec<Doc>, String> {
    use tauri_plugin_dialog::DialogExt as _;
    let dialog = app.dialog().file();
    #[cfg(desktop)]
    let picked = if folder { dialog.blocking_pick_folder().map(|f| vec![f]) } else { dialog.blocking_pick_files() };
    #[cfg(not(desktop))]
    let picked = if folder { return Err("no_folders".into()) } else { dialog.blocking_pick_files() };
    let paths = picked.unwrap_or_default().into_iter().filter_map(|f| f.into_path().ok());
    Ok(paths.map(|p| outbox::Files::doc(&p)).collect())
}

/// Folders can be picked everywhere but on iOS (its picker is not wired for them).
const FOLDERS: bool = !cfg!(target_os = "ios");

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
    let app2 = app.clone();
    let docs = tauri::async_runtime::spawn_blocking(move || pick(&app2, folder)).await.map_err(|e| e.to_string())??;
    if docs.is_empty() {
        return Ok(false);
    }
    std::thread::Builder::new()
        .name("copy-prepare".into())
        .spawn(move || prepare(&app, key, peer, docs))
        .map_err(|e| e.to_string())?;
    Ok(true)
}

fn prepare<R: Runtime>(app: &AppHandle<R>, key: Key, peer: String, docs: Vec<Doc>) {
    let copies = app.state::<Copies>();
    let id = format!("prepare-{}", copies.prepared.fetch_add(1, Ordering::Relaxed));
    let name = match &docs[..] {
        [one] => one.name.clone(),
        [first, ..] => format!("{} (+{})", first.name, docs.len() - 1),
        [] => return,
    };
    let sizes = docs.iter().map(|d| u64::try_from(d.size).ok().filter(|_| !d.dir)).sum::<Option<u64>>();
    let mut item = Item::new(key, blank(id.clone(), peer.clone(), true, name, State::Waiting));
    item.preparing = true;
    item.status.bytes_total = sizes;
    // Show it, and keep the list the UI may ask for up to date.
    let show = |item: &Item| {
        if let Some(l) = copies.live.lock().unwrap().get_mut(&key).filter(|l| l.peer == peer) {
            match l.items.iter_mut().find(|i| i.status.id == item.status.id) {
                Some(i) => *i = item.clone(),
                None => l.items.push(item.clone()),
            }
        }
        let _ = app.emit("copy-status", item);
    };
    show(&item);

    let root = outbox_dir(app);
    let mut told = Instant::now();
    let staged = outbox::create(&root).map_err(Fail::from).and_then(|dir| {
        let into = dir.join("files");
        let mut step = |files, bytes| {
            if told.elapsed() >= Duration::from_millis(250) {
                told = Instant::now();
                (item.status.files, item.status.bytes) = (files, bytes);
                show(&item);
                keep_awake(app, true);
            }
            !copies.cancelled.lock().unwrap().contains(&id)
        };
        let free = || transfer::free_space(&root);
        #[cfg(target_os = "android")]
        let tree = Picked(app.clone());
        #[cfg(not(target_os = "android"))]
        let tree = outbox::Files;
        outbox::stage(&tree, docs, &into, &free, &mut step).map(|s| (dir.clone(), s)).inspect_err(|_| {
            let _ = std::fs::remove_dir_all(&dir);
        })
    });
    copies.cancelled.lock().unwrap().remove(&id);
    let ended = |mut item: Item, why| {
        item.preparing = false;
        item.status.state = State::Failed(why);
        show(&item);
        keep_awake(app, false);
    };
    let (dir, staged) = match staged {
        Ok(s) => s,
        Err(why) => {
            log::warn!("copies: the picked files were not prepared: {why:?}");
            return ended(
                item,
                match why {
                    Fail::Cancelled => Reason::Cancelled,
                    Fail::NoSpace => Reason::NoSpace,
                    Fail::Disk => Reason::DiskError,
                    Fail::Unreadable => Reason::Unreadable,
                },
            );
        }
    };
    // The session may have been replaced meanwhile, by one with the same computer or another.
    let Some((files, _)) = transfers(app, key).ok().filter(|(_, p)| *p == peer) else {
        let _ = std::fs::remove_dir_all(&dir);
        return ended(item, Reason::Disconnected);
    };
    let sent = {
        let _g = copies.outbox.lock().unwrap();
        let sent = files.send(staged.sources.into_iter().map(Source::path).collect(), "");
        if let Err(e) = outbox::assign(&dir, &sent) {
            log::warn!("copies: the copy will not survive a restart: {e}");
        }
        sent
    };
    let mut shown = None;
    if let Some(l) = copies.live.lock().unwrap().get_mut(&key) {
        l.items.retain(|i| i.status.id != id);
        if !staged.left_out.is_empty() {
            if !l.items.iter().any(|i| i.status.id == sent) {
                l.items.push(Item::new(key, blank(sent.clone(), peer, true, item.status.name.clone(), State::Waiting)));
            }
            let i = l.items.iter_mut().find(|i| i.status.id == sent).expect("just added");
            i.left_out = staged.left_out;
            shown = Some(i.clone());
        }
    }
    let _ = app.emit("copy-removed", Removed { role: key.0, session: key.1, id });
    if let Some(i) = shown {
        let _ = app.emit("copy-status", i);
    }
}

#[derive(Clone, Serialize)]
struct Removed {
    role: Role,
    session: u32,
    id: String,
}

// ── Commands ─────────────────────────────────────────────────────────────────

/// Copy a file or folder of the computer on session `slot` to this phone. `path` as its file
/// browser names it. Returns the copy's id.
///
/// JS: `invoke('copy_fetch', { slot, path, folder })`
#[tauri::command]
pub async fn copy_fetch<R: Runtime>(app: AppHandle<R>, slot: u8, path: String, folder: bool) -> Result<String, String> {
    let key = (Role::Client, slot as u32);
    transfers(&app, key)?;
    let app2 = app.clone();
    let into = tauri::async_runtime::spawn_blocking(move || received_dir(&app2)).await.map_err(|e| e.to_string())?;
    let (files, _) = transfers(&app, key)?;
    let id = files.fetch(&path, into);
    if let Some(l) = app.state::<Copies>().live.lock().unwrap().get_mut(&key).filter(|_| folder) {
        l.folders.insert(id.clone());
    }
    Ok(id)
}

#[derive(Clone, Copy, Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Action {
    Pause,
    Resume,
    Cancel,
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
    let copies = app.state::<Copies>();
    let mut live = copies.live.lock().unwrap();
    let l = live.get_mut(&(role, session)).ok_or("no active session")?;
    match (action, &l.files) {
        (Action::Dismiss, _) => l.items.retain(|i| i.status.id != id || !i.over()),
        (Action::Cancel, _) if l.items.iter().any(|i| i.status.id == id && i.preparing) => {
            copies.cancelled.lock().unwrap().insert(id);
        }
        (Action::Pause, Some(f)) => f.pause(&id),
        (Action::Resume, Some(f)) => f.resume(&id),
        (Action::Cancel, Some(f)) => f.cancel(&id),
        (_, None) => return Err("no active session".into()),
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

/// The copies of a session, unfinished ones of earlier sessions included.
///
/// JS: `invoke('copy_list', { role, session })`
#[tauri::command]
pub fn copy_list<R: Runtime>(app: AppHandle<R>, role: Role, session: u32) -> CopyList {
    let key = (role, session);
    let stored = transfer::stored(&state_dir(&app, role));
    let copies = app.state::<Copies>();
    let live = copies.live.lock().unwrap();
    let Some(l) = live.get(&key) else {
        return CopyList { folders: FOLDERS, old_peer: false, items: Vec::new() };
    };
    CopyList {
        folders: FOLDERS,
        old_peer: l.files.as_ref().is_some_and(|f| f.peer() == Peer::Old),
        items: with_stored(key, l, stored),
    }
}

/// The engine says nothing about copies the user paused in an earlier session.
fn with_stored(key: Key, l: &Live, stored: Vec<transfer::Stored>) -> Vec<Item> {
    let mut items = l.items.clone();
    for s in stored.into_iter().filter(|s| s.peer == l.peer && s.paused) {
        if !items.iter().any(|i| i.status.id == s.id) {
            items.push(Item::new(key, blank(s.id, s.peer, s.outgoing, s.name, State::Paused(Reason::Paused))));
        }
    }
    items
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
        Live { gen: 0, files: None, peer: "aa".into(), items: Vec::new(), folders: HashSet::new() }
    }

    fn status(id: &str, state: State, bytes: u64) -> Status {
        Status { bytes, ..blank(id.into(), "aa".into(), false, "x".into(), state) }
    }

    #[test]
    fn only_arriving_bytes_keep_the_phone_awake() {
        let mut l = live();
        assert!(!l.update(KEY, status("a", State::Waiting, 0)).moved);
        assert!(l.update(KEY, status("a", State::Running, 10)).moved);
        assert!(!l.update(KEY, status("a", State::Running, 10)).moved);
        assert!(l.update(KEY, status("a", State::Running, 11)).moved);
        assert!(!l.update(KEY, status("a", State::Paused(Reason::NoSpace), 12)).moved);
        assert_eq!(l.items.len(), 1);
    }

    #[test]
    fn what_the_app_knows_survives_a_status() {
        let mut l = live();
        l.update(KEY, status("a", State::Running, 1));
        l.items[0].left_out = vec!["b.txt".into()];
        assert_eq!(l.update(KEY, status("a", State::Done, 2)).item.left_out, ["b.txt"]);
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
    fn paused_copies_of_earlier_sessions_are_listed_for_their_computer_only() {
        let mut l = live();
        l.update(KEY, status("here", State::Paused(Reason::Paused), 5));
        let s = |id: &str, peer: &str, paused| transfer::Stored {
            id: id.into(),
            peer: peer.into(),
            outgoing: true,
            name: "Game".into(),
            paused,
        };
        let stored = vec![s("here", "aa", true), s("old", "aa", true), s("other", "bb", true), s("runs", "aa", false)];
        let items = with_stored(KEY, &l, stored);
        assert_eq!(items.iter().map(|i| &i.status.id[..]).collect::<Vec<_>>(), ["here", "old"]);
        assert_eq!(items[0].status.bytes, 5);
    }

    #[test]
    fn the_ui_gets_flat_items() {
        let v = serde_json::to_value(Item::new(KEY, status("a", State::Failed(Reason::NoSpace), 1))).unwrap();
        assert_eq!(v["role"], "client");
        assert_eq!((&v["state"], &v["reason"]), (&"failed".into(), &"no_space".into()));
        assert_eq!((&v["preparing"], &v["bytes"]), (&false.into(), &1.into()));
        assert_eq!(serde_json::from_str::<Role>(r#""host""#).unwrap(), Role::Host);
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

        /// Wait for a state of the latest copy.
        async fn until(&self, key: Key, what: impl Fn(&Item) -> bool) -> Item {
            for _ in 0..1500 {
                if let Some(i) = self.item(key).filter(&what) {
                    return i;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            panic!("not reached: {:?}", self.item(key));
        }

        fn send(&self, path: &Path) {
            let peer = self.0.state::<Copies>().live.lock().unwrap()[&CLIENT].peer.clone();
            prepare(self.0.handle(), CLIENT, peer, vec![outbox::Files::doc(path)]);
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
            let app = phone.0.handle();
            let mut c = self.client.connect_direct(self.host.local_addr().unwrap(), None).await.unwrap();
            let mut h = self.host.next_incoming().await.unwrap();
            let ask = authenticate(&mut c, "");
            let answer = async {
                recv_auth(&mut h).await.unwrap();
                accept(&mut h).await.unwrap();
            };
            let _ = tokio::join!(ask, answer);
            let data = DataHandlers {
                transfers: Some(host_up(app, HOST.1, &h, view_only.clone()).await),
                ..Default::default()
            };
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
        // The prepared copy goes, the picked files stay.
        for _ in 0..200 {
            if outbox::all(&outbox_dir(phone.0.handle())).is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(outbox::all(&outbox_dir(phone.0.handle())).is_empty());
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
        let first = phone.until(CLIENT, |i| !i.preparing && i.status.bytes > 20 << 20).await;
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
}
