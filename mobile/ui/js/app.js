/**
 * app.js — Pulsar Mobile application entry point
 *
 * Exports:
 *   bus  — EventTarget singleton for JS→JS events (bus.emit/on)
 *
 * Boots:
 *   1. i18n (lang detection)
 *   2. config store (initial load from Rust)
 *   3. router (wire bottom-nav + Tauri conn-phase listener for net-pill)
 *   4. screen modules (self-register via registerScreen())
 *   5. session in-session bar wiring
 *   6. touch forwarding (verbatim from original index.html)
 *
 * The import list is the ONLY thing that grows when a new screen or session
 * module is added. No other structural change is needed.
 *
 * JS→JS event bus convention:
 *   bus.emit(name, detail)  — dispatch
 *   bus.on(name, cb)        — subscribe (cb receives detail)
 *   Standard events: 'mode-changed', 'session-started', 'session-ended',
 *                    'session-bg', 'net-transport'
 *
 * W2-shell-glue additions:
 *   - Import screens/connecting.js  (W2-connecting — self-registers)
 *   - Import session/session.js     (W2-session — self-registers + manages lifecycle)
 *   - Pass tauri module to initRouter so it can listen to 'conn-phase'
 *   - After connect_host resolves, emit 'net-transport' so the pill updates
 *   - btnEnd now calls end_session (§2.5) before detach
 */

// Theme first: applies <html data-theme> + native bar style at import, before the
// screens render, so there's no light→dark flash on boot.
import './theme.js';
import { lang, setLang, t, applyI18n } from './i18n.js';
import { getConfig, netmode } from './store/config.js';
import { withRelayAuth } from './relay-auth.js';
import { getPref, setPref } from './store/prefs.js';
import { initRouter, show, premount, setMode, enterSession, exitSession, setNetPill, setNetPillMode } from './router.js';
import * as tauri            from './tauri.js';
import { toast }             from './toast.js';
import { identityChangedId, confirmIdentityChange } from './trust-guard.js';
const { invoke, hasTauri, listen } = tauri;

// Screen modules — each calls registerScreen() at import time
import './screens/connect.js';
import './screens/host.js';
import './screens/settings.js';
import './screens/devices.js';

// Global swipe-down-to-dismiss for every bottom sheet (app-wide, self-installing).
import './sheet-swipe.js';
import { startGamepadNav } from './gamepad-nav.js';
import { isTv } from './tv.js';

// W2 modules — connecting overlay + session lifecycle
// These files are created by W2-connecting and W2-session lanes.
// Guarded with a dynamic import so a missing file degrades gracefully
// rather than blocking the whole boot.
const _importConnecting = import('./screens/connecting.js').catch(() => null);
const _importSession    = import('./session/session.js').catch(() => null);

// Cache the resolved session module so synchronous hot-path code (touch routing)
// can read the live session registry / active slot without re-importing.
let _sessionMod = null;
_importSession.then((m) => { _sessionMod = m; });

// In-session chrome (W3/W5): the overlay menu, the perf HUD / info strip, the
// quality controls and the feature panels. Each self-mounts on import + listens
// for session events — but none of them were ever imported, so the in-session UI
// (overlay, info bar, bandwidth/quality controls) never appeared. overlay.js first
// so its registerCard() is ready when the panels self-register; each guarded so a
// single broken module can't block the session.
const _importOverlay = import('./session/overlay.js').catch(() => null);
_importOverlay.then(() => import('./session/hud.js')).catch(() => null);
_importOverlay.then(() => import('./session/quality.js')).catch(() => null);
_importOverlay.then(() => import('./session/display.js')).catch(() => null);
_importOverlay.then(() => import('./session/audio.js')).catch(() => null);
// Voice calls (call card on every screen + the overlay's "Voice call" card).
_importOverlay.then(() => import('./call.js')).catch(() => null);
_importOverlay.then(() => import('./session/sidechannels.js')).catch(() => null);
_importOverlay.then(() => import('./session/files.js')).catch(() => null);
_importOverlay.then(() => import('./session/keyboard.js')).catch(() => null);
// On-screen touch controller (game mode; toggled from the overlay's Controllers card).
_importOverlay.then(() => import('./session/vpad.js')).catch(() => null);
// Android picture-in-picture ("Small window"): auto-enter on leaving the app, the overlay
// button, overlay UI hidden while in PiP, session end when the PiP window is closed.
_importOverlay.then(() => import('./session/pip.js')).catch(() => null);
// "Only watch" switch for the active session (Stream section; Rust gate in src/watch.rs).
_importOverlay.then(() => import('./session/watch.js')).catch(() => null);
// Says when a file copy ended or was interrupted, on any screen.
import('./copies.js').then((m) => m.watchCopies()).catch(() => null);
// Global connected-controller monitor (toast on connect + the "Controllers" list).
import('./session/gamepad-monitor.js').catch(() => null);

// ---- Event bus ---------------------------------------------------------------

/**
 * Minimal JS→JS event bus backed by a plain EventTarget.
 * Usage:
 *   bus.emit('mode-changed', 'game')
 *   bus.on('mode-changed', (detail) => …)
 */
const _et = new EventTarget();

export const bus = {
	/**
	 * Dispatch a named event with an optional payload.
	 * @param {string} name
	 * @param {*} [detail]
	 */
	emit(name, detail) {
		_et.dispatchEvent(Object.assign(new Event(name), { detail }));
	},
	/**
	 * Subscribe to a named event.
	 * @param {string} name
	 * @param {(detail: any) => void} cb
	 * @returns {() => void} unsubscribe function
	 */
	on(name, cb) {
		const handler = (e) => cb(e.detail);
		_et.addEventListener(name, handler);
		return () => _et.removeEventListener(name, handler);
	},
	// Expose raw EventTarget for modules that need addEventListener directly
	addEventListener: _et.addEventListener.bind(_et),
	removeEventListener: _et.removeEventListener.bind(_et),
};

// ---- Bootstrap ---------------------------------------------------------------

/** Tap the top "P2P → relay" pill → a brief explanation of the auto connection model. */
function wireNetPillInfo() {
	const pill = document.getElementById('net-pill');
	if (!pill) return;
	pill.style.cursor = 'pointer';
	pill.setAttribute('role', 'button');
	pill.addEventListener('click', () => {
		if (document.getElementById('netpill-sheet')) return;
		// Mode-aware: explain what the CURRENTLY-selected network mode actually does,
		// not just the general P2P→relay model. Mode comes from the live config cache.
		const mode = netmode();
		const bodyKey = mode === 'p2p-only'   ? 'm.netpill.bodyP2p'
		              : mode === 'relay-only' ? 'm.netpill.bodyRelay'
		              : 'm.netpill.bodyAuto';
		const backdrop = document.createElement('div');
		backdrop.className = 'sheet-backdrop';
		const sheet = document.createElement('div');
		sheet.className = 'sheet';
		sheet.id = 'netpill-sheet';
		sheet.setAttribute('role', 'dialog');
		sheet.setAttribute('aria-modal', 'true');
		sheet.innerHTML =
			'<div class="sheet-handle"></div>' +
			'<div style="font-size:17px;font-weight:700;margin:2px 2px 8px;">' + t('m.netpill.title') + '</div>' +
			'<div style="font-size:14px;color:var(--text-muted);line-height:1.5;margin:0 2px 14px;">' + t(bodyKey) + '</div>' +
			'<div style="font-size:12.5px;color:var(--text-faint);line-height:1.4;margin:0 2px 18px;">' + t('m.netpill.change') + '</div>' +
			'<button class="btn btn-primary" id="netpill-ok">' + t('m.common.ok') + '</button>';
		document.body.appendChild(backdrop);
		document.body.appendChild(sheet);
		requestAnimationFrame(() => { backdrop.classList.add('open'); sheet.classList.add('open'); });
		const close = () => {
			backdrop.classList.remove('open'); sheet.classList.remove('open');
			setTimeout(() => { backdrop.remove(); sheet.remove(); }, 280);
		};
		backdrop.addEventListener('click', close);
		sheet.querySelector('#netpill-ok').addEventListener('click', close);
	});
}

