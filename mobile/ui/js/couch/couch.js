/**
 * couch/couch.js — the couch interface (desktop `CouchShell.svelte` port): a full-screen,
 * game-centric home for game mode. Tabs Home / Library / Devices / Settings; the last game
 * up front with its art behind, "Continue playing", favorites, every device's games from
 * memory (couch/store.js), a game page, library search. Touch and pad (gamepad-nav.js
 * hooks: LB/RB tabs, B back, the focused tile drives the hero).
 *
 * Shown while body[data-mode=game] and the `couchUi` pref is on (default), hidden during a
 * stream. The classic Settings section is moved in for the Settings tab and moved back out.
 */

import { t, lang } from '../i18n.js';
import { invoke } from '../tauri.js';
import { getPref } from '../store/prefs.js';
import { relay, netmode, deviceName } from '../store/config.js';
import { withRelayAuth, relayRefusalText } from '../relay-auth.js';
import { identityChangedId, confirmIdentityChange } from '../trust-guard.js';
import { premount } from '../router.js';
import { setNavHooks, padFocus, padCurrent, padBack } from '../gamepad-nav.js';
import { peerEvents, gameHistoryPeers, savedPeers, normalizeId, fmtPeerId, allPeers } from '../store/peers.js';
import { doConnect, canConnectTarget, isAddr, fmtTarget } from '../screens/connect.js';
import {
	couch, couchEvents, saveLibrary, libraryOf, artFor, ago, playTimeLabel,
	isFav, toggleFav, forgetRecentGame,
} from './store.js';

const TABS = ['home', 'library', 'devices', 'settings'];

const S = {
	tab: 'home',
	/** Device page: { id, name } */
	page: null,
	/** Game page: a game object */
	game: null,
	query: '',
	selKey: '',
	busy: {},
	errors: {},
	connectOpen: false,
};

let root = null;
let stage = null;
let shown = false;
let clockTimer = 0;
let battery = null;

// ---- helpers ---------------------------------------------------------------------------

