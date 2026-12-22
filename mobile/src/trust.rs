//! Peer-identity trust for the mobile app — the desktop app's three trust files, same
//! names, same JSON shapes, same semantics (`pulsar-desktop/src-tauri/src/{util,pairing,
//! device_creds}.rs`):
//!
//! - `known_peers.json` (client, TOFU): `{"<relay>/<id>": "<hex pubkey>"}` — the static
//!   X25519 key first seen behind a relay id. The relay maps pubkey → id but never proves
//!   WHICH key owns an id to the requester, so a malicious / compromised relay (or a peer that
//!   won the id registration race) could answer in a known device's place with its own key.
//!   A later connect passes the pinned key to `Node::connect_pinned`, which refuses an answer
//!   with a different key (`ConnError::IdentityChanged`). A pin is NEVER overwritten
//!   silently: only the user's explicit "trust the new key" (`forget_peer`) removes it, and
//!   the next connect pins again.
//! - `paired_devices.json` (host): the clients this phone trusts by their static key, and by
//!   their post-quantum identity once it is bound — a paired device skips the one-time password
//!   and the Allow/Deny sheet.
//! - `device_creds.json` (client): per target, whether a host accepted our `PairRequest`.
//!   The desktop also keeps a sealed connect password there; the mobile app saves none, so
//!   `enc` / `pw` stay empty (kept so the file reads the same on both apps).
//! - `password_clients.json` (host, phone only): the clients that proved the connect password;
//!   only says whose attempts have their own limit (`guess_limit.rs`), grants no access.
//!
//! All of them live in `<app_data_dir>` next to `identity.key` and `config.json`.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Emitter, Manager, Runtime};

use pulsar_core::proto::{DeviceId, PublicKey};

use crate::config::load_config;

