/**
 * session/files.js — remote file browser + the session's file copies
 *
 * Single-column directory browser with breadcrumb and 44px tap rows. Every row can be copied to
 * the phone, folders as well; the header sends files or a folder of the phone (system picker).
 * The copies themselves (progress, pause, open, ...) are drawn by ../copies.js.
 *
 * Registers itself with the overlay via registerCard() at import time: section 'tools', order 20,
 * remote mode only.
 *
 * Events:   fs-entries { slot, path, entries:[{name,dir,size}] }, and those of ../copies.js
 * Commands: fs_list { slot, path }, copy_pick { slot, folder }, copy_fetch { slot, path, folder }
 */

import { invoke, listen } from '../tauri.js';
import { t }              from '../i18n.js';
import { registerCard }   from './overlay.js';
import { copyList, fmtSize } from '../copies.js';

// ── Helpers ──────────────────────────────────────────────────────────────────

/** Return a file extension icon (emoji or simple ASCII). */
function _fileIcon(name, isDir) {
	if (isDir) return '📁';
	const ext = (name.split('.').pop() || '').toLowerCase();
	const icons = {
		jpg: '🖼', jpeg: '🖼', png: '🖼', gif: '🖼', webp: '🖼', bmp: '🖼', svg: '🖼',
		mp4: '🎬', mkv: '🎬', avi: '🎬', mov: '🎬', wmv: '🎬', webm: '🎬',
		mp3: '🎵', flac: '🎵', wav: '🎵', ogg: '🎵', aac: '🎵', m4a: '🎵',
		pdf: '📄', doc: '📝', docx: '📝', xls: '📊', xlsx: '📊', ppt: '📊',
		zip: '🗜', rar: '🗜', tar: '🗜', gz: '🗜', '7z': '🗜',
		txt: '📃', md: '📃', csv: '📃', json: '📃', xml: '📃', log: '📃',
		exe: '⚙', msi: '⚙', sh: '⚙', bat: '⚙', app: '⚙',
	};
	return icons[ext] || '📄';
}

// ── Copies ────────────────────────────────────────────────────────────────────

/** A session is open: the last words of one that ended are not listed (a toast says them). */
let _live = false;

const _copies = copyList((c) => _live && c.role === 'client' && c.session === _slot);

/** What the phone and the other device can do with folders (`copy_list`). */
let _canSendFolder = false;
let _oldPeer = false;

// ── Browser state ──────────────────────────────────────────────────────────────

/** @type {number} — current session slot */
let _slot = 0;

/** @type {string[]} — breadcrumb path stack (each entry = a path segment) */
let _crumbs = [];

/** @type {{ name:string, dir:boolean, size:number }[]|null} — null while loading */
let _entries = null;

/** @type {boolean} */
let _loading = false;

/** @type {string|null} — error message or null */
let _error   = null;

// ── DOM references ──────────────────────────────────────────────────────────────

/** @type {HTMLElement|null} — card root, set in mount() */
let _el = null;

// ── Path helpers ─────────────────────────────────────────────────────────────────

/** Build the current absolute remote path from the breadcrumb stack. */
function _currentPath() {
	if (_crumbs.length === 0) return '/';
	return '/' + _crumbs.join('/');
}

/** Push a segment onto the breadcrumb and navigate into it. */
function _pushDir(segment) {
	_crumbs.push(segment);
	_loadDir(_currentPath());
}

/** Pop one level and navigate up. */
function _popDir() {
	if (_crumbs.length === 0) return;
	_crumbs.pop();
	_loadDir(_currentPath());
}

/** Navigate to a specific breadcrumb index (0 = root). */
function _navToCrumb(index) {
	_crumbs = _crumbs.slice(0, index);
	_loadDir(_currentPath());
}

// ── Data loading ─────────────────────────────────────────────────────────────────

/**
 * Request a directory listing from the host.
 * The host will reply with an 'fs-entries' event.
 * @param {string} path
 */