async function boot() {
	// 1. i18n — already loaded at module parse time; nothing async needed.

	// 2. Config — kick off async load; screens read the cache synchronously.
	getConfig()
		.then(() => setNetPillMode(netmode())) // pill shows the CONFIGURED mode, not a hardcoded label
		.catch(() => { /* non-fatal — falls back to localStorage */ });
	// Settings changed the network mode → reflect it immediately.
	bus.on('netmode-changed', (m) => setNetPillMode(m));
	// Session over → drop the live-transport override, back to the mode label.
	bus.on('session-ended', () => setNetPillMode(netmode()));
	// Language switched → re-render the pill's mode label in the new language.
	window.addEventListener('langchange', () => setNetPillMode(netmode()));

	// 2a. Two-way clipboard sync (Settings → Session) — the Rust watcher starts enabled;
	// tell it the stored choice before any session opens.
	invoke('set_clipboard_sync', { enabled: getPref('clipboardSync') !== false }).catch(() => {});

	// 3. Router — wire bottom-nav + bus listeners + Tauri conn-phase listener.
	// Pass the tauri module so the router can subscribe to 'conn-phase' and
	// update the net-pill with the real transport (Direct / Relay) before auth.
	initRouter(bus, tauri);

	// 3a. App personality (remote / game), chosen from the top-bar toggle and
	// persisted so the app reopens in the last mode. setMode() (router) is the
	// sole writer of body[data-mode]; restore it before the first paint settles.
	// A TV (no touch, no mouse) starts in game mode — the couch interface — until the user
	// picks a mode themselves; `body.tv` gives couch its overscan-safe margins.
	const tv = isTv();
	document.body.classList.toggle('tv', tv);
	const storedMode = (getPref('appMode') ?? (tv ? 'game' : 'remote')) === 'game' ? 'game' : 'remote';
	setMode(storedMode);
	const modeBtn = document.getElementById('mode-toggle');
	modeBtn?.addEventListener('click', () => {
		const next = document.body.dataset.mode === 'game' ? 'remote' : 'game';
		setPref('appMode', next);
		bus.emit('mode-changed', next); // router.setMode() applies it (single writer)
	});

	// 3b. Pre-mount the host screen so its incoming-connection listener
	// (session-request → approval modal) + the approval sheet are live from
	// boot, regardless of which tab is active. Without this the modal only
	// works after the user has opened My Device at least once.
	premount('host');

	// 3c. Pre-mount the connect screen too. initRouter() only marks the boot
	// tab active (it doesn't call mount() for the already-visible .tab.on), so
	// connect's mount() — which wires the form AND starts the relay-health
	// indicator poll — otherwise wouldn't run until the user navigates away and
	// back. Guarded by router (_mounted) so navigating to connect won't re-wire.
	premount('connect');

	// 3d. Couch interface (game mode's full-screen home). Lazy so a module error there
	// can never take the classic UI down with it.
	import('./couch/couch.js').then((m) => m.initCouch()).catch((e) => console.error('[couch] init failed', e));

	// 3d. Translate the static shell (data-i18n in index.html) to the active
	// language, and keep it in sync when the user switches language in Settings.
	// JS-rendered screens (settings/host/devices) translate via their own t()
	// renders; this covers the hardcoded connect screen + in-session bar.
	applyI18n(document);
	window.addEventListener('langchange', () => applyI18n(document));

	// 3e. Net pill (P2P → relay) tap → explain the automatic connection model.
	wireNetPillInfo();

	// 3f. Controller navigation of the whole app UI (D-pad/stick + A/B).
	startGamepadNav();

	// 3g. Update check (GitHub latest release) → top-bar indicator + update sheet
	// (Android only). Guarded like the session modules so it can never block boot.
	import('./update.js').then((m) => m.initUpdate()).catch(() => null);

	// 4. In-session bar wiring.
	wireSessionBar();

	// 5. Touch forwarding (verbatim from original index.html inline script).
	wireTouchForwarding();

	// 6. Wire Tauri 'play-ended' → bus 'play-ended'. session.js listens to the Tauri
	// 'play-ended' directly and, via _dropSlot, is the SOLE driver of the bus
	// 'session-ended' — which it emits only when the LAST live pane ends. Emitting
	// 'session-ended' here on every per-pane play-ended tore down the in-session
	// chrome (and every module that cleans up on 'session-ended') while a sibling
	// split pane was still live.
	listen('play-ended', (payload) => {
		// payload: {slot, reason}
		bus.emit('play-ended', payload);
	}).catch(() => { /* no Tauri — ok */ });

	// 7. The phone's decoder could not keep up: the stream runs one fps rung lower than the
	// session's (fps < userFps), or a later retry put it back (fps === userFps).
	// payload: {slot, fps, userFps}
	listen('play-decode-limit', (p) => {
		if (!p || !p.fps || !p.userFps) return;
		toast(p.fps < p.userFps
			? t('session.decodeLimit', { fps: p.fps, userFps: p.userFps })
			: t('session.decodeRestored', { fps: p.fps }), 4000);
	}).catch(() => { /* no Tauri — ok */ });
}

// ---- In-session control bar --------------------------------------------------

/**
 * Update bar-meta with codec + real transport information.
 * Called after connect_host resolves with a result containing transport.
 * @param {{ codec?: string, mos?: boolean, transport?: string }} result
 */
export function updateBarMeta(result) {
	const barMeta = document.getElementById('bar-meta');
	if (!barMeta || !result) return;
	const codecPart = result.codec ? result.codec.toUpperCase() : '?';
	let transportPart;
	if (result.transport === 'direct') {
		transportPart = t('m.netpill.transportP2p');
	} else if (result.transport === 'relay') {
		transportPart = t('m.netpill.transportRelay');
	} else if (result.mos) {
		transportPart = t('m.bar.session');
	} else {
		transportPart = t('m.netpill.transportP2p');
	}
	barMeta.textContent = codecPart + ' · ' + transportPart;
	// An older Pulsar on the host skipped the post-quantum upgrade: say so.
	if (result.pq === false) toast(t('m.pq.hostOld'), 7000);
	// Also update the net-pill to reflect the real transport
	if (result.transport) {
		setNetPill(result.transport);
		bus.emit('net-transport', result.transport);
	}
}

/**
 * Track the active slot for the current session (used by split / end_session).
 * Set by session.js or connect.js when a session starts.
 */
let _activeSlot = 0;

/** @param {number} slot */
export function setActiveSlot(slot) {
	_activeSlot = slot;
}

