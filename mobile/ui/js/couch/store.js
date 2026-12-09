/**
 * couch/store.js — the couch interface's memory (desktop `couchStore.svelte.ts` port).
 *
 * What each host offered the last time we asked (its game list), which games were played
 * where (with total play time) and which are starred. Kept on this device so the couch
 * screens paint at once — no host has to answer before a game can be shown.
 *
 * Lists live in IndexedDB (covers are data URLs, too big for localStorage); the recent and
 * favorite timelines are small and live in localStorage. A change fires `couchEvents`
 * 'change' so the shell repaints.
 */

import { normalizeId } from '../store/peers.js';
import { t } from '../i18n.js';

const RECENT_KEY = 'pulsar.couch.recent.v1';
const FAV_KEY = 'pulsar.couch.fav.v1';
const RECENT_MAX = 30;
const DB_NAME = 'pulsar-couch';
const STORE = 'kv';
const hasLS = typeof localStorage !== 'undefined';
const hasIDB = typeof indexedDB !== 'undefined';

export const couchEvents = new EventTarget();
const changed = () => couchEvents.dispatchEvent(new Event('change'));

/** @typedef {{ games: {id:string,title:string,kind?:string,image?:string}[], desktopImg: string, consoleHome: boolean, at: number }} HostLibrary */
/** @typedef {{ target: string, gameId: string, title: string, at: number, playMs?: number }} RecentGame */

export const couch = {
	/** @type {Record<string, HostLibrary>} */
	libs: {},
	/** @type {RecentGame[]} */
	recent: loadList(RECENT_KEY),
	/** @type {{ target: string, gameId: string, title: string, at: number }[]} */
	favs: loadList(FAV_KEY),
};

function loadList(k) {
	if (!hasLS) return [];
	try {
		const list = JSON.parse(localStorage.getItem(k) || '[]');
		return Array.isArray(list) ? list.filter((r) => r && typeof r.target === 'string') : [];
	} catch {
		return [];
	}
}

function saveList(k, list) {
	if (!hasLS) return;
	try {
		localStorage.setItem(k, JSON.stringify(list));
	} catch {
		// quota: keep the in-memory list
	}
}
const saveRecent = () => saveList(RECENT_KEY, couch.recent);
const saveFavs = () => saveList(FAV_KEY, couch.favs);

// ---- IndexedDB (best effort) -----------------------------------------------------------

let dbp = null;
function db() {
	if (!hasIDB) return Promise.resolve(null);
	dbp = dbp || new Promise((resolve) => {
		try {
			const req = indexedDB.open(DB_NAME, 1);
			req.onupgradeneeded = () => req.result.createObjectStore(STORE);
			req.onsuccess = () => resolve(req.result);
			req.onerror = () => resolve(null);
		} catch {
			resolve(null);
		}
	});
	return dbp;
}

function put(key, value) {
	db().then((d) => {
		if (!d) return;
		try { d.transaction(STORE, 'readwrite').objectStore(STORE).put(value, key); } catch { /* ignore */ }
	});
}

function loadAll() {
	db().then((d) => {
		if (!d) return;
		try {
			const req = d.transaction(STORE, 'readonly').objectStore(STORE).openCursor();
			const libs = {};
			req.onsuccess = () => {
				const cur = req.result;
				if (cur) {
					const k = String(cur.key);
					if (k.startsWith('lib:')) libs[k.slice(4)] = cur.value;
					cur.continue();
					return;
				}
				couch.libs = { ...libs, ...couch.libs };
				changed();
			};
		} catch { /* ignore */ }
	});
}
loadAll();

// ---- API -------------------------------------------------------------------------------

const key = (target) => normalizeId(target);

/** Remember a fresh game list for `target` (the raw list, `desktop` entry included). */
export function saveLibrary(target, fetched) {
	const home = fetched.find((g) => g.id === 'desktop');
	const lib = {
		games: fetched.filter((g) => g.id !== 'desktop'),
		desktopImg: (home && home.image) || (couch.libs[key(target)] || {}).desktopImg || '',
		consoleHome: !!home && home.kind === 'console-home',
		at: Date.now(),
	};
	couch.libs[key(target)] = lib;
	put('lib:' + key(target), lib);
	changed();
	return lib;
}