fn data_file<R: Runtime>(app: &AppHandle<R>, name: &str) -> PathBuf {
    app.path()
        .app_data_dir()
        .unwrap_or_else(|_| PathBuf::from("."))
        .join(name)
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Write `json` to a sibling `.tmp` file, then rename it over `path`, so a crash mid-write
/// can't leave a truncated file that silently resets every pin / pairing. Flushed to the disk
/// before the rename: a power loss could otherwise leave the new name on an empty file.
/// `false` = not written (logged), the old file is still there.
pub(crate) fn atomic_write_json(path: &Path, json: &str) -> bool {
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let tmp = path.with_extension("json.tmp");
    let write = || {
        use std::io::Write;
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(json.as_bytes())?;
        f.sync_all()
    };
    if let Err(e) = write() {
        log::warn!("pulsar trust: could not write {}: {e}", tmp.display());
        return false;
    }
    if let Err(e) = std::fs::rename(&tmp, path) {
        log::warn!("pulsar trust: rename failed, falling back to direct write: {e}");
        let written = std::fs::write(path, json);
        let _ = std::fs::remove_file(&tmp);
        return written.is_ok();
    }
    true
}

/// Hex form of a public key (lowercase, 64 chars).
pub(crate) fn key_hex(key: &[u8; 32]) -> String {
    key.iter().map(|b| format!("{b:02x}")).collect()
}

pub(crate) fn parse_key(hex: &str) -> Option<[u8; 32]> {
    let hex = hex.trim();
    if hex.len() != 64 {
        return None;
    }
    let mut k = [0u8; 32];
    for (i, b) in k.iter_mut().enumerate() {
        *b = u8::from_str_radix(hex.get(i * 2..i * 2 + 2)?, 16).ok()?;
    }
    Some(k)
}

/// Short grouped fingerprint for display: the first 16 hex chars in groups of 4.
pub(crate) fn fingerprint(hex: &str) -> String {
    hex.get(..16)
        .unwrap_or(hex)
        .as_bytes()
        .chunks(4)
        .map(|c| String::from_utf8_lossy(c).into_owned())
        .collect::<Vec<_>>()
        .join(" ")
}

/// The relay a command acts on: the caller's, else the saved one (what `connect_host` uses).
pub(crate) fn relay_or_config<R: Runtime>(app: &AppHandle<R>, relay: &str) -> String {
    if relay.trim().is_empty() {
        load_config(app).relay
    } else {
        relay.to_string()
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// known_peers.json — client-side TOFU pins
// ─────────────────────────────────────────────────────────────────────────────

/// Serializes read-modify-write of `known_peers.json` (two first-connects at once must not
/// clobber each other's pin).
static PEERS_LOCK: Mutex<()> = Mutex::new(());

/// The map key: ids are minted per relay, so the same 9-digit id is a different device on
/// another relay — a pin is scoped to `(relay, id)` (desktop `peer_key_entry`).
fn peer_key_entry(relay: &str, id: &DeviceId) -> String {
    format!("{}/{}", relay.trim().to_ascii_lowercase(), id.0)
}

fn load_pins(path: &Path) -> HashMap<String, String> {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .unwrap_or_default()
}

fn pinned_in(path: &Path, relay: &str, id: &DeviceId) -> Option<PublicKey> {
    parse_key(load_pins(path).get(&peer_key_entry(relay, id))?)
}

/// Pin `key` for `(relay, id)` unless a pin already exists. Never overwrites: a changed
/// key is rejected by `connect_pinned` before this runs, and only `forget_peer` clears a pin.
fn pin_in(path: &Path, relay: &str, id: &DeviceId, key: &PublicKey) -> bool {
    let _g = PEERS_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut map = load_pins(path);
    let entry = peer_key_entry(relay, id);
    if map.contains_key(&entry) {
        return false;
    }
    map.insert(entry, key_hex(key));
    if let Ok(json) = serde_json::to_string(&map) {
        atomic_write_json(path, &json);
    }
    true
}

fn forget_in(path: &Path, relay: &str, id: &DeviceId) -> bool {
    let _g = PEERS_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut map = load_pins(path);
    if map.remove(&peer_key_entry(relay, id)).is_none() {
        return false;
    }
    if let Ok(json) = serde_json::to_string(&map) {
        atomic_write_json(path, &json);
    }
    true
}

fn known_peers_path<R: Runtime>(app: &AppHandle<R>) -> PathBuf {
    data_file(app, "known_peers.json")
}

/// The key pinned for `(relay, id)` on an earlier connect, if any.
pub(crate) fn known_peer_key<R: Runtime>(app: &AppHandle<R>, relay: &str, id: &DeviceId) -> Option<PublicKey> {
    let _g = PEERS_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    pinned_in(&known_peers_path(app), relay, id)
}

/// Record the key first seen behind `(relay, id)` (TOFU). No-op when already pinned.
pub(crate) fn pin_peer_key<R: Runtime>(app: &AppHandle<R>, relay: &str, id: &DeviceId, key: &PublicKey) {
    if pin_in(&known_peers_path(app), relay, id, key) {
        log::info!("pulsar trust: pinned host key for {} ({})", id.grouped(), fingerprint(&key_hex(key)));
    }
}

/// The error string a connect returns for a pinned-key mismatch: `IDENTITY_CHANGED:` + the
/// grouped id (the desktop's sentinel), so the UI can show the blocking warning.
pub(crate) fn identity_changed_err(id: &DeviceId) -> String {
    format!("IDENTITY_CHANGED:{}", id.grouped())
}

/// The user explicitly chose "trust the new key" on the identity-changed warning: drop the
/// pin for `(relay, id)`, so the next connect pins whatever key answers. `relay` "" = the
/// saved relay. JS: `invoke('forget_peer', { relay, id })`.
#[tauri::command]
pub fn forget_peer<R: Runtime>(app: AppHandle<R>, relay: String, id: String) -> Result<bool, String> {
    let device_id = DeviceId::parse(&id).ok_or_else(|| format!("bad device id: {id}"))?;
    let relay = relay_or_config(&app, &relay);
    let removed = forget_in(&known_peers_path(&app), &relay, &device_id);
    log::warn!("pulsar trust: user accepted a NEW host key for {} (pin removed: {removed})", device_id.grouped());
    Ok(removed)
}

// ─────────────────────────────────────────────────────────────────────────────
// paired_devices.json — host-side trust store (desktop `pairing::TrustStore`)
// ─────────────────────────────────────────────────────────────────────────────

/// One trusted client.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct PairedDevice {
    /// The client's static X25519 public key, lowercase hex (64 chars).
    pub key: String,
    /// The client's display name at pairing time.
    #[serde(default)]
    pub name: String,
    /// The peer label at pairing time (relay id or a direct address).
    #[serde(default)]
    pub id: String,
    /// Epoch ms.
    #[serde(default)]
    pub paired_at: u64,
    /// Epoch ms of the last connection the pairing let in (0 = never since pairing).
    #[serde(default)]
    pub last_seen: u64,
    /// Hash of the client's post-quantum (ML-DSA-87) identity, lowercase hex
    /// (`Session::peer_pq_key`), bound when it pairs or on the first post-quantum connection the
    /// pairing lets in. Once set, the X25519 key alone no longer passes. Empty = not bound yet
    /// (an older client, or paired before this was stored).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub pq: String,
    /// The phone's user blocked its control: its sessions may only watch, until allowed again.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub blocked: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct TrustStore {
    #[serde(default)]
    pub devices: Vec<PairedDevice>,
    /// Blocked devices that unpaired THEMSELVES. Not trusted; kept so that a client cannot shed
    /// the block by unpairing. A list of its own: a Pulsar that does not know it trusts nobody
    /// in it. The phone's user allows or removes them like the paired ones.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub left_blocked: Vec<PairedDevice>,
}

/// Longest name / label kept per entry (a client chooses its name).
const NAME_MAX: usize = 64;
/// Most paired devices kept; pairing one more drops the least recently seen.
const MAX_DEVICES: usize = 64;

fn clip(s: &str) -> String {
    s.trim().chars().filter(|c| !c.is_control()).take(NAME_MAX).collect()
}

impl TrustStore {
    /// A missing or corrupt file is an empty store (nobody trusted).
    pub fn load(path: &Path) -> Self {
        std::fs::read_to_string(path)
            .ok()
            .and_then(|raw| serde_json::from_str(&raw).ok())
            .unwrap_or_default()
    }

    /// `false` = not saved, the file is as it was.
    pub fn save(&self, path: &Path) -> bool {
        serde_json::to_string_pretty(self).is_ok_and(|json| atomic_write_json(path, &json))
    }

    pub fn is_trusted(&self, key: &[u8; 32]) -> bool {
        let k = key_hex(key);
        self.devices.iter().any(|d| d.key == k)
    }

    /// [`is_trusted`](Self::is_trusted), and a device with a post-quantum identity bound shows
    /// that same one: neither another nor none passes.
    pub fn is_trusted_pq(&self, key: &[u8; 32], pq: Option<&[u8; 32]>) -> bool {
        let k = key_hex(key);
        self.devices.iter().any(|d| d.key == k && (d.pq.is_empty() || pq.is_some_and(|p| key_hex(p) == d.pq)))
    }

    /// Bind the post-quantum identity of a trusted device that has none bound yet. Never replaces
    /// one: only removing the pairing does.
    pub fn bind_pq(&mut self, key: &[u8; 32], pq: Option<&[u8; 32]>) {
        let k = key_hex(key);
        if let (Some(d), Some(p)) = (self.devices.iter_mut().find(|d| d.key == k && d.pq.is_empty()), pq) {
            d.pq = key_hex(p);
        }
    }

    /// Trust `key` (or refresh its name / label if it already is). True when it was new.
    pub fn add(&mut self, key: &[u8; 32], name: &str, id: &str, now_ms: u64) -> bool {
        let k = key_hex(key);
        if let Some(d) = self.devices.iter_mut().find(|d| d.key == k) {
            if !name.trim().is_empty() {
                d.name = clip(name);
            }
            d.id = clip(id);
            return false;
        }
        // Pairing again does not lift the block.
        let left = self.left_blocked.len();
        self.left_blocked.retain(|d| d.key != k);
        let blocked = self.left_blocked.len() != left;
        if self.devices.len() >= MAX_DEVICES {
            if let Some(i) = self
                .devices
                .iter()
                .enumerate()
                .min_by_key(|(_, d)| (d.blocked, d.last_seen.max(d.paired_at)))
                .map(|(i, _)| i)
            {
                self.devices.remove(i);
            }
        }
        self.devices.push(PairedDevice {
            key: k,
            name: clip(name),
            id: clip(id),
            paired_at: now_ms,
            last_seen: 0,
            pq: String::new(),
            blocked,
        });
        true
    }

    /// Stop trusting the key given as hex (case-insensitive). True when an entry was removed.
    pub fn remove_hex(&mut self, key_hex: &str) -> bool {
        let k = key_hex.trim().to_ascii_lowercase();
        let before = self.devices.len() + self.left_blocked.len();
        self.devices.retain(|d| d.key != k);
        self.left_blocked.retain(|d| d.key != k);
        self.devices.len() + self.left_blocked.len() != before
    }

    /// The device asked to be forgotten: stop trusting it, but keep a block the user set.
    pub fn leave(&mut self, key: &[u8; 32]) -> bool {
        let k = key_hex(key);
        let Some(i) = self.devices.iter().position(|d| d.key == k) else { return false };
        let d = self.devices.remove(i);
        if d.blocked {
            self.left_blocked.push(d);
        }
        true
    }

    /// Did the phone's user block the control of this key?
    pub fn is_blocked(&self, key: &[u8; 32]) -> bool {
        let k = key_hex(key);
        self.devices.iter().any(|d| d.key == k && d.blocked) || self.left_blocked.iter().any(|d| d.key == k)
    }

    /// Is there an entry for this key, trusted or only blocked?
    pub fn is_listed(&self, key: &[u8; 32]) -> bool {
        self.is_trusted(key) || self.is_blocked(key)
    }

    /// Block / allow the control of a listed device. True when that changed anything.
    pub fn set_blocked(&mut self, key: &[u8; 32], on: bool) -> bool {
        if !self.is_listed(key) || self.is_blocked(key) == on {
            return false;
        }
        let k = key_hex(key);
        // Allowed and not paired: nothing left to keep.
        self.left_blocked.retain(|d| d.key != k);
        if let Some(d) = self.devices.iter_mut().find(|d| d.key == k) {
            d.blocked = on;
        }
        true
    }

    pub fn touch(&mut self, key: &[u8; 32], now_ms: u64) -> bool {
        let k = key_hex(key);
        match self.devices.iter_mut().find(|d| d.key == k) {
            Some(d) => {
                d.last_seen = now_ms;
                true
            }
            None => false,
        }
    }
}

/// What let an accepted session in — drives the pairing decision (desktop `AuthVia`; the
/// phone host has no same-device pre-auth and no host 2FA).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AuthVia {
    Unattended,
    Paired,
    /// The one-time password or the standing connect password.
    Password,
    /// The phone's user tapped Allow on the approval sheet.
    Operator,
}

/// How the host answers a `PairRequest`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PairDecision {
    /// Trust the key now: this session proved a password and has control, or is still paired.
    Accept,
    /// Ask the phone's user on a pairing sheet first.
    AskOperator,
}

