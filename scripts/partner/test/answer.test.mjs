import test from 'node:test';
import assert from 'node:assert/strict';
import http from 'node:http';
import os from 'node:os';
import path from 'node:path';
import fs from 'node:fs';

process.env.PARTNER_HOME = fs.mkdtempSync(path.join(os.tmpdir(), 'partner-answer-'));
const { answerItem, answerLocal, APP_CLOSED_REVIEW } = await import('../answer.mjs');
const { mintId } = await import('../contract.mjs');
const { SIG_HEADERS, PEER_SIG_INVALID, signResponse, verifyRequest } = await import('../auth.mjs');

const TOK = 'answer-test-secret-0123456';
const config = { deviceId: 'a', deviceName: 'A', peers: [{ deviceId: 'b', name: 'B', url: 'http://127.0.0.1:9', token: TOK }] };
const amItem = { id: 'appmaster:ask123', source: 'appmaster', deviceId: 'a', project: 'kp', question: 'Ship now?', options: ['Ship', 'Wait'], ref: { slug: 'kp', askId: 'ask123' } };
function journal() {
  const lines = [];
  return { lines, logEvent: (kind, f) => { const l = { id: mintId(), at: new Date().toISOString(), kind, ...f }; lines.push(l); return l; } };
}
function recorder(result = { code: 0, stdout: JSON.stringify({ askId: 'ask123', state: 'answered' }), stderr: '' }) {
  const calls = [];
  return { calls, exec: async (file, args, opts) => { calls.push({ file, args, opts }); return typeof result === 'function' ? result() : result; } };
}

test('appmaster: the exact appmaster.mjs answer argv, canonical label', async () => {
  const r = recorder();
  const out = await answerLocal(amItem, { choice: 'ship', notes: 'go today' }, { exec: r.exec, appmasterCli: 'C:\\p\\.claude\\skills\\appmaster\\appmaster.mjs' });
  assert.equal(r.calls.length, 1);
  assert.equal(r.calls[0].file, process.execPath);
  assert.deepEqual(r.calls[0].args, ['C:\\p\\.claude\\skills\\appmaster\\appmaster.mjs', 'answer', '--ask', 'ask123', '--choice', 'Ship', '--notes', 'go today']);
  assert.equal(out.ok, true); assert.equal(out.via, 'appmaster'); assert.equal(out.ask.state, 'answered');
});

test('appmaster: Other needs notes; an unknown choice lists the options; neither runs the CLI', async () => {
  const r = recorder();
  const other = await answerLocal(amItem, { choice: 'Other' }, { exec: r.exec });
  assert.equal(other.ok, false); assert.match(other.detail, /Other needs notes/);
  const bad = await answerLocal(amItem, { choice: 'maybe' }, { exec: r.exec });
  assert.equal(bad.ok, false); assert.match(bad.detail, /Ship, Wait, Other/);
  assert.equal(r.calls.length, 0);
  const r2 = recorder();
  await answerLocal(amItem, { choice: 'Other', notes: '--do X' }, { exec: r2.exec, appmasterCli: 'cli' });
  assert.deepEqual(r2.calls[0].args.slice(-4), ['--choice', 'Other', '--notes', ' --do X']);
});

test('appmaster: a Refusal on stdout (exit 2) and an error on stderr (exit 1) become ok:false with the reason', async () => {
  const refused = recorder({ code: 2, stdout: JSON.stringify({ refused: 'ask already answered', askId: 'ask123' }), stderr: '' });
  const a = await answerLocal(amItem, { choice: 'Wait' }, { exec: refused.exec });
  assert.equal(a.ok, false); assert.match(a.detail, /refused: ask already answered/);
  const broke = recorder({ code: 1, stdout: '', stderr: '[appmaster answer] no ask ask123' });
  const b = await answerLocal(amItem, { choice: 'Wait' }, { exec: broke.exec });
  assert.equal(b.ok, false); assert.match(b.detail, /exit 1.*no ask ask123/);
});