async function _loadDir(path) {
	_loading = true;
	_entries = null;
	_error   = null;
	_render();

	try {
		await invoke('fs_list', { slot: _slot, path });
	} catch (err) {
		_loading = false;
		_error   = String(err);
		_render();
	}
}

// ── Copying ──────────────────────────────────────────────────────────────────────

/** Copy a file or folder of the current directory to this phone. */
async function _download(entry) {
	const dir = _currentPath();
	try {
		await invoke('copy_fetch', { slot: _slot, path: (dir === '/' ? '' : dir) + '/' + entry.name, folder: entry.dir });
	} catch (err) {
		console.error('[files] copy_fetch error:', err);
		_showToast(t('m.error'), 'danger');
	}
}

/** Let the user pick files, or a folder, and send them. */
async function _send(folder) {
	try {
		await invoke('copy_pick', { slot: _slot, folder });
	} catch (err) {
		console.error('[files] copy_pick error:', err);
		const text = String(err).includes('no_app') ? t('m.copy.noPicker')
			: String(err).includes('peer_too_old') ? t('m.copy.why.peer_too_old')
			: String(err).includes('unreadable') ? t('m.copy.why.unreadable')
			: t('m.error');
		_showToast(text, 'warn');
	}
}

/** The session's copies, and what it can do. */
async function _loadCopies() {
	_copies.clear();
	const slot = _slot;
	const list = await _copies.load('client', slot).catch(() => null);
	if (!list || slot !== _slot) return;
	if (list.folders !== _canSendFolder || list.old_peer !== _oldPeer) {
		_canSendFolder = !!list.folders;
		_oldPeer = !!list.old_peer;
		_render();
	}
}

// ── Toast notifications ──────────────────────────────────────────────────────────

/** @param {string} msg  @param {'ok'|'warn'|'danger'} [kind] */
function _showToast(msg, kind = 'ok') {
	// Re-use session-level flash if available; otherwise a simple local one.
	const toast = document.createElement('div');
	toast.className = 'files-toast files-toast--' + kind;
	toast.textContent = msg;
	toast.setAttribute('role', 'status');
	toast.setAttribute('aria-live', 'polite');

	const anchor = _el?.closest('.overlay-card') || document.body;
	anchor.appendChild(toast);

	// Fade in
	requestAnimationFrame(() => toast.classList.add('visible'));

	// Dismiss after 3.5s
	setTimeout(() => {
		toast.classList.remove('visible');
		setTimeout(() => toast.remove(), 350);
	}, 3500);
}

// ── Tauri event wiring ──────────────────────────────────────────────────────────

/** Once: the card stays mounted from session to session. */
async function _wireEvents() {
	await listen('fs-entries', ({ slot, path, entries }) => {
		if (slot !== _slot) return;
		_loading = false;
		_entries = entries || [];
		_error   = null;
		_render();
	});
	await _copies.follow();
}

// ── Render ───────────────────────────────────────────────────────────────────────

/**
 * Full re-render of the card content.
 * Called after any state change.
 */
