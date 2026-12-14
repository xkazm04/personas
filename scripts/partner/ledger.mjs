// The append-only journal under PARTNER_HOME: intent, next step, nudge claims, dispatch and answer log.
// One JSON object per line. A kill mid-write loses at most that line: readers skip an unparseable
// line, and the writer starts a fresh line when the file does not end in a newline, so the next
// record is never glued onto a torn one.

import fs from 'node:fs';
import path from 'node:path';
import {
  INTENTS, JOURNAL_KINDS, NUDGE_KINDS, Refusal, journalPath, loadConfig, mintId, nowIso, readJsonl,
} from './contract.mjs';

export const LOCK_RETRY_MS = 50;
export const LOCK_WAIT_MS = 2000;
export const LOCK_STALE_MS = 10_000;

const lockPath = () => `${journalPath()}.lock`;

function present(obj) {
  const out = {};
  for (const [k, v] of Object.entries(obj)) if (v !== undefined && v !== null) out[k] = v;
  return out;
}

/** Append one line, starting a new line first if the previous write was torn. */
function appendLine(line) {
  const p = journalPath();
  fs.mkdirSync(path.dirname(p), { recursive: true });
  let prefix = '';
  try {
    const st = fs.statSync(p);
    if (st.size > 0) {
      const fd = fs.openSync(p, 'r');
      try {
        const b = Buffer.alloc(1);
        fs.readSync(fd, b, 0, 1, st.size - 1);
        if (b[0] !== 0x0a) prefix = '\n';
      } finally { fs.closeSync(fd); }
    }
  } catch (e) { if (e.code !== 'ENOENT') throw e; }
  fs.appendFileSync(p, `${prefix}${JSON.stringify(line)}\n`);
}

/** (kind, fields) => line  // kind in JOURNAL_KINDS; adds id + at */
export function logEvent(kind, fields = {}) {
  if (!JOURNAL_KINDS.includes(kind)) throw new Refusal(`unknown journal kind ${kind}`, { kind, allowed: JOURNAL_KINDS });
  const { id: _id, kind: _k, at, ...rest } = fields ?? {};
  const line = present({ id: mintId(), at: at ?? nowIso(), kind, key: rest.key, ...rest });
  appendLine(line);
  return line;
}

/** () => line[] */
export function readJournal() {
  return readJsonl(journalPath()).filter((l) => l && typeof l === 'object' && typeof l.kind === 'string');
}

const DATE_RE = /^(\d{4})-(\d{2})-(\d{2})$/;
function validDate(s) {
  const m = DATE_RE.exec(String(s ?? ''));
  if (!m) return false;
  const d = new Date(Date.UTC(+m[1], +m[2] - 1, +m[3]));
  return d.getUTCFullYear() === +m[1] && d.getUTCMonth() === +m[2] - 1 && d.getUTCDate() === +m[3];
}
function requireKey(key) {
  if (typeof key !== 'string' || !key.trim()) throw new Refusal('a project key is required', { key });
}

/** (key, fields) => line  // intent in INTENTS; parked requires parkedUntil (ISO date) */
export function setIntent(key, { intent, cadenceDays, parkedUntil, note } = {}) {
  requireKey(key);
  if (!INTENTS.includes(intent)) throw new Refusal(`intent must be one of ${INTENTS.join(', ')}`, { intent });
  if (intent === 'parked' && !validDate(parkedUntil)) throw new Refusal('parked needs parkedUntil as YYYY-MM-DD', { parkedUntil });
  if (intent !== 'parked' && parkedUntil !== undefined && parkedUntil !== null) {
    throw new Refusal('parkedUntil only applies to intent parked', { intent, parkedUntil });
  }
  if (cadenceDays !== undefined && cadenceDays !== null && !(Number.isInteger(cadenceDays) && cadenceDays > 0)) {
    throw new Refusal('cadenceDays must be a positive integer', { cadenceDays });
  }
  if (note !== undefined && note !== null && typeof note !== 'string') throw new Refusal('note must be a string', { note });
  return logEvent('intent', { key, intent, cadenceDays, parkedUntil, note: note || undefined });
}

/** (key, {text}) => line */
export function setNextStep(key, { text } = {}) {
  requireKey(key);
  if (typeof text !== 'string' || !text.trim()) throw new Refusal('next step text is required', { text });
  return logEvent('next_step', { key, text: text.trim() });
}

function foldLedger(lines) {
  const map = new Map();
  const entry = (k) => { if (!map.has(k)) map.set(k, {}); return map.get(k); };
  for (const l of lines) {
    if (!l.key) continue;
    if (l.kind === 'intent') {
      // The latest intent line replaces the earlier one whole: a later 'active' clears parkedUntil.
      const e = entry(l.key);
      for (const f of ['intent', 'cadenceDays', 'parkedUntil', 'note']) delete e[f];
      Object.assign(e, present({ intent: l.intent, cadenceDays: l.cadenceDays, parkedUntil: l.parkedUntil, note: l.note }));
    } else if (l.kind === 'next_step') {
      Object.assign(entry(l.key), present({ nextStep: l.text, nextStepAt: l.at }));
    } else if (l.kind === 'dispatch') {
      const e = entry(l.key);
      if (l.at && (!e.lastDispatchAt || l.at >= e.lastDispatchAt)) e.lastDispatchAt = l.at;
    }
  }
  return map;
}