const esc = (s) => String(s ?? '').replace(/[&<>"']/g, (c) => ({ '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;', "'": '&#39;' })[c]);

const ICON = {
	play: '<path d="M7 5v14l12-7z" fill="currentColor" stroke="none"/>',
	library: '<path d="M4 4v16M9 4v16M14 5l5 15"/>',
	star: '<path d="M12 3.5l2.6 5.3 5.9.9-4.3 4.1 1 5.8L12 16.9l-5.2 2.7 1-5.8-4.3-4.1 5.9-.9z"/>',
	x: '<path d="M6 6l12 12M18 6L6 18"/>',
	plus: '<path d="M12 5v14M5 12h14"/>',
	monitor: '<rect x="3" y="4" width="18" height="12" rx="2"/><path d="M8 20h8M12 16v4"/>',
	home: '<path d="M4 11l8-7 8 7v9h-5v-6H9v6H4z"/>',
	refresh: '<path d="M20 12a8 8 0 1 1-2.3-5.6M20 4v5h-5"/>',
	search: '<circle cx="11" cy="11" r="7"/><path d="M20 20l-3.5-3.5"/>',
	back: '<path d="M15 18l-6-6 6-6"/>',
	gamepad: '<path d="M6 12h4M8 10v4M15 13h.01M18 11h.01"/><rect x="2" y="6" width="20" height="12" rx="6"/>',
	connect: '<path d="M13 5l7 7-7 7M4 12h15"/>',
};
const icon = (n, size = 20) =>
	`<svg width="${size}" height="${size}" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">${ICON[n] || ''}</svg>`;

const initials = (s) => String(s || '?').split(/\s+/).map((w) => w[0]).filter(Boolean).slice(0, 2).join('').toUpperCase();

function peerOf(id) {
	const nid = normalizeId(id);
	return allPeers().find((p) => p.id === nid);
}
const devName = (id) => {
	const p = peerOf(id);
	return (p && p.name) || (isAddr(id) ? id : fmtPeerId(id));
};

/** Every device the couch knows: game history, saved devices, stored libraries. */
function devices() {
	const order = new Map();
	const bump = (id, at) => {
		const nid = normalizeId(id);
		if (!nid) return;
		order.set(nid, Math.max(order.get(nid) || 0, at || 0));
	};
	for (const p of gameHistoryPeers()) bump(p.id, p.gameConnected || 0);
	for (const r of couch.recent) bump(r.target, r.at);
	for (const p of savedPeers()) bump(p.id, p.lastConnected || 0);
	for (const id of Object.keys(couch.libs)) bump(id, 1);
	return [...order.entries()]
		.sort((a, b) => b[1] - a[1])
		.map(([id]) => {
			const p = peerOf(id);
			const lib = couch.libs[id];
			const img = (p && p.image && !String(p.image).startsWith('icon:') ? p.image : '') || (lib && lib.desktopImg) || (p && p.avatar) || '';
			return { id, name: devName(id), img, count: lib ? lib.games.length : null };
		});
}

const gameObj = (target, gameId, title, extra = {}) => ({
	key: normalizeId(target) + '|' + gameId,
	target: normalizeId(target),
	gameId,
	title,
	deviceName: devName(target),
	img: artFor(target, gameId),
	at: 0,
	playMs: 0,
	...extra,
});

const recents = () => couch.recent.slice(0, 14).map((r) => gameObj(r.target, r.gameId, r.title, { at: r.at, playMs: r.playMs }));
const favGames = () => couch.favs.map((f) => {
	const r = couch.recent.find((x) => x.target === f.target && x.gameId === f.gameId);
	return gameObj(f.target, f.gameId, f.title, { at: r ? r.at : 0, playMs: r ? r.playMs : 0 });
});

/** A device's games in the couch order: console "continue", its home screen, the whole screen, the rest. */
function deviceGames(id) {
	const lib = libraryOf(id);
	if (!lib) return [];
	const whole = gameObj(id, '', lib.consoleHome ? t('gaming.consoleScreen') : t('gaming.desktop'));
	const home = lib.consoleHome ? [gameObj(id, 'desktop', t('gaming.homeScreen'))] : [];
	const games = lib.games.map((g) => gameObj(id, g.id, g.title || g.id, {
		badge: g.kind === 'console-continue' ? t('gaming.continue') : g.kind === 'game-running' ? t('gaming.running') : '',
	}));
	const cont = games.filter((g) => g.badge === t('gaming.continue'));
	const rest = games.filter((g) => g.badge !== t('gaming.continue'));
	return [...cont, ...home, whole, ...rest];
}

// ---- host lists ------------------------------------------------------------------------

const inflight = new Map();
function fetchLib(id) {
	id = normalizeId(id) || id;
	if (inflight.has(id)) return inflight.get(id);
	S.busy[id] = true;
	delete S.errors[id];
	render();
	const p = withRelayAuth(relay(), (creds) => invoke('list_remote_games', {
		relay: relay(), target: id, password: '', netmode: netmode(), name: deviceName(), ...creds,
	}))
		.then((list) => { if (Array.isArray(list)) saveLibrary(id, list); })
		.catch(async (e) => {
			if (e && e.cancelled) return;
			const changedId = identityChangedId(e);
			if (changedId) {
				if (await confirmIdentityChange(changedId, relay())) { inflight.delete(id); return fetchLib(id); }
				return;
			}
			S.errors[id] = relayRefusalText(e) ?? String(e && e.message ? e.message : e);
		})
		.finally(() => { S.busy[id] = false; inflight.delete(id); render(); });
	inflight.set(id, p);
	return p;
}

// ---- actions ---------------------------------------------------------------------------

function play(g) {
	doConnect(g.target, 0, 'game', g.gameId);
}
function openDevice(id) {
	S.page = { id: normalizeId(id) || id, name: devName(id) };
	S.game = null;
	render(true);
	fetchLib(S.page.id);
}
let gameReturnKey = '';
function openGame(g) {
	const cur = padCurrent();
	gameReturnKey = (cur && cur.dataset && cur.dataset.k) || '';
	S.game = g;
	render(true);
}
function closeGame() {
	S.game = null;
	render();
	if (gameReturnKey) focusKey(gameReturnKey);
}
function goTab(tab) {
	S.connectOpen = false;
	S.page = null;
	S.game = null;
	S.selKey = '';
	S.tab = tab;
	render(true);
}

/** Something for B / Back to close (else the Android back button keeps its default). */
function canBack() {
	return S.connectOpen || !!S.game || !!S.page || (S.tab === 'library' && !!S.query) || S.tab !== 'home'
		|| !!document.querySelector('.sheet.open, .sheet-backdrop.open, .overlay-backdrop.open, .sheet-overlay.open');
}

// Android back button / TV remote Back: while the couch has a layer to close, it goes to the
// pad's B (`padBack`); on the couch home it is left to Android (the app goes to the
// background). Tauri delivers the button only while a listener is registered.
let backListener = null;
let backWanted = false;
function syncBack() {
	const want = shown && canBack();
	if (want === backWanted) return;
	backWanted = want;
	const core = window.__TAURI__ && window.__TAURI__.core;
	if (!core || !core.addPluginListener) return;
	if (want) {
		core.addPluginListener('app', 'back-button', () => padBack()).then((l) => {
			if (backWanted && !backListener) backListener = l;
			else l.unregister();
		}).catch(() => {});
	} else if (backListener) {
		const l = backListener;
		backListener = null;
		l.unregister().catch?.(() => {});
	}
}

/** B: the innermost layer closes. False = nothing left (stay on Home). */
function back() {
	if (S.connectOpen) { closeConnect(); return true; }
	if (S.game) { closeGame(); return true; }
	if (S.page) { S.page = null; render(true); return true; }
	if (S.tab === 'library' && S.query) { S.query = ''; render(true); return true; }
	if (S.tab !== 'home') { goTab('home'); return true; }
	return false;
}

// ---- connect by ID (a couch page, not a pop-up) ----------------------------------------

let connectVal = '';
let connectReturn = '';

function openConnect() {
	const cur = padCurrent();
	connectReturn = cur && cur.dataset ? cur.dataset.k || '' : '';
	connectVal = '';
	S.game = null;
	S.connectOpen = true;
	render(true);
	const input = document.getElementById('couch-connect-id');
	if (input && !padCurrent()) setTimeout(() => input.focus(), 0);
}
function closeConnect() {
	S.connectOpen = false;
	render(true);
	if (connectReturn) focusKey(connectReturn);
}
function connectGo() {
	const raw = connectVal.trim();
	const v = isAddr(raw) ? raw : raw.replace(/\D/g, '');
	const err = document.getElementById('couch-connect-err');
	if (!canConnectTarget(v)) { if (err) err.textContent = t('home.idOrIp'); return; }
	S.connectOpen = false;
	openDevice(v);
}
/** The keypad edits the ID box in place (no repaint: the pad keeps its key). */
function connectKey(k) {
	const input = document.getElementById('couch-connect-id');
	if (!input) return;
	const digits = isAddr(connectVal) ? connectVal : connectVal.replace(/\s/g, '');
	const next = k === 'del' ? digits.slice(0, -1) : digits + k;
	connectVal = fmtTarget(next);
	input.value = connectVal;
	const err = document.getElementById('couch-connect-err');
	if (err) err.textContent = '';
	syncConnectGo();
}
function syncConnectGo() {
	const go = document.getElementById('couch-connect-go');
	const raw = connectVal.trim();
	if (go) go.disabled = !canConnectTarget(isAddr(raw) ? raw : raw.replace(/\D/g, ''));
}

function connectHtml() {
	const keys = ['1', '2', '3', '4', '5', '6', '7', '8', '9', '.', '0', ':'];
	return {
		bg: '',
		html: `<div class="cconnect">
			<div class="cc-left">
				<span class="eyebrow">${esc(t('couch.connectSub'))}</span>
				<h1>${esc(t('couch.connect'))}</h1>
				<input class="cc-id" id="couch-connect-id" data-k="cc-id" inputmode="text" autocomplete="off" spellcheck="false" placeholder="000 000 000" value="${esc(connectVal)}" />
				<div class="cerr" id="couch-connect-err"></div>
				<div class="actions">
					<button class="cbtn primary" id="couch-connect-go" data-act="connect-go" data-k="cc-go">${icon('connect', 18)}${esc(t('couch.loadGames'))}</button>
				</div>
			</div>
			<div class="cc-pad" role="group" data-navside>
				${keys.map((k) => `<button class="cc-key" data-act="ckey" data-v="${k}" data-k="ck-${k}">${k}</button>`).join('')}
				<button class="cc-key wide" data-act="ckey" data-v="del" data-k="ck-del" data-navdelete>${icon('x', 16)}${esc(t('couch.backspace'))}</button>
			</div>
		</div>`,
		all: [],
	};
}

// ---- markup ----------------------------------------------------------------------------

function tile(g, { size = 'md', sub = '', act = 'game', k = g.key, iconName = '' } = {}) {
	const ic = iconName || (g.gameId === '' ? 'monitor' : g.gameId === 'desktop' ? 'home' : '');
	const pic = g.img
		? `<img src="${esc(g.img)}" alt="" loading="lazy" decoding="async" />`
		: ic ? `<span class="mark">${icon(ic, 26)}</span>` : `<span class="mark">${esc(initials(g.title))}</span>`;
	return `<button class="ctile ${size}" data-act="${act}" data-k="${esc(k)}">
		${pic}
		${g.badge ? `<span class="badge">${esc(g.badge)}</span>` : ''}
		<span class="foot"><span class="name">${esc(g.title)}</span>${sub ? `<span class="sub">${esc(sub)}</span>` : ''}</span>
	</button>`;
}

function shelf(title, items, extraHead = '') {
	return `<section class="row"><div class="rhead"><h2>${esc(title)}</h2>${extraHead}</div><div class="shelf">${items.join('')}</div></section>`;
}

function heroHome(sel) {
	if (!sel) {
		return `<span class="eyebrow">${esc(t('gaming.eyebrow'))}</span>
			<h1>${esc(t('couch.welcome'))}</h1>
			<span class="meta">${esc(t('couch.welcomeSub'))}</span>
			<div class="actions"><button class="cbtn primary" data-act="connect" data-k="connect">${icon('connect', 18)}${esc(t('couch.connect'))}</button></div>`;
	}
	const pt = playTimeLabel(sel.playMs);
	return `<span class="eyebrow">${esc(sel.deviceName)}</span>
		<h1>${esc(sel.title)}</h1>
		<span class="meta">${sel.at ? esc(t('couch.played', { when: ago(sel.at, lang) })) : ''}${pt ? ' · ' + esc(pt) : ''}</span>
		<div class="actions">
			<button class="cbtn primary" data-act="play-sel" data-k="hero-play">${icon('play', 18)}${esc(t('couch.play'))}</button>
			<button class="cbtn" data-act="device" data-id="${esc(sel.target)}" data-k="hero-dev">${icon('library', 18)}${esc(t('couch.deviceGames', { name: sel.deviceName }))}</button>
		</div>`;
}

function homeHtml() {
	const rec = recents();
	const favs = favGames();
	const all = [...rec, ...favs.map((f) => ({ ...f, key: 'f:' + f.key }))];
	const sel = all.find((g) => g.key === S.selKey) || rec[0];
	const devs = devices();
	return {
		bg: sel ? sel.img : '',
		html: `<div class="chome">
			<section class="hero" data-hero>${heroHome(sel)}</section>
			${rec.length ? shelf(t('couch.continue'), rec.map((g) => tile(g, { size: 'lg', sub: g.deviceName }))) : ''}
			${favs.length ? shelf(t('couch.favorites'), favs.map((g) => tile({ ...g, key: 'f:' + g.key }, { sub: g.deviceName }))) : ''}
			${shelf(t('couch.yourDevices'), [
				...devs.map((d) => tile({ key: 'd:' + d.id, title: d.name, img: d.img, gameId: '' }, {
					act: 'device', sub: d.count == null ? t('couch.notLoaded') : t('couch.gamesCount', { n: d.count }), iconName: 'monitor',
				}).replace('data-act="device"', `data-act="device" data-id="${esc(d.id)}"`)),
				tile({ key: 'connect', title: t('couch.connect'), img: '', gameId: '' }, { act: 'connect', sub: t('couch.connectSub'), iconName: 'plus' }),
			])}
		</div>`,
		all,
	};
}

const fold = (s) => String(s).toLocaleLowerCase(lang).normalize('NFD').replace(/\p{M}/gu, '').replace(/ı/g, 'i');

function libraryHtml() {
	const devs = devices();
	const rows = devs.map((d) => ({ d, games: deviceGames(d.id), lib: libraryOf(d.id) }));
	const allGames = rows.flatMap((r) => r.games);
	const favs = favGames().map((f) => ({ ...f, key: 'f:' + f.key }));
	const words = fold(S.query).split(/\s+/).filter(Boolean);
	let hits = null;
	if (words.length) {
		const pool = [...allGames, ...favs.filter((f) => !allGames.some((g) => 'f:' + g.key === f.key))];
		hits = pool.filter((g) => { const s = fold(g.title + ' ' + g.deviceName); return words.every((w) => s.includes(w)); });
	}
	const all = [...(hits || allGames), ...favs];
	const sel = all.find((g) => g.key === S.selKey) || (hits || allGames)[0];
	let body = '';
	if (hits) {
		body = `<section class="row"><div class="rhead"><h2>${esc(t('couch.results', { n: hits.length }))}</h2></div>
			${hits.length ? `<div class="grid">${hits.map((g) => tile(g, { sub: g.deviceName })).join('')}</div>` : `<div class="empty">${esc(t('couch.noResults'))}</div>`}</section>`;
	} else {
		if (favs.length) body += shelf(t('couch.favorites'), favs.map((g) => tile(g, { sub: g.deviceName })));
		if (!rows.length) body += `<div class="empty">${esc(t('couch.noDevices'))}</div>`;
		for (const r of rows) {
			const count = r.lib
				? esc(t('couch.gamesCount', { n: r.lib.games.length })) + ' · ' + esc(t('couch.updated', { when: ago(r.lib.at, lang) }))
				: esc(t('couch.notLoaded'));
			const head = `<span class="count">${count}</span>
				<button class="rbtn${S.busy[r.d.id] ? ' spin' : ''}" data-act="refresh" data-id="${esc(r.d.id)}" data-k="r:${esc(r.d.id)}" aria-label="${esc(t('couch.refresh'))}">${icon('refresh', 15)}</button>
				<button class="rbtn wide" data-act="device" data-id="${esc(r.d.id)}" data-k="o:${esc(r.d.id)}">${esc(t('couch.open'))}</button>`;
			const items = r.games.length
				? r.games.map((g) => tile(g))
				: [tile({ key: 'l:' + r.d.id, title: t('couch.loadGames'), img: '', gameId: '' }, { act: 'refresh', sub: r.d.name, iconName: 'refresh' })
					.replace('data-act="refresh"', `data-act="refresh" data-id="${esc(r.d.id)}"`)];
			body += shelf(r.d.name, items, head);
			if (S.errors[r.d.id]) body += `<div class="err">${esc(S.errors[r.d.id])}</div>`;
		}
	}
	return {
		bg: sel ? sel.img : '',
		html: `<div class="clib">
			<header class="lhead" data-hero>${libHero(sel)}</header>
			<label class="search${S.query ? ' has' : ''}">${icon('search', 18)}
				<input type="search" id="couch-q" value="${esc(S.query)}" placeholder="${esc(t('couch.searchPh'))}" aria-label="${esc(t('couch.search'))}" autocomplete="off" spellcheck="false" />
			</label>
			<div data-results>${body}</div>
		</div>`,
		all,
	};
}
const libHero = (sel) => sel
	? `<span class="eyebrow">${esc(sel.deviceName)}</span><h1>${esc(sel.title)}</h1>`
	: `<h1>${esc(t('couch.library'))}</h1>`;

function devicesHtml() {
	const devs = devices();
	return {
		bg: '',
		html: `<div class="clib"><header class="lhead"><h1>${esc(t('devices.title'))}</h1></header>
			<div class="grid">${devs.map((d) => tile({ key: 'd:' + d.id, title: d.name, img: d.img, gameId: '' }, {
				act: 'device', sub: d.count == null ? t('couch.notLoaded') : t('couch.gamesCount', { n: d.count }), iconName: 'monitor',
			}).replace('data-act="device"', `data-act="device" data-id="${esc(d.id)}"`)).join('')}
			${tile({ key: 'connect', title: t('couch.connect'), img: '', gameId: '' }, { act: 'connect', sub: t('couch.connectSub'), iconName: 'plus' })}</div>
			${devs.length ? '' : `<div class="empty">${esc(t('couch.noDevices'))}</div>`}
		</div>`,
		all: [],
	};
}

function pageHtml() {
	const id = S.page.id;
	const games = deviceGames(id);
	const lib = libraryOf(id);
	let body;
	if (games.length) body = `<div class="grid">${games.map((g) => tile(g)).join('')}</div>`;
	else if (S.busy[id]) body = `<div class="empty"><span class="spinner"></span></div>`;
	else body = `<div class="empty">${esc(S.errors[id] || t('couch.notLoaded'))}</div>
		<div class="actions"><button class="cbtn" data-act="refresh" data-id="${esc(id)}" data-k="p-retry">${icon('refresh', 18)}${esc(t('couch.loadGames'))}</button></div>`;
	return {
		bg: lib ? lib.desktopImg : '',
		html: `<div class="clib">
			<header class="phead">
				<button class="rbtn round" data-act="back" data-k="p-back" aria-label="${esc(t('couch.hintBack'))}">${icon('back', 20)}</button>
				<h1>${esc(S.page.name)}</h1>
				<button class="rbtn round${S.busy[id] ? ' spin' : ''}" data-act="refresh" data-id="${esc(id)}" data-k="p-refresh" aria-label="${esc(t('couch.refresh'))}">${icon('refresh', 18)}</button>
			</header>
			${lib ? `<div class="count pcount">${esc(t('couch.gamesCount', { n: lib.games.length }))} · ${esc(t('couch.updated', { when: ago(lib.at, lang) }))}</div>` : ''}
			${games.length && S.errors[id] ? `<div class="err">${esc(S.errors[id])}</div>` : ''}
			${body}
		</div>`,
		all: games,
	};
}

function gameHtml() {
	const g = S.game;
	const r = couch.recent.find((x) => x.target === g.target && x.gameId === g.gameId);
	const at = r ? r.at : g.at;
	const pt = playTimeLabel(r ? r.playMs : g.playMs);
	const fav = isFav(g.target, g.gameId);
	return {
		bg: g.img,
		html: `<div class="cgame">
			<span class="eyebrow">${esc(g.deviceName)}</span>
			<h1>${esc(g.title)}</h1>
			<div class="facts">
				${at ? `<span><b>${esc(t('couch.lastPlayed'))}</b>${esc(ago(at, lang))}</span>` : ''}
				${pt ? `<span><b>${esc(t('couch.playTime'))}</b>${esc(pt)}</span>` : ''}
			</div>
			<div class="actions">
				<button class="cbtn primary" data-act="play-game" data-k="g-play">${icon('play', 18)}${esc(t('couch.play'))}</button>
				<button class="cbtn icon${fav ? ' on' : ''}" data-act="fav" data-k="g-fav" aria-pressed="${fav}" aria-label="${esc(t(fav ? 'couch.unfav' : 'couch.fav'))}">${icon('star', 20)}</button>
				<button class="cbtn" data-act="device" data-id="${esc(g.target)}" data-k="g-dev">${icon('library', 18)}${esc(t('couch.deviceGames', { name: g.deviceName }))}</button>
				${r ? `<button class="cbtn icon" data-act="forget" data-k="g-forget" aria-label="${esc(t('couch.forget'))}">${icon('x', 20)}</button>` : ''}
			</div>
		</div>`,
		all: [],
	};
}

// ---- render ----------------------------------------------------------------------------

let lastAll = [];
let settingsHome = null; // where #t-settings lives outside couch: { parent, next }

function placeSettings(inCouch) {
	const sec = document.getElementById('t-settings');
	if (!sec) return;
	if (inCouch) {
		if (!settingsHome) settingsHome = { parent: sec.parentNode, next: sec.nextSibling, on: sec.classList.contains('on') };
		premount('settings');
		sec.classList.add('on');
		stage.appendChild(sec);
	} else if (settingsHome && sec.parentNode !== settingsHome.parent) {
		settingsHome.parent.insertBefore(sec, settingsHome.next);
		sec.classList.toggle('on', settingsHome.on);
		settingsHome = null;
	}
}

/** Repaint the stage. `fresh` = a new screen: the pad goes to its first item. */
function render(fresh = false) {
	if (!root || !shown) return;
	const cur = padCurrent();
	const keepKey = !fresh && cur && root.contains(cur) && cur.dataset ? cur.dataset.k : '';
	const keepQ = document.activeElement && document.activeElement.id === 'couch-q';

	root.querySelectorAll('.ctab').forEach((b) => b.classList.toggle('on', b.dataset.tab === S.tab && !S.page && !S.game && !S.connectOpen));

	const settings = S.tab === 'settings' && !S.page && !S.game && !S.connectOpen;
	if (!settings) placeSettings(false);
	let view;
	if (S.connectOpen) view = connectHtml();
	else if (S.game) view = gameHtml();
	else if (S.page) view = pageHtml();
	else if (S.tab === 'home') view = homeHtml();
	else if (S.tab === 'library') view = libraryHtml();
	else if (S.tab === 'devices') view = devicesHtml();
	else view = { bg: '', html: '', all: [] };
	lastAll = view.all;
	root.classList.toggle('settings', settings);

	if (settings) {
		[...stage.children].forEach((c) => { if (c.id !== 't-settings') c.remove(); });
		placeSettings(true);
	} else {
		stage.innerHTML = view.html;
	}
	backdrop(view.bg);

	if (keepQ) {
		const q = document.getElementById('couch-q');
		if (q) { q.focus(); q.setSelectionRange(q.value.length, q.value.length); }
	}
	if (S.connectOpen) syncConnectGo();
	if (keepKey) focusKey(keepKey);
	else if (fresh && padCurrent()) firstFocus();
	syncBack();
}

/** Keep the pad's place across a repaint (touch use has no pad focus to keep). */
function focusKey(k) {
	const el = root && [...root.querySelectorAll('[data-k]')].find((e) => e.dataset.k === k);
	if (el && padCurrent()) padFocus(el);
}
function firstFocus() {
	const el = stage.querySelector('.cbtn.primary, .ctile, .cbtn, button, input');
	if (el) padFocus(el);
}

/** The focused tile drives the hero (Home / Library) without a full repaint. */
function onPadFocus(e) {
	const el = e.target;
	if (!el || !el.dataset || !el.classList.contains('ctile') || S.game || S.page) return;
	if (S.tab !== 'home' && S.tab !== 'library') return;
	const g = lastAll.find((x) => x.key === el.dataset.k);
	if (!g) return;
	S.selKey = g.key;
	const hero = stage.querySelector('[data-hero]');
	if (hero) hero.innerHTML = S.tab === 'home' ? heroHome(g) : libHero(g);
	backdrop(g.img);
}

// Art too small to fill the screen (an icon) never stretches: the plain backdrop shows.
const bigArt = new Map();
let bgWanted = '';
function backdrop(img) {
	bgWanted = img || '';
	const el = root.querySelector('.cbg');
	const set = (src) => {
		el.style.backgroundImage = src ? `url("${src.replace(/"/g, '%22')}")` : '';
		el.classList.toggle('on', !!src);
	};
	if (!img) { set(''); return; }
	const known = bigArt.get(img);
	if (known !== undefined) { set(known ? img : ''); return; }
	const im = new Image();
	im.onload = () => {
		const big = !img.endsWith('.svg') && im.naturalWidth >= 480;
		bigArt.set(img, big);
		if (bgWanted === img) set(big ? img : '');
	};
	im.onerror = () => bigArt.set(img, false);
	im.src = img;
}

// ---- shell -----------------------------------------------------------------------------

function build() {
	root = document.createElement('div');
	root.id = 'couch';
	root.innerHTML = `
		<div class="cbg" aria-hidden="true"></div>
		<div class="cshade" aria-hidden="true"></div>
		<header class="ctop">
			<nav class="ctabs" role="tablist">
				<span class="bump">LB</span>
				${TABS.map((x) => `<button class="ctab" data-tab="${x}" data-k="tab:${x}">${esc(t('couch.tab.' + x))}</button>`).join('')}
				<span class="bump">RB</span>
			</nav>
			<div class="cright">
				<span class="cbatt" hidden></span>
				<span class="cclock"></span>
				<button class="rbtn round" data-act="leave" data-k="leave" aria-label="${esc(t('couch.leaveGaming'))}" title="${esc(t('couch.leaveGaming'))}">${icon('gamepad', 18)}</button>
			</div>
		</header>
		<div class="cstage" data-scroll></div>`;
	stage = root.querySelector('.cstage');
	document.body.appendChild(root);

	root.addEventListener('click', onClick);
	root.addEventListener('gpfocus', onPadFocus);
	root.addEventListener('keydown', (e) => {
		if (e.target.id === 'couch-connect-id' && e.key === 'Enter') { e.preventDefault(); connectGo(); }
	});
	root.addEventListener('input', (e) => {
		if (e.target.id === 'couch-connect-id') {
			connectVal = e.target.value;
			const err = document.getElementById('couch-connect-err');
			if (err) err.textContent = '';
			syncConnectGo();
			return;
		}
		if (e.target.id !== 'couch-q') return;
		S.query = e.target.value;
		S.selKey = '';
		const res = stage.querySelector('[data-results]');
		if (!res) return;
		const view = libraryHtml();
		const tmp = document.createElement('div');
		tmp.innerHTML = view.html;
		res.innerHTML = tmp.querySelector('[data-results]').innerHTML;
		stage.querySelector('[data-hero]').innerHTML = tmp.querySelector('[data-hero]').innerHTML;
		lastAll = view.all;
		e.target.parentElement.classList.toggle('has', !!S.query);
		backdrop(view.bg);
	});
	// A vertical wheel scrolls a shelf sideways (Chromebooks, a mouse on Android TV).
	root.addEventListener('wheel', (e) => {
		const sh = e.target.closest && e.target.closest('.shelf');
		if (!sh || Math.abs(e.deltaY) <= Math.abs(e.deltaX) || sh.scrollWidth <= sh.clientWidth) return;
		e.preventDefault();
		sh.scrollLeft += e.deltaY;
	}, { passive: false });
}

function onClick(e) {
	const tab = e.target.closest('.ctab');
	if (tab) { goTab(tab.dataset.tab); return; }
	const el = e.target.closest('[data-act]');
	if (!el || !root.contains(el)) return;
	const act = el.dataset.act;
	const id = el.dataset.id;
	const g = lastAll.find((x) => x.key === el.dataset.k);
	if (act === 'game' && g) openGame(g);
	else if (act === 'device' && id) openDevice(id);
	else if (act === 'refresh' && id) fetchLib(id);
	else if (act === 'connect') openConnect();
	else if (act === 'connect-go') connectGo();
	else if (act === 'ckey') connectKey(el.dataset.v);
	else if (act === 'back') back();
	else if (act === 'leave') document.getElementById('mode-toggle')?.click();
	else if (act === 'play-sel') {
		const sel = lastAll.find((x) => x.key === S.selKey) || recents()[0];
		if (sel) play(sel);
	} else if (act === 'play-game' && S.game) play(S.game);
	else if (act === 'fav' && S.game) { toggleFav(S.game.target, S.game.gameId, S.game.title); }
	else if (act === 'forget' && S.game) { forgetRecentGame(S.game.target, S.game.gameId); closeGame(); }
}

function tickClock() {
	const c = root.querySelector('.cclock');
	if (c) c.textContent = new Date().toLocaleTimeString(lang, { hour: '2-digit', minute: '2-digit' });
	root.classList.toggle('pad', !!(navigator.getGamepads && [...navigator.getGamepads()].some((p) => p && p.connected)));
}

function paintBattery() {
	const el = root.querySelector('.cbatt');
	if (!el || !battery) return;
	const pct = Math.round(battery.level * 100);
	el.hidden = false;
	el.textContent = (battery.charging ? '⚡ ' : '') + pct + '%';
	el.title = battery.charging ? t('couch.charging') : t('couch.battery', { n: pct });
	el.classList.toggle('low', pct <= 20 && !battery.charging);
}

function wanted() {
	const b = document.body;
	return b.dataset.mode === 'game' && getPref('couchUi') !== false && !b.classList.contains('in-session');
}

function sync() {
	const want = wanted();
	if (want === shown) return;
	shown = want;
	document.body.classList.toggle('couch', want);
	if (want) {
		if (!root) build();
		root.hidden = false;
		document.documentElement.setAttribute('data-couch', '');
		tickClock();
		paintBattery();
		clockTimer = setInterval(tickClock, 10000);
		render(true);
		// A pad in hand: the focus ring starts on the first item (touch use shows none).
		setTimeout(() => { if (!padCurrent() && (root.classList.contains('pad') || document.body.classList.contains('tv'))) firstFocus(); }, 0);
	} else {
		clearInterval(clockTimer);
		placeSettings(false);
		S.connectOpen = false;
		if (root) root.hidden = true;
		document.documentElement.removeAttribute('data-couch');
		syncBack();
	}
}

/** Boot: called once by app.js after the router is up. */
export function initCouch() {
	setNavHooks({
		root: () => (shown ? root : null),
		back,
		bumper: (d) => goTab(TABS[(TABS.indexOf(S.tab) + d + TABS.length) % TABS.length]),
	});
	new MutationObserver(sync).observe(document.body, { attributes: true, attributeFilter: ['data-mode', 'class'] });
	window.addEventListener('pulsar-prefs', sync);
	couchEvents.addEventListener('change', () => render());
	peerEvents.addEventListener('change', () => render());
	window.addEventListener('langchange', () => {
		if (!root) return;
		root.querySelectorAll('.ctab').forEach((b) => (b.textContent = t('couch.tab.' + b.dataset.tab)));
		render();
	});
	if (navigator.getBattery) {
		navigator.getBattery().then((b) => {
			battery = b;
			b.addEventListener('levelchange', paintBattery);
			b.addEventListener('chargingchange', paintBattery);
			if (root) paintBattery();
		}).catch(() => {});
	}
	sync();
	if (root && battery) paintBattery();
}


/** Tests: the state and render entry points. */
export const _test = { S, render, back, sync, devices, deviceGames, libraryHtml, homeHtml };