/// Pairing is never silent: Allow on the CONNECT sheet did not consent to permanent trust,
/// and unattended access proved nothing in this session. Nor does a password pair a session
/// without control: as a paired device it would come back without the password. `paired`: the
/// key is on the list now (the user may have taken it off since the session began).
pub(crate) fn pair_decision(via: AuthVia, control: bool, paired: bool) -> PairDecision {
    match via {
        AuthVia::Paired if paired => PairDecision::Accept,
        AuthVia::Password if control => PairDecision::Accept,
        AuthVia::Paired | AuthVia::Password | AuthVia::Operator | AuthVia::Unattended => PairDecision::AskOperator,
    }
}

static STORE_LOCK: Mutex<()> = Mutex::new(());

fn store_path<R: Runtime>(app: &AppHandle<R>) -> PathBuf {
    data_file(app, "paired_devices.json")
}

/// Does the pairing let this client in? Then `last_seen` is stamped and its post-quantum identity
/// `pq` (known once its first message is here) bound, if none is yet.
pub(crate) fn admit_paired<R: Runtime>(app: &AppHandle<R>, key: &[u8; 32], pq: Option<&[u8; 32]>) -> bool {
    let admitted = admit_in(&store_path(app), key, pq);
    if admitted {
        let _ = app.emit("paired-devices-changed", ());
    }
    admitted
}

