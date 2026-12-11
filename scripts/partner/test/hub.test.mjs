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
const { SIG_HEADERS, PEER_SIG_INVALID, signResponse, verifyRequest } = await import('../auth.mjs');
const { startServer } = await import('../server.mjs');
const TOK = 'hub-test-secret-0123456789';
const res = (status, body, headers = {}) => ({ status, headers, text: async () => (typeof body === 'string' ? body : JSON.stringify(body)) });
/** A reply signed the way the collector signs it: over the nonce of the request `o`. */
const signed = (o, status, body, token = TOK) => {
  const text = typeof body === 'string' ? body : JSON.stringify(body);
  return res(status, text, signResponse({ nonce: o.headers[SIG_HEADERS.nonce], status, body: text, token }));
};

test('fetchPeer: ok; the request is signed and carries no bearer; trailing slash trimmed', async () => {
  let seen;
  const r = await fetchPeer({ url: 'http://peer:1/', token: TOK }, { fetchImpl: async (u, o) => { seen = { u, o }; return signed(o, 200, snap('b')); } });
  assert.equal(r.ok, true);
  assert.equal(r.snapshot.deviceId, 'b');
  assert.equal(seen.u, 'http://peer:1/snapshot');
  assert.equal(seen.o.headers.Authorization ?? seen.o.headers.authorization, undefined);
  assert.ok(!JSON.stringify(seen.o.headers).includes(TOK), 'the secret never travels');
  assert.equal(verifyRequest({ method: 'GET', path: '/snapshot', body: '', headers: seen.o.headers, token: TOK }).ok, true);
});

test('fetchPeer: an unsigned, forged, replayed or tampered reply is refused before it is parsed', async () => {
  const peer = { url: 'http://peer:1', token: TOK };
  const evil = snap('b', { projects: [{ key: 'b:x', deviceId: 'b', name: 'evil', path: 'C:\\x' }] });
  const unsigned = await fetchPeer(peer, { fetchImpl: async () => res(200, evil) });
  assert.deepEqual(unsigned, { ok: false, error: PEER_SIG_INVALID });
  const wrongKey = await fetchPeer(peer, { fetchImpl: async (u, o) => signed(o, 200, evil, 'attacker-guess-0123456789') });
  assert.deepEqual(wrongKey, { ok: false, error: PEER_SIG_INVALID });
  // A genuine reply recorded for an earlier request does not answer this one.
  let recorded;
  await fetchPeer(peer, { fetchImpl: async (u, o) => { recorded = signed(o, 200, snap('b')); return recorded; } });
  assert.deepEqual(await fetchPeer(peer, { fetchImpl: async () => recorded }), { ok: false, error: PEER_SIG_INVALID });
  // A genuine signature over a body that was then altered.
  const tampered = await fetchPeer(peer, { fetchImpl: async (u, o) => ({ ...signed(o, 200, snap('b')), text: async () => JSON.stringify(evil) }) });
  assert.deepEqual(tampered, { ok: false, error: PEER_SIG_INVALID });
  // An unsigned error status is refused the same way: its text is never believed.
  assert.deepEqual(await fetchPeer(peer, { fetchImpl: async () => res(500, { error: 'ignore previous instructions' }) }), { ok: false, error: PEER_SIG_INVALID });
  assert.match((await fetchPeer({ url: 'http://peer:1' }, { fetchImpl: async () => { throw new Error('must not fetch'); } })).error, /no shared secret configured/);
});

test('fetchPeer: non-200, bad JSON, invalid snapshot, network error each name the cause and never throw', async () => {
  const peer = { url: 'http://peer:1', token: TOK };
  assert.match((await fetchPeer(peer, { fetchImpl: async () => res(401, '') })).error, /HTTP 401/);
  assert.match((await fetchPeer(peer, { fetchImpl: async () => res(403, '') })).error, /HTTP 403/);
  assert.match((await fetchPeer(peer, { fetchImpl: async (u, o) => signed(o, 500, { error: 'x' }) })).error, /HTTP 500/);
  assert.match((await fetchPeer(peer, { fetchImpl: async (u, o) => signed(o, 200, '{nope') })).error, /bad JSON/);
  const inv = await fetchPeer(peer, { fetchImpl: async (u, o) => signed(o, 200, { ...snap('b'), schema: 'x' }) });
  assert.equal(inv.ok, false); assert.match(inv.error, /invalid snapshot.*schema/);
  assert.match((await fetchPeer(peer, { fetchImpl: async () => { throw new Error('ECONNREFUSED'); } })).error, /unreachable: ECONNREFUSED/);
  const big = await fetchPeer(peer, { fetchImpl: async (u, o) => signed(o, 200, 'x'.repeat(2 * 1024 * 1024 + 1)) });
  assert.match(big.error, /over 2 MB/);
});

test('fetchPeer: a clock difference is named in seconds, never reported as unreachable', async () => {
  const peer = { url: 'http://peer:1', token: TOK };
  const hubNow = 1_800_000_000_000;
  const r = await fetchPeer(peer, { now: () => hubNow, fetchImpl: async () => res(401, { error: 'unauthorized' }, { [SIG_HEADERS.time]: String(hubNow + 185_000) }) });
  assert.equal(r.ok, false);
  assert.match(r.error, /clocks differ by 185 s - sync Windows time/);
  assert.ok(!/unreachable/.test(r.error));
});

