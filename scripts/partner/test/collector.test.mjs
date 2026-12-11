import test from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import http from 'node:http';
import { spawn } from 'node:child_process';
import { fileURLToPath } from 'node:url';
import { Refusal, validateSnapshot } from '../contract.mjs';
import { makeHandlers, makeRequestLogger, takeSnapshot, validateAnswerBody, validateDispatchBody } from '../collector.mjs';
import { startServer } from '../server.mjs';
import { SIG_HEADERS, signRequest, verifyResponse } from '../auth.mjs';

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
    { path: repo, prompt: 'p', name: '--dangerously-skip-permissions' },    // a name is a label, never an option
    { path: repo, prompt: 'p', name: '-n' }, { path: repo, prompt: 'p', name: ' x' }, { path: repo, prompt: 'p', name: 'a\nb' },
    { path: repo, prompt: 'p', name: 'x'.repeat(81) }, { path: repo, prompt: 'p', name: 'quote"d' },
    null, [], 'str',
  ];
  for (const b of bad) assert.throws(() => validateDispatchBody(b, config), Refusal, JSON.stringify(b));
  assert.ok(validateDispatchBody({ path: repo, prompt: 'x'.repeat(8000) }, config));
  assert.equal(validateDispatchBody({ path: repo, prompt: 'p', name: 'kp build 2.1:fix_it-now' }, config).name, 'kp build 2.1:fix_it-now');
  assert.equal(validateDispatchBody({ path: path.join(repo, '.', 'x', '..'), prompt: 'p' }, config).path, fs.realpathSync.native(repo), 'the path handed on is the real one');
});

test('answer body: only the id is taken from the caller; options, ref and source are dropped', () => {
  const item = { id: 'session:s', source: 'appmaster', options: ['--file'], ref: { askId: '--project' } };
  assert.deepEqual(validateAnswerBody({ item, choice: 'A' }), { item: { id: 'session:s' }, choice: 'A', notes: '' });
  for (const b of [{ item, choice: '' }, { item: { source: 'session' }, choice: 'A' }, { item: { id: 7 }, choice: 'A' }, { item: { id: '' }, choice: 'A' },
    { choice: 'A' }, { item, choice: 'A', notes: 5 }, null]) {
    assert.throws(() => validateAnswerBody(b), Refusal, JSON.stringify(b));
  }
});

