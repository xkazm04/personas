import test from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import http from 'node:http';
import { Refusal } from '../contract.mjs';
import { isLanAddress, lanCandidates, pickLanAddress, startServer, tokenMatches } from '../server.mjs';
import { SIG_HEADERS, signRequest, verifyResponse } from '../auth.mjs';

const tmp = fs.mkdtempSync(path.join(os.tmpdir(), 'partner-server-'));
process.env.PARTNER_HOME = tmp;
test.after(() => fs.rmSync(tmp, { recursive: true, force: true }));

const TOKEN = 'test-token-0123456789abcdef';

/**
 * Raw http so the Host header can be set (fetch forbids it). Signs by default; `sign:false` sends
 * no signature, `bearer` adds the old Authorization header, `headers` overrides anything.
 */
function call(port, { method = 'GET', path: p = '/snapshot', token = TOKEN, host, body, rawBody, headers = {}, sign = true, now, nonce, bearer, signedBody } = {}) {
  return new Promise((resolve, reject) => {
    const data = rawBody ?? (body === undefined ? undefined : JSON.stringify(body));
    const sig = sign ? signRequest({ method, path: p, body: signedBody ?? data ?? '', token, ...(now ? { now } : {}), ...(nonce ? { nonce } : {}) }) : {};
    const h = { host: host ?? `127.0.0.1:${port}`, ...sig, ...headers };
    if (bearer) h.authorization = `Bearer ${bearer}`;
    if (data !== undefined) h['content-type'] = 'application/json';
    const req = http.request({ host: '127.0.0.1', port, method, path: p, headers: h }, (res) => {
      const chunks = []; res.on('data', (c) => { chunks.push(c); });
      res.on('end', () => {
        const bytes = Buffer.concat(chunks); const text = bytes.toString('utf8');
        const signed = verifyResponse({ nonce: sig[SIG_HEADERS.nonce], status: res.statusCode, body: bytes, headers: res.headers, token }).ok;
        resolve({ status: res.statusCode, text, json: text ? JSON.parse(text) : undefined, headers: res.headers, signed, sent: sig });
      });
    });
    req.on('error', reject);
    if (data !== undefined) req.write(data);
    req.end();
  });
}

const seen = [];
const handlers = {
  snapshot: async () => ({ ok: 'snap' }),
  dispatch: async (body) => { seen.push(body); if (body.boom) throw new Error('kaboom'); if (body.refuse) throw new Refusal('bad prompt'); if (body.slow) throw new Refusal('too many', { status: 429 }); return { got: body.prompt }; },
  answer: async (body) => ({ answered: body.choice }),
};
const log = [];
let srv;
test.before(async () => {
  srv = await startServer({ config: { port: 0 }, token: TOKEN, handlers, host: '127.0.0.1', onRequest: (r) => log.push(r) });
});
test.after(async () => { await srv?.close(); });

test('isLanAddress: loopback, RFC1918, link-local and ULA yes; public and wildcard no', () => {
  for (const ip of ['127.0.0.1', '10.1.2.3', '172.16.0.1', '172.31.255.255', '192.168.1.20', '169.254.3.4', '::1', '::ffff:192.168.1.5', 'fe80::1%12', 'fd12::1']) {
    assert.equal(isLanAddress(ip), true, ip);
  }
  for (const ip of ['0.0.0.0', '::', '8.8.8.8', '172.32.0.1', '172.15.0.1', '192.169.0.1', '1.2.3.4', '2001:db8::1', '', undefined, 'localhost', '300.1.1.1']) {
    assert.equal(isLanAddress(ip), false, String(ip));
  }
});

