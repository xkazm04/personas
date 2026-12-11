// Start work on a project on the PC where it lives.
// WP2. Two routes: a project an App Master manages gets the instruction in that master's channel
// (the master decides at its next wake); any other repo gets a background Claude Code session on a
// new worktree branch. Neither route merges or pushes. Every effect is injected (exec, fetch,
// journal), so tests never start a real `claude --bg`.

import fs from 'node:fs';
import path from 'node:path';
import { execFile } from 'node:child_process';
import { fileURLToPath } from 'node:url';
import { Refusal, readJson, readJsonl, normPath, mintId } from './contract.mjs';

/** The Personas checkout this file lives in (scripts/partner/ -> repo root). */
export const PERSONAS_ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..', '..');
export const APPMASTER_CLI = () => path.join(PERSONAS_ROOT, '.claude', 'skills', 'appmaster', 'appmaster.mjs');
/** Mirrors DEFAULT_MANAGED in .claude/skills/appmaster/lib/contract.mjs (the projects it wakes without `headless: true`). */
export const APPMASTER_DEFAULT_MANAGED = ['pof', 'ascent', 'kp'];

/** Appended to every background-session prompt. */
export const SESSION_SUFFIX = [
  '',
  '---',
  'Ground rules from the dev partner: work only on this worktree branch and commit there.',
  'Never merge, never push, never open a pull request.',
  'When you are blocked or need a decision, stop and ask - do not guess.',
].join('\n');

/** (file, args, opts) => Promise<{code, stdout, stderr, error?}>  // never rejects, no shell */
export function execFileP(file, args, opts = {}) {
  return new Promise((resolve) => {
    execFile(file, args, { windowsHide: true, maxBuffer: 8 * 1024 * 1024, timeout: 120_000, ...opts }, (err, stdout, stderr) => {
      const code = err ? (typeof err.code === 'number' ? err.code : 1) : 0;
      const out = { code, stdout: String(stdout ?? ''), stderr: String(stderr ?? '') };
      if (err && typeof err.code !== 'number') out.error = err.message;
      resolve(out);
    });
  });
}

/** A value that a `--flag value` parser would read as a flag gets a leading space. */
const argSafe = (s) => (String(s).startsWith('-') ? ` ${s}` : String(s));

// ---------------------------------------------------------------- App Master lookup

/**
 * The repo root an App Master slug manages: newest `headless/wakes.jsonl` line carrying
 * project.root (what the appmaster's own resolveManaged reads), else state.json project.root
 * (/master's onboarding record), else a root/path/repo field in brief.json itself. The briefs on
 * this PC carry none of the three; the root lives in wakes/state.
 */
export function masterRoot(stateRoot, slug) {
  const dir = path.join(stateRoot, slug);
  const wakes = readJsonl(path.join(dir, 'headless', 'wakes.jsonl')).filter((w) => w?.project?.root);
  if (wakes.length) return { root: wakes.at(-1).project.root, projectId: wakes.at(-1).project.id };
  const state = readJson(path.join(dir, 'state.json'), null);
  if (state?.project?.root) return { root: state.project.root, projectId: state.project.id };
  const brief = readJson(path.join(dir, 'brief.json'), null);
  const r = brief?.root ?? brief?.path ?? (typeof brief?.repo === 'string' ? brief.repo : undefined);
  return r ? { root: r } : null;
}

/** (repoPath, stateRoot) => slug | undefined  // only slugs the appmaster CLI manages */
export function findAppMaster(repoPath, stateRoot) {
  let names; try { names = fs.readdirSync(stateRoot); } catch { return undefined; }
  const want = normPath(repoPath);
  for (const slug of names.sort()) {
    const brief = readJson(path.join(stateRoot, slug, 'brief.json'), null);
    if (!brief) continue;
    if (!APPMASTER_DEFAULT_MANAGED.includes(slug) && brief.headless !== true) continue;
    const m = masterRoot(stateRoot, slug);
    if (m && normPath(m.root) === want) return slug;
  }
  return undefined;
}

