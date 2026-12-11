import test from 'node:test';
import assert from 'node:assert/strict';
import http from 'node:http';
import os from 'node:os';
import path from 'node:path';
import fs from 'node:fs';

const TMP = fs.mkdtempSync(path.join(os.tmpdir(), 'partner-dispatch-'));
process.env.PARTNER_HOME = path.join(TMP, 'home');
const { startDispatch, runLocalDispatch, findAppMaster, parseSessionId, SESSION_SUFFIX } = await import('../dispatch.mjs');
const { Refusal, projectKey, mintId } = await import('../contract.mjs');

// A fake repo (a .git folder is all runLocalDispatch checks) and a fake App Master state root.
const repo = (name) => { const p = path.join(TMP, 'repos', name); fs.mkdirSync(path.join(p, '.git'), { recursive: true }); return p; };
const KP = repo('kp');
const PLAIN = repo('plain');
const UNMANAGED = repo('unmanaged');
const STATE = path.join(TMP, 'master');
function master(slug, brief, root, where = 'wakes') {
  const d = path.join(STATE, slug);
  fs.mkdirSync(path.join(d, 'headless'), { recursive: true });
  fs.writeFileSync(path.join(d, 'brief.json'), JSON.stringify(brief));
  if (where === 'wakes') fs.writeFileSync(path.join(d, 'headless', 'wakes.jsonl'), `${JSON.stringify({ wakeId: 'w1' })}\n${JSON.stringify({ wakeId: 'w2', project: { id: 'p1', root: root.replace(/\\/g, '/') } })}\n`);
  if (where === 'state') fs.writeFileSync(path.join(d, 'state.json'), JSON.stringify({ project: { root } }));
}
master('kp', { project: 'kp' }, KP);
master('side', { project: 'side' }, UNMANAGED, 'state');            // not headless, not default-managed
master('headlessone', { project: 'h', headless: true }, repo('headlessone'), 'state');

function journal() {
  const lines = [];
  const logEvent = (kind, fields) => { const l = { id: mintId(), at: new Date().toISOString(), kind, ...fields }; lines.push(l); return l; };
  return { lines, logEvent };
}
const ok = (stdout) => async () => ({ code: 0, stdout, stderr: '' });

test('findAppMaster: matches the wake root by normPath, honours the managed list', () => {
  assert.equal(findAppMaster(KP.toUpperCase(), STATE), 'kp');
  assert.equal(findAppMaster(UNMANAGED, STATE), undefined);
  assert.equal(findAppMaster(path.join(TMP, 'repos', 'headlessone'), STATE), 'headlessone');
  assert.equal(findAppMaster(PLAIN, STATE), undefined);
  assert.equal(findAppMaster(PLAIN, path.join(TMP, 'nowhere')), undefined);
});