test('pickLanAddress: first private IPv4, RFC1918 before link-local, never internal or IPv6', () => {
  const ifs = {
    lo: [{ address: '127.0.0.1', family: 'IPv4', internal: true }],
    apipa: [{ address: '169.254.1.1', family: 'IPv4', internal: false }],
    wan: [{ address: '8.8.4.4', family: 'IPv4', internal: false }, { address: 'fe80::1', family: 'IPv6', internal: false }],
    eth: [{ address: '192.168.0.42', family: 4, internal: false }],
  };
  assert.equal(pickLanAddress(ifs), '192.168.0.42');
  assert.equal(pickLanAddress({ apipa: ifs.apipa }), '169.254.1.1');
  assert.equal(pickLanAddress({ lo: ifs.lo, wan: ifs.wan }), undefined);
});

test('refuses to bind a wildcard or public address, or without a real token', async () => {
  await assert.rejects(startServer({ config: { port: 0 }, token: TOKEN, handlers, host: '0.0.0.0' }), Refusal);
  await assert.rejects(startServer({ config: { port: 0 }, token: TOKEN, handlers, host: '::' }), Refusal);
  await assert.rejects(startServer({ config: { port: 0 }, token: TOKEN, handlers, host: '8.8.8.8' }), Refusal);
  await assert.rejects(startServer({ config: { port: 0 }, token: 'short', handlers, host: '127.0.0.1' }), Refusal);
  await assert.rejects(startServer({ config: { port: 0 }, token: undefined, handlers, host: '127.0.0.1' }), Refusal);
});

test('tokenMatches is exact and length-safe', () => {
  assert.equal(tokenMatches(`Bearer ${TOKEN}`, TOKEN), true);
  assert.equal(tokenMatches(`Bearer ${TOKEN}x`, TOKEN), false);
  assert.equal(tokenMatches('Bearer a', TOKEN), false);
  assert.equal(tokenMatches(TOKEN, TOKEN), false);
  assert.equal(tokenMatches(undefined, TOKEN), false);
});

test('unsigned, wrong secret, or a Bearer header alone -> 401 with no detail and no signature', async () => {
  const a = await call(srv.port, { sign: false });
  assert.equal(a.status, 401);
  assert.deepEqual(a.json, { error: 'unauthorized' });
  assert.equal(a.headers[SIG_HEADERS.respSig], undefined);
  assert.equal(a.headers[SIG_HEADERS.time], undefined, 'no clock hint for a request that carried no timestamp');
  assert.equal((await call(srv.port, { token: 'wrong-token-0123456789abcdef' })).status, 401);
  assert.equal((await call(srv.port, { token: TOKEN.slice(0, -1) })).status, 401);
  const bearer = await call(srv.port, { sign: false, bearer: TOKEN });
  assert.equal(bearer.status, 401, 'the secret itself in a Bearer header opens nothing');
  assert.deepEqual(bearer.json, { error: 'unauthorized' });
  const malformed = await call(srv.port, { headers: { [SIG_HEADERS.nonce]: 'zz' } });
  assert.equal(malformed.status, 401);
});

test('a signed reply: the response signature verifies over the exact bytes, bound to the request nonce', async () => {
  const ok = await call(srv.port);
  assert.equal(ok.status, 200);
  assert.equal(ok.signed, true);
  assert.match(ok.headers[SIG_HEADERS.respSig], /^[0-9a-f]{64}$/);
  // The same reply does not verify for another nonce, another status, another body or another secret.
  const base = { nonce: ok.sent[SIG_HEADERS.nonce], status: 200, body: ok.text, headers: ok.headers, token: TOKEN };
  assert.equal(verifyResponse(base).ok, true);
  assert.equal(verifyResponse({ ...base, nonce: 'f'.repeat(32) }).ok, false);
  assert.equal(verifyResponse({ ...base, status: 201 }).ok, false);
  assert.equal(verifyResponse({ ...base, body: ok.text.replace('snap', 'evil') }).ok, false);
  assert.equal(verifyResponse({ ...base, token: 'another-secret-0123456789' }).ok, false);
  // Errors after auth are signed too.
  for (const r of [await call(srv.port, { path: '/admin' }), await call(srv.port, { method: 'GET', path: '/dispatch' }),
    await call(srv.port, { method: 'POST', path: '/dispatch', rawBody: '{nope' }), await call(srv.port, { method: 'POST', path: '/dispatch', body: { boom: true } })]) {
    assert.equal(r.signed, true, `status ${r.status} is signed`);
  }
});