const review = { id: 'review:r1', source: 'review', deviceId: 'a', question: 'Approve deploy?', options: ['approve', 'reject'], ref: { reviewId: 'r1' } };

test('review: app closed -> the Approvals fix, nothing executed', async () => {
  const r = recorder();
  const out = await answerLocal(review, { choice: 'approve' }, { exec: r.exec, fetchImpl: async () => { throw new Error('ECONNREFUSED'); }, bridgeBase: 'http://127.0.0.1:1' });
  assert.deepEqual([out.ok, out.via, out.detail], [false, 'review', APP_CLOSED_REVIEW]);
  assert.equal(r.calls.length, 0);
});

test('review: app bridge up -> master.mjs answer --review with the mapped status', async () => {
  const r = recorder({ code: 0, stdout: 'answered r1: approved ("x")\n', stderr: '' });
  const out = await answerLocal(review, { choice: 'Approve', notes: 'fine' }, { exec: r.exec, fetchImpl: async () => ({ status: 200 }), masterCli: 'm.mjs', bridgeBase: 'http://b' });
  assert.deepEqual(r.calls[0].args, ['m.mjs', 'answer', '--review', 'r1', '--status', 'approved', '--notes', 'fine']);
  assert.equal(r.calls[0].opts.env.PERSONAS_BASE, 'http://b');
  assert.equal(out.ok, true);
  const odd = await answerLocal(review, { choice: 'retry with sonnet' }, { exec: r.exec, fetchImpl: async () => ({ status: 200 }) });
  assert.equal(odd.ok, false); assert.match(odd.detail, /Approvals/);
});

test('session: a SendMessage action for the caller; permission prompts say tap it', async () => {
  const s = { id: 'session:1', source: 'session', deviceId: 'a', question: 'which db?', options: [], ref: { sessionId: 'uuid-1', name: 'kp build', waitingFor: 'input needed' } };
  const out = await answerLocal(s, { choice: 'postgres', notes: 'use the docker one' });
  assert.equal(out.ok, false); assert.equal(out.via, 'session');
  assert.deepEqual(out.detail, { action: 'SendMessage', to: 'kp build', text: 'postgres. use the docker one', permission: false, sessionId: 'uuid-1' });
  const p = await answerLocal({ ...s, ref: { ...s.ref, permission: true } }, { choice: 'yes' });
  assert.equal(p.detail.permission, true); assert.match(p.detail.note, /tap it in the Claude app/);
});

test('standup: ok:false naming the PATCH door and that it needs the app', async () => {
  const out = await answerLocal({ id: 'standup:x', source: 'standup', deviceId: 'a', question: 'q', options: [], ref: { standupId: 's1', itemId: 'i1' } }, { choice: 'skip' });
  assert.equal(out.ok, false);
  assert.equal(out.detail.door, 'PATCH /companion/standup/item');
  assert.deepEqual(out.detail.body, { standupId: 's1', patch: { id: 'i1', state: 'skipped' } });
  assert.equal(out.detail.needsApp, true);
});

test('answerItem: local item goes to answerLocal and is journaled', async () => {
  const j = journal();
  const out = await answerItem(amItem, { choice: 'Ship', notes: '' }, { config, logEvent: j.logEvent, answerLocal: async () => ({ ok: true, via: 'appmaster', detail: 'done' }) });
  assert.equal(out.ok, true);
  assert.deepEqual({ ...j.lines[0], id: 0, at: 0 }, { id: 0, at: 0, kind: 'answer', itemId: 'appmaster:ask123', source: 'appmaster', choice: 'Ship', notes: '', ok: true, via: 'appmaster' });
});

