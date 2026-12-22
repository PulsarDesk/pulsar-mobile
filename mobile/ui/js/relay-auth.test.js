import { expect, it } from 'bun:test';

globalThis.window ??= {};
globalThis.localStorage ??= { getItem: () => null, setItem() {} };
const { relayRefusalText } = await import('./relay-auth.js');
const { t } = await import('./i18n.js');

it('tells the refusals of a relay apart from a wrong password', () => {
	expect(relayRefusalText('RELAY_AUTH_THROTTLED')).toBe(t('m.relayAuth.throttled'));
	expect(relayRefusalText(new Error('RELAY_FULL'))).toBe(t('m.relayAuth.full'));
	for (const other of ['', undefined, 'RELAY_AUTH_FAILED', 'RELAY_AUTH_REQUIRED:true:false']) {
		expect(relayRefusalText(other)).toBe(null);
	}
});
