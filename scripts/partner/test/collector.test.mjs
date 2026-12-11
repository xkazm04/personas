import test from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import http from 'node:http';
import { spawn } from 'node:child_process';
import { fileURLToPath } from 'node:url';
import { Refusal, validateSnapshot } from '../contract.mjs';
import { makeHandlers, takeSnapshot, validateAnswerBody, validateDispatchBody } from '../collector.mjs';
import { startServer } from '../server.mjs';

const tmp = fs.mkdtempSync(path.join(os.tmpdir(), 'partner-collector-'));
process.env.PARTNER_HOME = path.join(tmp, 'home');
test.after(() => fs.rmSync(tmp, { recursive: true, force: true }));
const COLLECTOR = path.join(path.dirname(fileURLToPath(import.meta.url)), '..', 'collector.mjs');

const root = path.join(tmp, 'roots', 'kiro');
const repo = path.join(root, 'app');
fs.mkdirSync(path.join(repo, '.git'), { recursive: true });
fs.mkdirSync(path.join(root, 'plain'), { recursive: true });
fs.mkdirSync(path.join(tmp, 'outside', '.git'), { recursive: true });
const config = { deviceId: 'pc1', deviceName: 'PC One', roots: [root], port: 0, masterStateRoot: '', appDbPath: '' };

const project = { key: 'pc1:x', deviceId: 'pc1', name: 'x', path: 'C:\\x', commits30d: 1, dirty: 0 };
const fakeDeps = {
  scanRepos: (roots, { deviceId }) => ({ projects: [{ ...project, deviceId }], errors: ['x: dirty: boom'] }),
  listSessions: ({ deviceId }) => ({ sessions: [{ id: 's', deviceId, cwd: 'C:\\x', state: 'blocked' }], errors: [] }),
  collectInbox: ({ sessions }) => ({ items: sessions.map((s) => ({ id: `session:${s.id}`, source: 'session', deviceId: 'pc1', question: 'q', options: [], ref: {} })), errors: ['review: database not found'] }),
};

test('takeSnapshot: a valid partner-snapshot/1 with every source error concatenated', async () => {
  const snap = await takeSnapshot(config, fakeDeps);
  assert.deepEqual(validateSnapshot(snap), []);
  assert.equal(snap.deviceId, 'pc1');
  assert.equal(snap.deviceName, 'PC One');
  assert.equal(snap.projects.length, 1);
  assert.equal(snap.sessions.length, 1);
  assert.equal(snap.inbox.length, 1, 'the inbox was fed the listed sessions');
  assert.deepEqual(snap.errors, ['x: dirty: boom', 'review: database not found']);
  assert.ok(!JSON.stringify(snap).includes('null'));
});

test('takeSnapshot: a source that throws is an errors entry, the rest still arrive', async () => {
  const snap = await takeSnapshot(config, {
    ...fakeDeps,
    scanRepos: () => { throw new Error('git missing'); },
    listSessions: async () => { throw new Error('claude missing'); },
  });
  assert.deepEqual(validateSnapshot(snap), []);
  assert.deepEqual(snap.projects, []);
  assert.deepEqual(snap.sessions, []);
  assert.ok(snap.errors.includes('scan: git missing'));
  assert.ok(snap.errors.includes('sessions: claude missing'));
  assert.ok(snap.errors.includes('review: database not found'));
});

test('takeSnapshot: no roots configured is said, not silently empty', async () => {
  const snap = await takeSnapshot({ ...config, roots: [] }, { ...fakeDeps, scanRepos: () => ({ projects: [], errors: [] }) });
  assert.ok(snap.errors.includes('scan: no roots configured'));
});

test('dispatch body: path must be a repo inside a configured root; prompt 1..8000 chars', () => {
  const ok = validateDispatchBody({ path: repo, prompt: 'do it', name: 'n' }, config);
  assert.equal(ok.prompt, 'do it');
  assert.equal(ok.name, 'n');
  const bad = [
    { path: repo, prompt: '' }, { path: repo, prompt: '  ' }, { path: repo, prompt: 'x'.repeat(8001) }, { path: repo },
    { path: path.join(root, 'plain'), prompt: 'p' },                      // not a repo
    { path: path.join(tmp, 'outside'), prompt: 'p' },                     // a repo outside the roots
    { path: path.join(repo, '..', '..', 'kiro', 'app', '..', '..', '..', 'outside'), prompt: 'p' },   // traversal
    { path: 'app', prompt: 'p' },                                          // relative
    { path: repo, prompt: 'p', name: 7 },
    null, [], 'str',
  ];
  for (const b of bad) assert.throws(() => validateDispatchBody(b, config), Refusal, JSON.stringify(b));
  assert.ok(validateDispatchBody({ path: repo, prompt: 'x'.repeat(8000) }, config));
});

