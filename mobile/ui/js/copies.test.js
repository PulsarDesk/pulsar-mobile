import { describe, expect, it } from 'bun:test';
import en from './i18n/en.js';
import kk from './i18n/kk.js';
import ru from './i18n/ru.js';
import tr from './i18n/tr.js';
import zh from './i18n/zh.js';

globalThis.window ??= {};
const { actionsFor, copyText, fmtSize, leftOutText, notice, percent, reasonText } = await import('./copies.js');

const t = (key, vars = {}) => {
	if (!(key in en)) throw new Error('no text: ' + key);
	return en[key].replace(/\{(\w+)\}/g, (_, v) => vars[v]);
};
const GB = 1024 ** 3;
const copy = {
	role: 'client', session: 0, id: 'a', name: 'Portal', outgoing: false, state: 'running', files: 120, files_total: 4000,
	bytes: GB, bytes_total: 4 * GB, bytes_per_s: 35 * 1024 * 1024, problems: [], problem_count: 0, links: 0,
	confirmed: true, preparing: false, uri: '', mime: '', location: '', left_out: [],
};
// pulsar-core `transfer::Reason`.
const REASONS = ['cancelled', 'paused', 'disconnected', 'no_control', 'no_space', 'refused', 'busy', 'disk_error', 'not_found',
	'corrupt', 'peer_too_old', 'incomplete', 'protocol', 'unreadable', 'changed', 'bad_name', 'other'];

describe('a copy in words', () => {
	it('says how far it is', () => {
		expect(copyText(copy, t)).toBe('25% · 1.0 GB of 4.0 GB · 120 of 4000 files · 35.0 MB/s');
		expect(copyText({ ...copy, bytes_total: null, files_total: null }, t)).toBe('1.0 GB · 35.0 MB/s');
		expect(copyText({ ...copy, preparing: true, state: 'waiting' }, t)).toBe('Preparing… · 25%');
	});

	it('is at 100 % only when it is over', () => {
		expect(percent({ ...copy, bytes: 4 * GB })).toBe(99);
		expect(percent({ ...copy, bytes: 0, bytes_total: 0, state: 'done' })).toBe(100);
		expect(percent({ ...copy, bytes_total: null })).toBe(null);
	});

	it('gives every reason its own text, in every language', () => {
		const texts = REASONS.map((reason) => reasonText({ ...copy, state: 'failed', reason }, t));
		expect(new Set(texts).size).toBe(REASONS.length);
		// One from a later version.
		expect(reasonText({ ...copy, reason: 'new_reason' }, t)).toBe(texts.at(-1));
		for (const [code, lang] of Object.entries({ tr, ru, kk, zh })) {
			const missing = Object.keys(en).filter((k) => k.startsWith('m.copy.') && !lang[k]);
			expect({ code, missing }).toEqual({ code, missing: [] });
			for (const k of Object.keys(en).filter((k) => k.startsWith('m.copy.'))) {
				const vars = (s) => (s.match(/\{\w+\}/g) || []).sort();
				expect(vars(lang[k])).toEqual(vars(en[k]));
			}
		}
	});

	it('names the side that has to act', () => {
		const full = { ...copy, state: 'paused', reason: 'no_space' };
		expect(reasonText(full, t)).toContain('this phone');
		expect(reasonText({ ...full, outgoing: true }, t)).toContain('other device');
		expect(reasonText({ ...full, outgoing: true, id: 'prepare-1' }, t)).toContain('this phone');
		const control = { ...copy, state: 'paused', reason: 'no_control' };
		expect(reasonText({ ...control, role: 'host' }, t)).not.toBe(reasonText(control, t));
	});

	it('names files that were left out', () => {
		expect(leftOutText(copy, t)).toBe('');
		const c = { ...copy, left_out: ['x'], problems: [{ path: 'a/b' }, { path: 'c' }, { path: 'd' }], problem_count: 70, links: 2 };
		expect(leftOutText(c, t)).toContain('71');
		expect(leftOutText(c, t)).toContain('x, a/b, c, …');
		expect(leftOutText(c, t)).toContain('2');
	});

	it('does not claim that an old computer got the file', () => {
		const c = { ...copy, outgoing: true, state: 'done', confirmed: false };
		expect(copyText(c, t)).toBe(en['m.copy.unconfirmed']);
		expect(notice(c, t)).toBe(null);
	});
});

describe('what can be done', () => {
	it('fits the state', () => {
		expect(actionsFor(copy)).toEqual(['pause', 'cancel']);
		expect(actionsFor({ ...copy, state: 'waiting', preparing: true })).toEqual(['cancel']);
		expect(actionsFor({ ...copy, state: 'paused', reason: 'no_space' })).toEqual(['resume', 'cancel']);
		expect(actionsFor({ ...copy, state: 'paused', reason: 'disconnected' })).toEqual(['cancel']);
		expect(actionsFor({ ...copy, state: 'failed', reason: 'refused' })).toEqual(['dismiss']);
		const done = { ...copy, state: 'done', uri: 'content://x', mime: 'image/png' };
		expect(actionsFor(done)).toEqual(['open', 'share', 'dismiss']);
		expect(actionsFor({ ...done, mime: 'vnd.android.document/directory' })).toEqual(['open', 'dismiss']);
		expect(actionsFor({ ...done, uri: '' })).toEqual(['dismiss']);
	});
});

describe('what is said out loud', () => {
	it('speaks when a copy ends or is stuck, not when the user did it', () => {
		expect(notice(copy, t)).toBe(null);
		expect(notice({ ...copy, state: 'done' }, t)).toBe(null);
		expect(notice({ ...copy, state: 'done', location: 'Download/x' }, t)).toContain('Download/x');
		expect(notice({ ...copy, state: 'paused', reason: 'disconnected' }, t)).toContain('Portal: ');
		expect(notice({ ...copy, state: 'paused', reason: 'paused' }, t)).toBe(null);
		expect(notice({ ...copy, state: 'failed', reason: 'cancelled' }, t)).toBe(null);
	});
});

it('writes sizes', () => {
	expect([0, 1023, 1536, 100 * GB].map(fmtSize)).toEqual(['0 B', '1023 B', '1.5 KB', '100.0 GB']);
});
