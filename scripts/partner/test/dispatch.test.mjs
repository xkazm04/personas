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
const { SIG_HEADERS, PEER_SIG_INVALID, signResponse, verifyRequest } = await import('../auth.mjs');

// A fake repo (a .git folder is all runLocalDispatch checks) and a fake App Master state root.
// Paths are compared after realpath, which is what the confinement hands on (8.3 names, drive case).
const repo = (name) => { const p = path.join(TMP, 'repos', name); fs.mkdirSync(path.join(p, '.git'), { recursive: true }); return fs.realpathSync.native(p); };
const ROOTS = { roots: [path.join(TMP, 'repos')] };
const OUTSIDE = (() => { const p = path.join(TMP, 'outside', 'secret'); fs.mkdirSync(path.join(p, '.git'), { recursive: true }); return fs.realpathSync.native(p); })();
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
  const r = await runLocalDispatch({ path: KP, prompt: 'fix the login bug', name: 'n' }, { exec, stateRoot: STATE, appmasterCli: 'C:\\pr\\appmaster.mjs', config: ROOTS });
  assert.equal(calls.length, 1);
  assert.equal(calls[0].file, process.execPath);
  assert.deepEqual(calls[0].args, ['C:\\pr\\appmaster.mjs', 'say', '--project', 'kp', '--text', 'fix the login bug']);
  assert.equal(calls[0].opts.env.APPMASTER_STATE_ROOT, STATE);
  assert.equal(r.via, 'appmaster');
  assert.match(r.detail, /kp App Master's channel \(message ch1\).*No builder was started.*next wake/);
});

test('runLocalDispatch: a prompt that looks like a flag cannot become one', async () => {
  const calls = [];
  await runLocalDispatch({ path: KP, prompt: '--force it' }, { exec: async (f, a) => { calls.push(a); return { code: 0, stdout: '{}' }; }, stateRoot: STATE, appmasterCli: 'x', config: ROOTS });
  assert.equal(calls[0].at(-1), ' --force it');
});

test('runLocalDispatch: other repos get claude --bg on a partner worktree with the suffix', async () => {
  const calls = [];
  const exec = async (file, args, opts) => { calls.push({ file, args, opts }); return { code: 0, stdout: 'Started in the background: 3fa85f64\n', stderr: '' }; };
  const r = await runLocalDispatch({ path: PLAIN, prompt: 'add tests', name: 'plain tests' }, { exec, stateRoot: STATE, shortId: 'ab12cd34', config: ROOTS });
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
  await assert.rejects(runLocalDispatch({ path: path.join(TMP, 'nope'), prompt: 'x' }, { exec: ok(''), config: ROOTS }), Refusal);
  await assert.rejects(runLocalDispatch({ path: PLAIN, prompt: '  ' }, { exec: ok(''), config: ROOTS }), Refusal);
  await assert.rejects(runLocalDispatch({ path: PLAIN, prompt: 'x' }, { exec: async () => ({ code: 1, stdout: '', stderr: 'not logged in' }), stateRoot: STATE, config: ROOTS }), /claude --bg failed \(exit 1\): not logged in/);
});

test('runLocalDispatch is confined: outside the roots, traversal, no roots, or a flag-shaped name -> Refusal and exec is never called', async () => {
  const calls = [];
  const exec = async (...a) => { calls.push(a); return { code: 0, stdout: '', stderr: '' }; };
  const deps = { exec, stateRoot: STATE, shortId: 'abcd1234', config: ROOTS };
  await assert.rejects(runLocalDispatch({ path: OUTSIDE, prompt: 'x' }, deps), /not a repo inside the configured roots/);
  await assert.rejects(runLocalDispatch({ path: path.join(PLAIN, '..', '..', 'outside', 'secret'), prompt: 'x' }, deps), /not a repo inside the configured roots/);
  await assert.rejects(runLocalDispatch({ path: PLAIN, prompt: 'x' }, { ...deps, config: { roots: [] } }), /not a repo inside the configured roots/);
  await assert.rejects(runLocalDispatch({ path: PLAIN, prompt: 'x' }, { exec, stateRoot: STATE }), Refusal, 'no config given: the (empty, temp) partner config confines it');
  for (const name of ['--dangerously-skip-permissions', '-p', ' lead', 'a/b', 'x'.repeat(81), 'semi;colon', 7]) {
    await assert.rejects(runLocalDispatch({ path: PLAIN, prompt: '-p evil', name }, deps), /name must be/, String(name));
  }
  assert.equal(calls.length, 0, 'nothing was executed');
  // What does run: no value slot of the argv starts with a dash.
  await runLocalDispatch({ path: PLAIN, prompt: '-p evil', name: 'ok name-1.2:3' }, deps);
  const argv = calls[0][1];
  assert.deepEqual(argv.slice(0, 7), ['--bg', '-n', 'ok name-1.2:3', '-w', 'partner-abcd1234', '--permission-mode', 'acceptEdits']);
  assert.ok(argv[7].startsWith(' -p evil'));
  for (const i of [2, 4, 6, 7]) assert.ok(!argv[i].startsWith('-'), `argv[${i}] = ${argv[i].slice(0, 20)}`);
});

