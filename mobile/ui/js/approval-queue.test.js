import { afterAll, beforeAll, describe, expect, it, setSystemTime } from 'bun:test';
import { ApprovalQueue, ARM_MS, ASK_MS, GAP_MS, cleanName, requestFrom } from './approval-queue.js';
import en from './i18n/en.js';
import kk from './i18n/kk.js';
import ru from './i18n/ru.js';
import tr from './i18n/tr.js';
import zh from './i18n/zh.js';

const req = (reqId, more = {}) => requestFrom('connect', { reqId, peer: `10.0.0.${reqId}:9000`, ...more });

/** A queue with `reqs` in it, the first one on screen and ready for an answer at time 0. */
function ready(...reqs) {
	const q = new ApprovalQueue();
	for (const r of reqs) q.add(r, -ARM_MS);
	q.current(-ARM_MS);
	return q;
}

describe('approval queue', () => {
	it('keeps the request on screen when a newer one comes', () => {
		const q = ready(req(1));
		q.press(0);
		q.add(req(2), 1);
		expect(q.current(2).reqId).toBe(1);
		expect(q.answer(3).reqId).toBe(1);
	});

	it('shows the next one after a pause, and not ready at once', () => {
		const q = ready(req(1), req(2));
		expect(q.answer(0).reqId).toBe(1);
		// The second tap of a double tap.
		expect(q.answer(1)).toBe(null);
		expect(q.current(GAP_MS - 1)).toBe(null);
		expect(q.current(GAP_MS).reqId).toBe(2);
		expect(q.answer(GAP_MS + ARM_MS - 1)).toBe(null);
		expect(q.answer(GAP_MS + ARM_MS).reqId).toBe(2);
		expect(q.size).toBe(0);
	});

	it('drops a tap that began on another request', () => {
		const q = ready(req(1), req(2));
		q.press(0);
		q.remove((r) => r.reqId === 1, 1);
		const later = 1 + GAP_MS;
		expect(q.current(later).reqId).toBe(2);
		expect(q.answer(later + ARM_MS)).toBe(null);
		// Looked at and tapped again.
		q.press(later + ARM_MS);
		expect(q.answer(later + ARM_MS + 1).reqId).toBe(2);
	});

	it('drops a tap that began before the request was ready', () => {
		const q = new ApprovalQueue();
		q.add(req(1), 0);
		q.current(0);
		q.press(ARM_MS - 1);
		expect(q.answer(ARM_MS + 1)).toBe(null);
	});

	it('takes no answer for a request that ran out', () => {
		const q = ready(req(1));
		expect(q.answer(ASK_MS)).toBe(null);
		expect(q.size).toBe(0);
	});

	it('leaves the one on screen when a waiting one is closed', () => {
		const q = ready(req(1), req(2));
		q.remove((r) => r.reqId === 2, 0);
		expect(q.answer(0).reqId).toBe(1);
		expect(q.size).toBe(0);
	});

	it('cleans the name a device chose', () => {
		expect(cleanName('  Living\nroom \u202Epc\u0000 ')).toBe('Livingroom pc');
		expect(cleanName('x'.repeat(500)).length).toBe(64);
		expect(cleanName('\u200B')).toBe(null);
		expect(cleanName(undefined)).toBe(null);
	});
});

