import { describe, expect, it } from 'vitest';
import { connectPasswordPatch, otpActive, otpToggle } from './otp-rule.js';

describe('one-time password switch', () => {
	it('defaults on for a config without the field', () => {
		expect(otpActive({ unattendedAccess: false, connectPassword: '' })).toBe(true);
		expect(otpToggle({ unattendedAccess: false, connectPassword: 'pw' })).toEqual({ on: true, disabled: false, note: null });
	});

	it('is off and locked while unattended access is on', () => {
		const cfg = { unattendedAccess: true, connectPassword: 'pw', oneTimePassword: true };
		expect(otpToggle(cfg)).toEqual({ on: false, disabled: true, note: 'unattended' });
		expect(otpActive(cfg)).toBe(false);
	});

	it('stays on and locked without a connect password', () => {
		expect(otpToggle({ unattendedAccess: false, connectPassword: '', oneTimePassword: false }))
			.toEqual({ on: true, disabled: true, note: 'needPassword' });
	});

	it('can be off with a connect password', () => {
		const cfg = { unattendedAccess: false, connectPassword: 'pw', oneTimePassword: false };
		expect(otpToggle(cfg)).toEqual({ on: false, disabled: false, note: null });
		expect(otpActive(cfg)).toBe(false);
	});

	it('comes back on when the password is removed', () => {
		const off = { unattendedAccess: false, connectPassword: 'pw', oneTimePassword: false };
		expect(connectPasswordPatch(off, '')).toEqual({ connectPassword: '', oneTimePassword: true });
		expect(connectPasswordPatch(off, 'new')).toEqual({ connectPassword: 'new' });
		expect(connectPasswordPatch({ ...off, oneTimePassword: true }, '')).toEqual({ connectPassword: '' });
	});
});
