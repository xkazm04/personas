// Git repo scan: one ProjectState per repo found under the configured roots.
// Read-only: every git call is plumbing or `--no-optional-locks status`, so a scan never takes the
// index lock or refreshes the index of a repo another session is working in.

import fs from 'node:fs';
import path from 'node:path';
import { execFileSync } from 'node:child_process';
import { projectKey } from './contract.mjs';

/** Per-call ceiling for one git (or claude) invocation. */
export const EXEC_TIMEOUT_MS = 8000;

/**
 * The default `exec`: (cmd, args) => stdout. Throws on a non-zero exit or a timeout; the thrown
 * error's message is the first line of stderr when there is one.
 */
export function defaultExec(cmd, args, { timeout = EXEC_TIMEOUT_MS } = {}) {
  try {
    return execFileSync(cmd, args, {
      encoding: 'utf8', timeout, windowsHide: true, maxBuffer: 16 * 1024 * 1024,
      stdio: ['ignore', 'pipe', 'pipe'],
    });
  } catch (e) {
    throw new Error(firstLine(e.stderr) || firstLine(e.message) || 'failed');
  }
}

export const firstLine = (s) => String(s ?? '').split(/\r?\n/).map((l) => l.trim()).find(Boolean) ?? '';

const SKIP = new Set(['node_modules']);
const isRepo = (dir) => fs.existsSync(path.join(dir, '.git'));

/** (roots) => { dirs: string[], errors: string[] }  // the root itself if a repo, then its direct child repos */
export function findRepos(roots) {
  const dirs = []; const errors = []; const seen = new Set();
  const add = (d) => { const k = d.toLowerCase(); if (!seen.has(k)) { seen.add(k); dirs.push(d); } };
  for (const raw of roots ?? []) {
    const root = path.resolve(String(raw));
    let entries;
    try { entries = fs.readdirSync(root, { withFileTypes: true }); } catch (e) {
      errors.push(`root ${root}: ${e.code || firstLine(e.message)}`);
      continue;
    }
    if (isRepo(root)) add(root);
    for (const ent of entries) {
      if (!ent.isDirectory() || ent.name.startsWith('.') || SKIP.has(ent.name)) continue;
      const dir = path.join(root, ent.name);
      if (isRepo(dir)) add(dir);
    }
  }
  return { dirs, errors };
}

const NO_COMMITS = /does not have any commits|bad default revision|unknown revision|ambiguous argument 'HEAD'/i;
const NO_UPSTREAM = /no upstream|upstream branch|@\{u\}|unknown revision|ambiguous argument/i;

/** (dir, opts) => { project: ProjectState, errors: string[] }  // one repo; a failed read is named, the rest still filled */
export function scanOne(dir, { deviceId, exec = defaultExec } = {}) {
  const name = path.basename(dir);
  const errors = [];
  const git = (...args) => exec('git', ['-C', dir, ...args]);
  const project = { key: projectKey(deviceId, dir), deviceId, name, path: dir, commits30d: 0, dirty: 0 };

  let empty = false;
  try {
    const at = git('log', '-1', '--format=%cI').trim();
    if (at) project.lastCommitAt = new Date(at).toISOString();
  } catch (e) {
    if (NO_COMMITS.test(e.message)) empty = true;
    else errors.push(`${name}: last commit: ${e.message}`);
  }
  if (!empty) {
    try {
      const n = Number.parseInt(git('rev-list', '--count', '--since=30.days', 'HEAD').trim(), 10);
      if (Number.isFinite(n)) project.commits30d = n;
      else errors.push(`${name}: commits30d: unparseable count`);
    } catch (e) { errors.push(`${name}: commits30d: ${e.message}`); }
  }
  try {
    project.dirty = git('--no-optional-locks', 'status', '--porcelain').split(/\r?\n/).filter((l) => l.trim()).length;
  } catch (e) { errors.push(`${name}: dirty: ${e.message}`); }
  try {
    const b = empty ? git('symbolic-ref', '--short', '-q', 'HEAD').trim() : git('rev-parse', '--abbrev-ref', 'HEAD').trim();
    if (b) project.branch = b;
  } catch (e) { errors.push(`${name}: branch: ${e.message}`); }
  if (!empty) {
    try {
      const n = Number.parseInt(git('rev-list', '--count', '@{u}..HEAD').trim(), 10);
      if (Number.isFinite(n)) project.unpushed = n;
    } catch (e) {
      // No upstream is a fact about the repo, not a failed read: the key is simply absent.
      if (!NO_UPSTREAM.test(e.message)) errors.push(`${name}: unpushed: ${e.message}`);
    }
  }
  return { project, errors };
}

/** (roots, opts) => { projects: ProjectState[], errors: string[] }  // a child folder with .git is a repo; read-only git plumbing only */
export function scanRepos(roots, { deviceId, now = new Date(), exec = defaultExec } = {}) {
  void now; // commits30d is relative to git's clock (--since=30.days); kept for signature stability
  const { dirs, errors } = findRepos(roots);
  const projects = [];
  for (const dir of dirs) {
    const r = scanOne(dir, { deviceId, exec });
    projects.push(r.project);
    errors.push(...r.errors);
  }
  return { projects, errors };
}
