// One snapshot of this PC, and the CLI: node collector.mjs snapshot | serve.

import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import {
  PARTNER_HOME, Refusal, SNAPSHOT_SCHEMA, loadConfig, normPath, nowIso, tokenPath,
} from './contract.mjs';
import { DISPATCH_CAP_MESSAGE, PROMPT_MAX, createRateCap, validateDispatchBody } from './auth.mjs';
import { scanRepos as realScanRepos } from './scan.mjs';
import { listSessions as realListSessions } from './sessions.mjs';
import { collectInbox as realCollectInbox } from './asks.mjs';
import { startServer } from './server.mjs';

// The dispatch confinement lives in auth.mjs so the hub-local route (dispatch.mjs) applies the
// very same check; it stays an export of this module.
export { PROMPT_MAX, validateDispatchBody };
const msg = (e) => String(e?.message ?? e).split('\n')[0];

/** (config, deps) => Snapshot  // deps: { scanRepos, listSessions, collectInbox } for tests */
export async function takeSnapshot(config, deps = {}) {
  const { scanRepos = realScanRepos, listSessions = realListSessions, collectInbox = realCollectInbox, now = () => new Date() } = deps;
  const deviceId = config.deviceId; const errors = [];
  let projects = []; let sessions = []; let inbox = [];
  try {
    const r = await scanRepos(config.roots ?? [], { deviceId });
    projects = r.projects ?? []; errors.push(...(r.errors ?? []));
  } catch (e) { errors.push(`scan: ${msg(e)}`); }
  if (!(config.roots ?? []).length) errors.push('scan: no roots configured');
  try {
    const r = await listSessions({ deviceId });
    sessions = r.sessions ?? []; errors.push(...(r.errors ?? []));
  } catch (e) { errors.push(`sessions: ${msg(e)}`); }
  try {
    const r = await collectInbox({
      deviceId, sessions, stateRoot: config.masterStateRoot || undefined, dbPath: config.appDbPath || undefined,
    });
    inbox = r.items ?? []; errors.push(...(r.errors ?? []));
  } catch (e) { errors.push(`inbox: ${msg(e)}`); }
  return {
    schema: SNAPSHOT_SCHEMA, deviceId, deviceName: config.deviceName, takenAt: nowIso(now()),
    projects, sessions, inbox, errors,
  };
}

// ---------------------------------------------------------------- request validation (before any handler)

/**
 * (body) => {item: {id}, choice, notes}
 * Only the item's id is taken from the caller. Its source, options and ref are whatever the caller
 * says they are, so they are dropped here: the handler looks the id up in this PC's own inbox.
 */
export function validateAnswerBody(body) {
  if (!body || typeof body !== 'object' || Array.isArray(body)) throw new Refusal('body must be an object');
  const { item, choice, notes = '' } = body;
  if (!item || typeof item !== 'object' || typeof item.id !== 'string' || !item.id || item.id.length > 300) {
    throw new Refusal('item.id must name an inbox item');
  }
  if (typeof choice !== 'string' || !choice.trim() || choice.length > 2000) throw new Refusal('choice must be a non-empty string');
  if (typeof notes !== 'string' || notes.length > PROMPT_MAX) throw new Refusal(`notes must be a string of at most ${PROMPT_MAX} characters`);
  return { item: { id: item.id }, choice, notes };
}

/**
 * A full snapshot takes ~11 s on a 34-repo PC; the hub waits seconds, not that. Serve the last
 * snapshot at once and refresh it behind the request when it is older than `maxAgeMs`; only the
 * very first request waits for a scan. One refresh at a time. (Director, seam smoke 2026-12-11.)
 * (take, maxAgeMs) => () => Promise<Snapshot>
 */
export function snapshotCache(take, maxAgeMs = 60_000) {
  let last = null; let lastAt = 0; let inflight = null;
  const refresh = () => {
    inflight ??= Promise.resolve().then(take)
      .then((s) => { last = s; lastAt = Date.now(); return s; })
      .finally(() => { inflight = null; });
    return inflight;
  };
  return async () => {
    if (!last) return refresh();
    if (Date.now() - lastAt > maxAgeMs) refresh().catch(() => {});
    return last;
  };
}

