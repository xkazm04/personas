// The one inbox: every question waiting on the operator, from every queue, as InboxItem.
// Four sources, each read-only: the headless App Masters' asks.jsonl files, the app's pending
// manual reviews (personas.db), the armed standup's parked asks (personas_data.db) and the Claude
// Code sessions that are blocked on input. A source that cannot be read is NAMED in `errors`.

import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { DatabaseSync } from 'node:sqlite';
import { readJsonl } from './contract.mjs';
import { firstLine } from './scan.mjs';
import { WAITING_STATES } from './sessions.mjs';

const HERE = path.dirname(fileURLToPath(import.meta.url));
export const DEFAULT_STATE_ROOT = path.resolve(HERE, '..', '..', '.claude', 'master');
export const defaultDbPath = () => path.join(process.env.APPDATA || path.join(os.homedir(), 'AppData', 'Roaming'),
  'com.personas.desktop', 'personas.db');
/** The standup tables live in the USER database beside the main one (db/src/lib.rs init_user_db). */
export const userDbPathFor = (dbPath) => path.join(path.dirname(dbPath), 'personas_data.db');

const REVIEW_QUESTION_DESC_CHARS = 300;
const DEFAULT_REVIEW_OPTIONS = ['approve', 'reject'];

const isoOf = (v) => {
  if (v === undefined || v === null || v === '') return undefined;
  // SQLite datetime('now') text has no zone and is UTC.
  const s = typeof v === 'string' && /^\d{4}-\d\d-\d\d \d\d:\d\d(:\d\d)?$/.test(v) ? `${v.replace(' ', 'T')}Z` : v;
  const d = new Date(s);
  return Number.isNaN(d.getTime()) ? undefined : d.toISOString();
};
function present(obj) {
  const out = {};
  for (const [k, v] of Object.entries(obj)) if (v !== undefined && v !== null) out[k] = v;
  return out;
}
const labelOf = (o) => (o && typeof o === 'object' ? o.label ?? o.title ?? o.action ?? o.name : o);
const labels = (arr) => (Array.isArray(arr) ? arr.map(labelOf).filter((x) => x !== undefined && x !== null && String(x).trim()).map(String) : []);

function openReadOnly(p) {
  if (!fs.existsSync(p)) throw new Error(`database not found at ${p}`);
  const d = new DatabaseSync(p, { readOnly: true });
  d.exec('PRAGMA busy_timeout = 3000');
  return d;
}

// ---------------------------------------------------------------- 1. appmaster

/** (stateRoot, deviceId) => { items, errors } */
export function appmasterAsks(stateRoot, deviceId) {
  const items = []; const errors = [];
  let slugs;
  try {
    slugs = fs.readdirSync(stateRoot, { withFileTypes: true }).filter((e) => e.isDirectory()).map((e) => e.name);
  } catch (e) { return { items, errors: [`appmaster: state root ${stateRoot} unreadable: ${e.code || firstLine(e.message)}`] }; }
  for (const slug of slugs) {
    const file = path.join(stateRoot, slug, 'headless', 'asks.jsonl');
    if (!fs.existsSync(file)) continue;
    // Latest line per askId wins, fields merged (store.mjs latestBy).
    const byId = new Map();
    for (const r of readJsonl(file)) if (r.askId) byId.set(r.askId, { ...(byId.get(r.askId) ?? {}), ...r });
    for (const a of byId.values()) {
      if (a.state !== 'open') continue;
      items.push(present({
        id: `appmaster:${a.askId}`, source: 'appmaster', deviceId, project: a.slug || slug,
        question: String(a.question ?? ''), options: labels(a.options), waitingSince: isoOf(a.raisedAt),
        ref: { slug: a.slug || slug, askId: a.askId },
      }));
    }
  }
  return { items, errors };
}

// ---------------------------------------------------------------- 2. manual reviews

/** suggested_actions is free JSON in the wild: string[], {label}[], {actions: string[]} or null. */
export function reviewOptions(raw) {
  if (raw === undefined || raw === null || raw === '') return DEFAULT_REVIEW_OPTIONS;
  let v; try { v = JSON.parse(String(raw)); } catch { return DEFAULT_REVIEW_OPTIONS; }
  const got = Array.isArray(v) ? labels(v) : labels(v?.actions ?? v?.options);
  return got.length ? got : DEFAULT_REVIEW_OPTIONS;
}

