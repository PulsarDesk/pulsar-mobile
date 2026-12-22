/**
 * Settings → Paired devices: the rows (settings.js wires the buttons).
 * `tr` = the translate function, `date` = epoch ms → text.
 */

import { cleanName } from './approval-queue.js';

export const esc = (v) => String(v).replace(/[<>&"]/g, (c) => ({ '<': '&lt;', '>': '&gt;', '&': '&amp;', '"': '&quot;' }[c]));

export const pairedName = (d) => cleanName(d.name) || d.id || d.fingerprint || '';

/** One device. `blocked`: its control stays blocked until allowed; `paired` false: only that is left. */
export function pairedRow(d, tr, date) {
  const label = (key) => `${esc(tr(key))}: ${esc(pairedName(d))}`;
  const sub = [d.id ? esc(d.id) : '', esc(d.fingerprint)].filter(Boolean).join(' · ');
  const since = d.pairedAt ? esc(tr('m.settings.pairedSince', { d: date(d.pairedAt) })) : '';
  const seen = d.lastSeen ? esc(tr('m.settings.pairedLastSeen', { d: date(d.lastSeen) })) : '';
  const state = d.blocked
    ? [tr('m.settings.pairedBlocked'), d.paired === false ? tr('m.settings.pairedLeft') : ''].filter(Boolean).map(esc).join(' · ')
    : '';
  return `<div class="paired-item">
      <div class="paired-meta">
        <div class="paired-name">${esc(pairedName(d))}</div>
        <div class="paired-sub mono">${sub}</div>
        <div class="paired-sub">${[since, seen].filter(Boolean).join(' · ')}</div>
        ${state ? `<div class="paired-blocked">${state}</div>` : ''}
      </div>
      <div class="paired-actions">
        ${d.blocked ? `<button class="btn btn-ghost paired-allow" data-key="${esc(d.key)}" aria-label="${label('m.settings.pairedAllow')}">${esc(tr('m.settings.pairedAllow'))}</button>` : ''}
        <button class="btn btn-ghost paired-revoke" data-key="${esc(d.key)}" aria-label="${label('m.settings.pairedRevoke')}">${esc(tr('m.settings.pairedRevoke'))}</button>
      </div>
    </div>`;
}

/** Remove the pairing. The text key of what went wrong, or null. */
export async function removePaired(d, invoke) {
  try {
    await invoke('revoke_paired_device', { key: d.key });
    return null;
  } catch (_) {
    return 'm.settings.pairedRevokeFailed';
  }
}

/** What the confirm sheet says before a pairing is removed. */
export function revokeText(d, tr) {
  const text = tr('m.settings.pairedRevokeConfirm', { name: pairedName(d) });
  return d.blocked ? `${text} ${tr('m.settings.pairedRevokeBlocked')}` : text;
}