/// [`admit_paired`] on a store file. Checked and bound under one lock, so of two first connections
/// with different identities only one gets in.
fn admit_in(path: &Path, key: &[u8; 32], pq: Option<&[u8; 32]>) -> bool {
    let _g = STORE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut s = TrustStore::load(path);
    if !s.is_trusted_pq(key, pq) {
        if s.is_trusted(key) {
            log::warn!("pulsar host: a paired device came without its post-quantum identity: asking as for an unpaired one");
        }
        return false;
    }
    s.touch(key, now_ms());
    s.bind_pq(key, pq);
    s.save(path);
    true
}

/// [`add_paired`] when [`pair_decision`] says so. Decided and stored under one lock, so a removal
/// happens before it (and is seen) or after it (and takes the key off again).
#[allow(clippy::too_many_arguments)]
pub(crate) fn add_unasked<R: Runtime>(
    app: &AppHandle<R>,
    key: &[u8; 32],
    pq: Option<&[u8; 32]>,
    name: &str,
    id: &str,
    via: AuthVia,
    control: impl FnOnce() -> bool,
    blocked: impl FnOnce() -> bool,
) -> bool {
    add_if(app, key, pq, name, id, |s| pair_decision(via, control(), s.is_trusted(key)) == PairDecision::Accept, blocked)
}

/// Trust the key. `blocked`: the user blocked this session's control before it paired, so the
/// block is kept with the pairing from now on. `pq`: the client's post-quantum identity.
pub(crate) fn add_paired<R: Runtime>(
    app: &AppHandle<R>,
    key: &[u8; 32],
    pq: Option<&[u8; 32]>,
    name: &str,
    id: &str,
    blocked: impl FnOnce() -> bool,
) {
    add_if(app, key, pq, name, id, |_| true, blocked);
}

fn add_if<R: Runtime>(
    app: &AppHandle<R>,
    key: &[u8; 32],
    pq: Option<&[u8; 32]>,
    name: &str,
    id: &str,
    may: impl FnOnce(&TrustStore) -> bool,
    blocked: impl FnOnce() -> bool,
) -> bool {
    let path = store_path(app);
    {
        let _g = STORE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let mut s = TrustStore::load(&path);
        if !may(&s) {
            return false;
        }
        s.add(key, name, id, now_ms());
        s.bind_pq(key, pq);
        if blocked() {
            s.set_blocked(key, true);
        }
        s.save(&path);
    }
    log::info!("pulsar host: pairing — client key trusted ({id}, {})", fingerprint(&key_hex(key)));
    let _ = app.emit("paired-devices-changed", ());
    true
}

/// `password_clients.json` (host): client keys that proved the connect password. Not trusted,
/// they still need it: their attempts are only counted apart from strangers' (`guess_limit`).
fn password_clients_path<R: Runtime>(app: &AppHandle<R>) -> PathBuf {
    data_file(app, "password_clients.json")
}

pub(crate) fn knows_password<R: Runtime>(app: &AppHandle<R>, key: &[u8; 32]) -> bool {
    let _g = STORE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    TrustStore::load(&password_clients_path(app)).is_trusted(key)
}

pub(crate) fn note_password_client<R: Runtime>(app: &AppHandle<R>, key: &[u8; 32], label: &str) {
    let _g = STORE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let path = password_clients_path(app);
    let mut s = TrustStore::load(&path);
    s.add(key, "", label, now_ms());
    s.touch(key, now_ms());
    s.save(&path);
}

/// List a new session under the store's lock. `list` gets whether the user blocked this device's
/// control: a block set at the same moment is either seen here or finds the session listed. `None`:
/// the user removed the device since the session `began` to connect, so it must not come in.
pub(crate) fn list_session<R: Runtime, T>(
    app: &AppHandle<R>,
    key: Option<&[u8; 32]>,
    began: Instant,
    list: impl FnOnce(bool) -> T,
) -> Option<T> {
    let _g = STORE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    if key.is_some_and(|k| revoked_since(k, began)) {
        return None;
    }
    Some(list(key.is_some_and(|k| TrustStore::load(&store_path(app)).is_blocked(k))))
}

/// The user blocks (`on`) or allows a device's control. A paired one keeps that across
/// reconnects and restarts. `live` changes the live sessions, under the store's lock: all of the
/// device's when it is told `true`, else (nothing to keep) only the one the user chose.
pub(crate) fn set_block<R: Runtime>(
    app: &AppHandle<R>,
    key: Option<&[u8; 32]>,
    on: bool,
    live: impl FnOnce(bool),
) -> Result<(), String> {
    let kept = set_block_in(&store_path(app), key, on, live)?;
    if kept {
        log::info!("pulsar host: paired device control {}", if on { "blocked" } else { "allowed" });
        let _ = app.emit("paired-devices-changed", ());
    }
    Ok(())
}

