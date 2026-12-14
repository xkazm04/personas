import test from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { execFileSync } from 'node:child_process';
import { findRepos, scanOne, scanRepos } from '../scan.mjs';
import { projectKey } from '../contract.mjs';

const tmp = fs.mkdtempSync(path.join(os.tmpdir(), 'partner-scan-'));
process.env.PARTNER_HOME = path.join(tmp, 'home');
test.after(() => fs.rmSync(tmp, { recursive: true, force: true }));

const git = (cwd, ...args) => execFileSync('git', ['-C', cwd, '-c', 'user.name=t', '-c', 'user.email=t@example.invalid',
  '-c', 'commit.gpgsign=false', ...args], { encoding: 'utf8', stdio: ['ignore', 'pipe', 'pipe'] });

function makeTree() {
  const root = path.join(tmp, 'root');
  fs.mkdirSync(root, { recursive: true });
  const full = path.join(root, 'full'); fs.mkdirSync(full);
  git(full, 'init', '-q', '-b', 'main');
  fs.writeFileSync(path.join(full, 'a.txt'), 'a');
  git(full, 'add', 'a.txt'); git(full, 'commit', '-q', '-m', 'one');
  fs.writeFileSync(path.join(full, 'b.txt'), 'dirty');
  const empty = path.join(root, 'empty'); fs.mkdirSync(empty);
  git(empty, 'init', '-q', '-b', 'trunk');
  // Skipped: node_modules, dot folders, plain folders.
  for (const d of ['node_modules', '.hidden']) { fs.mkdirSync(path.join(root, d, '.git'), { recursive: true }); }
  fs.mkdirSync(path.join(root, 'plain'));
  // A worktree-style repo: `.git` is a FILE.
  const wt = path.join(root, 'wt'); fs.mkdirSync(wt);
  fs.writeFileSync(path.join(wt, '.git'), 'gitdir: elsewhere\n');
  return { root, full, empty, wt };
}
const tree = makeTree();

test('finds direct child repos (dir or file .git) and skips node_modules, dot folders, plain folders', () => {
  const { dirs, errors } = findRepos([tree.root]);
  assert.deepEqual(errors, []);
  assert.deepEqual(dirs.map((d) => path.basename(d)).sort(), ['empty', 'full', 'wt']);
});

test('the root itself is a repo when it has .git', () => {
  const { dirs } = findRepos([tree.full]);
  assert.deepEqual(dirs, [path.resolve(tree.full)]);
});

test('a missing root is an error, not an empty success', () => {
  const r = scanRepos([path.join(tmp, 'nope')], { deviceId: 'pc' });
  assert.equal(r.projects.length, 0);
  assert.equal(r.errors.length, 1);
  assert.match(r.errors[0], /^root .*nope: ENOENT/);
});

test('real git: a repo with a commit and a dirty file', () => {
  const { project, errors } = scanOne(tree.full, { deviceId: 'pc' });
  assert.deepEqual(errors, []);
  assert.equal(project.key, projectKey('pc', tree.full));
  assert.equal(project.name, 'full');
  assert.equal(project.commits30d, 1);
  assert.equal(project.dirty, 1);
  assert.equal(project.branch, 'main');
  assert.ok(!Number.isNaN(Date.parse(project.lastCommitAt)));
  assert.equal('unpushed' in project, false, 'no upstream -> key omitted');
});

test('real git: a repo with no commits omits lastCommitAt and counts 0', () => {
  const { project, errors } = scanOne(tree.empty, { deviceId: 'pc' });
  assert.deepEqual(errors, []);
  assert.equal('lastCommitAt' in project, false);
  assert.equal(project.commits30d, 0);
  assert.equal(project.branch, 'trunk');
  assert.equal('unpushed' in project, false);
});

test('real git: a broken repo is listed AND named in errors', () => {
  const r = scanRepos([tree.root], { deviceId: 'pc' });
  const wt = r.projects.find((p) => p.name === 'wt');
  assert.ok(wt, 'the broken repo is still listed');
  assert.ok(r.errors.some((e) => e.startsWith('wt: ')), r.errors.join('\n'));
  assert.equal(r.projects.length, 3);
});

test('injected exec: values parsed, unpushed read when an upstream exists, no null written', () => {
  const calls = [];
  const exec = (cmd, args) => {
    calls.push(args.slice(2).join(' '));
    const a = args.slice(2).join(' ');
    if (a.startsWith('log -1')) return '2026-12-01T10:00:00+01:00\n';
    if (a.startsWith('rev-list --count --since')) return '7\n';
    if (a.includes('status --porcelain')) return ' M a\n?? b\n\n';
    if (a.startsWith('rev-parse')) return 'feature/x\n';
    if (a.includes('@{u}..HEAD')) return '2\n';
    throw new Error('unexpected');
  };
  const { project, errors } = scanOne(tree.full, { deviceId: 'pc', exec });
  assert.deepEqual(errors, []);
  assert.equal(project.lastCommitAt, '2026-12-01T09:00:00.000Z');
  assert.equal(project.commits30d, 7);
  assert.equal(project.dirty, 2);
  assert.equal(project.branch, 'feature/x');
  assert.equal(project.unpushed, 2);
  assert.ok(Object.values(project).every((v) => v !== null && v !== undefined));
  assert.ok(calls.some((c) => c.startsWith('--no-optional-locks status')), 'status never takes the index lock');
});

test('injected exec: git failing everywhere names every failed read and keeps the repo', () => {
  const exec = () => { throw new Error('fatal: not a git repository'); };
  const r = scanRepos([tree.root], { deviceId: 'pc', exec });
  assert.equal(r.projects.length, 3);
  for (const p of r.projects) assert.ok(r.errors.some((e) => e.startsWith(`${p.name}: `)), p.name);
});