function post(port, p, body, token) {
  return new Promise((resolve, reject) => {
    const data = JSON.stringify(body);
    const sig = signRequest({ method: 'POST', path: p, body: data, token });
    const req = http.request({ host: '127.0.0.1', port, method: 'POST', path: p,
      headers: { ...sig, 'content-type': 'application/json' } }, (res) => {
      const chunks = []; res.on('data', (c) => { chunks.push(c); });
      res.on('end', () => {
        const bytes = Buffer.concat(chunks);
        resolve({ status: res.statusCode, json: JSON.parse(bytes.toString('utf8')), signed: verifyResponse({ nonce: sig[SIG_HEADERS.nonce], status: res.statusCode, body: bytes, headers: res.headers, token }).ok });
      });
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
    assert.equal(refused.signed, true);
    assert.equal(calls.length, 0, 'an invalid body never reaches the handler');
    const ok = await post(srv.port, '/dispatch', { path: repo, prompt: 'p' }, token);
    assert.equal(ok.status, 200);
    assert.deepEqual(ok.json, { via: 'session' });
    const ans = await post(srv.port, '/answer', { item: { id: 'session:s' }, choice: 'yes' }, token);
    assert.equal(ans.status, 200);
    assert.deepEqual(calls.map((c) => c[0]), ['dispatch', 'answer']);
    const snap = await handlers.snapshot();
    assert.deepEqual(validateSnapshot(snap), []);
  } finally { await srv.close(); }
});

test('POST /answer answers the collector\'s OWN row: a forged item cannot bring its own options or ref', async () => {
  const own = { id: 'appmaster:ask1', source: 'appmaster', deviceId: 'pc1', question: 'Ship?', options: ['Ship', 'Wait'], ref: { slug: 'kp', askId: 'ask1' } };
  const answered = [];
  const handlers = makeHandlers(config, {
    answerLocal: async (item, b) => { answered.push([item, b]); return { ok: true, via: 'appmaster', detail: 'done' }; },
    snapshotDeps: { ...fakeDeps, collectInbox: () => ({ items: [own], errors: [] }) },
  });
  const token = 'collector-test-token-0123456789';
  const srv = await startServer({ config, token, handlers, host: '127.0.0.1' });
  try {
    // A known id, with the caller's own idea of the source, options and ref.
    const forged = { id: 'appmaster:ask1', source: 'review', options: ['--file'], ref: { askId: '--project', reviewId: 'r9' } };
    const r = await post(srv.port, '/answer', { item: forged, choice: 'Ship', notes: '' }, token);
    assert.equal(r.status, 200);
    assert.equal(answered.length, 1);
    assert.deepEqual(answered[0][0], own, 'the row answered is the one this collector read itself');
    assert.deepEqual(answered[0][1], { choice: 'Ship', notes: '' });
    // An id this collector does not hold answers nothing.
    const unknown = await post(srv.port, '/answer', { item: { id: 'x', source: 'appmaster', options: ['--file'], ref: { askId: '--project' } }, choice: '--file', notes: '' }, token);
    assert.equal(unknown.status, 400);
    assert.match(unknown.json.error, /no inbox item x on this PC/);
    assert.equal(answered.length, 1);
  } finally { await srv.close(); }

  // End to end through the real answerLocal: the argv comes from the collector's row, never the caller's.
  const { answerLocal } = await import('../answer.mjs');
  const argv = [];
  const real = makeHandlers(config, {
    answerLocal: (item, b) => answerLocal(item, b, { appmasterCli: 'AM.mjs', exec: async (f, a) => { argv.push(a); return { code: 0, stdout: '{}', stderr: '' }; } }),
    snapshotDeps: { ...fakeDeps, collectInbox: () => ({ items: [own], errors: [] }) },
  });
  const out = await real.answer({ item: { id: 'appmaster:ask1', options: ['--file'], ref: { askId: '--project' } }, choice: '--file', notes: '' });
  assert.equal(out.ok, false, 'the caller-supplied option is not an option of the real ask');
  assert.equal(argv.length, 0);
  await real.answer({ item: { id: 'appmaster:ask1', ref: { askId: '--project' } }, choice: 'wait', notes: '' });
  assert.deepEqual(argv[0], ['AM.mjs', 'answer', '--ask', 'ask1', '--choice', 'Wait', '--notes', '']);
});

test('POST /dispatch: the 4th dispatch inside 10 minutes is a signed 429; the window slides', async () => {
  let clock = 1_800_000_000_000; let ran = 0;
  const handlers = makeHandlers(config, { runLocalDispatch: async () => { ran += 1; return { via: 'session' }; }, snapshotDeps: fakeDeps, now: () => clock });
  const token = 'collector-test-token-0123456789';
  const srv = await startServer({ config, token, handlers, host: '127.0.0.1' });
  try {
    for (let i = 0; i < 3; i++) { assert.equal((await post(srv.port, '/dispatch', { path: repo, prompt: 'p' }, token)).status, 200); clock += 60_000; }
    const fourth = await post(srv.port, '/dispatch', { path: repo, prompt: 'p' }, token);
    assert.equal(fourth.status, 429);
    assert.equal(fourth.signed, true);
    assert.match(fourth.json.error, /at most 3 dispatches per 10 minutes/);
    assert.equal(ran, 3);
    // A refused body does not use up the allowance, and the cap lifts as the window slides.
    assert.equal((await post(srv.port, '/dispatch', { path: path.join(tmp, 'outside'), prompt: 'p' }, token)).status, 400);
    clock += 8 * 60_000;
    assert.equal((await post(srv.port, '/dispatch', { path: repo, prompt: 'p' }, token)).status, 200);
    assert.equal(ran, 4);
  } finally { await srv.close(); }
});

test('collector.log: refused requests are logged at most once per 10 s and paths are cut at 120 chars', () => {
  const lines = []; let clock = Date.parse('2026-12-11T10:00:00Z');
  const log = makeRequestLogger((l) => lines.push(l), { now: () => clock });
  for (let i = 0; i < 500; i++) { log({ method: 'GET', path: `/probe${i}`, status: i % 2 ? 401 : 403, ms: 1 }); clock += 10; }
  assert.equal(lines.length, 1, '500 refused requests in 5 s: one line');
  log({ method: 'GET', path: '/snapshot', status: 200, ms: 3 });
  assert.equal(lines.length, 2, 'a served request is always logged');
  clock += 10_000;
  log({ method: 'POST', path: `/${'a'.repeat(5000)}`, status: 401, ms: 1 });
  assert.equal(lines.length, 3);
  assert.match(lines[2], / 401 1ms \(\+499 refused requests not logged\)\n$/);
  assert.ok(lines[2].length < 220, `a 5000-char path is cut (${lines[2].length})`);
  assert.ok(lines.every((l) => l.endsWith('\n') && l.split('\n').length === 2));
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