test('answerItem: a peer item POSTs only its id, signed, to a real listener; an unreachable peer is ok:false with the fix', async () => {
  let got;
  const server = http.createServer((req, res) => {
    let b = ''; req.on('data', (c) => { b += c; });
    req.on('end', () => {
      got = { url: req.url, auth: req.headers.authorization, body: JSON.parse(b), verified: verifyRequest({ method: req.method, path: req.url, body: b, headers: req.headers, token: TOK }).ok };
      const text = JSON.stringify({ ok: true, via: 'appmaster', detail: 'far done' });
      res.writeHead(200, signResponse({ nonce: req.headers[SIG_HEADERS.nonce], status: 200, body: text, token: TOK })); res.end(text);
    });
  });
  await new Promise((r) => server.listen(0, '127.0.0.1', r));
  const far = { ...amItem, deviceId: 'b' };
  try {
    const j = journal();
    const cfg = { ...config, peers: [{ ...config.peers[0], url: `http://127.0.0.1:${server.address().port}` }] };
    const out = await answerItem(far, { choice: 'Wait', notes: 'n' }, { config: cfg, logEvent: j.logEvent });
    assert.deepEqual(got, { url: '/answer', auth: undefined, body: { item: { id: far.id }, choice: 'Wait', notes: 'n' }, verified: true });
    assert.equal(out.ok, true); assert.equal(j.lines[0].via, 'appmaster');
  } finally { await new Promise((r) => server.close(r)); }

  const j2 = journal();
  const down = await answerItem(far, { choice: 'Wait' }, { config, logEvent: j2.logEvent, fetchImpl: async () => { throw new Error('ECONNREFUSED'); } });
  assert.equal(down.ok, false); assert.equal(down.via, 'peer');
  assert.match(down.detail, /unreachable.*collector\.mjs serve/);
  assert.equal(j2.lines[0].ok, false);

  // An unsigned "ok" from whoever answered on that address is not an answer.
  const j3 = journal();
  const forged = await answerItem(far, { choice: 'Wait' }, { config, logEvent: j3.logEvent, fetchImpl: async () => ({ status: 200, text: async () => JSON.stringify({ ok: true, via: 'appmaster', detail: 'done' }) }) });
  assert.deepEqual([forged.ok, forged.via, forged.detail], [false, 'peer', PEER_SIG_INVALID]);
  assert.equal(j3.lines[0].ok, false);
});

test('argv: an id, a label or a note shaped like a flag never sits in a value slot starting with a dash', async () => {
  const hostile = { id: 'x', source: 'appmaster', deviceId: 'a', question: 'q', options: ['--file', '-rf'], ref: { slug: '--project', askId: '--project' } };
  const r = recorder();
  await answerLocal(hostile, { choice: '--file', notes: '--notes-are-flags' }, { exec: r.exec, appmasterCli: 'AM.mjs' });
  assert.deepEqual(r.calls[0].args, ['AM.mjs', 'answer', '--ask', ' --project', '--choice', ' --file', '--notes', ' --notes-are-flags']);
  for (const i of [3, 5, 7]) assert.ok(!r.calls[0].args[i].startsWith('-'));
  const r2 = recorder({ code: 0, stdout: 'ok', stderr: '' });
  await answerLocal({ id: 'review:r', source: 'review', deviceId: 'a', question: 'q', options: [], ref: { reviewId: '--status' } }, { choice: 'approve', notes: '-x' },
    { exec: r2.exec, fetchImpl: async () => ({ status: 200 }), masterCli: 'm.mjs', bridgeBase: 'http://b' });
  assert.deepEqual(r2.calls[0].args, ['m.mjs', 'answer', '--review', ' --status', '--status', 'approved', '--notes', ' -x']);
});

test('answerItem: never throws, even when answerLocal or the journal does', async () => {
  const out = await answerItem(amItem, { choice: 'Ship' }, { config, logEvent: () => { throw new Error('disk full'); }, answerLocal: async () => { throw new Error('kaboom'); } });
  assert.equal(out.ok, false); assert.match(out.detail, /kaboom/); assert.match(out.journalError, /disk full/);
});