/**
 * The handler set `serve` mounts; deps override the lazy WP2 imports in tests.
 * - dispatch: confined (validateDispatchBody), and at most DISPATCH_CAP per window per process -> 429
 * - answer: the caller names an id; the row that is answered is this collector's OWN inbox row
 */
export function makeHandlers(config, deps = {}) {
  const dispatch = deps.runLocalDispatch ?? ((b) => import('./dispatch.mjs').then((m) => m.runLocalDispatch(b, { config })));
  const answer = deps.answerLocal ?? ((item, b) => import('./answer.mjs').then((m) => m.answerLocal(item, b)));
  const snapshot = snapshotCache(() => takeSnapshot(config, deps.snapshotDeps), deps.cacheMs);
  const cap = deps.dispatchCap ?? createRateCap({ now: deps.now });
  return {
    snapshot,
    dispatch: (body) => {
      const b = validateDispatchBody(body, config);
      if (!cap.take()) throw new Refusal(DISPATCH_CAP_MESSAGE, { status: 429 });
      return dispatch(b);
    },
    answer: async (body) => {
      const b = validateAnswerBody(body);
      const own = ((await snapshot()).inbox ?? []).find((i) => i.id === b.item.id);
      if (!own) throw new Refusal(`no inbox item ${b.item.id.slice(0, 80)} on this PC: it may already be answered`);
      return answer(own, { choice: b.choice, notes: b.notes });
    },
  };
}

/**
 * The collector.log writer. A 401/403 line is written at most once per `quietMs` (the next one
 * says how many were held back), and a logged path is cut at 120 characters: a caller without
 * the secret cannot grow the log.
 * (write, opts) => ({method, path, status, ms}) => void
 */
export function makeRequestLogger(write, { now = () => Date.now(), quietMs = 10_000, pathMax = 120 } = {}) {
  let lastRefusedAt = -Infinity; let held = 0;
  return ({ method, path: p, status, ms }) => {
    const t = now();
    let note = '';
    if (status === 401 || status === 403) {
      if (t - lastRefusedAt < quietMs) { held += 1; return; }
      lastRefusedAt = t;
      if (held) { note = ` (+${held} refused requests not logged)`; held = 0; }
    }
    write(`${nowIso(new Date(t))} ${String(method).slice(0, 10)} ${String(p).slice(0, pathMax)} ${status} ${ms}ms${note}\n`);
  };
}

// ---------------------------------------------------------------- CLI

async function serve() {
  const config = loadConfig();
  let token;
  try { token = fs.readFileSync(tokenPath(), 'utf8').trim(); } catch { token = ''; }
  if (!token) {
    process.stderr.write(`no token at ${tokenPath()}: run setup first\n`);
    process.exit(2);
  }
  const logFile = path.join(PARTNER_HOME(), 'collector.log');
  fs.mkdirSync(PARTNER_HOME(), { recursive: true });
  const handlers = makeHandlers(config);
  handlers.snapshot().catch(() => {});   // warm the cache so the hub's first look is instant
  const srv = await startServer({
    config, token, handlers,
    onRequest: makeRequestLogger((line) => fs.appendFileSync(logFile, line)),
  });
  process.stdout.write(`partner collector ${config.deviceId} listening on ${srv.address}:${srv.port}\n`);
  const stop = () => srv.close().then(() => process.exit(0));
  process.on('SIGINT', stop);
  process.on('SIGTERM', stop);
}

async function main(argv) {
  const cmd = argv[0];
  if (cmd === 'snapshot') {
    const snap = await takeSnapshot(loadConfig());
    process.stdout.write(`${JSON.stringify(snap, null, 2)}\n`);
    return;
  }
  if (cmd === 'serve') { await serve(); return; }
  process.stderr.write('usage: node scripts/partner/collector.mjs snapshot | serve\n');
  process.exit(64);
}

const invokedDirectly = process.argv[1]
  && normPath(fileURLToPath(import.meta.url)) === normPath(path.resolve(process.argv[1]));
if (invokedDirectly) {
  main(process.argv.slice(2)).catch((e) => { process.stderr.write(`${msg(e)}\n`); process.exit(1); });
}
