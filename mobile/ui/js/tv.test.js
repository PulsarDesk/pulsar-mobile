import { describe, expect, it, afterEach } from 'vitest';
import { isTv } from './tv.js';

const realNav = globalThis.navigator;
const realMM = globalThis.matchMedia;
function env(ua, coarse, fine) {
	Object.defineProperty(globalThis, 'navigator', { value: { userAgent: ua }, configurable: true });
	globalThis.matchMedia = (q) => ({ matches: q.includes('coarse') ? coarse : q.includes('fine') ? fine : false });
}
afterEach(() => {
	Object.defineProperty(globalThis, 'navigator', { value: realNav, configurable: true });
	globalThis.matchMedia = realMM;
});

describe('isTv', () => {
	it('is a TV with no touch and no mouse on Android', () => {
		env('Mozilla/5.0 (Linux; Android 12; BRAVIA 4K) AppleWebKit', false, false);
		expect(isTv()).toBe(true);
		env('Mozilla/5.0 (Linux; Android 11; Chromecast) AppleWebKit', false, false);
		expect(isTv()).toBe(true);
		env('Mozilla/5.0 (Linux; Android 9; AFTKA) AppleWebKit', true, false);
		expect(isTv()).toBe(true);
	});
	it('is not a phone or tablet', () => {
		env('Mozilla/5.0 (Linux; Android 14; Pixel 8) AppleWebKit', true, false);
		expect(isTv()).toBe(false);
	});
});
