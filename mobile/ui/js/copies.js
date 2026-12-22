/**
 * copies.js — the list of file copies: what a copy looks like and says, and a list that shows
 * the copies of one session (session/files.js) or of every guest (screens/host.js).
 *
 * The Rust side (copies.rs) reports by events: `copy-status` (an item: the engine's Status plus
 * role, session, preparing, uri, mime, location, left_out) and `copy-removed` { role, session, id }.
 */

import { invoke, listen } from './tauri.js';
import { t } from './i18n.js';
import { toast } from './toast.js';

const REASONS = new Set([
	'cancelled', 'paused', 'disconnected', 'no_control', 'no_space', 'refused', 'busy', 'disk_error',
	'not_found', 'corrupt', 'peer_too_old', 'incomplete', 'protocol', 'unreadable', 'changed', 'bad_name',
]);

/** Names of files that were left out, shown at most. */
const NAMES_SHOWN = 3;

/** 1536 -> "1.5 KB" */
export function fmtSize(bytes) {
	const units = ['B', 'KB', 'MB', 'GB', 'TB'];
	let i = 0;
	let v = Math.max(0, bytes || 0);
	while (v >= 1024 && i < units.length - 1) { v /= 1024; i++; }
	return (i === 0 ? v : v.toFixed(1)) + ' ' + units[i];
}

export function isOver(c) {
	return c.state === 'done' || c.state === 'failed';
}

/** 0..100, or null while the total is not known. */
export function percent(c) {
	if (c.bytes_total == null) return null;
	if (c.bytes_total === 0) return isOver(c) ? 100 : 0;
	// 100 only when it is over: the last files are still being checked.
	return Math.min(99, Math.floor((c.bytes / c.bytes_total) * 100));
}

/** Why a copy stands still or ended, in plain words. */
export function reasonText(c, tr = t) {
	const why = REASONS.has(c.reason) ? c.reason : 'other';
	if (why === 'no_control' && c.role === 'host') return tr('m.copy.why.no_control_here');
	if (why === 'no_space') {
		// Whose disk is full: ours when we receive, or while picked files are prepared here.
		const here = !c.outgoing || String(c.id).startsWith('prepare-');
		return tr(here ? 'm.copy.why.no_space_here' : 'm.copy.why.no_space');
	}
	return tr('m.copy.why.' + why);
}

/** The line under the name. */
export function copyText(c, tr = t) {
	const pct = percent(c);
	const parts = [];
	if (c.preparing) {
		parts.push(tr('m.copy.preparing'));
		if (pct != null) parts.push(pct + '%');
		else if (c.bytes) parts.push(fmtSize(c.bytes));
	} else if (c.state === 'waiting') {
		parts.push(tr('m.copy.waiting'));
	} else if (c.state === 'running') {
		if (pct != null) parts.push(pct + '%');
		parts.push(c.bytes_total != null
			? tr('m.copy.of', { done: fmtSize(c.bytes), total: fmtSize(c.bytes_total) })
			: fmtSize(c.bytes));
		if (c.files_total > 1) parts.push(tr('m.copy.files', { done: c.files, total: c.files_total }));
		if (c.bytes_per_s) parts.push(fmtSize(c.bytes_per_s) + '/s');
	} else if (c.state === 'done') {
		if (c.location) parts.push(tr('m.copy.savedTo', { path: c.location }));
		else parts.push(tr(c.confirmed === false ? 'm.copy.unconfirmed' : 'm.copy.done'));
	} else {
		if (c.state === 'paused' && pct != null && pct > 0) parts.push(pct + '%');
		parts.push(reasonText(c, tr));
	}
	return parts.join(' · ');
}

/** What did not come along: files with a problem, and links. '' = nothing. */
export function leftOutText(c, tr = t) {
	const names = [...(c.left_out || []), ...(c.problems || []).map((p) => p.path)];
	const n = (c.left_out || []).length + (c.problem_count || 0);
	const lines = [];
	if (n > 0) {
		const more = n > NAMES_SHOWN ? ', …' : '';
		lines.push(tr('m.copy.leftOut', { n, names: names.slice(0, NAMES_SHOWN).join(', ') + more }));
	}
	if (c.links > 0) lines.push(tr('m.copy.links', { n: c.links }));
	return lines.join(' ');
}

/** The buttons of a row, in order. */
export function actionsFor(c) {
	if (c.preparing) return ['cancel'];
	switch (c.state) {
		case 'done': {
			const folder = c.mime === 'vnd.android.document/directory';
			return [...(c.uri ? (folder ? ['open'] : ['open', 'share']) : []), 'dismiss'];
		}
		case 'failed': return ['dismiss'];
		// It goes on by itself when the devices are connected again.
		case 'paused': return c.reason === 'disconnected' ? ['cancel'] : ['resume', 'cancel'];
		default: return ['pause', 'cancel'];
	}
}

const LABEL = {
	pause: 'm.copy.pause', resume: 'm.copy.resume', cancel: 'm.cancel',
	open: 'm.files.open', share: 'm.files.share', dismiss: 'm.copy.dismiss',
};

const keyOf = (c) => `${c.role}/${c.session}/${c.id}`;

