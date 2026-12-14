// The hub view: this PC merged with every reachable peer.
// WP2. Every dependency is injectable so the tests never need a real collector, peer or ledger.

import { validateSnapshot, normPath, projectKey } from './contract.mjs';
import { signedExchange } from './auth.mjs';

const DAY_MS = 86_400_000;

/**
 * (peer, opts) => { ok: true, snapshot } | { ok: false, error }  // validates with validateSnapshot
 * The request is signed and the reply's signature is verified over the exact bytes received
 * BEFORE they are parsed: an unsigned or forged reply is `peer response signature invalid`.
 */
export async function fetchPeer(peer, { fetchImpl = globalThis.fetch, timeoutMs = 20000, now } = {}) {   // a cold collector scans ~11 s; warm it answers at once
  const url = `${String(peer?.url ?? '').replace(/\/+$/, '')}/snapshot`;
  const r = await signedExchange(peer, { method: 'GET', route: '/snapshot', fetchImpl, timeoutMs, ...(now ? { now } : {}) });
  if (!r.ok) return { ok: false, error: r.code === 'signature' ? r.error : `${r.error} (${url})` };
  if (r.status !== 200) return { ok: false, error: `HTTP ${r.status} from ${url}` };
  let body;
  try { body = JSON.parse(r.text); } catch { return { ok: false, error: `bad JSON from ${url}` }; }
  const problems = validateSnapshot(body);
  if (problems.length) return { ok: false, error: `invalid snapshot from ${url}: ${problems.join('; ')}` };
  return { ok: true, snapshot: body };
}

/**
 * (config, deps) => { devices: {deviceId, deviceName, reachable, takenAt?, error?}[], projects, sessions, inbox }
 * An unreachable peer is a device row with reachable:false, never missing. Each project gains
 * `ledger`. Extra: `errors[]` names every source that could not be read (snapshot errors are
 * prefixed with the device id).
 *
 * A peer speaks for itself only. Its whole snapshot is refused (reachable:false, the error says
 * why) when it claims this hub's deviceId, a deviceId another peer already holds, or one that
 * differs from the deviceId configured for that peer. Inside an accepted snapshot a project,
 * session or inbox row naming another device, and a project whose key is not the key of its own
 * device and path, is dropped and counted in `errors`.
 */
export async function mergedPortfolio(config, deps = {}) {
  const takeSnapshot = deps.takeSnapshot ?? (async (c) => (await import('./collector.mjs')).takeSnapshot(c));
  const peerFetch = deps.fetchPeer ?? ((peer) => fetchPeer(peer, { fetchImpl: deps.fetchImpl, timeoutMs: deps.timeoutMs }));
  const peers = Array.isArray(config?.peers) ? config.peers : [];

  const [local, ...remote] = await Promise.all([
    Promise.resolve().then(() => takeSnapshot(config)).then(
      (snapshot) => ({ ok: true, snapshot }),
      (e) => ({ ok: false, error: `local snapshot failed: ${e?.message || e}` })),
    ...peers.map((p) => Promise.resolve().then(() => peerFetch(p)).catch((e) => ({ ok: false, error: String(e?.message || e) }))),
  ]);

  const out = { devices: [], projects: [], sessions: [], inbox: [], errors: [] };
  const taken = new Set();   // deviceIds already spoken for
  const add = (r, fallback, extra, expectId) => {
    let res = r;
    if (res.ok && expectId !== undefined) {
      const id = res.snapshot.deviceId;
      const shown = JSON.stringify(String(id).slice(0, 80));
      if (id === config?.deviceId) res = { ok: false, error: `the peer claims this hub's deviceId ${shown}: give each PC its own deviceId in its partner config` };
      else if (taken.has(id)) res = { ok: false, error: `the peer claims deviceId ${shown}, which another device already holds` };
      else if (expectId && id !== expectId) res = { ok: false, error: `the peer says it is ${shown} but is configured as ${JSON.stringify(expectId)}: fix the peer's deviceId in the hub config` };
    }
    if (!res.ok) {
      out.devices.push({ deviceId: fallback.deviceId, deviceName: fallback.deviceName, reachable: false, error: res.error, ...extra });
      out.errors.push(`${fallback.deviceId}: ${res.error}`);
      return;
    }
    const s = res.snapshot;
    taken.add(s.deviceId);
    let dropped = 0;
    const own = (rows, extraTest = () => true) => (rows ?? []).filter((row) => {
      const ok = !!row && typeof row === 'object' && row.deviceId === s.deviceId && extraTest(row);
      if (!ok) dropped += 1;
      return ok;
    });
    out.devices.push({ deviceId: s.deviceId, deviceName: s.deviceName, reachable: true, takenAt: s.takenAt, ...extra, errors: s.errors ?? [] });
    out.projects.push(...own(s.projects, (p) => typeof p.path === 'string' && p.key === projectKey(s.deviceId, p.path)));
    out.sessions.push(...own(s.sessions));
    out.inbox.push(...own(s.inbox));
    for (const e of s.errors ?? []) out.errors.push(`${s.deviceId}: ${e}`);
    if (dropped) out.errors.push(`${s.deviceId}: dropped ${dropped} row${dropped === 1 ? '' : 's'} that named another device or carried a foreign project key`);
  };
  add(local, { deviceId: config?.deviceId, deviceName: config?.deviceName }, { local: true });
  if (config?.deviceId) taken.add(config.deviceId);
  peers.forEach((p, i) => add(remote[i], { deviceId: p.deviceId ?? p.name ?? p.url, deviceName: p.name ?? p.deviceId ?? p.url }, { url: p.url }, p.deviceId ?? ''));

  // One journal read per merge (allLedger), not one per project. `deps.projectLedger` is still
  // honoured for callers that inject a per-key lookup.
  let ledgerOfKey = deps.projectLedger;
  if (!ledgerOfKey) {
    try {
      const map = (deps.allLedger ?? (await import('./ledger.mjs')).allLedger)() ?? new Map();
      ledgerOfKey = (k) => map.get(k);
    } catch (e) {
      out.errors.push(`ledger: ${e?.message || e}`);
      ledgerOfKey = () => ({});
    }
  }
  for (const p of out.projects) {
    try { p.ledger = ledgerOfKey(p.key) ?? {}; } catch (e) {
      p.ledger = {};
      out.errors.push(`ledger ${p.key}: ${e?.message || e}`);
    }
  }
  return out;
}

