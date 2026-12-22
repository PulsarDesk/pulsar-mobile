import { describe, expect, it } from 'bun:test';
import { pairedRow, removePaired, revokeText } from './paired-list.js';
import en from './i18n/en.js';
import kk from './i18n/kk.js';
import ru from './i18n/ru.js';
import tr from './i18n/tr.js';
import zh from './i18n/zh.js';

const t = (key, vars = {}) => en[key].replace(/\{(\w+)\}/g, (_, v) => vars[v]);
const date = (ms) => `day ${ms}`;
const device = { key: 'ab', fingerprint: 'abab', name: 'Laptop', id: '123', pairedAt: 1, lastSeen: 2, blocked: false, paired: true };

describe('paired devices list', () => {
	it('shows a block and offers to lift it', () => {
		const html = pairedRow({ ...device, blocked: true }, t, date);
		expect(html).toContain('Control blocked until you allow it');
		expect(html).toContain('paired-allow');
		expect(html).toContain('paired-revoke');
		expect(html).not.toContain('It removed the pairing itself');
	});

	it('has nothing to allow without a block', () => {
		const html = pairedRow(device, t, date);
		expect(html).not.toContain('paired-allow');
		expect(html).not.toContain('paired-blocked');
	});

	it('says when only the block is left', () => {
		expect(pairedRow({ ...device, blocked: true, paired: false }, t, date)).toContain('It removed the pairing itself');
	});

	it('escapes the name a device chose', () => {
		const html = pairedRow({ ...device, name: '<img src=x>"', blocked: true }, t, date);
		expect(html).not.toContain('<img');
		expect(html).not.toContain('>"');
	});

	it('shows no text-direction or invisible characters from the name', () => {
		const html = pairedRow({ ...device, name: 'a\u202Eb' }, t, date);
		expect(html).toContain('>ab<');
		expect(revokeText({ ...device, name: '\u200B' }, t)).toContain('with 123?');
	});

	it('says that removing the pairing lifts the block', () => {
		expect(revokeText(device, t)).not.toContain('control block');
		expect(revokeText({ ...device, blocked: true }, t)).toContain('This also removes its control block.');
	});

	it('says when a removal could not be saved', async () => {
		const calls = [];
		expect(await removePaired(device, async (...a) => { calls.push(a); return true; })).toBe(null);
		expect(calls).toEqual([['revoke_paired_device', { key: 'ab' }]]);
		const failed = await removePaired(device, async () => { throw 'could not save the paired devices'; });
		expect(t(failed)).toContain('can still connect');
	});

	it('says that a connected device is disconnected', () => {
		const ends = [[en, 'its session ends'], [tr, 'oturumu sonlanır'], [ru, 'сеанс завершится'], [kk, 'сеансы аяқталады'], [zh, '会话将结束']];
		for (const [cat, text] of ends) expect(cat['m.settings.pairedRevokeConfirm']).toContain(text);
	});

	it('has the same keys and placeholders in every language', () => {
		const holes = (s) => (s.match(/\{\w+\}/g) || []).sort();
		for (const cat of [kk, ru, tr, zh]) {
			expect(Object.keys(cat).sort()).toEqual(Object.keys(en).sort());
			for (const key of Object.keys(en)) expect([key, holes(cat[key])]).toEqual([key, holes(en[key])]);
		}
	});

	it('is translated', () => {
		for (const cat of [kk, ru, tr, zh]) {
			for (const key of ['Allow', 'AllowFailed', 'Blocked', 'Left', 'RevokeBlocked', 'RevokeFailed']) {
				const text = cat[`m.settings.paired${key}`];
				expect(text).toBeTruthy();
				expect(text).not.toBe(en[`m.settings.paired${key}`]);
			}
		}
	});
});