test('runLocalDispatch: App Master route appends to the channel and starts no builder', async () => {
  const calls = [];
  const exec = async (file, args, opts) => { calls.push({ file, args, opts }); return { code: 0, stdout: JSON.stringify({ id: 'ch1', slug: 'kp', outbox: 'o1' }), stderr: '' }; };
  const r = await runLocalDispatch({ path: KP, prompt: 'fix the login bug', name: 'n' }, { exec, stateRoot: STATE, appmasterCli: 'C:\\pr\\appmaster.mjs' });
  assert.equal(calls.length, 1);
  assert.equal(calls[0].file, process.execPath);
  assert.deepEqual(calls[0].args, ['C:\\pr\\appmaster.mjs', 'say', '--project', 'kp', '--text', 'fix the login bug']);
  assert.equal(calls[0].opts.env.APPMASTER_STATE_ROOT, STATE);
  assert.equal(r.via, 'appmaster');
  assert.match(r.detail, /kp App Master's channel \(message ch1\).*No builder was started.*next wake/);
});

test('runLocalDispatch: a prompt that looks like a flag cannot become one', async () => {
  const calls = [];
  await runLocalDispatch({ path: KP, prompt: '--force it' }, { exec: async (f, a) => { calls.push(a); return { code: 0, stdout: '{}' }; }, stateRoot: STATE, appmasterCli: 'x' });
  assert.equal(calls[0].at(-1), ' --force it');
});

test('runLocalDispatch: other repos get claude --bg on a partner worktree with the suffix', async () => {
  const calls = [];
  const exec = async (file, args, opts) => { calls.push({ file, args, opts }); return { code: 0, stdout: 'Started in the background: 3fa85f64\n', stderr: '' }; };
  const r = await runLocalDispatch({ path: PLAIN, prompt: 'add tests', name: 'plain tests' }, { exec, stateRoot: STATE, shortId: 'ab12cd34' });
  assert.equal(calls[0].file, 'claude');
  assert.deepEqual(calls[0].args, ['--bg', '-n', 'plain tests', '-w', 'partner-ab12cd34', '--permission-mode', 'acceptEdits', `add tests${SESSION_SUFFIX}`]);
  assert.equal(calls[0].opts.cwd, PLAIN);
  assert.equal(calls[0].opts.windowsHide, true);
  assert.match(SESSION_SUFFIX, /never merge, never push/i);
  assert.match(SESSION_SUFFIX, /stop and ask/i);
  assert.equal(r.via, 'session');
  assert.equal(r.sessionId, '3fa85f64');
  assert.equal(r.branch, 'worktree-partner-ab12cd34');
  assert.match(r.detail, /claude attach 3fa85f64/);
});

test('runLocalDispatch: refuses a path that is not a repo, and an empty prompt; exec failure throws', async () => {
  await assert.rejects(runLocalDispatch({ path: path.join(TMP, 'nope'), prompt: 'x' }, { exec: ok('') }), Refusal);
  await assert.rejects(runLocalDispatch({ path: PLAIN, prompt: '  ' }, { exec: ok('') }), Refusal);
  await assert.rejects(runLocalDispatch({ path: PLAIN, prompt: 'x' }, { exec: async () => ({ code: 1, stdout: '', stderr: 'not logged in' }), stateRoot: STATE }), /claude --bg failed \(exit 1\): not logged in/);
});

test('parseSessionId: uuid first, else 8 hex, else undefined', () => {
  assert.equal(parseSessionId('id 072d3fab-808d-471f-8f08-11b4d4237903 and 12345678'), '072d3fab-808d-471f-8f08-11b4d4237903');
  assert.equal(parseSessionId('Session 0ac90cc2 started'), '0ac90cc2');
  assert.equal(parseSessionId('nothing here'), undefined);
});

// ---------------------------------------------------------------- startDispatch

const config = { deviceId: 'a', deviceName: 'A', peers: [{ deviceId: 'b', name: 'B', url: 'http://127.0.0.1:9', token: 'tok' }] };
const localP = { key: projectKey('a', PLAIN), deviceId: 'a', name: 'plain', path: PLAIN, commits30d: 0, dirty: 0 };
const peerP = { key: projectKey('b', 'D:\\code\\far'), deviceId: 'b', name: 'far', path: 'D:\\code\\far', commits30d: 0, dirty: 0 };
const portfolio = async () => ({ devices: [], projects: [localP, peerP], sessions: [], inbox: [] });

test('startDispatch: an unreachable peer throws; journal holds requested + failed, no started', async () => {
  const j = journal();
  const err = await startDispatch({ key: peerP.key, prompt: 'go' }, {
    config, portfolio, logEvent: j.logEvent, timeoutMs: 300,
    fetchImpl: async () => { throw new Error('connect ECONNREFUSED'); },
  }).then(() => null, (e) => e);
  assert.ok(err instanceof Refusal);
  assert.match(err.message, /far on b failed: peer b unreachable: connect ECONNREFUSED/);
  assert.deepEqual(j.lines.map((l) => l.state), ['requested', 'failed']);
  assert.equal(j.lines[0].deviceId, 'b');
  assert.equal(j.lines[1].runId, j.lines[0].id);
  assert.equal(err.detail.runId, j.lines[0].id);
});

test('startDispatch: the requested line is written BEFORE the effect', async () => {
  const j = journal();
  let seenAtEffect;
  await startDispatch({ key: localP.key, prompt: 'go' }, {
    config, portfolio, logEvent: j.logEvent,
    runLocalDispatch: async () => { seenAtEffect = j.lines.map((l) => l.state); return { via: 'session', sessionId: 'abcd1234', branch: 'worktree-partner-1', detail: 'started' }; },
  });
  assert.deepEqual(seenAtEffect, ['requested']);
  assert.deepEqual(j.lines.map((l) => l.state), ['requested', 'started']);
});

test('startDispatch: local success returns runId = requested id and journals started with via + detail', async () => {
  const j = journal();
  const r = await startDispatch({ key: localP.key, prompt: 'go', name: 'nm' }, {
    config, portfolio, logEvent: j.logEvent,
    runLocalDispatch: async (req) => { assert.deepEqual(req, { path: PLAIN, prompt: 'go', name: 'nm' }); return { via: 'appmaster', detail: 'queued' }; },
  });
  assert.deepEqual(r, { runId: j.lines[0].id, via: 'appmaster', deviceId: 'a', detail: 'queued' });
  assert.deepEqual({ ...j.lines[1], id: undefined, at: undefined }, { id: undefined, at: undefined, kind: 'dispatch', key: localP.key, runId: j.lines[0].id, state: 'started', via: 'appmaster', detail: 'queued' });
  assert.ok(!JSON.stringify(j.lines).includes('null'));
});

test('startDispatch: a peer project POSTs {path, prompt, name} with the bearer to a real listener', async () => {
  let got;
  const server = http.createServer((req, res) => {
    let body = ''; req.on('data', (c) => { body += c; });
    req.on('end', () => {
      got = { method: req.method, url: req.url, auth: req.headers.authorization, body: JSON.parse(body) };
      res.writeHead(200, { 'Content-Type': 'application/json' });
      res.end(JSON.stringify({ via: 'session', sessionId: 'feedbeef', branch: 'worktree-partner-x', detail: 'started far' }));
    });
  });
  await new Promise((r) => server.listen(0, '127.0.0.1', r));
  try {
    const j = journal();
    const cfg = { ...config, peers: [{ ...config.peers[0], url: `http://127.0.0.1:${server.address().port}` }] };
    const r = await startDispatch({ key: peerP.key, prompt: 'go far', name: 'far run' }, { config: cfg, portfolio, logEvent: j.logEvent });
    assert.deepEqual(got, { method: 'POST', url: '/dispatch', auth: 'Bearer tok', body: { path: 'D:\\code\\far', prompt: 'go far', name: 'far run' } });
    assert.equal(r.via, 'session'); assert.equal(r.deviceId, 'b'); assert.equal(r.sessionId, 'feedbeef');
    assert.deepEqual(j.lines.map((l) => l.state), ['requested', 'started']);
  } finally {
    await new Promise((r) => server.close(r));
  }
});

test('startDispatch: a peer 500 and an unknown key both refuse; unknown key journals nothing', async () => {
  const j = journal();
  await assert.rejects(startDispatch({ key: peerP.key, prompt: 'go' }, {
    config, portfolio, logEvent: j.logEvent, fetchImpl: async () => ({ status: 500, text: async () => JSON.stringify({ error: 'boom' }) }),
  }), /HTTP 500: boom/);
  assert.deepEqual(j.lines.map((l) => l.state), ['requested', 'failed']);
  const j2 = journal();
  await assert.rejects(startDispatch({ key: 'x:y', prompt: 'go' }, { config, portfolio, logEvent: j2.logEvent }), /no project x:y/);
  assert.equal(j2.lines.length, 0);
});