function _render() {
	if (!_el) return;
	_el.innerHTML = '';

	// Card header row: title + send buttons
	const header = document.createElement('div');
	header.className = 'files-header';
	const sendBtn = (label, icon) => `
		<button class="files-upload-btn icon-btn" type="button" aria-label="${label}" title="${label}">
			<svg width="18" height="18" viewBox="0 0 24 24" fill="none" aria-hidden="true"
			     stroke="currentColor" stroke-width="2.2" stroke-linecap="round" stroke-linejoin="round">${icon}</svg>
		</button>`;
	header.innerHTML = `
		<span class="overlay-card-label files-title">${t('session.filesPanel')}</span>
		${sendBtn(t('m.copy.sendFiles'), '<path d="M12 3v12M8 7l4-4 4 4M5 20h14"/>')}
		${_canSendFolder && !_oldPeer
			? sendBtn(t('m.copy.sendFolder'), '<path d="M3 6h6l2 2h10v11H3zM12 17v-6M9.5 13.5L12 11l2.5 2.5"/>')
			: ''}
	`;
	header.querySelectorAll('.files-upload-btn').forEach((b, i) => b.addEventListener('click', () => _send(i === 1)));
	_el.appendChild(header);

	// The copies of this session (hidden while there are none)
	_el.appendChild(_copies.el);

	// Breadcrumb navigation strip
	_renderBreadcrumb();

	// Directory content
	if (_loading) {
		const loader = document.createElement('div');
		loader.className   = 'files-state';
		loader.textContent = t('files.loading');
		_el.appendChild(loader);
		return;
	}

	if (_error) {
		const errEl = document.createElement('div');
		errEl.className = 'files-state files-state--error';
		errEl.innerHTML =
			`<span>${_error}</span>
			 <button class="btn btn-ghost files-retry" type="button">${t('m.retry')}</button>`;
		errEl.querySelector('.files-retry').addEventListener('click', () =>
			_loadDir(_currentPath())
		);
		_el.appendChild(errEl);
		return;
	}

	if (_entries === null) {
		// Not yet loaded — show the root-navigate prompt
		const prompt = document.createElement('button');
		prompt.className   = 'btn btn-ghost files-root-btn';
		prompt.textContent = t('files.home');
		prompt.type        = 'button';
		prompt.addEventListener('click', () => _loadDir('/'));
		_el.appendChild(prompt);
		return;
	}

	if (_entries.length === 0) {
		const empty = document.createElement('div');
		empty.className   = 'files-state';
		empty.textContent = t('files.empty');
		_el.appendChild(empty);
		return;
	}

	// Entry list
	const list = document.createElement('ul');
	list.className   = 'files-list';
	list.setAttribute('role', 'list');

	_entries.forEach((entry) => {
		const li = document.createElement('li');
		li.className = 'files-row';
		li.setAttribute('role', 'listitem');

		const icon    = _fileIcon(entry.name, entry.dir);
		const sizeStr = entry.dir ? '' : fmtSize(entry.size);

		li.innerHTML = `
			<span class="files-row-icon" aria-hidden="true">${icon}</span>
			<span class="files-row-info">
				<span class="files-row-name">${_escapeHtml(entry.name)}</span>
				${sizeStr ? `<span class="files-row-size">${sizeStr}</span>` : ''}
			</span>
			${entry.dir && _oldPeer ? '' : `<button class="files-dl-btn icon-btn" type="button">
				<svg width="18" height="18" viewBox="0 0 24 24" fill="none" aria-hidden="true">
					<path d="M12 3v12M8 11l4 4 4-4" stroke="currentColor" stroke-width="2.2"
					      stroke-linecap="round" stroke-linejoin="round"/>
					<path d="M5 20h14" stroke="currentColor" stroke-width="2"
					      stroke-linecap="round"/>
				</svg>
			</button>`}
			${entry.dir ? `<svg class="files-row-chevron" width="16" height="16" viewBox="0 0 24 24"
			       fill="none" aria-hidden="true">
					<path d="M9 6l6 6-6 6" stroke="currentColor" stroke-width="2.2"
					      stroke-linecap="round" stroke-linejoin="round"/>
				</svg>` : ''}
		`;

		if (entry.dir) {
			li.setAttribute('role', 'button');
			li.tabIndex = 0;
			li.style.cursor = 'pointer';
			li.addEventListener('click', () => _pushDir(entry.name));
			li.addEventListener('keydown', (e) => {
				// Not for the download button in the row.
				if (e.target !== li) return;
				if (e.key === 'Enter' || e.key === ' ') { e.preventDefault(); _pushDir(entry.name); }
			});
		}
		const dl = li.querySelector('.files-dl-btn');
		// Not in the markup: the name comes from the host and may hold quotes.
		dl?.setAttribute('aria-label', t(entry.dir ? 'm.copy.getFolder' : 'files.download') + ' — ' + entry.name);
		dl?.addEventListener('click', (e) => {
			e.stopPropagation();
			_download(entry);
		});

		list.appendChild(li);
	});

	_el.appendChild(list);
}

