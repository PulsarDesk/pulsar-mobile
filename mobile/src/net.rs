//! Shared relay [`Node`] used by BOTH roles: client (outgoing connects, see
//! [`crate::client::connect_host`]) and host (incoming accepts, see
//! [`crate::host::go_online`]).
//!
//! The phone is simultaneously a client and a host, and both roles derive the
//! SAME relay identity. Binding a SEPARATE `Node` per role (the previous design)
//! registered TWO UDP sockets under one device id, so the relay's `dev.addr`
//! flapped between them on every heartbeat and an INBOUND connection (another
//! device → this phone) was routed to whichever node registered last — usually a
//! client node, which has no accept loop. The host therefore never saw the
//! request: no approval popup, no session. (Verified live: the relay logged two
//! ports for one id and forwarded `Incoming` to the client node's port.)
//!
//! One shared `Arc<Node>` fixes this: a SINGLE registration → a single heartbeat
//! → a single relay address, so `next_incoming()` (host) and `connect()` (client)
//! share it and inbound connections always reach the accept loop. `Node::register`
//! spawns the heartbeat keyed on a weak ref, so the node stays alive exactly as
//! long as this `Arc` is held in managed state.

use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;

use tauri::{AppHandle, Manager, Runtime};
use tokio::sync::Mutex;

use pulsar_core::proto::DeviceId;
use pulsar_core::{ConnError, Discovery, NetworkMode, Node, RelayCreds};

use crate::identity::load_identity;

/// Parse a user-entered relay address, defaulting to the standard relay port when
/// the input has none (e.g. just a hostname/IP) — so typing "192.168.1.50" works
/// without also typing ":21116". The stored/displayed config value is untouched;
/// only the address actually used to connect gets the default port.
///
/// Resolves DNS names, not just numeric IPs: `str::parse::<SocketAddr>()` only
/// accepts a literal IP, so a hostname like `vps.example.com:21121` would `Err`
/// and the node never reached the relay (IP worked, name didn't). We fall back to
/// `lookup_host` and prefer IPv4 — the relay binds `0.0.0.0`, and a name that
/// resolves to `::1`/AAAA first would never reach an IPv4-only relay.
pub(crate) async fn parse_relay(s: &str) -> Result<SocketAddr, String> {
    let s = s.trim();
    let with_port = if s.contains(':') {
        s.to_string()
    } else {
        format!("{s}:{}", pulsar_core::proto::DEFAULT_RELAY_PORT)
    };
    // Numeric IP:port — no resolver needed.
    if let Ok(parsed) = with_port.parse::<SocketAddr>() {
        return Ok(parsed);
    }
    // Hostname → DNS.
    let resolved: Vec<SocketAddr> = tokio::net::lookup_host(&with_port)
        .await
        .map_err(|e| format!("bad relay: {e}"))?
        .collect();
    resolved
        .iter()
        .copied()
        .find(SocketAddr::is_ipv4)
        .or_else(|| resolved.first().copied())
        .ok_or_else(|| format!("bad relay: could not resolve {with_port}"))
}

/// Resolve a direct-connect target — an `IP`, `IP:port`, `host`, or `host:port`
/// (a bare address gets the default node port) — to a socket address. Mirrors the
/// desktop `connect_target` flow: a bare LAN IP works WITHOUT a port, and DNS names
/// resolve (IPv4 first — the host binds an IPv4 socket). Returns `None` for a
/// non-address (e.g. a 9-digit relay ID), so the caller falls through to
/// `DeviceId::parse`. Previously the callers used `target.parse::<SocketAddr>()`,
/// which requires a literal `IP:port` — a bare IP or a hostname both `Err`'d and
/// the connect died as "bad target".
pub(crate) async fn resolve_target(s: &str) -> Option<SocketAddr> {
    let s = s.trim();
    // Numeric fast paths: IP:port, then bare IP (default node port).
    if let Ok(sa) = s.parse::<SocketAddr>() {
        return Some(sa);
    }
    if let Ok(ip) = s.parse::<IpAddr>() {
        return Some(SocketAddr::new(ip, pulsar_core::proto::DEFAULT_NODE_PORT));
    }
    // A bare relay ID (9 digits) has neither a dot nor a colon — skip DNS so a
    // relay-ID connect never blocks on a doomed lookup.
    if !s.contains('.') && !s.contains(':') {
        return None;
    }
    let with_port = if s.contains(':') {
        s.to_string()
    } else {
        format!("{s}:{}", pulsar_core::proto::DEFAULT_NODE_PORT)
    };
    let resolved: Vec<SocketAddr> = tokio::net::lookup_host(&with_port).await.ok()?.collect();
    resolved
        .iter()
        .copied()
        .find(SocketAddr::is_ipv4)
        .or_else(|| resolved.first().copied())
}