/// [`set_block`] on a store file. Whether the device is one the store keeps this for.
fn set_block_in(path: &Path, key: Option<&[u8; 32]>, on: bool, live: impl FnOnce(bool)) -> Result<bool, String> {
    let _g = STORE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut s = TrustStore::load(path);
    let Some(key) = key.filter(|k| s.is_listed(k) && (on || s.is_blocked(k))) else {
        live(false);
        return Ok(false);
    };
    let changed = s.set_blocked(key, on);
    if changed {
        s.save(path);
    }
    live(true);
    if changed && TrustStore::load(path).is_blocked(key) != on {
        log::warn!("pulsar host: the control block could not be saved");
        return Err("could not save the paired devices".into());
    }
    Ok(true)
}

/// Keys the user removed, and when: a session still being let in is refused ([`list_session`]).
static REVOKED: LazyLock<Mutex<HashMap<[u8; 32], Instant>>> = LazyLock::new(Default::default);
/// Longer than letting a session in can take.
const REVOKED_KEPT: Duration = Duration::from_secs(600);

fn note_revoked(key: &[u8; 32]) {
    let mut g = REVOKED.lock().unwrap_or_else(|e| e.into_inner());
    g.retain(|_, at| at.elapsed() < REVOKED_KEPT);
    g.insert(*key, Instant::now());
}

fn revoked_since(key: &[u8; 32], began: Instant) -> bool {
    REVOKED.lock().unwrap_or_else(|e| e.into_inner()).get(key).is_some_and(|at| *at >= began)
}

/// The phone's user removes the device: its block goes too. `end` ends its live sessions, under the
/// store's lock, also when the removal cannot be saved (`Err`: the device is still on the list).
pub(crate) fn remove_paired<R: Runtime>(
    app: &AppHandle<R>,
    key: &[u8; 32],
    end: impl FnOnce(),
) -> Result<bool, String> {
    forget(app, |s| remove_from(s, key, end))
}

fn remove_from(s: &mut TrustStore, key: &[u8; 32], end: impl FnOnce()) -> bool {
    let removed = s.remove_hex(&key_hex(key));
    if removed {
        note_revoked(key);
        end();
    }
    removed
}

/// The device's own wish (`Unpair`): it must not lift a block (`TrustStore::leave`). `Err`: not
/// saved, it is still paired.
pub(crate) fn leave_paired<R: Runtime>(app: &AppHandle<R>, key: &[u8; 32]) -> Result<bool, String> {
    forget(app, |s| s.leave(key))
}

fn forget<R: Runtime>(app: &AppHandle<R>, take: impl FnOnce(&mut TrustStore) -> bool) -> Result<bool, String> {
    let removed = forget_paired_in(&store_path(app), take)?;
    if removed {
        log::info!("pulsar host: pairing — client key revoked");
        let _ = app.emit("paired-devices-changed", ());
    }
    Ok(removed)
}

/// [`forget`] on a store file. Whether `take` removed anything.
fn forget_paired_in(path: &Path, take: impl FnOnce(&mut TrustStore) -> bool) -> Result<bool, String> {
    let _g = STORE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut s = TrustStore::load(path);
    let removed = take(&mut s);
    if removed && !s.save(path) {
        log::warn!("pulsar host: the removal of a pairing could not be saved");
        return Err("could not save the paired devices".into());
    }
    Ok(removed)
}

/// Settings → Paired devices row.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PairedView {
    key: String,
    fingerprint: String,
    name: String,
    id: String,
    paired_at: u64,
    last_seen: u64,
    /// Its control is blocked.
    blocked: bool,
    /// False: it unpaired itself, only its block is left.
    paired: bool,
}

/// JS: `invoke('list_paired_devices')` → `PairedView[]`.
#[tauri::command]
pub fn list_paired_devices<R: Runtime>(app: AppHandle<R>) -> Vec<PairedView> {
    let _g = STORE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let s = TrustStore::load(&store_path(&app));
    let left = s.left_blocked.into_iter().map(|d| (d, false));
    s.devices
        .into_iter()
        .map(|d| (d, true))
        .chain(left)
        .map(|(d, paired)| PairedView {
            fingerprint: fingerprint(&d.key),
            key: d.key,
            name: d.name,
            id: d.id,
            paired_at: d.paired_at,
            last_seen: d.last_seen,
            blocked: d.blocked,
            paired,
        })
        .collect()
}

// ─────────────────────────────────────────────────────────────────────────────
// device_creds.json — client-side "the host accepted our pairing" flags
// ─────────────────────────────────────────────────────────────────────────────

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct CredEntry {
    /// Desktop: how `pw` is encoded. Always empty here (the mobile app saves no password).
    #[serde(default)]
    pub enc: String,
    #[serde(default)]
    pub pw: String,
    /// The host accepted our `PairRequest` (cleared on unpair).
    #[serde(default)]
    pub paired: bool,
}

static CREDS_LOCK: Mutex<()> = Mutex::new(());

