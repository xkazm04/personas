import test from 'node:test';
import assert from 'node:assert/strict';
import http from 'node:http';
import os from 'node:os';
import path from 'node:path';
import fs from 'node:fs';

process.env.PARTNER_HOME = fs.mkdtempSync(path.join(os.tmpdir(), 'partner-hub-'));
const { fetchPeer, mergedPortfolio, neglectDue, untriaged, insidePath } = await import('../hub.mjs');
const { SNAPSHOT_SCHEMA, projectKey } = await import('../contract.mjs');

const snap = (deviceId, extra = {}) => ({
  schema: SNAPSHOT_SCHEMA, deviceId, deviceName: deviceId.toUpperCase(), takenAt: '2026-12-11T08:00:00.000Z',
  projects: [], sessions: [], inbox: [], errors: [], ...extra,
});
const res = (status, body) => ({ status, text: async () => (typeof body === 'string' ? body : JSON.stringify(body)) });

test('fetchPeer: ok, bearer sent, trailing slash trimmed', async () => {
  let seen;
  const r = await fetchPeer({ url: 'http://peer:1/', token: 'tok' }, { fetchImpl: async (u, o) => { seen = { u, o }; return res(200, snap('b')); } });
  assert.equal(r.ok, true);
  assert.equal(r.snapshot.deviceId, 'b');
  assert.equal(seen.u, 'http://peer:1/snapshot');
  assert.equal(seen.o.headers.Authorization, 'Bearer tok');
});

test('fetchPeer: non-200, bad JSON, invalid snapshot, network error each name the cause and never throw', async () => {
  const peer = { url: 'http://peer:1', token: 't' };
  assert.match((await fetchPeer(peer, { fetchImpl: async () => res(401, '') })).error, /HTTP 401/);
  assert.match((await fetchPeer(peer, { fetchImpl: async () => res(200, '{nope') })).error, /bad JSON/);
  const inv = await fetchPeer(peer, { fetchImpl: async () => res(200, { ...snap('b'), schema: 'x' }) });
  assert.equal(inv.ok, false); assert.match(inv.error, /invalid snapshot.*schema/);
  assert.match((await fetchPeer(peer, { fetchImpl: async () => { throw new Error('ECONNREFUSED'); } })).error, /unreachable: ECONNREFUSED/);
});

test('fetchPeer: a real listener that never answers times out', async () => {
  const sockets = new Set();
  const server = http.createServer(() => { /* never respond */ });
  server.on('connection', (s) => { sockets.add(s); });
  await new Promise((r) => server.listen(0, '127.0.0.1', r));
  try {
    const t0 = Date.now();
    const r = await fetchPeer({ url: `http://127.0.0.1:${server.address().port}`, token: 't' }, { timeoutMs: 150 });
    assert.equal(r.ok, false);
    assert.match(r.error, /timeout after 150 ms/);
    assert.ok(Date.now() - t0 < 3000);
  } finally {
    for (const s of sockets) s.destroy();
    await new Promise((r) => server.close(r));
  }
});

test('mergedPortfolio: unreachable peer is a device row, projects gain ledger, all in parallel', async () => {
  const config = { deviceId: 'a', deviceName: 'A', peers: [{ deviceId: 'b', name: 'B', url: 'http://b', token: 't' }, { deviceId: 'c', name: 'C', url: 'http://c', token: 't' }] };
  const pa = { key: 'a:c:\\r\\one', deviceId: 'a', name: 'one', path: 'C:\\r\\one', commits30d: 1, dirty: 0 };
  const pb = { key: 'b:c:\\r\\two', deviceId: 'b', name: 'two', path: 'C:\\r\\two', commits30d: 1, dirty: 2 };
  let inflight = 0; let maxInflight = 0;
  const slow = async (v) => { inflight++; maxInflight = Math.max(maxInflight, inflight); await new Promise((r) => setTimeout(r, 20)); inflight--; return v; };
  const pf = await mergedPortfolio(config, {
    takeSnapshot: () => slow(snap('a', { projects: [{ ...pa }], errors: ['claude: missing'] })),
    fetchPeer: (p) => slow(p.deviceId === 'b'
      ? { ok: true, snapshot: snap('b', { projects: [{ ...pb }], inbox: [{ id: 'x', source: 'session', deviceId: 'b', question: 'q', options: [], ref: {} }] }) }
      : { ok: false, error: 'timeout after 4000 ms' }),
    projectLedger: (k) => (k === pa.key ? { intent: 'active' } : {}),
  });
  assert.equal(maxInflight, 3);
  assert.deepEqual(pf.devices.map((d) => [d.deviceId, d.reachable]), [['a', true], ['b', true], ['c', false]]);
  assert.equal(pf.devices[2].error, 'timeout after 4000 ms');
  assert.equal(pf.devices[2].deviceName, 'C');
  assert.equal(pf.projects.length, 2);
  assert.deepEqual(pf.projects[0].ledger, { intent: 'active' });
  assert.equal(pf.inbox.length, 1);
  assert.ok(pf.errors.includes('a: claude: missing'));
  assert.ok(pf.errors.some((e) => e.startsWith('c: timeout')));
  assert.ok(!JSON.stringify(pf).includes('null'));
});