/** Render the breadcrumb navigation strip. */
function _renderBreadcrumb() {
	if (!_el) return;

	_el.querySelector('.files-breadcrumb')?.remove();

	const strip = document.createElement('nav');
	strip.className = 'files-breadcrumb';
	strip.setAttribute('aria-label', t('m.files.breadcrumb'));

	// Root segment
	const rootBtn = document.createElement('button');
	rootBtn.type = 'button';
	rootBtn.className = 'files-crumb' + (_crumbs.length === 0 ? ' files-crumb--active' : '');
	rootBtn.textContent = '/';
	rootBtn.setAttribute('aria-current', _crumbs.length === 0 ? 'page' : undefined);
	rootBtn.addEventListener('click', () => _navToCrumb(0));
	strip.appendChild(rootBtn);

	_crumbs.forEach((seg, idx) => {
		const sep = document.createElement('span');
		sep.className   = 'files-crumb-sep';
		sep.textContent = '›';
		sep.setAttribute('aria-hidden', 'true');
		strip.appendChild(sep);

		const btn = document.createElement('button');
		btn.type = 'button';
		const isLast = idx === _crumbs.length - 1;
		btn.className  = 'files-crumb' + (isLast ? ' files-crumb--active' : '');
		btn.textContent = seg;
		btn.setAttribute('aria-current', isLast ? 'page' : undefined);
		btn.addEventListener('click', () => _navToCrumb(idx + 1));
		strip.appendChild(btn);
	});

	// "Up" button (hidden at root)
	if (_crumbs.length > 0) {
		const upBtn = document.createElement('button');
		upBtn.type = 'button';
		upBtn.className = 'files-up-btn icon-btn';
		upBtn.setAttribute('aria-label', t('files.up'));
		upBtn.title = t('files.up');
		upBtn.innerHTML = `
			<svg width="16" height="16" viewBox="0 0 24 24" fill="none" aria-hidden="true">
				<path d="M6 15l6-6 6 6" stroke="currentColor" stroke-width="2.2"
				      stroke-linecap="round" stroke-linejoin="round"/>
			</svg>
		`;
		upBtn.addEventListener('click', () => _popDir());
		strip.appendChild(upBtn);
	}

	_copies.el.after(strip);
}

// ── XSS guard ────────────────────────────────────────────────────────────────────

const _esc = document.createElement('div');
/** @param {string} s @returns {string} */
function _escapeHtml(s) {
	_esc.textContent = s;
	return _esc.innerHTML;
}

// ── Styles ───────────────────────────────────────────────────────────────────────