/** The host screen itself, on a stand-in DOM: what the sheet says is what gets answered. */
describe('approval sheet', () => {
	const before = { window: globalThis.window, document: globalThis.document, localStorage: globalThis.localStorage };
	const els = new Map();
	const listeners = {};
	const calls = [];
	let now = 1_000_000;

	const element = () => {
		const on = {};
		const classes = new Set();
		return {
			style: {}, dataset: {}, textContent: '', innerHTML: '',
			classList: {
				add: (c) => classes.add(c), remove: (c) => classes.delete(c), contains: (c) => classes.has(c),
				toggle: (c, v) => (v ? classes.add(c) : classes.delete(c)),
			},
			addEventListener: (type, f) => { (on[type] ||= []).push(f); },
			fire: (type) => (on[type] || []).forEach((f) => f({ isTrusted: true, stopPropagation() {} })),
			setAttribute() {}, appendChild() {}, remove() {}, querySelector: () => null, querySelectorAll: () => [],
		};
	};
	const $ = (id) => {
		if (!els.has(id)) els.set(id, element());
		return els.get(id);
	};
	const emit = (name, payload) => listeners[name].forEach((f) => f({ payload }));
	const wait = (ms) => { now += ms; setSystemTime(new Date(now)); };
	/** Any event redraws the sheet, as its timer does. */
	const redraw = () => emit('session-request-closed', { reqId: -1 });
	const tap = (id) => { $('h-req-sheet').fire('pointerdown'); $(id).fire('click'); };
	const answers = () => calls.filter((c) => c.cmd === 'respond_request').map((c) => c.args);
	const open = () => $('h-req-sheet').classList.contains('open');

	beforeAll(async () => {
		wait(0);
		const doc = {
			...element(), hidden: false, getElementById: $, createElement: element, createTextNode: element,
			body: element(), head: element(), documentElement: element(),
		};
		globalThis.document = doc;
		globalThis.localStorage = { getItem: () => null, setItem() {}, removeItem() {} };
		globalThis.window = {
			addEventListener() {}, dispatchEvent() {},
			__TAURI__: {
				core: { invoke: async (cmd, args) => { calls.push({ cmd, args }); return null; } },
				event: { listen: async (name, f) => { (listeners[name] ||= []).push(f); return () => {}; } },
			},
		};
		await import('./screens/host.js');
		const { premount } = await import('./router.js');
		premount('host');
		await new Promise((r) => setTimeout(r, 20));
	});

	afterAll(() => {
		setSystemTime();
		Object.assign(globalThis, before);
	});

	it('answers the request it shows, with the name, then shows the next', () => {
		emit('session-request', { reqId: 11, peer: '10.0.0.1:1', hasPassword: false, name: 'Laptop', id: '123456789' });
		wait(ARM_MS);
		emit('session-request', { reqId: 12, peer: '10.0.0.2:1', hasPassword: true, name: null, id: null });
		expect($('h-req-name').textContent).toBe('Laptop');
		expect($('h-req-detail').textContent).toBe('123 456 789 · 10.0.0.1:1');
		tap('h-req-allow');
		tap('h-req-allow');
		expect(answers()).toEqual([{ reqId: 11, allow: true }]);
		expect(open()).toBe(false);

		wait(GAP_MS);
		redraw();
		expect(open()).toBe(true);
		expect($('h-req-name').textContent).toBe('10.0.0.2:1');
		expect($('h-req-pw-status').textContent).toBe(en['approve.pwBad']);
		tap('h-req-allow');
		expect(answers().length).toBe(1);
		wait(ARM_MS);
		tap('h-req-deny');
		expect(answers()[1]).toEqual({ reqId: 12, allow: false });
	});

	it('does not call a password wrong that was not checked', () => {
		wait(GAP_MS);
		emit('session-request', { reqId: 15, peer: '10.0.0.5:1', hasPassword: true, passwordUnchecked: true });
		expect($('h-req-pw-status').textContent).toBe(en['approve.pwUnchecked']);
		for (const cat of [kk, ru, tr, zh]) {
			expect(cat['approve.pwUnchecked']).toBeTruthy();
			expect(cat['approve.pwUnchecked']).not.toBe(en['approve.pwUnchecked']);
		}
		emit('session-request-closed', { reqId: 15 });
	});

	it('stays open when another device disconnects', () => {
		wait(GAP_MS);
		emit('session-request', { reqId: 21, peer: '10.0.0.3:1' });
		emit('host-peer-disconnected', { sid: 5 });
		expect(open()).toBe(true);
		emit('session-request-closed', { reqId: 21 });
		expect(open()).toBe(false);
	});

	it('drops the pairing request of a device that left', () => {
		wait(GAP_MS);
		emit('pair-request', { reqId: 31, sid: 6, peer: '10.0.0.4:1', name: 'Tablet', fingerprint: 'ab' });
		expect(open()).toBe(true);
		emit('host-peer-disconnected', { sid: 6 });
		expect(open()).toBe(false);
	});
});
