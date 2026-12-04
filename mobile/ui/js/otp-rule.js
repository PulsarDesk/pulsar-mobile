/**
 * otp-rule.js — the host's one-time-password switch (Settings → Access to this device).
 *
 * Mirrors pulsar-core `Config::otp_active` / `otp_can_disable` / `enforce_otp_rule`; the
 * Rust `set_config` enforces the same rule, this keeps the UI in step. Fields are the
 * MobileConfig (camelCase) ones: `unattendedAccess`, `connectPassword`, `oneTimePassword`.
 */

/** The switch's stored value (a config without the field = on). */
export function otpSwitch(cfg) {
	return cfg?.oneTimePassword ?? true;
}

/** The host issues and accepts a one-time password right now. */
export function otpActive(cfg) {
	return !cfg?.unattendedAccess && otpSwitch(cfg);
}

/**
 * What the switch shows: `{ on, disabled, note }`, note = 'unattended' | 'needPassword' | null.
 * Unused (off, locked) with unattended access; locked on without a connect password.
 */
export function otpToggle(cfg) {
	if (cfg?.unattendedAccess) return { on: false, disabled: true, note: 'unattended' };
	if (!cfg?.connectPassword) return { on: true, disabled: true, note: 'needPassword' };
	return { on: otpSwitch(cfg), disabled: false, note: null };
}

/**
 * The config patch for a new connect password: removing the password while the one-time
 * password is off turns it back on.
 */
export function connectPasswordPatch(cfg, password) {
	const patch = { connectPassword: password };
	if (!password && cfg?.oneTimePassword === false) patch.oneTimePassword = true;
	return patch;
}