export function libraryOf(target) {
	return couch.libs[key(target)];
}

/** Best picture for a game: the list's cover, else (whole screen) the desktop picture. */
export function artFor(target, gameId) {
	const lib = couch.libs[key(target)];
	if (!lib) return '';
	if (!gameId || gameId === 'desktop') return lib.desktopImg || '';
	const g = lib.games.find((x) => x.id === gameId);
	return (g && g.image) || '';
}

/** A game's title from the stored list ('' = the whole screen). */
export function titleFor(target, gameId) {
	const lib = couch.libs[key(target)];
	if (!gameId) return t(lib && lib.consoleHome ? 'gaming.consoleScreen' : 'gaming.desktop');
	if (gameId === 'desktop') return t('gaming.homeScreen');
	const g = lib && lib.games.find((x) => x.id === gameId);
	return (g && g.title) || gameId;
}

export function recordGamePlay(target, gameId, title) {
	const tk = key(target);
	const prev = couch.recent.find((r) => r.target === tk && r.gameId === gameId);
	const rest = couch.recent.filter((r) => r !== prev);
	couch.recent = [{ target: tk, gameId, title, at: Date.now(), playMs: (prev && prev.playMs) || 0 }, ...rest].slice(0, RECENT_MAX);
	saveRecent();
	changed();
}

export function addPlayTime(target, gameId, ms) {
	if (!(ms > 0)) return;
	const tk = key(target);
	const r = couch.recent.find((x) => x.target === tk && x.gameId === gameId);
	if (!r) return;
	r.playMs = (r.playMs || 0) + ms;
	saveRecent();
	changed();
}

export function forgetRecentGame(target, gameId) {
	const tk = key(target);
	couch.recent = couch.recent.filter((r) => !(r.target === tk && r.gameId === gameId));
	saveRecent();
	changed();
}

export function isFav(target, gameId) {
	const tk = key(target);
	return couch.favs.some((f) => f.target === tk && f.gameId === gameId);
}

export function toggleFav(target, gameId, title) {
	const tk = key(target);
	if (isFav(tk, gameId)) {
		couch.favs = couch.favs.filter((f) => !(f.target === tk && f.gameId === gameId));
		saveFavs();
		changed();
		return false;
	}
	couch.favs = [{ target: tk, gameId, title, at: Date.now() }, ...couch.favs];
	saveFavs();
	changed();
	return true;
}

/** { h, m } for a play time, null under a minute. */
export function playTime(ms) {
	const min = Math.floor((ms || 0) / 60000);
	if (min < 1) return null;
	return { h: Math.floor(min / 60), m: min % 60 };
}

export function playTimeLabel(ms) {
	const p = playTime(ms);
	if (!p) return '';
	return p.h ? t('couch.hm', { h: p.h, m: p.m }) : t('couch.m', { m: p.m });
}

/** "2 hours ago"-style label. */
export function ago(at, lang, now = Date.now()) {
	const s = Math.round((at - now) / 1000);
	const rtf = new Intl.RelativeTimeFormat(lang, { numeric: 'auto' });
	const a = Math.abs(s);
	if (a < 60) return rtf.format(0, 'second');
	if (a < 3600) return rtf.format(Math.round(s / 60), 'minute');
	if (a < 86400) return rtf.format(Math.round(s / 3600), 'hour');
	if (a < 86400 * 30) return rtf.format(Math.round(s / 86400), 'day');
	return rtf.format(Math.round(s / (86400 * 30)), 'month');
}

// ---- play time: game-mode sessions per slot (connect.js calls these) -------------------

const _playing = new Map();

/** A game-mode stream started on `slot` (connect.js, after connect_host succeeded). */
export function couchGameStarted(target, gameId, slot) {
	recordGamePlay(target, gameId, titleFor(target, gameId));
	_playing.set(slot, { target: key(target), gameId, at: Date.now() });
}

/** The stream on `slot` ended: add its length to the game's total. */
export function couchGameEnded(slot) {
	const p = _playing.get(slot);
	if (!p) return;
	_playing.delete(slot);
	addPlayTime(p.target, p.gameId, Date.now() - p.at);
}

/** Tests: empty memory. */
export function _resetCouch() {
	couch.libs = {};
	couch.recent = [];
	couch.favs = [];
	_playing.clear();
}