/// Store key for a connect target: relay ids are scoped to the relay, addresses stand alone
/// (desktop `device_creds::entry_key`).
pub(crate) fn cred_entry_key(relay: &str, target: &str) -> String {
    let despaced: String = target.chars().filter(|c| !c.is_whitespace()).collect();
    if despaced.len() == 9 && despaced.chars().all(|c| c.is_ascii_digit()) {
        format!("{}/{}", relay.trim().to_ascii_lowercase(), despaced)
    } else {
        format!("addr/{}", target.trim().to_ascii_lowercase())
    }
}

fn creds_path<R: Runtime>(app: &AppHandle<R>) -> PathBuf {
    data_file(app, "device_creds.json")
}

fn load_creds(path: &Path) -> HashMap<String, CredEntry> {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .unwrap_or_default()
}

/// Record whether the host behind `(relay, target)` has paired us. An entry with nothing
/// left in it is dropped.
pub(crate) fn set_paired_flag<R: Runtime>(app: &AppHandle<R>, relay: &str, target: &str, paired: bool) {
    let path = creds_path(app);
    let key = cred_entry_key(relay, target);
    let _g = CREDS_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut map = load_creds(&path);
    let e = map.entry(key.clone()).or_default();
    e.paired = paired;
    if *e == CredEntry::default() {
        map.remove(&key);
    }
    if let Ok(json) = serde_json::to_string(&map) {
        atomic_write_json(&path, &json);
    }
}

/// What the Devices UI shows for one device (desktop `CredInfo`).
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CredInfo {
    has_password: bool,
    paired: bool,
}