test('mergedPortfolio: a failing local snapshot is still a device row', async () => {
  const pf = await mergedPortfolio({ deviceId: 'a', deviceName: 'A', peers: [] }, {
    takeSnapshot: () => { throw new Error('not implemented'); }, projectLedger: () => ({}),
  });
  assert.deepEqual(pf.devices, [{ deviceId: 'a', deviceName: 'A', reachable: false, error: 'local snapshot failed: not implemented', local: true }]);
});

// ---------------------------------------------------------------- neglect

const NOW = new Date('2026-12-11T12:00:00Z');
const daysAgo = (n) => new Date(NOW.getTime() - n * 86_400_000).toISOString();
const proj = (name, extra = {}) => ({ key: projectKey('a', `C:\\kiro\\${name}`), deviceId: 'a', name, path: `C:\\kiro\\${name}`, commits30d: 0, dirty: 0, ...extra });

function fixture() {
  const projects = [
    proj('fresh', { lastCommitAt: daysAgo(1) }),
    proj('stale5', { lastCommitAt: daysAgo(5) }),
    proj('stale10', { lastCommitAt: daysAgo(10) }),
    proj('sessioned', { lastCommitAt: daysAgo(20) }),
    proj('custom', { lastCommitAt: daysAgo(6) }),
    proj('parkedpast', { lastCommitAt: daysAgo(40) }),
    proj('parkedfuture', { lastCommitAt: daysAgo(40) }),
    proj('archived', { lastCommitAt: daysAgo(90) }),
    proj('noline', { lastCommitAt: daysAgo(90) }),
    proj('sess-other-device', { lastCommitAt: daysAgo(8) }),
  ];
  const sessions = [
    { id: 's1', deviceId: 'a', cwd: 'c:/kiro/sessioned/.claude/worktrees/x', state: 'working', startedAt: daysAgo(0.5) },
    { id: 's2', deviceId: 'b', cwd: 'C:\\kiro\\sess-other-device', state: 'working', startedAt: daysAgo(0.1) },
    { id: 's3', deviceId: 'a', cwd: 'C:\\kiro\\stale10-sibling', state: 'working', startedAt: daysAgo(0.1) },
  ];
  const k = (n) => projectKey('a', `C:\\kiro\\${n}`);
  const ledger = new Map([
    [k('fresh'), { intent: 'active' }],
    [k('stale5'), { intent: 'active', nextStep: 'ship it' }],
    [k('stale10'), { intent: 'active' }],
    [k('sessioned'), { intent: 'active' }],
    [k('custom'), { intent: 'active', cadenceDays: 7 }],
    [k('parkedpast'), { intent: 'parked', parkedUntil: '2026-12-11' }],
    [k('parkedfuture'), { intent: 'parked', parkedUntil: '2026-12-12' }],
    [k('archived'), { intent: 'archived' }],
    [k('sess-other-device'), { intent: 'active' }],
  ]);
  return { portfolio: { devices: [], projects, sessions, inbox: [] }, ledger };
}

test('neglectDue: exactly the active projects past cadence plus passed parks, most idle first', () => {
  const { portfolio, ledger } = fixture();
  const due = neglectDue(portfolio, ledger, { now: NOW, config: { cadenceDays: 3 } });
  assert.deepEqual(due.map((r) => [r.name, r.idleDays, r.reason]), [
    ['parkedpast', 40, 'parked_until_passed'],
    ['stale10', 10, 'idle'],
    ['sess-other-device', 8, 'idle'],
    ['stale5', 5, 'idle'],
  ]);
  assert.equal(due.find((r) => r.name === 'stale5').nextStep, 'ship it');
  assert.equal(due.find((r) => r.name === 'stale5').cadenceDays, 3);
});

test('neglectDue: a session inside the project path resets idleness; a sibling folder does not', () => {
  const { portfolio, ledger } = fixture();
  const names = neglectDue(portfolio, ledger, { now: NOW, config: { cadenceDays: 3 } }).map((r) => r.name);
  assert.ok(!names.includes('sessioned'));
  assert.ok(names.includes('stale10'));
  assert.ok(insidePath('C:/kiro/a/b', 'c:\\kiro\\a'));
  assert.ok(!insidePath('C:/kiro/ab', 'c:\\kiro\\a'));
});

test('neglectDue: per-project cadence, plain-object ledger, no-activity project sorts first', () => {
  const { portfolio, ledger } = fixture();
  const obj = Object.fromEntries(ledger);
  obj[projectKey('a', 'C:\\kiro\\custom')].cadenceDays = 5;
  portfolio.projects.push(proj('empty'));
  obj[projectKey('a', 'C:\\kiro\\empty')] = { intent: 'active' };
  const due = neglectDue(portfolio, obj, { now: NOW, config: { cadenceDays: 3 } });
  assert.equal(due[0].name, 'empty');
  assert.equal(due[0].reason, 'no_activity_recorded');
  assert.ok(!('idleDays' in due[0]));
  assert.ok(due.some((r) => r.name === 'custom' && r.cadenceDays === 5));
});

test('untriaged: projects with no intent line', () => {
  const { portfolio, ledger } = fixture();
  assert.deepEqual(untriaged(portfolio, ledger).map((p) => p.name), ['noline']);
});