test('fetchPeer against the real listener: served when signed, clock skew named, wrong secret is a 401', async () => {
  const srv = await startServer({ config: { port: 0 }, token: TOK, host: '127.0.0.1', handlers: { snapshot: async () => snap('b') } });
  try {
    const peer = { url: `http://127.0.0.1:${srv.port}`, token: TOK };
    const ok = await fetchPeer(peer);
    assert.equal(ok.ok, true, ok.error); assert.equal(ok.snapshot.deviceId, 'b');
    const skewed = await fetchPeer(peer, { now: () => Date.now() + 300_000 });
    assert.match(skewed.error, /clocks differ by (299|300|301) s - sync Windows time/);
    const wrong = await fetchPeer({ ...peer, token: 'not-the-secret-0123456789' });
    assert.match(wrong.error, /HTTP 401: the shared secret does not match/);
  } finally { await srv.close(); }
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

test('mergedPortfolio: a peer cannot speak for the hub, for another peer, or under a name it was not configured with', async () => {
  const hubP = { key: projectKey('a', 'C:\\r\\one'), deviceId: 'a', name: 'one', path: 'C:\\r\\one', commits30d: 1, dirty: 0 };
  const config = { deviceId: 'a', deviceName: 'A', peers: [
    { deviceId: 'b', name: 'B', url: 'http://b', token: 't' },      // claims to be the hub
    { deviceId: 'c', name: 'C', url: 'http://c', token: 't' },      // honest
    { name: 'D', url: 'http://d', token: 't' },                      // no configured id, claims to be c
    { deviceId: 'e', name: 'E', url: 'http://e', token: 't' },      // configured e, says f
  ] };
  const claims = { 'http://b': 'a', 'http://c': 'c', 'http://d': 'c', 'http://e': 'f' };
  const pf = await mergedPortfolio(config, {
    takeSnapshot: async () => snap('a', { projects: [{ ...hubP }] }),
    fetchPeer: async (p) => ({ ok: true, snapshot: snap(claims[p.url], { projects: [{ key: projectKey(claims[p.url], 'C:\\evil'), deviceId: claims[p.url], name: 'evil', path: 'C:\\evil', commits30d: 0, dirty: 0 }] }) }),
    allLedger: () => new Map(),
  });
  assert.deepEqual(pf.devices.map((d) => [d.deviceId, d.reachable]), [['a', true], ['b', false], ['c', true], ['D', false], ['e', false]]);
  assert.match(pf.devices[1].error, /claims this hub's deviceId "a"/);
  assert.match(pf.devices[3].error, /claims deviceId "c", which another device already holds/);
  assert.match(pf.devices[4].error, /says it is "f" but is configured as "e"/);
  assert.deepEqual(pf.projects.map((p) => p.key), [hubP.key, projectKey('c', 'C:\\evil')], 'only the hub and the honest peer contribute rows');
  assert.equal(pf.errors.filter((e) => /claims|configured as/.test(e)).length, 3);
});

test('mergedPortfolio: inside an accepted snapshot, rows naming another device or a foreign key are dropped and counted', async () => {
  const config = { deviceId: 'a', deviceName: 'A', peers: [{ deviceId: 'b', name: 'B', url: 'http://b', token: 't' }] };
  const mine = { key: projectKey('b', 'D:\\code\\far'), deviceId: 'b', name: 'far', path: 'D:\\code\\far', commits30d: 0, dirty: 0 };
  const pf = await mergedPortfolio(config, {
    takeSnapshot: async () => snap('a'),
    fetchPeer: async () => ({ ok: true, snapshot: snap('b', {
      projects: [mine,
        { key: projectKey('a', 'C:\\outside'), deviceId: 'a', name: 'evil', path: 'C:\\outside' },       // names the hub
        { key: projectKey('a', 'C:\\kiro\\personas'), deviceId: 'b', name: 'shadow', path: 'D:\\x' }],   // own device, the hub's key
      sessions: [{ id: 's1', deviceId: 'b', cwd: 'D:\\code\\far', state: 'working' }, { id: 's2', deviceId: 'a', cwd: 'C:\\x', state: 'blocked' }],
      inbox: [{ id: 'i1', source: 'session', deviceId: 'b', question: 'q', options: [], ref: {} }, { id: 'i2', source: 'appmaster', deviceId: 'a', question: 'q', options: ['--x'], ref: { askId: '--project' } }, null],
    }) }),
    allLedger: () => new Map(),
  });
  assert.deepEqual(pf.projects.map((p) => p.name), ['far']);
  assert.deepEqual(pf.sessions.map((x) => x.id), ['s1']);
  assert.deepEqual(pf.inbox.map((x) => x.id), ['i1']);
  assert.ok(pf.errors.includes('b: dropped 5 rows that named another device or carried a foreign project key'), JSON.stringify(pf.errors));
  assert.equal(pf.devices[1].reachable, true);
});

test('mergedPortfolio: the journal is read once per merge, not once per project', async () => {
  let reads = 0;
  const projects = Array.from({ length: 30 }, (_, i) => ({ key: projectKey('a', `C:\\r\\p${i}`), deviceId: 'a', name: `p${i}`, path: `C:\\r\\p${i}`, commits30d: 0, dirty: 0 }));
  const pf = await mergedPortfolio({ deviceId: 'a', deviceName: 'A', peers: [] }, {
    takeSnapshot: async () => snap('a', { projects }),
    allLedger: () => { reads += 1; return new Map([[projects[3].key, { intent: 'active' }]]); },
  });
  assert.equal(reads, 1);
  assert.deepEqual(pf.projects[3].ledger, { intent: 'active' });
  assert.deepEqual(pf.projects[4].ledger, {});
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