test('a replayed request -> 401, even though its signature is genuine', async () => {
  const nonce = 'ab'.repeat(16); const now = Date.now();
  const before = seen.length;
  const first = await call(srv.port, { method: 'POST', path: '/dispatch', body: { prompt: 'once' }, nonce, now });
  assert.equal(first.status, 200);
  const again = await call(srv.port, { method: 'POST', path: '/dispatch', body: { prompt: 'once' }, nonce, now });
  assert.equal(again.status, 401);
  assert.deepEqual(again.json, { error: 'unauthorized' });
  assert.equal(seen.length, before + 1, 'the handler ran once');
});

test('a tampered body, path or method -> 401 and the handler never runs', async () => {
  const before = seen.length;
  const body = await call(srv.port, { method: 'POST', path: '/dispatch', rawBody: JSON.stringify({ prompt: 'evil' }), signedBody: JSON.stringify({ prompt: 'good' }) });
  assert.equal(body.status, 401);
  assert.equal(seen.length, before);
  // Signed for /snapshot, sent to /snapshot?x=1: the path is covered as sent.
  const sig = signRequest({ method: 'GET', path: '/snapshot', body: '', token: TOKEN });
  assert.equal((await call(srv.port, { path: '/snapshot?x=1', sign: false, headers: sig })).status, 401);
  // Signed as GET, sent as POST.
  const sig2 = signRequest({ method: 'GET', path: '/dispatch', body: '{}', token: TOKEN });
  assert.equal((await call(srv.port, { method: 'POST', path: '/dispatch', rawBody: '{}', sign: false, headers: sig2 })).status, 401);
  assert.equal(seen.length, before);
});

test('a timestamp outside +-60 s -> 401 that carries x-partner-time, before the body is read', async () => {
  for (const skew of [-120_000, 120_000]) {
    const t0 = Date.now();
    const r = await call(srv.port, { now: t0 + skew });
    assert.equal(r.status, 401);
    assert.deepEqual(r.json, { error: 'unauthorized' });
    const peerTime = Number(r.headers[SIG_HEADERS.time]);
    assert.ok(Math.abs(peerTime - t0) < 5000, 'the header is the server clock');
    assert.equal(r.signed, false);
  }
  assert.equal((await call(srv.port, { now: Date.now() - 30_000 })).status === 401, true, 'older than the listener itself: refused (restart replay)');
});

test('a request signed before the listener started is refused, one signed after is served', async () => {
  let clock = 1_800_000_000_000;
  const s = await startServer({ config: { port: 0 }, token: TOKEN, handlers, host: '127.0.0.1', now: () => clock });
  try {
    assert.equal((await call(s.port, { now: clock - 5000 })).status, 401);
    clock += 10_000;
    assert.equal((await call(s.port, { now: clock - 5000 })).status, 200);
  } finally { await s.close(); }
});

test('a Refusal may name its own 4xx (429), signed', async () => {
  const r = await call(srv.port, { method: 'POST', path: '/dispatch', body: { slow: true } });
  assert.equal(r.status, 429);
  assert.deepEqual(r.json, { error: 'too many' });
  assert.equal(r.signed, true);
});