test('answer body: an InboxItem with a ref and a non-empty choice', () => {
  const item = { id: 'session:s', source: 'session', ref: { sessionId: 's' } };
  assert.deepEqual(validateAnswerBody({ item, choice: 'A' }), { item, choice: 'A', notes: '' });
  for (const b of [{ item, choice: '' }, { item: { ...item, source: 'mail' }, choice: 'A' }, { item: { id: 'x', source: 'session' }, choice: 'A' },
    { choice: 'A' }, { item, choice: 'A', notes: 5 }, null]) {
    assert.throws(() => validateAnswerBody(b), Refusal, JSON.stringify(b));
  }
});

function post(port, p, body, token) {
  return new Promise((resolve, reject) => {
    const data = JSON.stringify(body);
    const req = http.request({ host: '127.0.0.1', port, method: 'POST', path: p,
      headers: { authorization: `Bearer ${token}`, 'content-type': 'application/json' } }, (res) => {
      let t = ''; res.on('data', (c) => { t += c; }); res.on('end', () => resolve({ status: res.statusCode, json: JSON.parse(t) }));
    });
    req.on('error', reject); req.end(data);
  });
}

test('served handlers validate BEFORE the WP2 door runs', async () => {
  const calls = [];
  const handlers = makeHandlers(config, {
    runLocalDispatch: async (b) => { calls.push(['dispatch', b]); return { via: 'session' }; },
    answerLocal: async (item, b) => { calls.push(['answer', item.id, b.choice]); return { ok: true }; },
    snapshotDeps: fakeDeps,
  });
  const token = 'collector-test-token-0123456789';
  const srv = await startServer({ config, token, handlers, host: '127.0.0.1' });
  try {
    const refused = await post(srv.port, '/dispatch', { path: path.join(tmp, 'outside'), prompt: 'p' }, token);
    assert.equal(refused.status, 400);
    assert.equal(calls.length, 0, 'an invalid body never reaches the handler');
    const ok = await post(srv.port, '/dispatch', { path: repo, prompt: 'p' }, token);
    assert.equal(ok.status, 200);
    assert.deepEqual(ok.json, { via: 'session' });
    const ans = await post(srv.port, '/answer', { item: { id: 'session:s', source: 'session', ref: {} }, choice: 'yes' }, token);
    assert.equal(ans.status, 200);
    assert.deepEqual(calls.map((c) => c[0]), ['dispatch', 'answer']);
    const snap = await handlers.snapshot();
    assert.deepEqual(validateSnapshot(snap), []);
  } finally { await srv.close(); }
});

function runCli(args, env) {
  return new Promise((resolve, reject) => {
    const child = spawn(process.execPath, [COLLECTOR, ...args], { env: { ...process.env, ...env }, stdio: ['ignore', 'pipe', 'pipe'], windowsHide: true });
    let out = ''; let err = '';
    child.stdout.on('data', (d) => { out += d; }); child.stderr.on('data', (d) => { err += d; });
    child.on('error', reject);
    child.on('exit', (code) => resolve({ code, out, err }));
  });
}

test('CLI: serve without a token exits 2 with "run setup first"', async () => {
  const home = path.join(tmp, 'cli-home');
  fs.mkdirSync(home, { recursive: true });
  const r = await runCli(['serve'], { PARTNER_HOME: home });
  assert.equal(r.code, 2);
  assert.match(r.err, /run setup first/);
});

test('CLI: an unknown command prints usage and exits non-zero', async () => {
  const r = await runCli(['bogus'], { PARTNER_HOME: path.join(tmp, 'cli-home') });
  assert.notEqual(r.code, 0);
  assert.match(r.err, /usage/);
});

test('snapshotCache serves the last snapshot at once and refreshes behind it', async () => {
  const { snapshotCache } = await import('../collector.mjs');
  let n = 0;
  const take = async () => { n += 1; await new Promise((r) => setTimeout(r, 30)); return { n }; };
  const get = snapshotCache(take, -1);   // always stale
  assert.deepEqual(await get(), { n: 1 });          // first request waits for the scan
  const t0 = Date.now();
  assert.deepEqual(await get(), { n: 1 });          // stale: served at once, refresh started
  assert.ok(Date.now() - t0 < 25);
  await new Promise((r) => setTimeout(r, 60));
  assert.deepEqual(await get(), { n: 2 });
});