test('runLocalDispatch: a folder name with odd characters still yields a safe session name', async () => {
  const odd = repo('we (ird)$name');
  const calls = [];
  await runLocalDispatch({ path: odd, prompt: 'go' }, { exec: async (f, a) => { calls.push(a); return { code: 0, stdout: '' }; }, stateRoot: STATE, shortId: 'abcd1234', config: ROOTS });
  assert.equal(calls[0][2], 'partner we -ird--name abcd1234');
});

test('parseSessionId: uuid first, else 8 hex, else undefined', () => {
  assert.equal(parseSessionId('id 072d3fab-808d-471f-8f08-11b4d4237903 and 12345678'), '072d3fab-808d-471f-8f08-11b4d4237903');
  assert.equal(parseSessionId('Session 0ac90cc2 started'), '0ac90cc2');
  assert.equal(parseSessionId('nothing here'), undefined);
});

// ---------------------------------------------------------------- startDispatch

const TOK = 'dispatch-test-secret-012345';
const config = { deviceId: 'a', deviceName: 'A', ...ROOTS, peers: [{ deviceId: 'b', name: 'B', url: 'http://127.0.0.1:9', token: TOK }] };
const signed = (o, status, body, token = TOK) => {
  const text = JSON.stringify(body);
  return { status, headers: signResponse({ nonce: o.headers[SIG_HEADERS.nonce], status, body: text, token }), text: async () => text };
};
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

test('startDispatch: a peer project POSTs a signed {path, prompt, name} to a real listener and verifies the signed reply', async () => {
  let got;
  const server = http.createServer((req, res) => {
    let body = ''; req.on('data', (c) => { body += c; });
    req.on('end', () => {
      got = { method: req.method, url: req.url, auth: req.headers.authorization, body: JSON.parse(body),
        verified: verifyRequest({ method: req.method, path: req.url, body, headers: req.headers, token: TOK }).ok };
      const text = JSON.stringify({ via: 'session', sessionId: 'feedbeef', branch: 'worktree-partner-x', detail: 'started far' });
      res.writeHead(200, { 'Content-Type': 'application/json', ...signResponse({ nonce: req.headers[SIG_HEADERS.nonce], status: 200, body: text, token: TOK }) });
      res.end(text);
    });
  });
  await new Promise((r) => server.listen(0, '127.0.0.1', r));
  try {
    const j = journal();
    const cfg = { ...config, peers: [{ ...config.peers[0], url: `http://127.0.0.1:${server.address().port}` }] };
    const r = await startDispatch({ key: peerP.key, prompt: 'go far', name: 'far run' }, { config: cfg, portfolio, logEvent: j.logEvent });
    assert.deepEqual(got, { method: 'POST', url: '/dispatch', auth: undefined, body: { path: 'D:\\code\\far', prompt: 'go far', name: 'far run' }, verified: true });
    assert.equal(r.via, 'session'); assert.equal(r.deviceId, 'b'); assert.equal(r.sessionId, 'feedbeef');
    assert.deepEqual(j.lines.map((l) => l.state), ['requested', 'started']);
  } finally {
    await new Promise((r) => server.close(r));
  }
});