/// The app's single relay `Node`, created on first use (a client connect or
/// `go_online`) and reused by both roles thereafter. `None` until first use.
#[derive(Default)]
pub struct SharedNode(pub Mutex<Option<SharedNodeInner>>);

pub struct SharedNodeInner {
    pub node: Arc<Node>,
    pub my_id: DeviceId,
    /// The relay + network mode this node was bound to. A later caller requesting a
    /// DIFFERENT relay/mode (user edited Settings → Network) rebinds the node so the new
    /// setting takes effect this connect instead of only after an app restart. The
    /// core `Node`'s relay address is immutable once bound, so a change means a rebuild.
    pub relay_addr: SocketAddr,
    pub mode: NetworkMode,
    /// The relay's advertised E2E policy learned at registration (v4). Pulsar always
    /// encrypts; this drives the "E2E zorunlu" UI indicator only.
    pub e2e_required: bool,
    /// The relay answered, but did not take this device: see [`refusal`].
    pub refused: Option<&'static str>,
}

/// Build [`RelayCreds`] for a registration against `relay_label` (the relay address as
/// the user configured it — the key store is keyed by it).
///
/// The normal case is the stored ACCESS KEY alone: a device that authenticated once
/// re-registers silently forever after. `password`/`totp` are ONE-SHOT values the
/// connect-time prompt collected for this attempt only — neither is ever persisted, and
/// the key the relay issues in return is (see [`persist_issued_key`]).
pub(crate) fn relay_creds(
    cfg: &pulsar_core::Config,
    relay_label: &str,
    password: Option<String>,
    totp: Option<String>,
) -> RelayCreds {
    let one_shot = |v: Option<String>| v.filter(|s| !s.trim().is_empty()).map(|s| s.trim().to_string());
    RelayCreds {
        key: cfg.relay_key_for(relay_label).map(str::to_string),
        password: one_shot(password),
        totp: one_shot(totp),
    }
}

/// Store the durable access key a relay just issued, so this device is never prompted
/// again (until the operator rotates the relay's credentials, which invalidates it).
/// Best-effort: a save failure is logged, not surfaced — the session itself is fine, the
/// user would just be prompted again next launch.
async fn persist_issued_key<R: Runtime>(app: &AppHandle<R>, relay_label: &str, node: &Node) {
    let Some(key) = node.issued_relay_key().await else {
        return;
    };
    let path = crate::config::config_path(app);
    let mut cfg = pulsar_core::Config::load(&path);
    cfg.set_relay_key(relay_label, Some(key));
    match cfg.save(&path) {
        Ok(()) => log::info!("pulsar: relay access key stored — this device won't be prompted again"),
        Err(e) => log::warn!("pulsar: could not persist the relay access key: {e}"),
    }
}

/// Map a registration error into the wire string the JS layer recognises: relay-auth
/// signals get a stable prefix so the UI can prompt; everything else is passed through.
fn map_register_err(e: ConnError) -> String {
    match e {
        ConnError::RelayAuthRequired { password, totp } => {
            format!("RELAY_AUTH_REQUIRED:{password}:{totp}")
        }
        ConnError::RelayAuthFailed => "RELAY_AUTH_FAILED".to_string(),
        other => format!("{other}"),
    }
}

/// Why the relay did not take this device although it answered, as the JS layer knows it; `None` for
/// any other error. Neither is about what the user typed, so no prompt: the node stays usable on the
/// LAN, and the next connect or go_online asks the relay again.
fn refusal(e: &ConnError) -> Option<&'static str> {
    match e {
        ConnError::RelayAuthThrottled => Some("RELAY_AUTH_THROTTLED"),
        ConnError::RelayFull => Some("RELAY_FULL"),
        _ => None,
    }
}

/// See [`refusal`]: of the last registration, `None` when it worked.
pub(crate) async fn relay_refusal<R: Runtime>(app: &AppHandle<R>) -> Option<&'static str> {
    app.state::<SharedNode>().0.lock().await.as_ref()?.refused
}