function _injectStyles() {
	if (document.getElementById('files-module-styles')) return;
	const style = document.createElement('style');
	style.id = 'files-module-styles';
	style.textContent = `
/* ============================================================
   files.js — inline styles (dark-surface, inside overlay card)
   Brand = var(--brand) which swaps indigo→cyan in game mode,
   but this card is remote-only so it will always be indigo.
   ============================================================ */

/* ---- Card header ---- */
.files-header {
	display: flex;
	align-items: center;
	justify-content: space-between;
	gap: 8px;
	margin-bottom: 6px;
	min-height: var(--touch-min, 44px);
}

.files-title {
	flex: 1;
	/* overlay-card-label provides typography */
}

/* Upload button */
.files-upload-btn {
	width: 40px;
	height: 40px;
	min-width: 40px;
	min-height: 40px;
	display: flex;
	align-items: center;
	justify-content: center;
	border-radius: var(--r-sm, 9px);
	background: oklch(1 0 0 / 0.08);
	color: var(--brand, oklch(0.555 0.205 272));
	border: 1px solid oklch(1 0 0 / 0.12);
	transition: background 0.15s, transform 0.12s;
	-webkit-tap-highlight-color: transparent;
	cursor: pointer;
}
.files-upload-btn:active {
	background: oklch(1 0 0 / 0.18);
	transform: scale(0.93);
}

/* ---- Breadcrumb strip ---- */
.files-breadcrumb {
	display: flex;
	align-items: center;
	gap: 0;
	overflow-x: auto;
	-webkit-overflow-scrolling: touch;
	scrollbar-width: none;
	padding: 6px 0 8px;
	border-bottom: 1px solid oklch(1 0 0 / 0.08);
	margin-bottom: 4px;
	min-height: var(--touch-min, 44px);
	/* Scroll to the end so active segment is visible */
	scroll-snap-type: x proximity;
}
.files-breadcrumb::-webkit-scrollbar { display: none; }

.files-crumb {
	font-family: var(--font-mono, 'JetBrains Mono', monospace);
	font-size: 12px;
	font-weight: 500;
	color: oklch(0.62 0 0);
	background: none;
	border: none;
	padding: 8px 5px;
	cursor: pointer;
	white-space: nowrap;
	border-radius: var(--r-xs, 6px);
	min-height: var(--touch-min, 44px);
	display: flex;
	align-items: center;
	-webkit-tap-highlight-color: transparent;
	transition: color 0.15s, background 0.15s;
	scroll-snap-align: end;
}
.files-crumb:active {
	background: oklch(1 0 0 / 0.08);
}
.files-crumb--active {
	color: var(--brand, oklch(0.555 0.205 272));
	font-weight: 700;
	cursor: default;
}
.files-crumb-sep {
	font-size: 13px;
	color: oklch(0.45 0 0);
	padding: 0 1px;
	flex-shrink: 0;
	user-select: none;
}

/* "Up" button in breadcrumb */
.files-up-btn {
	margin-left: auto;
	flex-shrink: 0;
	width: 36px;
	height: 36px;
	display: flex;
	align-items: center;
	justify-content: center;
	border-radius: var(--r-sm, 9px);
	background: oklch(1 0 0 / 0.07);
	color: oklch(0.72 0 0);
	border: 1px solid oklch(1 0 0 / 0.1);
	cursor: pointer;
	-webkit-tap-highlight-color: transparent;
	transition: background 0.15s;
}
.files-up-btn:active {
	background: oklch(1 0 0 / 0.16);
}

/* ---- State messages (loading / empty / error) ---- */
.files-state {
	font-size: 13px;
	color: oklch(0.62 0 0);
	text-align: center;
	padding: 20px 8px;
}
.files-state--error {
	color: oklch(0.68 0.12 25);
	display: flex;
	flex-direction: column;
	align-items: center;
	gap: 10px;
}
.files-retry {
	font-size: 13px;
	min-height: var(--touch-min, 44px);
	padding: 8px 18px;
}

/* Root navigate button */
.files-root-btn {
	width: 100%;
	min-height: var(--touch-min, 44px);
	font-size: 14px;
	font-weight: 600;
	color: var(--brand, oklch(0.555 0.205 272));
	border: 1px solid oklch(1 0 0 / 0.15);
	border-radius: var(--r, 13px);
	background: oklch(1 0 0 / 0.05);
	-webkit-tap-highlight-color: transparent;
	transition: background 0.15s;
}
.files-root-btn:active {
	background: oklch(1 0 0 / 0.12);
}

/* ---- Entry list ---- */
.files-list {
	list-style: none;
	margin: 0;
	padding: 0;
	display: flex;
	flex-direction: column;
	gap: 2px;
}

.files-row {
	display: flex;
	align-items: center;
	gap: 10px;
	min-height: var(--touch-min, 44px);
	padding: 6px 4px 6px 6px;
	border-radius: var(--r-sm, 9px);
	transition: background 0.14s;
	-webkit-tap-highlight-color: transparent;
}
.files-row:active,
.files-row:focus-visible {
	background: oklch(1 0 0 / 0.07);
	outline: none;
}

.files-row-icon {
	font-size: 20px;
	flex-shrink: 0;
	line-height: 1;
	width: 28px;
	text-align: center;
	/* prevent ligature merging */
	font-variant-emoji: emoji;
}

.files-row-info {
	flex: 1;
	min-width: 0;
	display: flex;
	flex-direction: column;
	gap: 1px;
}

.files-row-name {
	font-size: 14px;
	font-weight: 500;
	color: oklch(0.92 0 0);
	white-space: nowrap;
	overflow: hidden;
	text-overflow: ellipsis;
}

.files-row-size {
	font-family: var(--font-mono, 'JetBrains Mono', monospace);
	font-size: 11px;
	color: oklch(0.58 0 0);
}

.files-row-chevron {
	flex-shrink: 0;
	color: oklch(0.5 0 0);
	margin-right: 2px;
}

/* Download button */
.files-dl-btn {
	flex-shrink: 0;
	width: 40px;
	height: 40px;
	min-width: 40px;
	display: flex;
	align-items: center;
	justify-content: center;
	border-radius: var(--r-sm, 9px);
	background: oklch(1 0 0 / 0.06);
	color: var(--brand, oklch(0.555 0.205 272));
	border: 1px solid oklch(1 0 0 / 0.1);
	cursor: pointer;
	-webkit-tap-highlight-color: transparent;
	transition: background 0.15s, transform 0.12s;
}
.files-dl-btn:active {
	background: oklch(1 0 0 / 0.16);
	transform: scale(0.9);
}

/* ---- Toast notifications ---- */
.files-toast {
	position: absolute;
	bottom: 60px;
	left: 12px;
	right: 12px;
	z-index: 20;
	padding: 10px 14px;
	border-radius: var(--r, 13px);
	font-size: 13px;
	font-weight: 500;
	color: oklch(0.97 0 0);
	background: oklch(0.25 0.02 268 / 0.92);
	box-shadow: 0 4px 20px oklch(0 0 0 / 0.35);
	opacity: 0;
	transform: translateY(8px);
	transition: opacity 0.25s var(--ease, cubic-bezier(0.16,1,0.3,1)),
	            transform 0.25s var(--ease, cubic-bezier(0.16,1,0.3,1));
	pointer-events: none;
}
.files-toast.visible {
	opacity: 1;
	transform: translateY(0);
}
.files-toast--ok     { background: oklch(0.32 0.06 158 / 0.92); }
.files-toast--warn   { background: oklch(0.38 0.1 75  / 0.92); }
.files-toast--danger { background: oklch(0.35 0.08 25  / 0.92); }
`;
	document.head.appendChild(style);
}