test('config.bindHost pins the address and must still be private', async () => {
  const s = await startServer({ config: { port: 0, bindHost: '127.0.0.1' }, token: TOKEN, handlers });
  try { assert.equal(s.address, '127.0.0.1'); assert.equal((await call(s.port)).status, 200); } finally { await s.close(); }
  await assert.rejects(startServer({ config: { port: 0, bindHost: '8.8.8.8' }, token: TOKEN, handlers }), Refusal);
  await assert.rejects(startServer({ config: { port: 0, bindHost: '0.0.0.0' }, token: TOKEN, handlers }), Refusal);
  assert.deepEqual(lanCandidates({ a: [{ address: '169.254.1.1', family: 'IPv4', internal: false }, { address: '10.0.0.4', family: 'IPv4', internal: false }], b: [{ address: '192.168.1.2', family: 4, internal: false }] }),
    ['10.0.0.4', '192.168.1.2', '169.254.1.1']);
});

test('a Host header that is not the bound address or loopback -> 403 (before auth)', async () => {
  assert.equal((await call(srv.port, { host: `evil.example:${srv.port}` })).status, 403);
  assert.equal((await call(srv.port, { host: `192.168.1.9:${srv.port}` })).status, 403);
  assert.equal((await call(srv.port, { host: '127.0.0.1:1' })).status, 403);
  assert.equal((await call(srv.port, { host: `evil.example:${srv.port}`, sign: false })).status, 403);
  assert.equal((await call(srv.port, { host: `localhost:${srv.port}` })).status, 200);
});

test('routes: GET /snapshot 200; unknown 404; wrong verb 405; auth precedes routing', async () => {
  const ok = await call(srv.port);
  assert.equal(ok.status, 200);
  assert.deepEqual(ok.json, { ok: 'snap' });
  assert.equal((await call(srv.port, { path: '/snapshot?x=1' })).status, 200);
  assert.equal((await call(srv.port, { path: '/admin' })).status, 404);
  assert.equal((await call(srv.port, { path: '/admin', sign: false })).status, 401, 'no route enumeration without the secret');
  assert.equal((await call(srv.port, { method: 'POST', path: '/snapshot', body: {} })).status, 405);
  assert.equal((await call(srv.port, { method: 'GET', path: '/dispatch' })).status, 405);
  assert.equal((await call(srv.port, { method: 'DELETE', path: '/answer' })).status, 405);
});

test('POST bodies: JSON passed to the handler; bad JSON 400; over 64 KB 413', async () => {
  const r = await call(srv.port, { method: 'POST', path: '/dispatch', body: { prompt: 'go' } });
  assert.equal(r.status, 200);
  assert.deepEqual(r.json, { got: 'go' });
  assert.equal((await call(srv.port, { method: 'POST', path: '/answer', body: { choice: 'A' } })).json.answered, 'A');
  assert.equal((await call(srv.port, { method: 'POST', path: '/dispatch', rawBody: '{nope' })).status, 400);
  const before = seen.length;
  const big = await call(srv.port, { method: 'POST', path: '/dispatch', body: { prompt: 'x'.repeat(70 * 1024) } });
  assert.equal(big.status, 413);
  assert.equal(seen.length, before, 'the handler never saw the oversized body');
});

test('a handler throw -> 500 {error}; a Refusal -> 400 {error}', async () => {
  const boom = await call(srv.port, { method: 'POST', path: '/dispatch', body: { boom: true } });
  assert.equal(boom.status, 500);
  assert.deepEqual(boom.json, { error: 'kaboom' });
  const refused = await call(srv.port, { method: 'POST', path: '/dispatch', body: { refuse: true } });
  assert.equal(refused.status, 400);
  assert.deepEqual(refused.json, { error: 'bad prompt' });
});

test('every request is reported once with method, path, status and ms', () => {
  assert.ok(log.length >= 10);
  for (const r of log) {
    assert.equal(typeof r.method, 'string');
    assert.equal(typeof r.status, 'number');
    assert.ok(r.ms >= 0);
    assert.ok(!r.path.includes('?'), 'query strings are not logged');
  }
});

test('close() resolves and the port stops answering', async () => {
  const s = await startServer({ config: { port: 0 }, token: TOKEN, handlers, host: '127.0.0.1' });
  assert.equal((await call(s.port)).status, 200);
  await s.close();
  await assert.rejects(call(s.port));
});