function wireSessionBar() {
	let splitActive = false;

	const btnSplit = document.getElementById('btn-split');
	const btnEnd   = document.getElementById('btn-end');

	btnSplit?.addEventListener('click', () => {
		splitActive = true;
		// W5-split will fully wire this; for now delegate to connect.js target
		const idEl = document.getElementById('id');
		const idVal = idEl ? idEl.value.replace(/\D/g, '') : '';
		if (idVal.length === 9) {
			const splitRelay = localStorage.getItem('pulsar.relay') || '';
			withRelayAuth(splitRelay, (creds) => invoke('connect_host', {
				relay:   splitRelay,
				target:  idVal,
				password: '', // host prompts via 'auth-prompt' → OTP sheet if needed
				slot:    1,
				netmode: localStorage.getItem('pulsar.netmode') || 'auto',
				name:    localStorage.getItem('pulsar.name') || '',
				mode:    document.body.dataset.mode || 'remote',
				codec:   localStorage.getItem('pulsar.codec') || 'auto',
				fps:     0,
				bitrateKbps: 0,
				width:   0,
				height:  0,
				quality: 'balanced',
				hdr:     false,
				// The Settings audio-quality pick applies to split panes too.
				audioQuality: getPref('audioQuality') || 'auto',
				...creds,
			})).catch((e) => {
				if (e && e.cancelled) return;
				// A changed host key blocks the pane; the warning lets the user trust the new
				// key explicitly (then tapping split again pins and connects it).
				const changedId = identityChangedId(e);
				if (changedId) { confirmIdentityChange(changedId, splitRelay); return; }
				console.warn('[app] split connect error', e);
			});
		}
	});

	btnEnd?.addEventListener('click', async () => {
		if (!hasTauri) {
			// Dev/browser mode — just clear the in-session state via bus
			splitActive = false;
			bus.emit('session-ended');
			return;
		}
		// Delegate teardown to session.js so the multi-session logic (detach only
		// when it's the last live pane; otherwise release just this slot and switch
		// panes) lives in ONE place. endSession ends session.js's authoritative
		// active slot — app.js's own _activeSlot is not kept in sync across panes.
		const sessionMod = await _importSession;
		if (sessionMod && typeof sessionMod.endSession === 'function') {
			try {
				const slot = sessionMod.activeSlot ? sessionMod.activeSlot() : _activeSlot;
				await sessionMod.endSession(slot);
			} catch (e) {
				console.warn('[app] endSession error', e);
			}
			splitActive = false;
			return;
		}
		// Fallback (session.js unavailable): §2.5 end_session FIRST, then detach.
		try {
			await invoke('end_session', { slot: _activeSlot });
		} catch (e) {
			console.warn('[app] end_session error', e);
		}
		try {
			await invoke('plugin:pulsar-video|detach');
		} catch (e) {
			console.warn('[app] detach error', e);
		}
		splitActive = false;
		bus.emit('session-ended');
	});

	// Expose splitActive getter for touch wiring
	window.__pulsarSplitActive = () => splitActive;
}

// ---- Touch forwarding --------------------------------------------------------
// Verbatim from original index.html inline script; refactored to use
// the splitActive accessor but logic unchanged.

