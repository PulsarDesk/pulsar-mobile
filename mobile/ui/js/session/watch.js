/**
 * watch.js — "Only watch" switch in the session menu (Stream section), pulsar-desktop#19.
 *
 * While on, none of this session's input (touch, keyboard, controllers) reaches the host:
 * the Rust gate (src/watch.rs) drops it, and turning it on lets go of anything held. The
 * switch changes only the active session; new sessions start from Settings →
 * "Only watch when I connect" (config `watchOnly`, seeded by connect_host).
 *
 * Commands: get_watch_only { slot } → bool, set_watch_only { slot, on }.
 */

import { invoke, hasTauri } from '../tauri.js';
import { t } from '../i18n.js';
import { activeSlot } from './session.js';

let _input = null;

/** Show the active session's state on the switch. */
async function refresh() {
	if (!_input || !hasTauri) return;
	try {
		_input.checked = !!(await invoke('get_watch_only', { slot: activeSlot() }));
	} catch (_) {}
}

function mount(el) {
	el.innerHTML = `
		<div class="overlay-row">
			<div style="flex:1;min-width:0">
				<div class="label">${t('m.overlay.watchOnly')}</div>
				<div class="hint">${t('m.overlay.watchOnlyHint')}</div>
			</div>
			<label class="overlay-toggle">
				<input type="checkbox" id="ov-watch-only" aria-label="${t('m.overlay.watchOnly')}" />
				<span class="track"></span>
				<span class="thumb"></span>
			</label>
		</div>`;
	_input = el.querySelector('#ov-watch-only');
	_input.addEventListener('change', async () => {
		const on = _input.checked;
		try {
			await invoke('set_watch_only', { slot: activeSlot(), on });
		} catch (e) {
			console.warn('[watch] set failed:', e);
			refresh();
		}
	});
	refresh();
}

function wireBus() {
	const tryBus = () => {
		const bus = window.__pulsarBus;
		if (!bus) return false;
		// A new session (seeded from the setting) or another pane: follow its state.
		bus.on('session-started', () => refresh());
		bus.on('active-pane-changed', () => refresh());
		return true;
	};
	if (!tryBus()) window.addEventListener('load', () => tryBus(), { once: true });
}

function register() {
	const tryReg = () => {
		const overlay = window.__pulsarOverlay;
		if (!overlay || typeof overlay.registerCard !== 'function') return false;
		overlay.registerCard({
			id:      'watch-only',
			modes:   ['remote', 'game'],
			section: 'stream',
			order:   5,
			mount,
		});
		return true;
	};
	if (!tryReg()) window.addEventListener('overlay-ready', () => tryReg(), { once: true });
}

wireBus();
register();