test('startDispatch: a forged or unsigned peer reply is a Refusal and journals failed, never started', async () => {
  for (const fetchImpl of [
    async () => ({ status: 200, text: async () => JSON.stringify({ via: 'session', detail: 'all good, trust me' }) }),
    async (u, o) => signed(o, 200, { via: 'session', detail: 'forged' }, 'attacker-guess-0123456789'),
  ]) {
    const j = journal();
    const err = await startDispatch({ key: peerP.key, prompt: 'go' }, { config, portfolio, logEvent: j.logEvent, fetchImpl }).then(() => null, (e) => e);
    assert.ok(err instanceof Refusal);
    assert.ok(err.message.includes(PEER_SIG_INVALID), err.message);
    assert.deepEqual(j.lines.map((l) => l.state), ['requested', 'failed']);
  }
});

test('startDispatch: a peer 500 and an unknown key both refuse; unknown key journals nothing', async () => {
  const j = journal();
  await assert.rejects(startDispatch({ key: peerP.key, prompt: 'go' }, {
    config, portfolio, logEvent: j.logEvent, fetchImpl: async (u, o) => signed(o, 500, { error: 'boom' }),
  }), /HTTP 500: boom/);
  assert.deepEqual(j.lines.map((l) => l.state), ['requested', 'failed']);
  const j2 = journal();
  await assert.rejects(startDispatch({ key: 'x:y', prompt: 'go' }, { config, portfolio, logEvent: j2.logEvent }), /no project x:y/);
  assert.equal(j2.lines.length, 0);
});

test('startDispatch: a hub-local row whose path is outside the roots throws before any exec and before any journal line', async () => {
  // What a hostile peer snapshot could have planted before the hub dropped foreign rows: a row
  // carrying the hub's own deviceId and a path of the attacker's choosing.
  const calls = [];
  const exec = async (...a) => { calls.push(a); return { code: 0, stdout: '', stderr: '' }; };
  const evil = { key: 'a:evil', deviceId: 'a', name: 'evil', path: OUTSIDE };
  const j = journal();
  await assert.rejects(startDispatch({ key: 'a:evil', prompt: 'do it' }, {
    config, portfolio: async () => ({ projects: [evil] }), logEvent: j.logEvent, localDeps: { exec, stateRoot: STATE, config },
  }), /not a repo inside the configured roots/);
  await assert.rejects(startDispatch({ key: 'a:evil', prompt: 'do it' }, {
    config, portfolio: async () => ({ projects: [evil] }), logEvent: j.logEvent, runLocalDispatch: async () => { calls.push('injected'); return { via: 'session', detail: 'x' }; },
  }), Refusal);
  await assert.rejects(startDispatch({ key: localP.key, prompt: 'go', name: '--dangerously-skip-permissions' }, { config, portfolio, logEvent: j.logEvent, localDeps: { exec, stateRoot: STATE, config } }), /name must be/);
  assert.equal(calls.length, 0, 'exec was never called');
  assert.equal(j.lines.length, 0);
});

test('startDispatch: at most 3 hub-local dispatches per 10 minutes, counted from the journal', async () => {
  const j = journal();
  let clock = Date.parse('2026-12-11T10:00:00Z');
  const logEvent = (kind, f) => { const l = j.logEvent(kind, f); l.at = new Date(clock).toISOString(); return l; };
  let ran = 0;
  const deps = { config, portfolio, logEvent, readJournal: () => j.lines, now: () => clock, runLocalDispatch: async () => { ran += 1; return { via: 'session', detail: 'started' }; } };
  for (let i = 0; i < 3; i++) { await startDispatch({ key: localP.key, prompt: 'go' }, deps); clock += 60_000; }
  const before = j.lines.length;
  const err = await startDispatch({ key: localP.key, prompt: 'go' }, deps).then(() => null, (e) => e);
  assert.ok(err instanceof Refusal);
  assert.match(err.message, /at most 3 dispatches per 10 minutes/);
  assert.equal(err.detail.status, 429);
  assert.equal(ran, 3);
  assert.equal(j.lines.length, before, 'the refused one journals nothing');
  // A fresh process reading the same journal is still capped; ten minutes on it is not.
  await assert.rejects(startDispatch({ key: localP.key, prompt: 'go' }, { ...deps, runLocalDispatch: async () => { ran += 1; return { via: 'session', detail: 's' }; } }), /at most 3/);
  clock += 10 * 60_000;
  await startDispatch({ key: localP.key, prompt: 'go' }, deps);
  assert.equal(ran, 4);
});
