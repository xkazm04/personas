// When she may speak unprompted: ritual times, the blocked rule, quiet hours.
// CLI: `node scripts/partner/rituals.mjs tick` prints ONE JSON line {due, blocked, quiet, errors}.
// The partner session runs it every 15 minutes and speaks only what it returns.

import { pathToFileURL } from 'node:url';
import { RITUALS, journalPath, loadConfig, readJsonl } from './contract.mjs';
import { UNTRUSTED_NOTICE } from './auth.mjs';

/** "HH:MM" -> minutes since local midnight; NaN for anything else. */
function minutesOf(hhmm) {
  const m = /^(\d{1,2}):(\d{2})$/.exec(String(hhmm ?? '').trim());
  if (!m) return NaN;
  const h = Number(m[1]); const min = Number(m[2]);
  return h < 24 && min < 60 ? h * 60 + min : NaN;
}
const minutesNow = (now) => now.getHours() * 60 + now.getMinutes();
/** Local calendar date YYYY-MM-DD (rituals are per local day, not per UTC day). */
export function localDate(d) {
  const p = (n) => String(n).padStart(2, '0');
  return `${d.getFullYear()}-${p(d.getMonth() + 1)}-${p(d.getDate())}`;
}

/** (Date, config) => boolean  // window may wrap midnight */
export function inQuietHours(now, config) {
  const start = minutesOf(config?.quietHours?.start);
  const end = minutesOf(config?.quietHours?.end);
  if (Number.isNaN(start) || Number.isNaN(end) || start === end) return false;
  const t = minutesNow(now);
  return start < end ? t >= start && t < end : t >= start || t < end;
}

/** True when the journal holds a `ritual` line for this ritual on now's local date. */
function ritualDoneToday(name, now, journal) {
  const today = localDate(now);
  return (journal ?? []).some((l) => {
    if (l?.kind !== 'ritual') return false;
    if ((l.ritual ?? l.key) !== name) return false; // mcp.mjs logs {key, ritual}
    const at = new Date(l.at);
    return !Number.isNaN(at.getTime()) && localDate(at) === today;
  });
}

/** (Date, config, journal lines) => ("morning"|"evening")[]  // due = time passed today and no ritual line for it today */
export function dueRituals(now, config, journal) {
  const quiet = inQuietHours(now, config);
  const due = RITUALS.filter((name) => {
    const at = minutesOf(config?.rituals?.[name]);
    if (Number.isNaN(at) || minutesNow(now) < at) return false;
    if (name === 'morning' && quiet) return false;
    return !ritualDoneToday(name, now, journal);
  });
  // A morning brief missed until evening is stale: the wrap covers the day instead (Director, 12-11).
  return due.includes('evening') ? ['evening'] : due;
}

/** (InboxItem[], Date, config) => InboxItem[]  // waitingSince older than blockedMinutes */
export function blockedDue(inbox, now, config) {
  const limitMs = Number(config?.blockedMinutes ?? 15) * 60_000;
  return (inbox ?? [])
    .filter((i) => {
      const since = new Date(i?.waitingSince ?? NaN).getTime();
      // No waitingSince = we cannot tell how long it waited; it never interrupts.
      return !Number.isNaN(since) && now.getTime() - since > limitMs;
    })
    .sort((a, b) => new Date(a.waitingSince) - new Date(b.waitingSince));
}

/**
 * One tick. Every dependency is injectable; the defaults import the ledger and the hub lazily so
 * this module loads (and its pure functions test) without them.
 * (deps) => { due, blocked, quiet, errors }
 */
export async function tick(deps = {}) {
  const now = deps.now ?? new Date();
  const config = deps.config ?? loadConfig();
  const journal = deps.journal ?? readJsonl(journalPath());
  const errors = [];
  const quiet = inQuietHours(now, config);
  if (quiet) return { due: [], blocked: [], quiet: true, errors };

  const due = dueRituals(now, config, journal);

  let inbox = deps.inbox;
  if (!inbox) {
    try {
      const { mergedPortfolio } = await import('./hub.mjs');
      inbox = (await mergedPortfolio(config))?.inbox ?? [];
    } catch (e) { errors.push(`inbox: ${e?.message ?? e}`); inbox = []; }
  }

  let claimNudge = deps.claimNudge;
  const candidates = blockedDue(inbox, now, config);
  const blocked = [];
  if (candidates.length) {
    if (!claimNudge) {
      try { ({ claimNudge } = await import('./ledger.mjs')); } catch (e) { errors.push(`ledger: ${e?.message ?? e}`); }
    }
    for (const item of claimNudge ? candidates : []) {
      try {
        const r = await claimNudge({ kind: 'blocked_question', key: item.id, now, config });
        if (r?.granted) blocked.push(item);
      } catch (e) { errors.push(`ledger: ${e?.message ?? e}`); break; }
    }
  }
  return { due, blocked, quiet: false, errors };
}

/**
 * The line the partner session reads. A blocked item's question and options were written by
 * another session, so they are printed under `untrusted`, and the line opens with the notice.
 * (tick result) => the same shape with blocked rows relabelled
 */
export function printable(out) {
  if (!out?.blocked?.length) return out;
  const blocked = out.blocked.map((i) => {
    const row = { id: i.id, source: i.source, deviceId: i.deviceId, permission: !!i.ref?.permission };
    if (i.project) row.project = i.project;
    if (i.waitingSince) row.waitingSince = i.waitingSince;
    row.untrusted = { question: i.question, options: i.options ?? [] };
    return row;
  });
  return { notice: UNTRUSTED_NOTICE, ...out, blocked };
}

async function main() {
  const cmd = process.argv[2];
  if (cmd !== 'tick') {
    process.stderr.write('usage: node scripts/partner/rituals.mjs tick\n');
    process.exitCode = 2;
    return;
  }
  const out = await tick();
  process.stdout.write(JSON.stringify(printable(out)) + '\n');
}

if (process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href) {
  main().catch((e) => {
    process.stdout.write(JSON.stringify({ due: [], blocked: [], quiet: false, errors: [`tick: ${e?.message ?? e}`] }) + '\n');
  });
}
