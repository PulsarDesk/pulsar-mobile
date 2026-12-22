/**
 * approval-queue.js — which request the approval sheet (screens/host.js) shows.
 *
 * One request at a time, oldest first: a newer one waits and never replaces the one on
 * screen. An answer counts only for the request the user was looking at (see `answer`).
 * The Rust host limits how many requests can be open and ends each one after 30 s.
 */

/** How long the host waits for an answer (`approvals.rs` ASK_TIME). */
export const ASK_MS = 30_000;
/** A request must be on screen this long before it takes an answer. */
export const ARM_MS = 700;
/** Pause between two requests: the sheet closes, so the change is seen (and a swipe that
 *  dismissed the last one, sheet-swipe.js, is over). */
export const GAP_MS = 400;

/** A device's name as the sheet shows it: the device chose it, so one line, no control or
 *  text-direction characters, not endless. */
export function cleanName(name) {
	if (typeof name !== 'string') return null;
	return name.replace(/[\p{C}\p{Zl}\p{Zp}]/gu, '').trim().slice(0, 64) || null;
}

/** The sheet's request from a `session-request` / `pair-request` payload. */
export function requestFrom(kind, payload) {
	return {
		kind,
		reqId:       payload.reqId,
		sid:         payload.sid ?? null,
		peer:        payload.peer || '?',
		hasPassword: !!payload.hasPassword,
		passwordUnchecked: !!payload.passwordUnchecked,
		name:        cleanName(payload.name),
		id:          payload.id || null,
		fingerprint: payload.fingerprint || '',
	};
}

/** Text key: what the sheet says about the password of a connect request. A right one never gets
 *  here: the host lets that client in without asking. */
export function passwordNote(req) {
	if (req.passwordUnchecked) return 'approve.pwUnchecked';
	return req.hasPassword ? 'approve.pwBad' : 'approve.pwNone';
}

export class ApprovalQueue {
	/** Waiting requests, the shown one first. */
	#queue = [];
	/** reqId on screen, or null. */
	#shown = null;
	#shownAt = 0;
	#nextAt = -Infinity;
	/** The request on screen when the finger went down (undefined = no touch in progress). */
	#pressed;

	get size() { return this.#queue.length; }

	add(req, now) {
		if (this.#queue.some((r) => r.reqId === req.reqId)) return;
		this.#queue.push({ ...req, until: now + ASK_MS });
	}

	/** Take out every request `match` returns true for (closed by the host, session gone). */
	remove(match, now) {
		this.#queue = this.#queue.filter((r) => !match(r));
		if (this.#shown !== null && !this.#queue.some((r) => r.reqId === this.#shown)) {
			this.#shown = null;
			this.#nextAt = now + GAP_MS;
		}
	}

	/** The request to show now, or null. Call it again while `size` > 0. */
	current(now) {
		this.remove((r) => now >= r.until, now);
		if (this.#shown === null && this.#queue.length && now >= this.#nextAt) {
			this.#shown = this.#queue[0].reqId;
			this.#shownAt = now;
		}
		return this.#shown === null ? null : this.#queue[0];
	}

	/** The request on screen has been there long enough to be answered. */
	armed(now) {
		return this.#shown !== null && now - this.#shownAt >= ARM_MS;
	}

	/** A finger went down on the sheet. */
	press(now) {
		this.#pressed = this.armed(now) ? this.#shown : null;
	}

	/**
	 * The user answered: the request this is for, now out of the queue, or null when the tap
	 * must not count (the sheet has just changed, or changed while the finger was down).
	 */
	answer(now) {
		const pressed = this.#pressed;
		this.#pressed = undefined;
		const req = this.current(now);
		if (!req || !this.armed(now)) return null;
		// No press: a gamepad, a TV remote or the swipe gesture.
		if (pressed !== undefined && pressed !== req.reqId) return null;
		this.remove((r) => r === req, now);
		return req;
	}
}
