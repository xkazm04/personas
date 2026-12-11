import test from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import http from 'node:http';
import { Refusal } from '../contract.mjs';
import { isLanAddress, pickLanAddress, startServer, tokenMatches } from '../server.mjs';

const tmp = fs.mkdtempSync(path.join(os.tmpdir(), 'partner-server-'));
process.env.PARTNER_HOME = tmp;
test.after(() => fs.rmSync(tmp, { recursive: true, force: true }));

const TOKEN = 'test-token-0123456789abcdef';

/** Raw http so the Host header can be set (fetch forbids it). */
function call(port, { method = 'GET', path: p = '/snapshot', token = TOKEN, host, body, rawBody, headers = {} } = {}) {
  return new Promise((resolve, reject) => {
    const data = rawBody ?? (body === undefined ? undefined : JSON.stringify(body));
    const h = { host: host ?? `127.0.0.1:${port}`, ...headers };
    if (token !== null) h.authorization = `Bearer ${token}`;
    if (data !== undefined) h['content-type'] = 'application/json';
    const req = http.request({ host: '127.0.0.1', port, method, path: p, headers: h }, (res) => {
      let text = ''; res.on('data', (c) => { text += c; });
      res.on('end', () => resolve({ status: res.statusCode, text, json: text ? JSON.parse(text) : undefined }));
    });
    req.on('error', reject);
    if (data !== undefined) req.write(data);
    req.end();
  });
}

const seen = [];
const handlers = {
  snapshot: async () => ({ ok: 'snap' }),
  dispatch: async (body) => { seen.push(body); if (body.boom) throw new Error('kaboom'); if (body.refuse) throw new Refusal('bad prompt'); return { got: body.prompt }; },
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

test('missing or wrong token -> 401 with no detail', async () => {
  const a = await call(srv.port, { token: null });
  assert.equal(a.status, 401);
  assert.deepEqual(a.json, { error: 'unauthorized' });
  assert.equal((await call(srv.port, { token: 'wrong-token-0123456789abcdef' })).status, 401);
  assert.equal((await call(srv.port, { token: TOKEN.slice(0, -1) })).status, 401);
});

test('a Host header that is not the bound address or loopback -> 403 (before auth)', async () => {
  assert.equal((await call(srv.port, { host: `evil.example:${srv.port}` })).status, 403);
  assert.equal((await call(srv.port, { host: `192.168.1.9:${srv.port}` })).status, 403);
  assert.equal((await call(srv.port, { host: '127.0.0.1:1' })).status, 403);
  assert.equal((await call(srv.port, { host: `evil.example:${srv.port}`, token: null })).status, 403);
  assert.equal((await call(srv.port, { host: `localhost:${srv.port}` })).status, 200);
});

test('routes: GET /snapshot 200; unknown 404; wrong verb 405; auth precedes routing', async () => {
  const ok = await call(srv.port);
  assert.equal(ok.status, 200);
  assert.deepEqual(ok.json, { ok: 'snap' });
  assert.equal((await call(srv.port, { path: '/snapshot?x=1' })).status, 200);
  assert.equal((await call(srv.port, { path: '/admin' })).status, 404);
  assert.equal((await call(srv.port, { path: '/admin', token: null })).status, 401, 'no route enumeration without a token');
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