/** (key) => { intent?, cadenceDays?, parkedUntil?, note?, nextStep?, nextStepAt?, lastDispatchAt? }  // latest line per kind wins */
export function projectLedger(key) {
  return foldLedger(readJournal().filter((l) => l.key === key)).get(key) ?? {};
}

/** () => Map<key, ledger entry> */
export function allLedger() {
  return foldLedger(readJournal());
}

// ---------------------------------------------------------------- the nudge budget

const sleepSync = (ms) => Atomics.wait(new Int32Array(new SharedArrayBuffer(4)), 0, 0, ms);

/** Take the journal lock: create-exclusive, retry, break a lock older than LOCK_STALE_MS. */
export function acquireLock({ waitMs = LOCK_WAIT_MS, staleMs = LOCK_STALE_MS } = {}) {
  const p = lockPath();
  fs.mkdirSync(path.dirname(p), { recursive: true });
  const deadline = Date.now() + waitMs;
  for (;;) {
    try {
      const fd = fs.openSync(p, 'wx');
      const mine = `${process.pid} ${mintId()} ${nowIso()}\n`;
      fs.writeSync(fd, mine);
      return () => {
        try { fs.closeSync(fd); } catch { /* already closed */ }
        // Unlink only a lock that is still ours: if it was broken as stale and taken again, the
        // file at this path belongs to someone else now.
        try { if (fs.readFileSync(p, 'utf8') === mine) fs.unlinkSync(p); } catch { /* gone */ }
      };
    } catch (e) {
      if (e.code !== 'EEXIST' && e.code !== 'EPERM' && e.code !== 'EBUSY') throw e;
    }
    try {
      const age = Date.now() - fs.statSync(p).mtimeMs;
      if (age > staleMs) {
        // Break it by RENAMING to a name only this process uses, then unlinking that. Two breakers
        // cannot both win the rename, and a plain unlink here could delete the fresh lock a faster
        // breaker had already taken at the same path.
        const dead = `${p}.stale.${process.pid}.${mintId()}`;
        try {
          fs.renameSync(p, dead);
          const stillStale = Date.now() - fs.statSync(dead).mtimeMs > staleMs;
          // The file renamed was a fresh lock (taken between the stat and the rename): put it back.
          if (!stillStale && !fs.existsSync(p)) fs.renameSync(dead, p); else fs.unlinkSync(dead);
        } catch { /* another breaker won the rename, or the holder released it */ }
        continue;
      }
    } catch { continue; /* vanished between open and stat: try again at once */ }
    if (Date.now() >= deadline) throw new Refusal('journal lock busy', { lock: p, waitedMs: waitMs });
    sleepSync(LOCK_RETRY_MS);
  }
}

const localDay = (d) => `${d.getFullYear()}-${String(d.getMonth() + 1).padStart(2, '0')}-${String(d.getDate()).padStart(2, '0')}`;
function minutesOf(hhmm) {
  const m = /^(\d{1,2}):(\d{2})$/.exec(String(hhmm ?? '').trim());
  if (!m || +m[1] > 23 || +m[2] > 59) return null;
  return +m[1] * 60 + +m[2];
}
/** (now, {start,end}) => boolean  // local time; a window whose start is after its end wraps midnight */
export function inQuietHours(now, quiet) {
  const s = minutesOf(quiet?.start); const e = minutesOf(quiet?.end);
  if (s === null || e === null || s === e) return false;
  const m = now.getHours() * 60 + now.getMinutes();
  return s < e ? m >= s && m < e : m >= s || m < e;
}

/** (claim) => { granted: boolean, reason: string }  // ATOMIC check-and-append: global + per-kind daily budget, quiet hours, same (kind,key) once per day. A refused claim is journaled as deferred */
export function claimNudge({ kind, key, now = new Date(), config } = {}) {
  if (!NUDGE_KINDS.includes(kind)) throw new Refusal(`nudge kind must be one of ${NUDGE_KINDS.join(', ')}`, { kind });
  requireKey(key);
  const cfg = config ?? loadConfig();
  const release = acquireLock();
  try {
    const today = localDay(now);
    const granted = readJournal().filter((l) => l.kind === 'nudge' && l.granted === true && l.at && localDay(new Date(l.at)) === today);
    let reason = 'granted';
    if (inQuietHours(now, cfg.quietHours)) reason = 'quiet_hours';
    else if (granted.some((l) => l.nudgeKind === kind && l.key === key)) reason = 'already_today';
    else if (granted.length >= Number(cfg.nudgeBudgetPerDay ?? 0)) reason = 'budget_day';
    else if (granted.filter((l) => l.nudgeKind === kind).length >= Number(cfg.nudgeBudgetPerKind ?? 0)) reason = 'budget_kind';
    const ok = reason === 'granted';
    logEvent('nudge', { at: nowIso(now), key, nudgeKind: kind, granted: ok, reason });
    return { granted: ok, reason };
  } finally { release(); }
}

/** (opts) => line[]  // refused claims since the given ISO time, for the next ritual */
export function deferredNudges({ since } = {}) {
  const t = since ? new Date(since).getTime() : -Infinity;
  if (Number.isNaN(t)) throw new Refusal('since must be an ISO time', { since });
  return readJournal().filter((l) => l.kind === 'nudge' && l.granted === false && new Date(l.at).getTime() >= t);
}
