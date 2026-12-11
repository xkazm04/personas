// One snapshot of this PC, and the CLI: node collector.mjs snapshot | serve.

import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import {
  INBOX_SOURCES, PARTNER_HOME, Refusal, SNAPSHOT_SCHEMA, loadConfig, normPath, nowIso, tokenPath,
} from './contract.mjs';
import { scanRepos as realScanRepos } from './scan.mjs';
import { listSessions as realListSessions } from './sessions.mjs';
import { collectInbox as realCollectInbox } from './asks.mjs';
import { startServer } from './server.mjs';

export const PROMPT_MAX = 8000;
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

function realDir(p) { try { return fs.realpathSync.native(p); } catch { return null; } }

/** (body, config) => {path, prompt, name?}  // path must be a repo that is a configured root or its direct child */
export function validateDispatchBody(body, config) {
  if (!body || typeof body !== 'object' || Array.isArray(body)) throw new Refusal('body must be an object');
  const { path: p, prompt, name } = body;
  if (typeof prompt !== 'string' || !prompt.trim()) throw new Refusal('prompt must be a non-empty string');
  if (prompt.length > PROMPT_MAX) throw new Refusal(`prompt is over ${PROMPT_MAX} characters`);
  if (name !== undefined && (typeof name !== 'string' || name.length > 200)) throw new Refusal('name must be a string of at most 200 characters');
  if (typeof p !== 'string' || !p.trim() || !path.isAbsolute(p)) throw new Refusal('path must be an absolute path');
  const real = realDir(path.resolve(p));
  if (!real || !fs.existsSync(path.join(real, '.git'))) throw new Refusal('path is not a git repo on this machine');
  const roots = (config.roots ?? []).map((r) => realDir(path.resolve(String(r)))).filter(Boolean).map(normPath);
  const inside = roots.includes(normPath(real)) || roots.includes(normPath(path.dirname(real)));
  if (!inside) throw new Refusal('path is not a repo inside the configured roots');
  return { path: real, prompt, ...(name ? { name } : {}) };
}

/** (body) => {item, choice, notes}  // shape only; the source's own door judges the content */
export function validateAnswerBody(body) {
  if (!body || typeof body !== 'object' || Array.isArray(body)) throw new Refusal('body must be an object');
  const { item, choice, notes = '' } = body;
  if (!item || typeof item !== 'object' || typeof item.id !== 'string' || !INBOX_SOURCES.includes(item.source)) {
    throw new Refusal('item must be an InboxItem');
  }
  if (!item.ref || typeof item.ref !== 'object') throw new Refusal('item.ref is required');
  if (typeof choice !== 'string' || !choice.trim() || choice.length > 2000) throw new Refusal('choice must be a non-empty string');
  if (typeof notes !== 'string' || notes.length > PROMPT_MAX) throw new Refusal(`notes must be a string of at most ${PROMPT_MAX} characters`);
  return { item, choice, notes };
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

/** The handler set `serve` mounts; deps override the lazy WP2 imports in tests. */
export function makeHandlers(config, deps = {}) {
  const dispatch = deps.runLocalDispatch ?? ((b) => import('./dispatch.mjs').then((m) => m.runLocalDispatch(b)));
  const answer = deps.answerLocal ?? ((item, b) => import('./answer.mjs').then((m) => m.answerLocal(item, b)));
  return {
    snapshot: snapshotCache(() => takeSnapshot(config, deps.snapshotDeps), deps.cacheMs),
    dispatch: (body) => dispatch(validateDispatchBody(body, config)),
    answer: (body) => { const b = validateAnswerBody(body); return answer(b.item, b); },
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
    onRequest: ({ method, path: p, status, ms }) => fs.appendFileSync(logFile, `${nowIso()} ${method} ${p} ${status} ${ms}ms\n`),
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