/** First UUID in the text, else the first 8-hex token: the id `claude --bg` prints. */
export function parseSessionId(text) {
  const s = String(text ?? '');
  const uuid = s.match(/\b[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}\b/i);
  if (uuid) return uuid[0];
  const short = s.match(/\b[0-9a-f]{8}\b/i);
  return short ? short[0] : undefined;
}

// ---------------------------------------------------------------- local

/**
 * (req, deps) => { via, sessionId?, branch?, detail }  // brief exists -> appmaster queue; else claude --bg on a new worktree branch; never merges, never pushes
 * deps: { exec, stateRoot, appmasterCli, claudeBin, shortId, config }
 */
export async function runLocalDispatch({ path: repoPath, prompt, name } = {}, deps = {}) {
  const exec = deps.exec ?? execFileP;
  if (!repoPath || typeof repoPath !== 'string') throw new Refusal('dispatch needs the repo path');
  if (!prompt || !String(prompt).trim()) throw new Refusal('dispatch needs a non-empty prompt');
  if (!fs.existsSync(path.join(repoPath, '.git'))) throw new Refusal(`${repoPath} is not a git repository on this PC`);

  const stateRoot = deps.stateRoot || deps.config?.masterStateRoot || path.join(PERSONAS_ROOT, '.claude', 'master');
  const slug = findAppMaster(repoPath, stateRoot);
  if (slug) {
    const cli = deps.appmasterCli ?? APPMASTER_CLI();
    const args = [cli, 'say', '--project', slug, '--text', argSafe(prompt)];
    // The appmaster CLI resolves its own state root; point it at the one this match came from.
    const r = await exec(process.execPath, args, { cwd: deps.personasRoot ?? PERSONAS_ROOT, env: { ...process.env, APPMASTER_STATE_ROOT: stateRoot } });
    if (r.code !== 0) {
      throw new Error(`appmaster say --project ${slug} failed (exit ${r.code}): ${(r.stderr || r.stdout || r.error || '').trim().slice(0, 400)}`);
    }
    let said = {}; try { said = JSON.parse(r.stdout); } catch { /* the message was still appended */ }
    return {
      via: 'appmaster', slug,
      detail: `Queued in the ${slug} App Master's channel${said.id ? ` (message ${said.id})` : ''}. `
        + 'No builder was started: the master reads it and decides at its next wake.',
    };
  }

  const shortId = deps.shortId ?? mintId().slice(0, 8);
  const worktree = `partner-${shortId}`;
  const sessionName = name || `partner ${path.basename(repoPath)} ${shortId}`;
  const args = ['--bg', '-n', sessionName, '-w', worktree, '--permission-mode', 'acceptEdits', argSafe(`${prompt}${SESSION_SUFFIX}`)];
  const r = await exec(deps.claudeBin ?? 'claude', args, { cwd: repoPath, windowsHide: true, timeout: 60_000 });
  if (r.code !== 0) {
    throw new Error(`claude --bg failed (exit ${r.code}): ${(r.stderr || r.stdout || r.error || '').trim().slice(0, 400)}`);
  }
  const sessionId = parseSessionId(r.stdout) ?? parseSessionId(r.stderr);
  // Claude Code names a -w worktree's branch `worktree-<name>` (docs; not verified by a real run).
  const branch = `worktree-${worktree}`;
  const out = {
    via: 'session', branch, worktree, name: sessionName,
    detail: `Background session "${sessionName}" started in ${repoPath} on branch ${branch}. `
      + `It commits there and never merges or pushes. Attach with: claude attach ${sessionId ?? `"${sessionName}"`}.`,
  };
  if (sessionId) out.sessionId = sessionId;
  return out;
}

// ---------------------------------------------------------------- hub side