/// Return the shared node, binding + registering it on the FIRST call. Later callers
/// reuse the existing node when they request the SAME relay + network mode (the hot
/// path — both roles read the same persisted `Config`, so they agree and the node is
/// shared); a caller requesting a DIFFERENT relay/mode rebinds a fresh node so a
/// Settings change applies without an app restart. The device name is still taken
/// from whoever binds. The async `Mutex` is held across `bind`/`register` so two
/// concurrent first-callers can't race two nodes into existence.
///
/// Note: rebinding replaces the strong `Arc` held here; the previous node then drops
/// (stopping its weak-ref-keyed heartbeat) once no live read/accept loop still holds
/// it. A device actively HOSTING should re-run `go_online` after a relay change so its
/// accept loop moves to the new node — a client connect alone rebinds only the shared
/// node, not the host's already-spawned accept loop.
pub(crate) async fn get_or_create_node<R: Runtime>(
    app: &AppHandle<R>,
    relay_addr: SocketAddr,
    relay_label: &str,
    mode: NetworkMode,
    dev_name: String,
    creds: RelayCreds,
) -> Result<(Arc<Node>, DeviceId), String> {
    let shared = app.state::<SharedNode>();
    let mut g = shared.0.lock().await;
    if let Some(inner) = g.as_mut() {
        if inner.relay_addr == relay_addr && inner.mode == mode {
            // Reusing a node that bound while the relay was down (offline, no id yet):
            // retry registration now — the relay may have come back — so a second
            // go_online upgrades offline → online WITHOUT a rebind.
            if inner.my_id.0 < DeviceId::MIN {
                // Update the credentials (a Settings password change or a fresh 2FA code)
                // before retrying so a relay that requires auth can now be satisfied.
                inner.node.set_relay_creds(creds);
                match inner.node.register().await {
                    Ok(id) => {
                        inner.my_id = id;
                        inner.refused = None;
                        inner.e2e_required = inner.node.relay_e2e_required().await;
                        persist_issued_key(app, relay_label, &inner.node).await;
                    }
                    Err(e @ (ConnError::RelayAuthRequired { .. } | ConnError::RelayAuthFailed)) => {
                        return Err(map_register_err(e));
                    }
                    Err(e) => {
                        inner.refused = refusal(&e);
                        log::info!("pulsar: relay register retry failed ({e:?}) — staying offline");
                    }
                }
            }
            return Ok((inner.node.clone(), inner.my_id));
        }
        log::info!(
            "pulsar: relay/mode changed ({} → {relay_addr}) — rebinding shared node",
            inner.relay_addr
        );
    }
    // Bind the user-configured node port (0 = ephemeral/random, the default).
    let port = crate::config::load_config(app).node_port;
    let local: SocketAddr = format!("0.0.0.0:{port}")
        .parse()
        .unwrap_or_else(|_| "0.0.0.0:0".parse().unwrap());
    let identity = load_identity(app);
    let node = Node::bind_with_identity_creds(local, relay_addr, mode, dev_name, identity, creds)
        .await
        .map_err(|e| format!("bind failed: {e}"))?;
    // Register is BEST-EFFORT: if the relay is unreachable we still keep the node bound +
    // stored so the host accept loop serves LAN peers by IP:port, AND a client can reach
    // a DIRECT ip:port target (neither needs the relay). `DeviceId(0)` (< DeviceId::MIN)
    // marks "no relay id yet"; a later go_online retries registration (see the reuse path
    // above). Previously a register failure `?`-returned here and dropped the node, so a
    // relay outage killed even relay-less direct connects + hosting.
    let mut refused = None;
    let (my_id, e2e_required) = match node.register().await {
        Ok(id) => {
            persist_issued_key(app, relay_label, &node).await;
            (id, node.relay_e2e_required().await)
        }
        Err(e @ (ConnError::RelayAuthRequired { .. } | ConnError::RelayAuthFailed)) => {
            // The relay REQUIRES auth and we couldn't satisfy it. Keep the bound node so a
            // retry (with a password/2FA the user then enters) reuses it via the offline
            // path above, but surface the auth signal so the UI prompts.
            *g = Some(SharedNodeInner {
                node: node.clone(),
                my_id: DeviceId(0),
                relay_addr,
                mode,
                e2e_required: false,
                refused: None,
            });
            return Err(map_register_err(e));
        }
        Err(e) => {
            refused = refusal(&e);
            log::info!("pulsar: not registered with the relay ({e:?}) — offline mode, node still bound + serving");
            (DeviceId(0), false)
        }
    };
    *g = Some(SharedNodeInner {
        node: node.clone(),
        my_id,
        relay_addr,
        mode,
        e2e_required,
        refused,
    });
    Ok((node, my_id))
}

/// The app's single LAN-discovery beacon (multicast 239.255.71.21). Announces this
/// device and collects peers seen on the local network. Created on the first
/// `lan_devices` call and reused thereafter. `None` until first use.
///
/// Note: Android drops inbound multicast unless a `WifiManager.MulticastLock` is
/// held — `PulsarVideoPlugin.load()` (tracked, in `crates/tauri-plugin-pulsar-video/`;
/// NOT the gitignored `gen/android/` MainActivity) acquires one at startup so
/// `recv_loop` actually sees other devices' announces.
#[derive(Default)]
pub struct SharedDiscovery(pub Mutex<Option<Arc<Discovery>>>);