/// Pairing badges for several devices at once. JS: `invoke('device_creds', { relay, targets })`.
#[tauri::command]
pub fn device_creds<R: Runtime>(app: AppHandle<R>, relay: String, targets: Vec<String>) -> HashMap<String, CredInfo> {
    let relay = relay_or_config(&app, &relay);
    let map = {
        let _g = CREDS_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        load_creds(&creds_path(&app))
    };
    targets
        .into_iter()
        .map(|t| {
            let e = map.get(&cred_entry_key(&relay, &t));
            (t, CredInfo { has_password: e.is_some_and(|e| !e.pw.is_empty()), paired: e.is_some_and(|e| e.paired) })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("pulsar-mobile-trust-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir.join("f.json")
    }

    const A: [u8; 32] = [0xAB; 32];
    const B: [u8; 32] = [0x01; 32];

    #[test]
    fn pin_is_first_use_and_never_overwritten() {
        let p = tmp("pin");
        let id = DeviceId(482_913_056);
        assert_eq!(pinned_in(&p, "relay:1", &id), None, "no file = nothing pinned");
        assert!(pin_in(&p, "Relay:1 ", &id, &A));
        assert_eq!(pinned_in(&p, "relay:1", &id), Some(A), "relay key is trimmed + lowercased");
        assert!(!pin_in(&p, "relay:1", &id, &B), "a changed key must not replace the pin");
        assert_eq!(pinned_in(&p, "relay:1", &id), Some(A));
        assert_eq!(pinned_in(&p, "other:1", &id), None, "pins are scoped per relay");
        assert!(forget_in(&p, "relay:1", &id));
        assert!(!forget_in(&p, "relay:1", &id));
        assert!(pin_in(&p, "relay:1", &id, &B), "after an explicit forget the next key pins");
        assert_eq!(pinned_in(&p, "relay:1", &id), Some(B));
    }

    #[test]
    fn pin_file_matches_desktop_format() {
        let p = tmp("fmt");
        let id = DeviceId(641_724_395);
        pin_in(&p, "relay.pulsardesk.com:21116", &id, &A);
        let map: HashMap<String, String> = serde_json::from_str(&std::fs::read_to_string(&p).unwrap()).unwrap();
        assert_eq!(map.get("relay.pulsardesk.com:21116/641724395"), Some(&"ab".repeat(32)));
    }

    #[test]
    fn corrupt_pin_file_pins_nothing() {
        let p = tmp("corrupt-pin");
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(&p, "{nope").unwrap();
        assert_eq!(pinned_in(&p, "r", &DeviceId(123_456_789)), None);
    }

    #[test]
    fn store_add_persist_revoke() {
        let p = tmp("store");
        let mut s = TrustStore::load(&p);
        assert!(!s.is_trusted(&A));
        assert!(s.add(&A, "Laptop", "482 913 056", 10));
        assert!(!s.add(&A, "Laptop 2", "482 913 056", 20), "re-pair refreshes, not duplicates");
        assert_eq!(s.devices.len(), 1);
        assert_eq!(s.devices[0].paired_at, 10);
        s.save(&p);
        let mut back = TrustStore::load(&p);
        assert!(back.is_trusted(&A));
        assert!(!back.is_trusted(&B));
        assert!(back.touch(&A, 99));
        assert!(back.remove_hex(&key_hex(&A).to_uppercase()));
        assert!(!back.remove_hex(&key_hex(&A)));
        back.save(&p);
        assert!(!TrustStore::load(&p).is_trusted(&A), "revocation persists");
    }

    #[test]
    fn store_caps_and_sanitizes() {
        let mut s = TrustStore::default();
        s.add(&A, &format!("  x\u{7}{}", "n".repeat(200)), "id", 1);
        assert_eq!(s.devices[0].name.chars().count(), NAME_MAX);
        assert!(!s.devices[0].name.contains('\u{7}'));
        for i in 0..MAX_DEVICES as u8 + 3 {
            s.add(&[i.wrapping_add(2); 32], "d", "id", 100 + i as u64);
        }
        assert_eq!(s.devices.len(), MAX_DEVICES);
    }

    #[test]
    fn a_block_is_kept_until_the_user_lifts_it() {
        let p = tmp("block");
        let mut s = TrustStore::default();
        assert!(!s.set_blocked(&A, true), "not paired: nothing to keep");
        s.add(&A, "Laptop", "1", 1);
        s.add(&B, "Other", "1", 1);
        assert!(s.set_blocked(&A, true) && !s.set_blocked(&A, true));
        s.save(&p);
        // A restart, a connection and pairing again keep it; the same id with another key is free.
        let mut s = TrustStore::load(&p);
        assert!(s.is_blocked(&A) && s.is_trusted(&A) && !s.is_blocked(&B));
        s.touch(&A, 5);
        s.bind_pq(&A, Some(&[7; 32]));
        s.add(&A, "Laptop 2", "2", 6);
        assert!(s.is_blocked(&A));
        assert!(s.set_blocked(&A, false) && !s.is_blocked(&A) && s.is_trusted(&A));
        s.set_blocked(&A, true);
        assert!(s.remove_hex(&key_hex(&A)) && !s.is_listed(&A), "removing the pairing removes the block");
        s.add(&A, "Laptop", "1", 7);
        assert!(!s.is_blocked(&A));
    }

    #[test]
    fn a_client_cannot_shed_its_block() {
        let p = tmp("leave");
        let mut s = TrustStore::default();
        s.add(&A, "Laptop", "1", 1);
        s.add(&B, "Other", "2", 1);
        s.set_blocked(&A, true);
        assert!(s.leave(&A) && s.leave(&B) && !s.leave(&B));
        assert!(!s.is_listed(&B), "not blocked: forgotten");
        s.save(&p);
        let mut s = TrustStore::load(&p);
        assert!(!s.is_trusted(&A) && s.is_blocked(&A), "no longer trusted, still blocked");
        s.add(&A, "Laptop", "1", 2);
        assert!(s.is_trusted(&A) && s.is_blocked(&A) && s.left_blocked.is_empty());
        s.leave(&A);
        assert!(s.set_blocked(&A, false) && !s.is_listed(&A));
        // Many new pairings do not push a blocked device out.
        s.add(&A, "Laptop", "1", 1);
        s.set_blocked(&A, true);
        for i in 0..MAX_DEVICES as u8 + 3 {
            s.add(&[i.wrapping_add(2); 32], "d", "id", 100 + i as u64);
        }
        assert!(s.is_blocked(&A) && s.devices.len() == MAX_DEVICES);
    }

    #[test]
    fn a_block_is_stored_for_paired_devices_only() {
        let p = tmp("set-block");
        let set = |key: Option<&[u8; 32]>, on| {
            let mut all = None;
            let kept = set_block_in(&p, key, on, |a| all = Some(a));
            (kept, all.expect("the live sessions are always changed"))
        };
        assert_eq!(set(Some(&A), true), (Ok(false), false));
        assert_eq!(set(None, true), (Ok(false), false));
        assert!(!p.exists(), "nothing written for a device that is not paired");
        let mut s = TrustStore::default();
        s.add(&A, "Laptop", "1", 1);
        s.save(&p);
        // Not blocked by the user: allowing concerns the one session ("start without control").
        assert_eq!(set(Some(&A), false), (Ok(false), false));
        assert_eq!(set(Some(&A), true), (Ok(true), true));
        assert_eq!(set(Some(&A), true), (Ok(true), true), "again: every session, still kept");
        assert!(TrustStore::load(&p).is_blocked(&A));
        assert_eq!(set(Some(&A), false), (Ok(true), true));
        assert!(!TrustStore::load(&p).is_blocked(&A) && TrustStore::load(&p).is_trusted(&A));
    }

    #[test]
    fn a_removal_is_remembered_for_sessions_still_connecting() {
        let (key, before) = ([0x5A; 32], Instant::now());
        assert!(!revoked_since(&key, before));
        note_revoked(&key);
        assert!(revoked_since(&key, before) && !revoked_since(&A, before));
        std::thread::sleep(Duration::from_millis(5));
        assert!(!revoked_since(&key, Instant::now()), "one that begins later is judged by the list alone");
    }

    #[test]
    fn a_bound_post_quantum_identity_must_match() {
        let p = tmp("pq");
        let (pq, other) = ([0x5A; 32], [0x77; 32]);
        assert!(!admit_in(&p, &A, Some(&pq)) && !p.exists(), "not paired");
        // Paired before the identity was stored: the X25519 key alone passes, and binds nothing.
        let mut s = TrustStore::default();
        s.add(&A, "PC", "1", 1);
        s.save(&p);
        assert!(admit_in(&p, &A, None));
        assert!(TrustStore::load(&p).devices[0].last_seen > 0 && TrustStore::load(&p).devices[0].pq.is_empty());
        // The first post-quantum connection binds it, after which only that identity passes.
        assert!(admit_in(&p, &A, Some(&pq)));
        assert_eq!(TrustStore::load(&p).devices[0].pq, key_hex(&pq));
        assert!(!admit_in(&p, &A, Some(&other)) && !admit_in(&p, &A, None));
        assert!(admit_in(&p, &A, Some(&pq)), "a refused connection changes nothing");
        // Pairing again does not replace it; removing the pairing first does.
        let mut s = TrustStore::load(&p);
        s.add(&A, "PC", "1", 2);
        s.bind_pq(&A, Some(&other));
        assert!(s.is_trusted_pq(&A, Some(&pq)) && !s.is_trusted_pq(&A, Some(&other)));
        s.remove_hex(&key_hex(&A));
        s.add(&A, "PC", "1", 3);
        s.bind_pq(&A, Some(&other));
        assert!(s.is_trusted_pq(&A, Some(&other)) && !s.is_trusted_pq(&A, Some(&pq)));
    }

    /// Real sessions: the client's first message finds its verified identity on the host, and the
    /// same X25519 key without that identity is asked like an unpaired device.
    #[tokio::test]
    async fn the_identity_is_known_with_the_first_message() {
        use pulsar_core::service::{recv_auth, send_auth};
        use pulsar_core::{Identity, NetworkMode, Node};
        let p = tmp("pq-session");
        let any = "127.0.0.1:0".parse().unwrap();
        // The relay address is never contacted: neither end registers.
        let host = Node::bind(any, any, NetworkMode::P2pOnly).await.unwrap();
        let paired = Identity::generate();
        let mut s = TrustStore::default();
        s.add(&paired.public_bytes(), "PC", "1", 1);
        s.save(&p);
        let bare = Identity::from_secret_bytes(paired.secret_bytes());
        for (identity, has_pq, admitted) in
            [(bare.clone(), false, true), (paired.clone(), true, true), (bare, false, false), (paired, true, true)]
        {
            let node = Node::bind_with_identity(any, any, NetworkMode::P2pOnly, "PC".into(), identity).await.unwrap();
            let mut c = node.connect_direct(host.local_addr().unwrap(), None).await.unwrap();
            let mut h = host.next_incoming().await.unwrap();
            send_auth(&mut c, "").await.unwrap();
            assert!(recv_auth(&mut h).await.is_some());
            let (key, pq) = (h.peer_pubkey().await.unwrap(), h.peer_pq_key().await);
            assert_eq!(pq.is_some(), has_pq);
            assert_eq!(admit_in(&p, &key, pq.as_ref()), admitted);
        }
    }

    #[test]
    fn a_removal_that_is_not_saved_is_reported() {
        let p = tmp("full");
        let key = [0x3C; 32];
        let mut s = TrustStore::default();
        s.add(&key, "Laptop", "1", 1);
        assert!(s.save(&p));
        // Nothing can be written: the temporary file's name is taken by a folder.
        let blocker = p.with_extension("json.tmp");
        std::fs::create_dir(&blocker).unwrap();
        let mut ended = false;
        assert!(forget_paired_in(&p, |s| remove_from(s, &key, || ended = true)).is_err());
        assert!(ended, "its sessions end all the same");
        assert!(forget_paired_in(&p, |s| s.leave(&key)).is_err());
        assert!(TrustStore::load(&p).is_trusted(&key), "still on the list, as the user is told");
        std::fs::remove_dir(&blocker).unwrap();
        assert_eq!(forget_paired_in(&p, |s| remove_from(s, &key, || {})), Ok(true));
        assert!(!TrustStore::load(&p).is_listed(&key));
        assert_eq!(forget_paired_in(&p, |s| remove_from(s, &key, || unreachable!())), Ok(false));
    }

    /// A file of an older Pulsar loads as it is and is written back the same.
    #[test]
    fn an_old_store_loads_unchanged() {
        let old = format!(
            r#"{{"devices":[{{"key":"{}","name":"PC","id":"1","paired_at":5,"last_seen":6}}]}}"#,
            key_hex(&A)
        );
        let s: TrustStore = serde_json::from_str(&old).unwrap();
        assert!(s.is_trusted(&A) && !s.is_blocked(&A) && s.left_blocked.is_empty());
        assert_eq!(serde_json::to_string(&s).unwrap(), old);
    }

    #[test]
    fn pairing_is_never_silent() {
        assert_eq!(pair_decision(AuthVia::Password, true, false), PairDecision::Accept);
        assert_eq!(pair_decision(AuthVia::Password, false, false), PairDecision::AskOperator);
        for control in [true, false] {
            assert_eq!(pair_decision(AuthVia::Paired, control, true), PairDecision::Accept);
            assert_eq!(pair_decision(AuthVia::Paired, control, false), PairDecision::AskOperator);
            assert_eq!(pair_decision(AuthVia::Operator, control, false), PairDecision::AskOperator);
            assert_eq!(pair_decision(AuthVia::Unattended, control, false), PairDecision::AskOperator);
        }
    }

    #[test]
    fn cred_keys_scope_ids_per_relay() {
        assert_eq!(cred_entry_key("Relay.Example:21116 ", "482 913 056"), "relay.example:21116/482913056");
        assert_ne!(cred_entry_key("a:1", "482913056"), cred_entry_key("b:1", "482913056"));
        assert_eq!(cred_entry_key("a:1", "192.168.1.5:9000"), cred_entry_key("b:1", " 192.168.1.5:9000"));
    }

    #[test]
    fn parse_key_and_fingerprint() {
        assert_eq!(parse_key(&key_hex(&A)), Some(A));
        assert_eq!(parse_key("abc"), None);
        assert_eq!(fingerprint(&key_hex(&A)), "abab abab abab abab");
    }
}