/** (dbPath, deviceId) => { items, errors } */
export function reviewAsks(dbPath, deviceId) {
  let d;
  try { d = openReadOnly(dbPath); } catch (e) { return { items: [], errors: [`review: ${firstLine(e.message)}`] }; }
  try {
    const rows = d.prepare(`select id, persona_id, title, description, severity, suggested_actions, created_at
      from persona_manual_reviews where status = 'pending' order by created_at`).all();
    const items = rows.map((r) => {
      const desc = r.description ? String(r.description).slice(0, REVIEW_QUESTION_DESC_CHARS) : '';
      return present({
        id: `review:${r.id}`, source: 'review', deviceId,
        question: desc ? `${r.title}\n${desc}` : String(r.title ?? ''),
        options: reviewOptions(r.suggested_actions), waitingSince: isoOf(r.created_at),
        ref: { reviewId: r.id },
      });
    });
    return { items, errors: [] };
  } catch (e) {
    return { items: [], errors: [`review: ${firstLine(e.message)}`] };
  } finally { d.close(); }
}

// ---------------------------------------------------------------- 3. standup parked asks

/**
 * Parked asks of the ARMED standup revision, open by the same rule as the app's report
 * (companion/standup/report.rs parked_ask_resolved): resolve.kind 'approval' is open while its
 * companion_approval row (user DB) is 'pending' (a missing row is resolved; an unreadable status
 * keeps it open); 'standup' or no resolve stays open; 'worker' is decided by an in-memory map in
 * the running app that no file holds, so it is kept open and marked ref.unverified = true.
 */
export function standupAsks(userDbPath, deviceId) {
  let d;
  try { d = openReadOnly(userDbPath); } catch (e) { return { items: [], errors: [`standup: ${firstLine(e.message)}`] }; }
  try {
    const head = d.prepare(`select id from companion_standup where status = 'armed'
      order by armed_at desc, revision desc limit 1`).get();
    if (!head) return { items: [], errors: [] };
    const events = d.prepare(`select id, at, project_id, summary, detail_json from companion_standup_event
      where standup_id = ? and kind = 'ask_parked' order by at asc, id asc limit 5000`).all(head.id);
    const approval = d.prepare('select status from companion_approval where id = ?');
    const items = []; const errors = [];
    for (const e of events) {
      let detail = {};
      try { detail = e.detail_json ? JSON.parse(e.detail_json) ?? {} : {}; } catch { /* unparseable: stays open, like the app */ }
      const kind = detail?.resolve?.kind; const rid = detail?.resolve?.id;
      let unverified;
      if (kind === 'approval' && rid) {
        try {
          const row = approval.get(String(rid));
          if (!row || row.status !== 'pending') continue;
        } catch (err) { errors.push(`standup: approval ${rid} status unreadable: ${firstLine(err.message)}`); }
      } else if (kind === 'worker' && rid) unverified = true;
      items.push(present({
        id: `standup:${e.id}`, source: 'standup', deviceId,
        question: String(e.summary ?? ''), options: labels(detail?.options),
        waitingSince: isoOf(typeof e.at === 'number' ? new Date(e.at).toISOString() : e.at),
        ref: present({ standupId: head.id, eventId: e.id, projectId: e.project_id ?? undefined,
          resolveKind: kind, resolveId: rid, unverified }),
      }));
    }
    return { items, errors };
  } catch (e) {
    return { items: [], errors: [`standup: ${firstLine(e.message)}`] };
  } finally { d.close(); }
}

// ---------------------------------------------------------------- 4. blocked sessions

/** (sessions, deviceId) => InboxItem[] */
export function sessionAsks(sessions, deviceId) {
  return (sessions ?? []).filter((s) => WAITING_STATES.has(s.state)).map((s) => {
    const label = s.name || s.cwd || s.id;
    const ref = present({ sessionId: s.id, name: s.name, waitingFor: s.waitingFor });
    if (/permission/i.test(s.waitingFor ?? '')) ref.permission = true;
    return present({
      id: `session:${s.id}`, source: 'session', deviceId: s.deviceId || deviceId,
      question: s.question || `${label} is waiting (${s.waitingFor || s.state})`,
      options: [], ref,
    });
  });
}

/** (opts) => { items: InboxItem[], errors: string[] }  // appmaster asks.jsonl (open) + persona_manual_reviews (pending, readOnly) + standup parked + blocked sessions */
export function collectInbox({ deviceId, stateRoot, dbPath, sessions = [], userDbPath } = {}) {
  const root = stateRoot || DEFAULT_STATE_ROOT;
  const db = dbPath || defaultDbPath();
  const parts = [appmasterAsks(root, deviceId), reviewAsks(db, deviceId),
    standupAsks(userDbPath || userDbPathFor(db), deviceId), { items: sessionAsks(sessions, deviceId), errors: [] }];
  return { items: parts.flatMap((p) => p.items), errors: parts.flatMap((p) => p.errors) };
}