// ---------------------------------------------------------------- neglect

/** Ledger entry for a key from a Map, a plain object, or the project's own merged `ledger`. */
export function ledgerOf(ledgerMap, project) {
  const k = project?.key;
  const hit = ledgerMap instanceof Map ? ledgerMap.get(k) : ledgerMap?.[k];
  return hit ?? project?.ledger ?? {};
}

/** True when cwd is the project path or inside it (normPath prefix on a separator boundary). */
export function insidePath(cwd, root) {
  const c = normPath(cwd); const r = normPath(root);
  return !!r && (c === r || c.startsWith(`${r}\\`));
}

/** ISO of the newest activity: lastCommitAt or the newest same-device session started inside the path. */
export function lastActivityAt(project, sessions = []) {
  const times = [];
  if (project?.lastCommitAt) times.push(Date.parse(project.lastCommitAt));
  for (const s of sessions) {
    if (s?.deviceId !== project?.deviceId || !s.startedAt || !insidePath(s.cwd, project.path)) continue;
    times.push(typeof s.startedAt === 'number' ? s.startedAt : Date.parse(s.startedAt));
  }
  const ok = times.filter((t) => Number.isFinite(t));
  return ok.length ? new Date(Math.max(...ok)).toISOString() : undefined;
}

/** Whole days since the project's last activity, or undefined when none is known. */
export function idleDaysOf(project, sessions, now = new Date()) {
  const at = lastActivityAt(project, sessions);
  if (!at) return undefined;
  return Math.max(0, Math.floor((now.getTime() - Date.parse(at)) / DAY_MS));
}

/** Local calendar date YYYY-MM-DD. */
export function localDate(d = new Date()) {
  const p = (n) => String(n).padStart(2, '0');
  return `${d.getFullYear()}-${p(d.getMonth() + 1)}-${p(d.getDate())}`;
}

/**
 * (portfolio, ledgerMap, opts) => { key, name, deviceId, idleDays?, cadenceDays, nextStep?, reason, intent, lastActivityAt? }[]
 * Active projects whose idle days reached their cadence (reason 'idle', or 'no_activity_recorded'
 * when no commit and no session is known), plus parked projects whose parkedUntil has come
 * (reason 'parked_until_passed'). Most idle first; unknown idleness sorts first.
 */
export function neglectDue(portfolio, ledger, { now = new Date(), config } = {}) {
  const today = localDate(now);
  const sessions = portfolio?.sessions ?? [];
  const fallbackCadence = config?.cadenceDays ?? 3;
  const due = [];
  for (const p of portfolio?.projects ?? []) {
    const l = ledgerOf(ledger, p);
    const cadenceDays = l.cadenceDays ?? fallbackCadence;
    const lastAt = lastActivityAt(p, sessions);
    const idleDays = idleDaysOf(p, sessions, now);
    let reason;
    if (l.intent === 'active') {
      if (idleDays === undefined) reason = 'no_activity_recorded';
      else if (idleDays >= cadenceDays) reason = 'idle';
    } else if (l.intent === 'parked' && l.parkedUntil && String(l.parkedUntil).slice(0, 10) <= today) {
      reason = 'parked_until_passed';
    }
    if (!reason) continue;
    const row = { key: p.key, name: p.name, deviceId: p.deviceId, cadenceDays, reason, intent: l.intent };
    if (idleDays !== undefined) row.idleDays = idleDays;
    if (lastAt) row.lastActivityAt = lastAt;
    if (l.nextStep) row.nextStep = l.nextStep;
    if (l.parkedUntil && l.intent === 'parked') row.parkedUntil = l.parkedUntil;
    due.push(row);
  }
  const rank = (r) => (r.idleDays === undefined ? Infinity : r.idleDays);
  return due.sort((a, b) => rank(b) - rank(a) || String(a.name).localeCompare(String(b.name)));
}

/** (portfolio, ledgerMap) => ProjectState[]  // projects with no intent line yet: triage material */
export function untriaged(portfolio, ledger) {
  return (portfolio?.projects ?? []).filter((p) => !ledgerOf(ledger, p).intent);
}