/**
 * A list element that follows the copies `wants` accepts.
 * Rows stay in place while the numbers change, so a tap is never lost to a redraw.
 * @param {(c: object) => boolean} wants
 */
export function copyList(wants) {
	const el = document.createElement('div');
	el.className = 'copies';
	el.hidden = true;
	/** @type {Map<string, {c: object, row: HTMLElement, shape: string}>} */
	const rows = new Map();

	const sync = () => { el.hidden = rows.size === 0; };

	function build(c) {
		const row = document.createElement('div');
		row.className = 'copy-row';
		row.dataset.state = c.preparing ? 'running' : c.state;
		const line = (cls) => {
			const d = document.createElement('div');
			d.className = cls;
			row.appendChild(d);
			return d;
		};
		line('copy-name').textContent = (c.outgoing ? '↑ ' : '↓ ') + c.name;
		line('copy-bar').appendChild(document.createElement('div'));
		line('copy-text');
		line('copy-left-out');
		const acts = line('copy-actions');
		for (const a of actionsFor(c)) {
			const b = document.createElement('button');
			b.type = 'button';
			b.textContent = t(LABEL[a]);
			b.setAttribute('aria-label', t(LABEL[a]) + ' — ' + c.name);
			b.addEventListener('click', (e) => { e.stopPropagation(); act(keyOf(c), a); });
			acts.appendChild(b);
		}
		return row;
	}

	function fill({ c, row }) {
		const pct = percent(c);
		const bar = row.querySelector('.copy-bar');
		bar.hidden = isOver(c);
		bar.classList.toggle('unknown', pct == null && (c.preparing || c.state === 'running'));
		bar.firstChild.style.width = (pct ?? 0) + '%';
		row.querySelector('.copy-text').textContent = copyText(c);
		const left = row.querySelector('.copy-left-out');
		left.textContent = leftOutText(c);
		left.hidden = !left.textContent;
	}

	function put(c) {
		if (!wants(c)) return;
		const key = keyOf(c);
		const shape = [c.name, c.preparing, c.state, c.mime, ...actionsFor(c)].join('|');
		const old = rows.get(key);
		const entry = old && old.shape === shape ? old : { row: build(c), shape };
		entry.c = c;
		if (!old) el.appendChild(entry.row);
		else if (entry !== old) old.row.replaceWith(entry.row);
		rows.set(key, entry);
		fill(entry);
		sync();
	}

	function drop(key) {
		rows.get(key)?.row.remove();
		rows.delete(key);
		sync();
	}

	async function act(key, action) {
		const c = rows.get(key)?.c;
		if (!c) return;
		const { role, session, id } = c;
		try {
			if (action === 'open' || action === 'share') return await openReceived(c, action);
			if (action === 'dismiss') drop(key);
			await invoke('copy_control', { role, session, id, action });
		} catch (err) {
			if (action !== 'dismiss') toast(t('m.error'));
			console.warn('[copies] ' + action, err);
		}
	}

	return {
		el,
		/** Take a session's copies from Rust (its `copy_list`). */
		async load(role, session) {
			const list = await invoke('copy_list', { role, session });
			(list?.items || []).forEach(put);
			return list;
		},
		clear() {
			for (const key of [...rows.keys()]) drop(key);
		},
		/** Draw everything again (language change). */
		redraw() {
			const all = [...rows.values()].map((r) => r.c);
			this.clear();
			all.forEach(put);
		},
		/** Follow the events; resolves to a function that stops it. */
		async follow() {
			const off = [
				await listen('copy-status', put),
				await listen('copy-removed', (r) => drop(keyOf(r))),
			];
			return () => off.forEach((f) => f());
		},
	};
}

/** Open a received file or folder in another app, or share a file. */
async function openReceived(c, how) {
	const res = await invoke(how === 'open' ? 'open_received' : 'share_received', { uri: c.uri, mime: c.mime || '' })
		.catch(() => ({ ok: false }));
	if (res && res.ok === false) toast(t(res.detail === 'no_app' ? 'm.files.noApp' : 'm.files.actionFail'));
}

/** What a change is worth saying out loud, wherever the user is; null = nothing. */
export function notice(c, tr = t) {
	const vars = { name: c.name };
	if (c.state === 'done') {
		// Received: said once it is in its place (`location`), which is a second event.
		if (!c.outgoing) return c.location ? tr('m.files.savedTo', { ...vars, path: c.location }) : null;
		return c.confirmed === false ? null : tr('session.fileSent', vars);
	}
	if (c.reason === 'cancelled' || c.reason === 'paused') return null;
	if (c.state === 'failed' || c.state === 'paused') return `${c.name}: ${reasonText(c, tr)}`;
	return null;
}

let watching = false;

/** Tell about ended and interrupted copies on any screen. Call once at start. */
export function watchCopies() {
	if (watching) return;
	watching = true;
	const said = new Map();
	listen('copy-status', (c) => {
		const text = notice(c);
		const key = keyOf(c);
		if (c.state === 'running') said.delete(key);
		if (!text || said.get(key) === text) return;
		said.set(key, text);
		toast(text, 4500);
	}).catch(() => {});
}