// ── Card mount ───────────────────────────────────────────────────────────────────

/**
 * Called by the overlay when it inserts this card's DOM element.
 * @param {HTMLElement} el
 * @param {number} slot — the overlay's session slot
 */
function _mount(el, slot) {
	_el = el;
	_el.classList.add('files-card');

	_slot = typeof slot === 'number' ? slot : 0;
	_live = document.body.classList.contains('in-session');

	// Initial render (shows "home" button to trigger the first load)
	_render();

	// Then the copies: their events, and what happened before the card was first shown.
	_wireEvents()
		.then(() => (_live ? _loadCopies() : null))
		.catch((e) => console.warn('[files] event wire error:', e));
	window.addEventListener('langchange', () => { _copies.redraw(); _render(); });

	// Listen for slot changes from the bus
	window.__pulsarBus?.on('session-started', ({ slot }) => {
		if (typeof slot === 'number') {
			_slot = slot;
			_live = true;
			_canSendFolder = _oldPeer = false;
			// Reset browser state for the new session
			_crumbs  = [];
			_entries = null;
			_loading = false;
			_error   = null;
			_render();
			_loadCopies();
		}
	});

	window.__pulsarBus?.on('session-ended', () => {
		_live = false;
		_copies.clear();
		_crumbs  = [];
		_entries = null;
		_loading = false;
		_error   = null;
		if (_el) _render();
	});
}

// ── Self-registration ─────────────────────────────────────────────────────────────

_injectStyles();

registerCard({
	id:      'files',
	modes:   ['remote'],          // remote-only per §1.2 and DT-files
	section: 'tools',
	order:   20,
	mount:   _mount,
});