function wireTouchForwarding() {
	// Skip touches that land on Pulsar UI (control bar, FAB, overlay dock/backdrop,
	// touch-mode button, sheets, bottom nav) — otherwise dragging the FAB or tapping
	// the overlay leaks a click/drag to the host (looked like text selection).
	const SKIP_SEL = '.bar, .fab, .overlay-dock, .overlay-backdrop, .touch-mode-btn, .sheet, .sheet-overlay, .sheet-backdrop, nav.bottom';
	const MAX_ZOOM = 4;
	const clamp = (v, lo, hi) => Math.max(lo, Math.min(hi, v));
	const W = () => innerWidth, H = () => innerHeight;

	// Pinch-zoom/pan (AnyDesk/RustDesk-style). Local-only: the host stream is
	// untouched; we magnify the native surface and map touches back to frame coords.
	// State is the video's destination rect on screen, in CSS px (slot 0 only). It's
	// aspect-correct: `vid` (the decoded size, from the native `video-size` event)
	// gives the fit rect; pinch scales it about the gesture's anchor + pans. We send
	// the rect NORMALIZED so the CSS-px webview and device-px native surface agree
	// regardless of devicePixelRatio.
	let vid = { vw: 0, vh: 0 }; // decoded video size, 0 = unknown
	let rect = null;            // {x,y,w,h} CSS px, null until video-size known
	let zfac = 1;               // zoom factor over fit (for the badge + pinch math)
	let pinch = null;           // active 2-finger pinch/pan state (for updatePinch)
	let multi = false;          // ≥2 fingers down at any point this gesture

	// ── Pointer mode (overlay-toggleable, PER PERSONALITY) ──────────────────────
	// 'mouse' = trackpad/relative: a local cursor moves by finger delta, tap=click
	//           at the cursor (precise, AnyDesk default). 'touch' = absolute: the
	//           host pointer follows the finger, tap=click where you touch.
	// Game streaming defaults to TOUCH (direct, Moonlight-style); remote desktop
	// defaults to MOUSE (trackpad + cursor dot). Each personality remembers its own
	// overlay choice under a distinct key — enabling mouse in the game overlay never
	// leaks into remote, and vice-versa.
	const MODE_KEY = 'pulsar.input.mode.v1';           // remote (legacy key)
	const MODE_KEY_GAME = 'pulsar.input.mode.game.v1'; // game
	const inputModeKey = () => (document.body.dataset.mode === 'game' ? MODE_KEY_GAME : MODE_KEY);
	const resolveInputMode = () => {
		try {
			const s = localStorage.getItem(inputModeKey());
			if (s === 'touch' || s === 'mouse') return s;
		} catch (_) {}
		return document.body.dataset.mode === 'game' ? 'touch' : 'mouse';
	};
	let mode = resolveInputMode();
	let cur = null;             // virtual cursor {x,y} CSS px (mouse mode), kept in rect
	let cursorEl = null;

	// ── Host pointer lock (a game grabbed the host's mouse) ─────────────────────
	// The host sends `pointer-lock` {slot, on} when its cursor hides (on) or shows again.
	// While on, absolute positions would spin a raw-input game's camera without end, so
	// one-finger motion goes out as RELATIVE deltas (in both pointer modes), clicks carry
	// no position, the local cursor dot hides and a physical mouse is captured natively
	// (raw deltas via `window.__pulsarCapMouse`). Mirrors the desktop client
	// (`kbdhook::set_pointer_lock`). The host reports only on change, so the state is kept
	// per slot until the session ends (a report can arrive before `session-started`).
	const ptrLocked = [false, false, false, false];
	const lockedAt = (slot) => !!ptrLocked[slot];
	const anyLocked = () => ptrLocked.some(Boolean);

	// Gesture bookkeeping
	const TAP_SLOP = 10, LONG_MS = 480, DBL_MS = 280, TAP_MAX_MS = 600, DRAG_DBL_MS = 250;
	// A double-tap-drag ("tap-and-a-half") or armed long-press grabs the left button
	// after this tiny move (px) — small so fast/short drags engage as a DRAG instead of
	// being misread as a double-click.
	const DRAG_ENGAGE = 3;
	// Double-tap-drag is stricter than the long-press drag above: it is easy to trigger
	// by accident (a quick re-tap that jitters), so the 2nd tap must come within
	// DRAG_DBL_MS and DBL_TAP_NEAR px of the 1st, and only a DBL_DRAG_ENGAGE px move
	// starts the drag.
	const DBL_TAP_NEAR = 32, DBL_DRAG_ENGAGE = 10;
	// A 2nd tap released in place within this many ms = double-click. Held longer or
	// moved = drag (whose button-down is delayed past the OS double-click window, so
	// the drag can never fabricate a double-click).
	const DBL_TAP_MS = 150;

	const PINCH_THRESH = 16, SCROLL_SLOP = 6, REL_SENS = 1.5;
	// Two-finger scroll gain: finger-px/frame → host wheel "pixels" (the host divides by
	// 100 for wheel notches). The old code DIVIDED by 2.4 (→ effective /240: a whole
	// swipe was barely 1 notch). Multiply so a swipe scrolls naturally.
	const SCROLL_GAIN = 12;
	let g1 = null;             // 1-finger: {sx,sy,x,y,t,moved,dragging}
	let g2 = null;             // 2-finger: {d0, mid0, type, lastMid}
	// Two-finger TAP → right click (the trackpad convention). Tracked apart from g2,
	// which is dropped as soon as one finger lifts, while the tap is only decided once
	// both are up: {t, x, y} at the second finger's touchdown; null once it scrolls /
	// zooms, a third finger lands or it is held too long.
	let tap2 = null;
	const TAP2_MAX_MS = 300;
	let longTimer = null;
	let lastTap = null;
	let lastClickSent = null; // {t,fx,fy} — cooldown so the HOST OS can never see two rapid clicks (= its own double-click)

	const inSession = () => hasTauri && document.body.classList.contains('in-session');
	// Input is gated until the FIRST video frame: while "waiting for video" the user
	// shouldn't be able to click/drag the host blindly. Reset on session end.
	let videoReady = false;
	try {
		const { listen } = window.__TAURI__.event;
		listen('play-firstframe', () => { videoReady = true; applyMode(); });
	} catch (_) {}
	if (bus && bus.on) bus.on('session-ended', () => { videoReady = false; applyMode(); });
	// Re-resolve the pointer mode for THIS session's personality (game → touch,
	// remote → mouse, or the per-personality overlay override) — the initial value
	// was read before any session set body[data-mode].
	if (bus && bus.on) bus.on('session-started', () => { mode = resolveInputMode(); applyMode(); });
	// Split touch-routing is active whenever ≥2 sessions are live, regardless of
	// which UI opened the split: the legacy #btn-split set window.__pulsarSplitActive,
	// but the overlay Split card / split.js target picker never did. The native layout
	// stacks the panes top/bottom, so norm() maps the top half → slot 0 and the bottom
	// half → slot 1 to match. Falls back to the legacy flag if the registry isn't up yet.
	const isSplit = () => {
		if (_sessionMod && _sessionMod.registry && _sessionMod.registry.length >= 2) return true;
		return !!(window.__pulsarSplitActive && window.__pulsarSplitActive());
	};
	// A finger on the on-screen controller (vpad.js) is gamepad input: a touch that
	// joins it must not become a pinch / 2-finger gesture on the host either.
	const onPad = (e) => !!(e.touches && [...e.touches].some((t) =>
		t.target && t.target.closest && t.target.closest('.gamepad-layer')));
	const uiBlocked = (e) =>
		document.body.classList.contains('overlay-open') ||
		document.body.classList.contains('fab-dragging') ||
		(e.target && e.target.closest && e.target.closest(SKIP_SEL)) ||
		onPad(e);

	// Aspect-fit rect (zoom factor 1) for the current video + screen, CSS px.
	const fitRect = () => {
		if (!vid.vw || !vid.vh) return null;
		const Wd = W(), Hd = H();
		const s = Math.min(Wd / vid.vw, Hd / vid.vh);
		const w = vid.vw * s, h = vid.vh * s;
		return { x: (Wd - w) / 2, y: (Hd - h) / 2, w, h };
	};
	// Base rect for zoom math. Aspect-fit when the video size is known; otherwise a
	// full-screen fallback so pinch still works (slightly off until `vid` is fetched).
	const baseRect = () => fitRect() || { x: 0, y: 0, w: W(), h: H() };
	// Clamp pan so the video covers the screen where it can (no empty borders beyond
	// the fit); on an axis smaller than the screen (letterbox) it stays centered.
	const clampRect = (r) => {
		const Wd = W(), Hd = H();
		r.x = r.w <= Wd ? (Wd - r.w) / 2 : clamp(r.x, Wd - r.w, 0);
		r.y = r.h <= Hd ? (Hd - r.h) / 2 : clamp(r.y, Hd - r.h, 0);
		return r;
	};
	// B2: the OS fires many touchmove events per animation frame; an invoke on each
	// floods the session (~2×+ the needed traffic) and adds latency. Coalesce the
	// high-frequency move + video-transform sends to ONE of each per frame, keeping
	// only the most recent payload.
	let _pendingMove = null; // latest { slot, x, y } for send_pointer
	let _pendingRel = null;  // summed { slot, dx, dy } for send_pointer_rel (pointer lock)
	// The host injects whole counts: carry the fraction so slow finger moves still add up.
	let relCarry = { x: 0, y: 0 };
	const sendRel = (r) => {
		const x = r.dx + relCarry.x, y = r.dy + relCarry.y;
		const ox = Math.trunc(x), oy = Math.trunc(y);
		relCarry = { x: x - ox, y: y - oy };
		if (ox || oy) invoke('send_pointer_rel', { slot: r.slot, dx: ox, dy: oy }).catch(() => {});
	};
	// Send queued relative motion NOW — before a button, so the click lands where aimed.
	const flushRel = () => { if (_pendingRel) { const r = _pendingRel; _pendingRel = null; sendRel(r); } };
	let _pendingRect = null; // latest { slot, x, y, w, h } for set_video_transform
	let _flushRaf = null;
	const _flushSends = () => {
		_flushRaf = null;
		if (_pendingMove) { const m = _pendingMove; _pendingMove = null; invoke('send_pointer', m).catch(() => {}); }
		flushRel();
		if (_pendingRect) { const r = _pendingRect; _pendingRect = null; invoke('set_video_transform', r).catch(() => {}); }
	};
	const _scheduleFlush = () => { if (_flushRaf === null) _flushRaf = requestAnimationFrame(_flushSends); };
	const queueRel = (slot, dx, dy) => {
		if (_pendingRel && _pendingRel.slot !== slot) flushRel();
		if (!_pendingRel) _pendingRel = { slot, dx: 0, dy: 0 };
		_pendingRel.dx += dx; _pendingRel.dy += dy;
		_scheduleFlush();
	};
	const sendRect = () => {
		if (!rect) return;
		const Wd = W(), Hd = H();
		// B2: queue the latest transform; flushed once per frame by _flushSends.
		_pendingRect = { slot: 0, x: rect.x / Wd, y: rect.y / Hd, w: rect.w / Wd, h: rect.h / Hd };
		_scheduleFlush();
	};
	// Reset to the aspect-fit view (zoom factor 1).
	const setFit = () => { zfac = 1; rect = fitRect(); sendRect(); };

	// A CSS-px screen point → normalized video-content coords, per split slot.
	const norm = (px, py) => {
		if (isSplit()) {
			const Wd = W(), Hd = H(), half = Hd / 2;
			if (py < half) return { slot: 0, x: clamp(px / Wd, 0, 1), y: clamp(py / half, 0, 1) };
			return { slot: 1, x: clamp(px / Wd, 0, 1), y: clamp((py - half) / half, 0, 1) };
		}
		if (rect && rect.w > 0 && rect.h > 0) {
			return { slot: 0, x: clamp((px - rect.x) / rect.w, 0, 1), y: clamp((py - rect.y) / rect.h, 0, 1) };
		}
		return { slot: 0, x: clamp(px / W(), 0, 1), y: clamp(py / H(), 0, 1) };
	};
	// True if a touch lands inside the displayed video rect (so we never drive the
	// host pointer from the letterbox / outside the screen being shared).
	const inRect = (t) => {
		if (!rect || isSplit()) return true;
		return t.clientX >= rect.x && t.clientX <= rect.x + rect.w &&
		       t.clientY >= rect.y && t.clientY <= rect.y + rect.h;
	};
	// Host pointer marker (issue #7, remote mode): while the person AT the host uses their own
	// mouse the host sends `host-pointer` {slot, active, x, y} (x/y < 0 = position unknown) and
	// holds our input back. Mark their pointer "Host" on the video and say why taps don't land.
	// Fades 1.5 s after the idle message. Not in game mode, not in split view.
	(() => {
		if (!hasTauri) return;
		const AMBER = '#ff9830';
		const mark = document.createElement('div');
		mark.setAttribute('aria-hidden', 'true');
		mark.style.cssText = 'position:fixed;left:0;top:0;z-index:60;pointer-events:none;display:none;transition:opacity .3s';
		const ring = document.createElement('div');
		ring.style.cssText = 'position:absolute;left:-11px;top:-11px;width:22px;height:22px;border-radius:50%;border:2px solid ' + AMBER + ';box-sizing:border-box';
		const tag = document.createElement('div');
		tag.style.cssText = 'position:absolute;left:14px;top:14px;padding:3px 7px;border-radius:6px;background:' + AMBER + ';color:#000;font:600 12px/1.2 system-ui,sans-serif;white-space:nowrap';
		mark.append(ring, tag);
		const note = document.createElement('div');
		note.setAttribute('role', 'status');
		note.style.cssText = 'position:fixed;left:50%;top:14px;transform:translateX(-50%);z-index:60;pointer-events:none;display:none;padding:6px 12px;border-radius:8px;border:1px solid ' + AMBER + ';background:rgba(10,11,16,.85);color:#ebe1d2;font:500 12.5px/1.3 system-ui,sans-serif;transition:opacity .3s';
		document.body.append(mark, note);
		let hostName = '';
		let fadeTimer = null;
		const hide = () => { mark.style.display = 'none'; note.style.display = 'none'; };
		const { listen } = window.__TAURI__.event;
		listen('peer-name', (e) => { const p = e.payload || {}; if (p.slot === 0 && p.name) hostName = String(p.name); });
		listen('host-pointer', (e) => {
			const p = e.payload || {};
			if (p.slot !== 0 || isSplit() || document.body.dataset.mode === 'game' || getPref('hostCursor') === false) { hide(); return; }
			clearTimeout(fadeTimer);
			if (!p.active) {
				mark.style.opacity = '0';
				note.style.opacity = '0';
				fadeTimer = setTimeout(hide, 1500);
				return;
			}
			note.textContent = t('m.hostptr.notice');
			note.style.opacity = '1';
			note.style.display = '';
			const r = rect || baseRect();
			if (p.x >= 0 && p.y >= 0 && r && r.w > 0) {
				tag.textContent = hostName ? 'Host · ' + hostName : 'Host';
				mark.style.transform = 'translate(' + (r.x + p.x * r.w) + 'px,' + (r.y + p.y * r.h) + 'px)';
				mark.style.opacity = '1';
				mark.style.display = '';
			} else {
				mark.style.display = 'none';
			}
			// Missed idle message: don't leave it up forever.
			fadeTimer = setTimeout(() => { mark.style.opacity = '0'; note.style.opacity = '0'; fadeTimer = setTimeout(hide, 1500); }, 3000);
		}).catch(() => {});
		if (bus && bus.on) bus.on('session-ended', hide);
	})();
	// The host cannot pass our input to its desktop (`input-unavailable` {slot, reason}: no
	// /dev/uinput access, no Accessibility grant on a Mac, an elevated window in front of a
	// non-elevated Windows host, the control service off on an Android host). Say why instead
	// of leaving a picture that ignores every tap. The host rate-limits these.
	(() => {
		if (!hasTauri) return;
		const REASONS = ['uinput_denied', 'mac_accessibility', 'win_elevated', 'win_secure_desktop', 'android_control_off', 'android_control_missing'];
		const { listen } = window.__TAURI__.event;
		listen('input-unavailable', (e) => {
			const p = e.payload || {};
			const why = REASONS.includes(p.reason) ? p.reason : 'unavailable';
			import('./toast.js')
				.then((m) => m.toast(t('m.input.title') + ': ' + t('m.input.' + why), 7000))
				.catch(() => {});
		}).catch(() => {});
	})();
	// Host pointer lock → relative mode + physical-mouse capture (see `ptrLocked` above).
	(() => {
		if (!hasTauri) return;
		let capOn = false;
		const capHeld = new Set(); // buttons the captured mouse holds down: {slot, button}
		const capSlot = () => { const i = ptrLocked.findIndex(Boolean); return i < 0 ? 0 : i; };
		const releaseHeld = (slot) => {
			for (const k of [...capHeld]) {
				const [s, b] = k.split(':').map(Number);
				if (slot !== undefined && s !== slot) continue;
				capHeld.delete(k);
				invoke('send_button', { slot: s, button: b, down: false }).catch(() => {});
			}
		};
		// Only while a session is live: a lock report can land after the session ended
		// (late data message) and must not grab the mouse on the home screen.
		const syncCapture = () => {
			const want = anyLocked() && inSession();
			if (want === capOn) return;
			capOn = want;
			invoke('plugin:pulsar-video|set_pointer_capture', { on: want }).catch(() => {});
		};
		// Called by the native PointerCapture (Kotlin) for a captured physical mouse:
		// 'm' dx dy = raw counts, 'b' button down(1/0), 'w' dx dy = wheel (100 = 1 notch).
		window.__pulsarCapMouse = (kind, a, b) => {
			if (kind === 'b' && !b) {
				// A release for a button we pressed always goes out, to the slot that got
				// the press, even after the lock / session state moved on (no stuck button).
				const k = [...capHeld].find((x) => x.endsWith(':' + a));
				if (!k) return;
				capHeld.delete(k);
				flushRel();
				invoke('send_button', { slot: Number(k.split(':')[0]), button: a, down: false }).catch(() => {});
				return;
			}
			const slot = capSlot();
			if (!anyLocked() || !inSession()) return;
			if (kind === 'b') {
				if (document.body.classList.contains('overlay-open')) return;
				capHeld.add(slot + ':' + a);
				flushRel();
				invoke('send_button', { slot, button: a, down: true }).catch(() => {});
				return;
			}
			if (document.body.classList.contains('overlay-open')) return;
			if (kind === 'm') queueRel(slot, a, b);
			else if (kind === 'w') invoke('send_scroll', { slot, dx: a, dy: b }).catch(() => {});
		};
		const { listen } = window.__TAURI__.event;
		listen('pointer-lock', (e) => {
			const p = e.payload || {};
			const s = Number(p.slot);
			if (!(s >= 0 && s < ptrLocked.length)) return;
			ptrLocked[s] = !!p.on;
			if (!p.on) releaseHeld(s);
			_pendingRel = null; relCarry = { x: 0, y: 0 };
			syncCapture();
			applyMode();
		}).catch(() => {});
		if (bus && bus.on) bus.on('session-started', () => setTimeout(syncCapture, 0)); // after body.in-session is set
		// One split pane ended while another lives on: forget that slot's lock (a new
		// stream re-reports its own first state) and release what the mouse held there.
		if (bus && bus.on) bus.on('session-slot-ended', (d) => {
			const s = Number(d && d.slot);
			if (!(s >= 0 && s < ptrLocked.length)) return;
			releaseHeld(s);
			ptrLocked[s] = false;
			_pendingRel = null; relCarry = { x: 0, y: 0 };
			syncCapture();
			applyMode();
		});
		if (bus && bus.on) bus.on('session-ended', () => {
			releaseHeld();
			ptrLocked.fill(false);
			_pendingRel = null; relCarry = { x: 0, y: 0 };
			syncCapture();
			applyMode();
		});
	})();

	// B2: queue the move; flushed once per frame by _flushSends (coalesces a burst).
	// Pointer-locked slot: no absolute positions at all (they would spin a game's camera).
	const sendMoveAt  = (px, py) => {
		const p = norm(px, py);
		if (lockedAt(p.slot)) return;
		_pendingMove = { slot: p.slot, x: p.x, y: p.y }; _scheduleFlush();
	};
	const sendClickAt = (px, py, button) => {
		const p = norm(px, py);
		// B2: this sends an explicit pointer position immediately; drop any queued
		// coalesced move so a stale move can't flush after the click's button-up.
		_pendingMove = null;
		flushRel();
		if (!lockedAt(p.slot)) invoke('send_pointer', { slot: p.slot, x: p.x, y: p.y }).catch(() => {});
		invoke('send_button', { slot: p.slot, button, down: true }).catch(() => {});
		invoke('send_button', { slot: p.slot, button, down: false }).catch(() => {});
	};
	// Press OR release one button at a position (no auto-release) — used for
	// hold-to-drag: button DOWN on drag start, pointer moves while held, button UP
	// on release. `down:true` then a series of moves then `down:false` = a drag.
	const sendButtonAt = (px, py, button, down) => {
		const p = norm(px, py);
		// B2: explicit pointer position — drop any queued coalesced move so it can't
		// flush out of order around this button press/release (e.g. drag start/end).
		_pendingMove = null;
		flushRel();
		if (!lockedAt(p.slot)) invoke('send_pointer', { slot: p.slot, x: p.x, y: p.y }).catch(() => {});
		invoke('send_button', { slot: p.slot, button, down }).catch(() => {});
	};

	// ── Virtual cursor (mouse/trackpad mode) ───────────────────────────────────
	const rectCenter  = () => { const r = rect || baseRect(); return { x: r.x + r.w / 2, y: r.y + r.h / 2 }; };
	const clampToRect = (p) => { const r = rect || baseRect(); return { x: clamp(p.x, r.x, r.x + r.w), y: clamp(p.y, r.y, r.y + r.h) }; };
	// One axis of cursor-follow pan: keep the cursor within `[EDGE, screen-EDGE]`;
	// when it pushes past, pan the (zoomed) view by the overflow so the host screen
	// scrolls under it. If the view can't pan further (host edge reached), the
	// leftover pushes the cursor on toward the real screen edge so it can still reach
	// the corner. Returns the new rect-origin + the on-screen cursor position.
	const EDGE_PAN = 44;
	const panAxis = (pos, rpos, size, screen) => {
		// Letterboxed axis (video doesn't fill the screen) → no pan; keep the cursor
		// ON the video so it never enters the black bars / leaves the displayed frame.
		if (size <= screen) return { rpos, cpos: clamp(pos, rpos, rpos + size) };
		const minR = screen - size; // most-negative origin (other extreme is 0)
		if (pos < EDGE_PAN) {
			const ov = EDGE_PAN - pos;
			const np = clamp(rpos + ov, minR, 0);
			return { rpos: np, cpos: clamp(EDGE_PAN - (ov - (np - rpos)), 0, screen) };
		}
		if (pos > screen - EDGE_PAN) {
			const ov = pos - (screen - EDGE_PAN);
			const np = clamp(rpos - ov, minR, 0);
			return { rpos: np, cpos: clamp((screen - EDGE_PAN) + (ov - (rpos - np)), 0, screen) };
		}
		return { rpos, cpos: pos };
	};
	const moveCursor = (p) => {
		if (rect && zfac > 1.001) {
			// Zoomed: cursor stays on-screen, the view pans to follow it (AnyDesk-style).
			const ax = panAxis(p.x, rect.x, rect.w, W());
			const ay = panAxis(p.y, rect.y, rect.h, H());
			const panned = ax.rpos !== rect.x || ay.rpos !== rect.y;
			rect = clampRect({ x: ax.rpos, y: ay.rpos, w: rect.w, h: rect.h });
			cur = { x: ax.cpos, y: ay.cpos };
			if (panned) sendRect();
		} else {
			cur = clampToRect(p);
		}
		if (cursorEl) cursorEl.style.transform = `translate(${cur.x}px, ${cur.y}px)`;
	};
	const ensureCursor = () => {
		if (cursorEl) return;
		cursorEl = document.createElement('div');
		cursorEl.id = 'pulsar-cursor';
		document.body.appendChild(cursorEl);
	};
	// 'cursor-mouse' on <body> gates the cursor's visibility via CSS (hidden when the
	// overlay is open or out of session). Place it at the rect centre when activating.
	const applyMode = () => {
		// Cursor only once the video is up — no floating pointer over the waiting screen.
		// Hidden while the host pointer is locked: the game hid its cursor, deltas aim instead.
		document.body.classList.toggle('cursor-mouse', mode === 'mouse' && videoReady && !lockedAt(0));
		if (mode === 'mouse') { ensureCursor(); if (!cur) cur = rectCenter(); moveCursor(cur); }
	};

	// Brief on-screen zoom level (AnyDesk-style) — also confirms the pinch is detected.
	let zBadge = null, zTimer = null;
	const showZoom = (s) => {
		if (!zBadge) {
			zBadge = document.createElement('div');
			zBadge.id = 'zoom-badge';
			zBadge.style.cssText = 'position:fixed;top:50%;left:50%;transform:translate(-50%,-50%);z-index:99;background:rgba(0,0,0,0.72);color:#fff;font:600 18px/1 system-ui,sans-serif;padding:9px 14px;border-radius:12px;pointer-events:none;opacity:0;transition:opacity .25s';
			document.body.appendChild(zBadge);
		}
		zBadge.textContent = `🔍 ${s.toFixed(1)}×`;
		zBadge.style.opacity = '1';
		clearTimeout(zTimer);
		zTimer = setTimeout(() => { if (zBadge) zBadge.style.opacity = '0'; }, 800);
	};

	const beginPinch = (touches) => {
		if (!vid.vw) fetchVid(); // safety: learn the size if the session-start poll missed it
		const a = touches[0], b = touches[1];
		const d = Math.hypot(a.clientX - b.clientX, a.clientY - b.clientY) || 1;
		const rect0 = rect ? { ...rect } : baseRect();
		return { d0: d, z0: zfac, rect0, mx: (a.clientX + b.clientX) / 2, my: (a.clientY + b.clientY) / 2 };
	};
	const updatePinch = (touches, allowZoom = true) => {
		if (!pinch || !pinch.rect0) return;
		const f = baseRect();
		const a = touches[0], b = touches[1];
		const d = Math.hypot(a.clientX - b.clientX, a.clientY - b.clientY) || 1;
		const mx = (a.clientX + b.clientX) / 2, my = (a.clientY + b.clientY) / 2;
		// Pan mode freezes the zoom: only a real 'zoom' gesture may change it — otherwise
		// natural finger-distance drift during a two-finger pan re-zooms the view.
		const z = allowZoom ? clamp(pinch.z0 * d / pinch.d0, 1, MAX_ZOOM) : pinch.z0;
		const w = f.w * z, h = f.h * z;
		// Keep the frame point under the gesture-start midpoint pinned, and pan with
		// the current midpoint (two-finger drag = pan).
		const u = (pinch.mx - pinch.rect0.x) / pinch.rect0.w;
		const v = (pinch.my - pinch.rect0.y) / pinch.rect0.h;
		rect = clampRect({ x: mx - u * w, y: my - v * h, w, h });
		zfac = z;
		sendRect();
		showZoom(z);
		// Keep the virtual cursor (mouse mode) on the visible video as the view
		// changes — if zooming would leave it outside, pull it in ("comes with the
		// zoom") and move the host pointer to match so the two don't desync.
		if (cur) {
			const Wd = W(), Hd = H();
			const nx = rect.w <= Wd ? clamp(cur.x, rect.x, rect.x + rect.w) : clamp(cur.x, 0, Wd);
			const ny = rect.h <= Hd ? clamp(cur.y, rect.y, rect.y + rect.h) : clamp(cur.y, 0, Hd);
			if (nx !== cur.x || ny !== cur.y) {
				cur = { x: nx, y: ny };
				if (cursorEl) cursorEl.style.transform = `translate(${cur.x}px, ${cur.y}px)`;
				sendMoveAt(cur.x, cur.y);
			}
		}
	};

	addEventListener('touchstart', (e) => {
		if (!inSession() || !videoReady || uiBlocked(e)) return; // gated until first frame
		if (e.touches.length >= 2) {
			// Two fingers → pinch-zoom / pan / scroll. Abort any pending 1-finger gesture.
			g1 = null; clearTimeout(longTimer); longTimer = null;
			multi = true;
			if (isSplit()) { g2 = null; pinch = null; tap2 = null; return; }
			const a = e.touches[0], b = e.touches[1];
			const mid0 = { x: (a.clientX + b.clientX) / 2, y: (a.clientY + b.clientY) / 2 };
			tap2 = e.touches.length === 2 ? { t: Date.now(), x: mid0.x, y: mid0.y } : null;
			g2 = { d0: Math.hypot(a.clientX - b.clientX, a.clientY - b.clientY) || 1, mid0, type: 'none', lastMid: mid0 };
			pinch = beginPinch(e.touches);
			return;
		}
		if (multi) return;
		const t = e.touches[0];
		// Touch (absolute) mode: ignore touches outside the shared screen rect.
		if (mode === 'touch' && !inRect(t)) { g1 = null; return; }
		g1 = { sx: t.clientX, sy: t.clientY, x: t.clientX, y: t.clientY, t: Date.now(), moved: false, dragging: false,
			slot: norm(t.clientX, t.clientY).slot };
		// Tap-and-a-half: a press that closely follows a tap becomes a left-button
		// DRAG as soon as it moves (the standard trackpad gesture; matches the
		// user's "double-click then hold to drag"). No long still-hold needed.
		if (lastTap && (Date.now() - lastTap.t) < DRAG_DBL_MS &&
		    Math.hypot(t.clientX - (lastTap.fx ?? lastTap.x), t.clientY - (lastTap.fy ?? lastTap.y)) < DBL_TAP_NEAR) {
			// 2nd tap of a double-tap: send NOTHING yet — disambiguate by what follows.
			//   release in place → down+up sent on RELEASE = click #2 → double-click
			//   move (>DBL_DRAG_ENGAGE) → button pressed at the start = drag, no wait
			//   hold still → nothing goes to the host, so no accidental double-click
			g1.afterTap = true;
			g1.dblArmed = true;
			g1.dragging = true; // suppress the plain tap-click path on release
			lastTap = null;
		}
		// Long-press → right click.
		clearTimeout(longTimer);
		longTimer = setTimeout(() => {
			longTimer = null;
			if (!g1 || g1.dragging || !inSession()) return;
			// Held in place long enough → ARM a press (no click yet). If the finger
			// now MOVES it becomes a left-button DRAG (e.g. move a window); if it
			// RELEASES without moving it's a right-click. Disambiguated in
			// touchmove (drag start) / touchend (right-click) below.
			g1.armed = true;
			g1.dragging = true; // suppress the normal tap on release
			if (navigator.vibrate) navigator.vibrate(18);
		}, LONG_MS);
		// Absolute mode places the pointer under the finger immediately.
		if (mode === 'touch') sendMoveAt(t.clientX, t.clientY);
	}, { passive: true });

	addEventListener('touchmove', (e) => {
		if (!inSession() || !videoReady) return; // gated until first frame
		if (multi) {
			if (!g2 || e.touches.length < 2) return;
			const a = e.touches[0], b = e.touches[1];
			const d = Math.hypot(a.clientX - b.clientX, a.clientY - b.clientY) || 1;
			const mid = { x: (a.clientX + b.clientX) / 2, y: (a.clientY + b.clientY) / 2 };
			if (g2.type === 'none') {
				const dDist = Math.abs(d - g2.d0);                              // pinch signal
				const dMid  = Math.hypot(mid.x - g2.mid0.x, mid.y - g2.mid0.y); // translation signal
				// Dominant motion wins: a two-finger DRAG (translation) → scroll/pan; only a
				// real PINCH (distance change out-growing the translation) → zoom. (Old code
				// checked zoom first on a fixed 16px delta, so drag jitter latched 'zoom'.)
				if (dDist > PINCH_THRESH && dDist > 1.4 * dMid) g2.type = 'zoom';
				else if (dMid > SCROLL_SLOP && dMid >= dDist) g2.type = 'scroll'; // two-finger drag = ALWAYS scroll (zoomed too; panning stays on pinch/cursor-edge)
			}
			if (g2.type !== 'none') tap2 = null;
			if (g2.type === 'zoom') {
				updatePinch(e.touches);
			} else if (g2.type === 'scroll') {
				const dx = mid.x - g2.lastMid.x, dy = mid.y - g2.lastMid.y;
				invoke('send_scroll', { slot: 0, dx: -(dx * SCROLL_GAIN), dy: -(dy * SCROLL_GAIN) }).catch(() => {});
			}
			g2.lastMid = mid;
			return;
		}
		if (!g1) return;
		const t = e.touches[0];
		if (!g1.moved && Math.hypot(t.clientX - g1.sx, t.clientY - g1.sy) > (g1.armed ? DRAG_ENGAGE : TAP_SLOP)) {
			g1.moved = true; g1.dragging = true; clearTimeout(longTimer); longTimer = null;
		}
		// Armed hold + first movement → press the LEFT button now and keep it down;
		// the moves below then drag (window move / text select) until release.
		// Double-tap-drag: the armed 2nd tap moved → press the LEFT button. CRITICAL:
		// Qt/KWin fire a double-click on the SECOND PRESS within ~400ms of a click, so
		// if this down lands too soon after the tap's click the HOST maximizes/opens
		// (the "phantom double-click"). Schedule the down for ≥450ms after the last
		// sent click; pointer-moves are held until the down goes out, then the drag
		// streams normally. No recent click → down is immediate.
		if (g1.dblArmed && !g1.dragStarted &&
		    Math.hypot(t.clientX - g1.sx, t.clientY - g1.sy) > DBL_DRAG_ENGAGE) {
			g1.dblArmed = false;
			g1.dragStarted = true;
			// Grab point = where the user AIMED at engage time (the local cursor visual
			// keeps moving during the delayed-down wait, so `cur` may drift — snapshot it).
			const downPos = (mode === 'mouse') ? { ...(cur || rectCenter()) } : { x: g1.sx, y: g1.sy };
			const dragDown = () => {
				g1w.waitingDown = false;
				sendButtonAt(downPos.x, downPos.y, 0, true);
				if (navigator.vibrate) try { navigator.vibrate(12); } catch (_) {}
			};
			const g1w = g1;
			const wait = lastClickSent ? Math.max(0, 420 - (Date.now() - lastClickSent.t)) : 0;
			if (wait > 0) {
				g1w.waitingDown = true;
				g1w.downTimer = setTimeout(() => { if (g1 === g1w) dragDown(); }, wait);
			} else {
				dragDown();
			}
		}
		if (g1.armed && !g1.dragStarted && g1.moved) {
			g1.dragStarted = true;
			if (mode === 'mouse') { const c = cur || rectCenter(); sendButtonAt(c.x, c.y, 0, true); }
			else { sendButtonAt(g1.sx, g1.sy, 0, true); }
			if (navigator.vibrate) try { navigator.vibrate(12); } catch (_) {}
		}
		if (g1.waitingDown) {
			// Delayed-down window: nothing goes to the host yet (double-click guard),
			// but keep the LOCAL cursor visual tracking the finger so it doesn't feel
			// frozen; when the down fires the host catches up in one step.
			if (mode === 'mouse') {
				const base = cur || rectCenter();
				moveCursor({ x: base.x + (t.clientX - g1.x) * REL_SENS, y: base.y + (t.clientY - g1.y) * REL_SENS });
			}
			g1.x = t.clientX; g1.y = t.clientY;
			return;
		}
		if (lockedAt(g1.slot)) {
			// Host pointer locked (a game reads raw motion): the finger delta goes out as a
			// relative move in either pointer mode — no cursor, no absolute position.
			queueRel(g1.slot, (t.clientX - g1.x) * REL_SENS, (t.clientY - g1.y) * REL_SENS);
			g1.x = t.clientX; g1.y = t.clientY;
		} else if (mode === 'mouse') {
			// Relative: move the cursor by finger delta (kept inside the rect), drive
			// the host pointer to follow the visible cursor.
			const base = cur || rectCenter();
			moveCursor({ x: base.x + (t.clientX - g1.x) * REL_SENS, y: base.y + (t.clientY - g1.y) * REL_SENS });
			g1.x = t.clientX; g1.y = t.clientY;
			sendMoveAt(cur.x, cur.y);
		} else if (inRect(t)) {
			sendMoveAt(t.clientX, t.clientY);
		}
	}, { passive: true });

	addEventListener('touchend', (e) => {
		if (e.touches.length === 0) {
			clearTimeout(longTimer); longTimer = null;
			if (multi) {
				multi = false; pinch = null; g2 = null;
				// Quick two-finger tap that neither scrolled nor zoomed → right click at the
				// cursor (mouse mode) or between the fingers (touch mode).
				if (tap2 && Date.now() - tap2.t <= TAP2_MAX_MS) {
					const p = mode === 'mouse' ? (cur || rectCenter()) : tap2;
					sendClickAt(p.x, p.y, 1);
					if (navigator.vibrate) try { navigator.vibrate(12); } catch (_) {}
				}
				tap2 = null;
				// Residual zoom lock: after any pinch, zfac rarely lands back at exactly 1,
				// and anything >1.001 classifies every later two-finger drag as 'pan' —
				// scroll becomes unreachable forever. If the gesture ended near fit, snap
				// to fit so two-finger scroll comes back. (Truly zoomed-in stays pan.)
				if (zfac > 1 && zfac < 1.06) setFit();
			}
			else if (g1) {
				const now = Date.now();
				if (g1.dblArmed && !g1.dragStarted) {
						// 2nd tap released in place. Quick (≤DBL_TAP_MS) → click #2 now: with
						// tap 1's click the host OS assembles the double-click on RELEASE.
						// Held longer → nothing (drag intent that never moved).
						if ((now - g1.t) <= DBL_TAP_MS) {
							const px = mode === 'mouse' ? (cur ? cur.x : g1.sx) : g1.sx;
							const py = mode === 'mouse' ? (cur ? cur.y : g1.sy) : g1.sy;
							sendClickAt(px, py, 0);
							// Anchor both guards on this click: a follow-up press-drag delays its
							// down past the OS window, and stray taps stay cooldown-swallowed.
							lastClickSent = { t: now, fx: g1.sx, fy: g1.sy };
							lastTap = { x: px, y: py, fx: g1.sx, fy: g1.sy, t: now };
							if (navigator.vibrate) try { navigator.vibrate([8, 24, 8]); } catch (_) {}
						}
					} else if (g1.dragStarted && g1.waitingDown) {
						// Drag ended before the delayed down ever went out → send nothing.
						clearTimeout(g1.downTimer);
					} else if (g1.dragStarted) {
						// End the hold-drag: release the left button at the cursor/finger.
						if (mode === 'mouse') { const c = cur || rectCenter(); sendButtonAt(c.x, c.y, 0, false); }
						else { sendButtonAt(g1.x, g1.y, 0, false); }
					} else if (g1.armed) {
						// Held in place without moving → right click.
						const rx = mode === 'mouse' ? (cur ? cur.x : g1.sx) : g1.sx;
						const ry = mode === 'mouse' ? (cur ? cur.y : g1.sy) : g1.sy;
						sendClickAt(rx, ry, 1);
					} else if (!g1.dragging && (now - g1.t) < TAP_MAX_MS) {
					const cx = mode === 'mouse' ? (cur ? cur.x : g1.sx) : g1.sx;
					const cy = mode === 'mouse' ? (cur ? cur.y : g1.sy) : g1.sy;
					// Single tap = single left click — but NEVER two rapid clicks to the host:
					// even when the drag-arm window misses (fast/far 2nd tap), a click landing
					// within 500ms & ~120px of the previous one is swallowed, so the host OS
					// cannot assemble a double-click on its own. (Synthetic dbl is removed.)
					lastTap = { x: cx, y: cy, fx: g1.sx, fy: g1.sy, t: now };
					const nearPrev = lastClickSent && (now - lastClickSent.t) < 500 &&
						Math.hypot(g1.sx - lastClickSent.fx, g1.sy - lastClickSent.fy) < 120;
					if (!nearPrev) {
						lastClickSent = { t: now, fx: g1.sx, fy: g1.sy };
						sendClickAt(cx, cy, 0);
					}
				}
				g1 = null;
			}
		} else if (multi && e.touches.length < 2) {
			pinch = null; g2 = null; // pinch needs two fingers; keep `multi` until all lift
		}
	}, { passive: true });

	addEventListener('touchcancel', () => {
		if (g1 && g1.downTimer) clearTimeout(g1.downTimer);
		if (g1 && g1.dragStarted && !g1.waitingDown) { const c = (mode === 'mouse') ? (cur || rectCenter()) : { x: g1.x, y: g1.y }; sendButtonAt(c.x, c.y, 0, false); }
		clearTimeout(longTimer); longTimer = null; g1 = null; g2 = null; pinch = null; multi = false; tap2 = null;
	}, { passive: true });

	// Pointer-mode toggle (from the overlay Display card). Persisted + reflected live.
	if (bus && bus.on) bus.on('input-mode-changed', (m) => {
		mode = (m === 'touch') ? 'touch' : 'mouse';
		try { localStorage.setItem(inputModeKey(), mode); } catch (_) {}
		applyMode();
	});
	applyMode();

	// Learn the decoded video size (slot 0) so zoom/touch-mapping is aspect-correct.
	// PULL model: we poll `get_video_size` after a session starts. (The plugin can't
	// push a `video-size` event — Tauri's plugin `registerListener` is not permitted
	// in this build, so neither global `listen` nor `addPluginListener` works.)
	const parseSize = (detail) => { const m = /^(\d+)x(\d+)$/.exec(detail || ''); return m && +m[1] > 0 ? { vw: +m[1], vh: +m[2] } : null; };
	const fetchVid = async () => {
		if (!hasTauri) return false;
		try {
			const r = await invoke('plugin:pulsar-video|get_video_size', { slot: 0 });
			const s = parseSize(r && r.detail);
			if (s) {
				const changed = s.vw !== vid.vw || s.vh !== vid.vh;
				vid = s;
				if (changed && zfac === 1) setFit(); // refit + populate rect for input mapping
				return true;
			}
		} catch (_) { /* command missing / no surface — fall back to full-screen */ }
		return false;
	};
	let _vidPoll = null;
	const startVidPoll = () => {
		clearInterval(_vidPoll);
		let tries = 0;
		_vidPoll = setInterval(async () => { if (await fetchVid() || ++tries > 40) clearInterval(_vidPoll); }, 250);
	};

	// Reset zoom + cursor + (re)learn the video size when a new session starts.
	if (bus && bus.on) bus.on('session-started', () => {
		zfac = 1; rect = null; vid = { vw: 0, vh: 0 }; cur = null;
		// B2: drop any queued move/transform from the previous session + cancel the
		// pending rAF so a stale send can't land in the new session.
		_pendingMove = null; _pendingRect = null; _pendingRel = null; relCarry = { x: 0, y: 0 };
		if (_flushRaf !== null) { cancelAnimationFrame(_flushRaf); _flushRaf = null; }
		startVidPoll(); applyMode();
	});

	// Rotation / resize → recompute the aspect-fit for the new screen geometry (also
	// keeps the touch→host mapping correct). Debounced; resets an active zoom to fit.
	let _resizeTimer = null;
	const onResize = () => {
		clearTimeout(_resizeTimer);
		_resizeTimer = setTimeout(() => { if (inSession() && vid.vw) setFit(); }, 150);
	};
	addEventListener('resize', onResize, { passive: true });
	addEventListener('orientationchange', onResize, { passive: true });
}

// ---- Expose bus + helpers on window for modules that cannot import app.js ----
// (avoids circular import: app.js → screens → bus → app.js)
window.__pulsarBus = bus;

/**
 * updateBarMeta and setActiveSlot are exposed on window so that connect.js
 * (owned by W2-connect) can call them after connect_host resolves, without
 * creating a circular import back into app.js.
 */
window.__pulsarUpdateBarMeta = updateBarMeta;
window.__pulsarSetActiveSlot = setActiveSlot;

// ---- Run ---------------------------------------------------------------------

if (document.readyState === 'loading') {
	document.addEventListener('DOMContentLoaded', boot);
} else {
	boot();
}