/// Start the discovery beacon on the first call, reuse it after. Started RECEIVE-ONLY
/// (announcing paused): the phone is a *discoverer* here (the connect screen's "on your
/// network" list + recents online dots), NOT a host. Merely opening the connect screen
/// must not advertise the phone on the LAN — without going online it can't accept a
/// connection, so announcing would make it show up (and look reachable) in other
/// devices' lists when it isn't. Receiving still runs, so the list keeps working. The
/// async `Mutex` serialises concurrent first-callers.
pub(crate) async fn get_or_create_discovery<R: Runtime>(
    app: &AppHandle<R>,
) -> Result<Arc<Discovery>, String> {
    let shared = app.state::<SharedDiscovery>();
    let mut g = shared.0.lock().await;
    if let Some(d) = g.as_ref() {
        return Ok(d.clone());
    }
    let cfg = crate::config::load_config(app);
    let pubkey = load_identity(app).public_bytes();
    let disc = Discovery::start(cfg.device_name, 0, pubkey, None)
        .await
        .map_err(|e| format!("discovery start failed: {e}"))?;
    // Receive-only until (and unless) the phone actually goes online as a host.
    disc.set_paused(true);
    *g = Some(disc.clone());
    Ok(disc)
}

/// Advertise on the LAN as a HOST: (re)start the beacon ANNOUNCING (unpaused) with the
/// real bound `node_port` + our relay `id` (if registered), replacing the receive-only
/// list beacon. This is what makes the device discoverable + directly reachable — but
/// ONLY after it has gone online as a host, never merely from opening the connect screen.
pub(crate) async fn announce_as_host<R: Runtime>(
    app: &AppHandle<R>,
    node_port: u16,
    id: Option<DeviceId>,
) {
    let cfg = crate::config::load_config(app);
    let pubkey = load_identity(app).public_bytes();
    HOSTING.store(true, std::sync::atomic::Ordering::Relaxed);
    match Discovery::start(cfg.device_name, node_port, pubkey, id).await {
        Ok(disc) => {
            // An unattended host (no password, no approval) stays silent: the beacon's
            // address + port are all a stranger on a shared network (café, hotel) needs to
            // connect. Clients that know its id still reach it over the LAN (the relay
            // rendezvous carries both sides' LAN candidates). Desktop parity:
            // host.rs `beacon_silent`.
            disc.set_paused(cfg.unattended_access);
            *app.state::<SharedDiscovery>().0.lock().await = Some(disc);
        }
        Err(e) => log::warn!("pulsar: host LAN beacon failed to start: {e}"),
    }
}

/// Whether this device is online as a host (between `announce_as_host` and
/// `stop_announcing`): the beacon announces then, unless unattended access is on.
static HOSTING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Whether this device is online as a host (between `go_online` and `go_offline`).
pub(crate) fn is_hosting() -> bool {
    HOSTING.load(std::sync::atomic::Ordering::Relaxed)
}

/// Settings changed the unattended switch: an online host goes silent (on) or announces
/// again (off) at once, not at the next go_online. Desktop parity: `host::refresh_beacon`.
pub(crate) async fn apply_unattended<R: Runtime>(app: &AppHandle<R>, unattended: bool) {
    if !HOSTING.load(std::sync::atomic::Ordering::Relaxed) {
        return;
    }
    if let Some(d) = app.state::<SharedDiscovery>().0.lock().await.as_ref() {
        d.set_paused(unattended);
    }
}

/// Go back to receive-only on the LAN (stop advertising) — called when the host goes
/// offline so the device stops appearing/being reachable to other devices.
pub(crate) async fn stop_announcing<R: Runtime>(app: &AppHandle<R>) {
    HOSTING.store(false, std::sync::atomic::Ordering::Relaxed);
    if let Some(d) = app.state::<SharedDiscovery>().0.lock().await.as_ref() {
        d.set_paused(true);
    }
}

/// Whether the relay this device last registered with advertised E2E-required (v4).
/// Pulsar sessions are always end-to-end encrypted, so this is a UI indicator only.
/// JS: `invoke('relay_e2e_status')` → bool.
#[tauri::command]
pub async fn relay_e2e_status<R: Runtime>(app: AppHandle<R>) -> Result<bool, String> {
    let shared = app.state::<SharedNode>();
    let g = shared.0.lock().await;
    Ok(g.as_ref().map(|i| i.e2e_required).unwrap_or(false))
}

/// Does this device hold an access key for the CONFIGURED relay — i.e. has it already
/// authenticated there? Drives the Settings status line ("This device is authorized"). Reports only
/// the boolean: the key itself never leaves the backend.
/// JS: `invoke('relay_authorized')` → bool.
#[tauri::command]
pub async fn relay_authorized<R: Runtime>(app: AppHandle<R>) -> Result<bool, String> {
    let cfg = crate::config::load_config(&app);
    Ok(cfg.relay_key_for(&cfg.relay).is_some())
}
