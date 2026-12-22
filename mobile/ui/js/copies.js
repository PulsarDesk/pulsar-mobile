/**
 * copies.js — the list of file copies: what a copy looks like and says, and a list that shows
 * the copies of one session (session/files.js) or of every guest (screens/host.js).
 *
 * The Rust side (copies.rs) reports by an event: `copy-status` (an item: the engine's Status plus
 * role, session, relay_spent, phone_full, uri, mime, location).
 */

import { invoke, listen } from './tauri.js';
import { t } from './i18n.js';
import { toast } from './toast.js';

const REASONS = new Set([
	'cancelled', 'paused', 'disconnected', 'no_control', 'no_space', 'refused', 'busy', 'disk_error',
	'not_found', 'corrupt', 'peer_too_old', 'incomplete', 'protocol', 'unreadable', 'changed', 'bad_name',
	'read_only', 'no_folder', 'no_drive', 'relay_limit', 'source_lost',
]);

/** What kept a file from being replaced in a folder that is updated (the engine's Obstacle). */
const OBSTACLES = new Set(['in_the_way', 'read_only', 'in_use']);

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
	// Whose disk is full: ours when we receive.
	if ((why === 'no_space' && !c.outgoing) || c.phone_full) return tr('m.copy.why.no_space_here');
	// Picked on the other device: nobody here can pick them again.
	if (why === 'source_lost' && !c.outgoing) return tr('m.copy.why.unreadable');
	// Stopped by an earlier connection: this one has its own allowance.
	if (why === 'relay_limit' && !c.relay_spent) return tr('m.copy.why.relay_limit_before');
	return tr('m.copy.why.' + why);
}

/** This device's user has to say what happens to a folder that exists at the target. */
export function asks(c) {
	return c.state === 'waiting' && !!c.question?.answer_here;
}

/** The question itself. '' = there is none. */
export function questionText(c, tr = t) {
	if (!asks(c)) return '';
	const names = c.question.folders.slice(0, NAMES_SHOWN).join(', ') + (c.question.folders.length > NAMES_SHOWN ? ', …' : '');
	return tr(c.outgoing ? 'm.copy.exists.there' : 'm.copy.exists.here', { name: names }) + ' ' + tr('m.copy.exists.what');
}

/** The line under the name. */
export function copyText(c, tr = t) {
	const pct = percent(c);
	const parts = [];
	if (c.state === 'waiting') {
		// (The question has its own lines.)
		if (asks(c)) return '';
		parts.push(tr(c.question ? 'm.copy.waitingAnswer' : 'm.copy.waiting'));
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
	const names = (c.problems || []).map((p) => (OBSTACLES.has(p.obstacle)
		? `${p.path} (${tr('m.copy.obstacle.' + p.obstacle)})` : p.path));
	const n = c.problem_count || 0;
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
	if (asks(c)) return ['update', 'new_copy', 'cancel'];
	switch (c.state) {
		case 'done': {
			const folder = c.mime === 'vnd.android.document/directory';
			return [...(c.uri ? (folder ? ['open'] : ['open', 'share']) : []), 'dismiss'];
		}
		case 'failed': return ['dismiss'];
		case 'paused': {
			// It goes on by itself when the devices are connected again; or only then can it go on.
			const later = c.reason === 'disconnected' || (c.reason === 'relay_limit' && c.relay_spent);
			return later ? ['cancel'] : ['resume', 'cancel'];
		}
		default: return ['pause', 'cancel'];
	}
}

const LABEL = {
	pause: 'm.copy.pause', resume: 'm.copy.resume', cancel: 'm.cancel',
	update: 'm.copy.update', new_copy: 'm.copy.newCopy',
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
		row.dataset.state = asks(c) ? 'asks' : c.state;
		const line = (cls) => {
			const d = document.createElement('div');
			d.className = cls;
			row.appendChild(d);
			return d;
		};
		line('copy-name').textContent = (c.outgoing ? '↑ ' : '↓ ') + c.name;
		line('copy-bar').appendChild(document.createElement('div'));
		line('copy-question').setAttribute('role', 'status');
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
		bar.hidden = isOver(c) || asks(c);
		bar.classList.toggle('unknown', pct == null && c.state === 'running');
		bar.firstChild.style.width = (pct ?? 0) + '%';
		const question = row.querySelector('.copy-question');
		question.textContent = questionText(c);
		question.hidden = !question.textContent;
		row.querySelector('.copy-text').textContent = copyText(c);
		const left = row.querySelector('.copy-left-out');
		left.textContent = leftOutText(c);
		left.hidden = !left.textContent;
	}

	function put(c) {
		if (!wants(c)) return;
		const key = keyOf(c);
		const shape = [c.name, c.state, c.mime, ...actionsFor(c)].join('|');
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
			return listen('copy-status', put);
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
	if (asks(c)) return tr('m.copy.exists.notice', vars);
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