/**
 * (req, deps) => { runId, via: "appmaster"|"session", deviceId, detail }  // journal line BEFORE the effect; unreachable peer throws and leaves no started line
 * deps: { config, portfolio() | mergedPortfolio, logEvent, runLocalDispatch, localDeps, fetchImpl, timeoutMs }
 */
export async function startDispatch({ key, prompt, name } = {}, deps = {}) {
  if (!key) throw new Refusal('dispatch needs a project key');
  if (!prompt || !String(prompt).trim()) throw new Refusal('dispatch needs a non-empty prompt');
  const config = deps.config ?? (await import('./contract.mjs')).loadConfig();
  const logEvent = deps.logEvent ?? (await import('./ledger.mjs')).logEvent;
  const portfolio = deps.portfolio
    ? await deps.portfolio()
    : await (deps.mergedPortfolio ?? (await import('./hub.mjs')).mergedPortfolio)(config);
  const project = (portfolio?.projects ?? []).find((p) => p.key === key);
  if (!project) throw new Refusal(`no project ${key} in the portfolio`);

  const requested = logEvent('dispatch', { key, state: 'requested', prompt: String(prompt), deviceId: project.deviceId, ...(name ? { name } : {}) });
  const runId = requested.id;
  const fail = (error) => {
    logEvent('dispatch', { key, runId, state: 'failed', error });
    return new Refusal(`dispatch to ${project.name} on ${project.deviceId} failed: ${error}`, { runId });
  };

  let result;
  try {
    if (project.deviceId === config.deviceId) {
      result = await (deps.runLocalDispatch ?? runLocalDispatch)({ path: project.path, prompt, name }, deps.localDeps ?? { config });
    } else {
      const peer = (config.peers ?? []).find((p) => p.deviceId === project.deviceId);
      if (!peer) throw new Error(`no peer configured for device ${project.deviceId}`);
      result = await postPeer(peer, '/dispatch', { path: project.path, prompt, name }, deps);
    }
  } catch (e) {
    throw fail(e?.message || String(e));
  }
  const started = { key, runId, state: 'started', via: result.via, detail: result.detail };
  if (result.sessionId) started.sessionId = result.sessionId;
  if (result.branch) started.branch = result.branch;
  logEvent('dispatch', started);
  const out = { runId, via: result.via, deviceId: project.deviceId, detail: result.detail };
  if (result.sessionId) out.sessionId = result.sessionId;
  if (result.branch) out.branch = result.branch;
  return out;
}

/** POST JSON to a peer collector with its bearer token; throws on network, timeout, non-2xx or bad JSON. */
export async function postPeer(peer, route, body, { fetchImpl = globalThis.fetch, timeoutMs = 15_000 } = {}) {
  const url = `${String(peer.url).replace(/\/+$/, '')}${route}`;
  const ctrl = new AbortController();
  let timedOut = false;
  const timer = setTimeout(() => { timedOut = true; ctrl.abort(); }, timeoutMs);
  try {
    let res;
    try {
      res = await fetchImpl(url, {
        method: 'POST', signal: ctrl.signal,
        headers: { Authorization: `Bearer ${peer.token ?? ''}`, 'Content-Type': 'application/json' },
        body: JSON.stringify(body),
      });
    } catch (e) {
      throw new Error(timedOut ? `peer ${peer.deviceId ?? peer.url} timed out after ${timeoutMs} ms` : `peer ${peer.deviceId ?? peer.url} unreachable: ${e?.message || e}`);
    }
    const text = await res.text().catch(() => '');
    let json; try { json = JSON.parse(text); } catch { json = undefined; }
    if (res.status < 200 || res.status > 299) throw new Error(`peer answered HTTP ${res.status}${json?.error ? `: ${json.error}` : ''}`);
    if (!json || typeof json !== 'object') throw new Error('peer answered with bad JSON');
    return json;
  } finally {
    clearTimeout(timer);
  }
}
