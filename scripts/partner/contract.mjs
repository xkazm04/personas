// The dev partner's frozen contract (WP0). Every wire-level identifier lives here and nowhere
// else: schema ids, journal line kinds, MCP tool names, collector routes, config keys, defaults.
// Design: Spark idea `dev-partner` (2026-12-11). No package edits this file after the fan-out
// without the Director; a package that needs a new identifier asks for it.
//
// Shapes (JSDoc, the single statement of each):
//
// @typedef {{ key:string, deviceId:string, name:string, path:string, lastCommitAt?:string,
//   commits30d:number, dirty:number, branch?:string, unpushed?:number }} ProjectState
// @typedef {{ id:string, deviceId:string, cwd:string, name?:string, kind?:string,
//   state:string, waitingFor?:string, startedAt?:string, question?:string }} SessionState
// @typedef {{ id:string, source:'appmaster'|'review'|'standup'|'session', deviceId:string,
//   project?:string, question:string, options:string[], waitingSince?:string, ref:object }} InboxItem
// @typedef {{ schema:'partner-snapshot/1', deviceId:string, deviceName:string, takenAt:string,
//   projects:ProjectState[], sessions:SessionState[], inbox:InboxItem[], errors:string[] }} Snapshot
//
// ABSENT VALUE CONVENTION: omit the key. `null` is never written to a snapshot or the journal.
// `errors` is always present (possibly empty): a source that could not be read is NAMED there,
// so "could not look" is never the same output as "nothing there".

import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import crypto from 'node:crypto';

export const SNAPSHOT_SCHEMA = 'partner-snapshot/1';
export const INTENTS = ['active', 'parked', 'archived'];
export const INBOX_SOURCES = ['appmaster', 'review', 'standup', 'session'];

/** Journal line kinds. Latest line per (kind, key) wins for intent / next_step; the rest are events. */
export const JOURNAL_KINDS = ['intent', 'next_step', 'nudge', 'dispatch', 'answer', 'ritual'];
/** Nudge kinds the budget is claimed against. */
export const NUDGE_KINDS = ['blocked_question', 'neglected_project'];
export const RITUALS = ['morning', 'evening'];

/** MCP tool names, exactly as registered. */
export const MCP_TOOLS = [
  'portfolio_list', 'portfolio_project', 'portfolio_set_intent', 'portfolio_set_next_step',
  'neglect_due', 'inbox_list', 'inbox_answer', 'dispatch_start',
  'brief_morning', 'wrap_evening', 'nudge_claim',
];

/** Collector HTTP routes. Every request is HMAC-signed with the shared secret (auth.mjs); the secret never travels. */
export const ROUTES = { snapshot: 'GET /snapshot', dispatch: 'POST /dispatch', answer: 'POST /answer' };
/** POST /dispatch body {path, prompt, name}; POST /answer body {item: {id}, choice, notes} - the collector answers its OWN row with that id. */

export const DEFAULTS = Object.freeze({
  port: 17480,
  roots: [],                       // directories whose child folders are scanned for git repos
  peers: [],                       // [{ deviceId, name, url, token }] - the hub lists the other PC here
  role: 'hub',                     // 'hub' | 'collector'
  cadenceDays: 3,                  // an active project with no commit and no session for this long is neglected
  blockedMinutes: 15,              // a question older than this may interrupt
  nudgeBudgetPerDay: 4,            // global ceiling on unprompted speech between rituals
  nudgeBudgetPerKind: 3,
  quietHours: { start: '22:00', end: '07:30' },
  rituals: { morning: '08:30', evening: '18:00' },
  voice: { sid: 3, engineDir: '' },   // engineDir '' = <home>/.personas/companion-tts
  masterStateRoot: '',             // '' = <personas repo>/.claude/master
  appDbPath: '',                   // '' = %APPDATA%/com.personas.desktop/personas.db
});

export class Refusal extends Error {
  constructor(message, detail = {}) { super(message); this.name = 'Refusal'; this.detail = detail; }
}

// ---------------------------------------------------------------- paths

export const PARTNER_HOME = () => process.env.PARTNER_HOME || path.join(os.homedir(), '.personas', 'partner');
export const configPath = () => path.join(PARTNER_HOME(), 'config.json');
export const journalPath = () => path.join(PARTNER_HOME(), 'journal.jsonl');
export const tokenPath = () => path.join(PARTNER_HOME(), 'token');
/** The partner session marks itself here so the Stop hook speaks for it alone: {sessionId}. */
export const partnerSessionPath = () => path.join(PARTNER_HOME(), 'partner-session.json');
/** Playback state of the speak hook: {pid} of the current player, cut on the next turn. */
export const speakStatePath = () => path.join(PARTNER_HOME(), 'speak-state.json');

// ---------------------------------------------------------------- small helpers

export const nowIso = (d = new Date()) => d.toISOString();
export const mintId = () => crypto.randomBytes(6).toString('hex');
export const normPath = (p) => String(p || '').replace(/\//g, '\\').replace(/\\+$/, '').toLowerCase();
/** The join key of a project across snapshot and ledger. */
export const projectKey = (deviceId, p) => `${deviceId}:${normPath(p)}`;

export function readJson(p, fallback = null) {
  try { return JSON.parse(fs.readFileSync(p, 'utf8').replace(/^﻿/, '')); } catch { return fallback; }
}
export function writeJson(p, v) {
  fs.mkdirSync(path.dirname(p), { recursive: true });
  const tmp = `${p}.${process.pid}.tmp`;
  fs.writeFileSync(tmp, JSON.stringify(v, null, 2) + '\n');
  fs.renameSync(tmp, p);
}
/** Append-only: one whole line per record, so a kill mid-write loses at most the last line. */
export function appendJsonl(p, v) {
  fs.mkdirSync(path.dirname(p), { recursive: true });
  fs.appendFileSync(p, JSON.stringify(v) + '\n');
}
export function readJsonl(p) {
  let text; try { text = fs.readFileSync(p, 'utf8').replace(/^﻿/, ''); } catch { return []; }
  return text.split('\n').filter(Boolean)
    .map((l) => { try { return JSON.parse(l); } catch { return null; } }).filter(Boolean);
}

/** Config = DEFAULTS overlaid by config.json, plus this device's identity. */
export function loadConfig() {
  const file = readJson(configPath(), {});
  return {
    ...DEFAULTS, ...file,
    quietHours: { ...DEFAULTS.quietHours, ...(file.quietHours ?? {}) },
    rituals: { ...DEFAULTS.rituals, ...(file.rituals ?? {}) },
    voice: { ...DEFAULTS.voice, ...(file.voice ?? {}) },
    deviceId: file.deviceId || os.hostname().toLowerCase(),
    deviceName: file.deviceName || os.hostname(),
  };
}
export const saveConfig = (cfg) => writeJson(configPath(), cfg);

/** string[] of problems; empty = a valid snapshot. Used by the hub before trusting a peer. */
export function validateSnapshot(s) {
  const e = [];
  if (!s || typeof s !== 'object') return ['not an object'];
  if (s.schema !== SNAPSHOT_SCHEMA) e.push(`schema is ${s.schema}, want ${SNAPSHOT_SCHEMA}`);
  for (const k of ['deviceId', 'deviceName', 'takenAt']) if (typeof s[k] !== 'string' || !s[k]) e.push(`${k} missing`);
  for (const k of ['projects', 'sessions', 'inbox', 'errors']) if (!Array.isArray(s[k])) e.push(`${k} is not an array`);
  for (const i of s.inbox ?? []) if (!INBOX_SOURCES.includes(i.source)) e.push(`inbox source ${i.source}`);
  return e;
}
