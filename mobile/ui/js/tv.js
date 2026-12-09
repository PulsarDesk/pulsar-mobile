/**
 * tv.js — is this an Android TV / TV box? No touchscreen and no mouse: neither a coarse nor a
 * fine pointer (a TV remote is a D-pad). Fire TV's user agent ("AFT…") counts too. A phone
 * or tablet always reports a coarse pointer, so it never matches.
 */
export function isTv() {
	try {
		if (/\bAFT\w*\b|Android TV|GoogleTV|BRAVIA|SMART-TV/i.test(navigator.userAgent)) return true;
		const coarse = matchMedia('(any-pointer: coarse)').matches;
		const fine = matchMedia('(any-pointer: fine)').matches;
		return /Android/i.test(navigator.userAgent) && !coarse && !fine;
	} catch {
		return false;
	}
}
