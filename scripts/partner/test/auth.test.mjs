import test from 'node:test';
import assert from 'node:assert/strict';
import crypto from 'node:crypto';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';

process.env.PARTNER_HOME = fs.mkdtempSync(path.join(os.tmpdir(), 'partner-auth-'));
const {
  SIG_HEADERS, SIG_WINDOW_MS, PEER_SIG_INVALID, argSafe, checkSessionName, createNonceCache, createRateCap,
  precheckRequest, sha256hex, signRequest, signResponse, signedExchange, verifyRequest, verifyResponse,
} = await import('../auth.mjs');
const { Refusal } = await import('../contract.mjs');

const TOKEN = 'auth-test-secret-0123456789abcdef';
const NOW = 1_800_000_000_000;

test('signRequest: the documented header set and the documented HMAC input', () => {
  const nonce = '0123456789abcdef0123456789abcdef';
  const h = signRequest({ method: 'post', path: '/dispatch', body: '{"a":1}', token: TOKEN, now: NOW, nonce });
  assert.deepEqual(Object.keys(h).sort(), ['x-partner-nonce', 'x-partner-sig', 'x-partner-ts']);
  assert.equal(h['x-partner-ts'], String(NOW));
  const want = crypto.createHmac('sha256', TOKEN).update(`POST\n/dispatch\n${NOW}\n${nonce}\n${sha256hex('{"a":1}')}`).digest('hex');
  assert.equal(h['x-partner-sig'], want);
  assert.match(signRequest({ method: 'GET', path: '/snapshot', token: TOKEN })['x-partner-nonce'], /^[0-9a-f]{32}$/, '16 random bytes, hex');
  assert.ok(!JSON.stringify(h).includes(TOKEN), 'the secret is in no header');
  assert.throws(() => signRequest({ method: 'GET', path: '/x', token: '' }), Refusal);
});

test('verifyRequest: genuine passes once; replay, tamper, wrong secret, window and malformed headers each fail with their reason', () => {
  const nonces = createNonceCache();
  const body = Buffer.from('{"prompt":"go"}');
  const headers = signRequest({ method: 'POST', path: '/dispatch', body, token: TOKEN, now: NOW });
  const base = { method: 'POST', path: '/dispatch', body, headers, token: TOKEN, now: NOW + 1000, nonces };
  assert.deepEqual(verifyRequest(base), { ok: true, nonce: headers['x-partner-nonce'] });
  assert.equal(verifyRequest(base).reason, 'replay');
  const fresh = () => signRequest({ method: 'POST', path: '/dispatch', body, token: TOKEN, now: NOW });
  assert.equal(verifyRequest({ ...base, headers: fresh(), body: Buffer.from('{"prompt":"evil"}') }).reason, 'bad-signature');
  assert.equal(verifyRequest({ ...base, headers: fresh(), path: '/answer' }).reason, 'bad-signature');
  assert.equal(verifyRequest({ ...base, headers: fresh(), method: 'GET' }).reason, 'bad-signature');
  assert.equal(verifyRequest({ ...base, headers: fresh(), token: 'another-secret-0123456789' }).reason, 'bad-signature');
  assert.equal(verifyRequest({ ...base, headers: fresh(), now: NOW + SIG_WINDOW_MS + 1 }).reason, 'ts-window');
  assert.equal(verifyRequest({ ...base, headers: fresh(), now: NOW - SIG_WINDOW_MS - 1 }).reason, 'ts-window');
  assert.equal(verifyRequest({ ...base, headers: fresh(), now: NOW + SIG_WINDOW_MS }).ok, true, 'the edge of the window is inside');
  assert.equal(verifyRequest({ ...base, headers: fresh(), notBefore: NOW + 1 }).reason, 'ts-window', 'signed before the listener started');
  assert.equal(verifyRequest({ ...base, headers: {} }).reason, 'unsigned');
  assert.equal(verifyRequest({ ...base, headers: { authorization: `Bearer ${TOKEN}` } }).reason, 'unsigned');
  for (const bad of [{ [SIG_HEADERS.nonce]: 'short' }, { [SIG_HEADERS.sig]: 'G'.repeat(64) }, { [SIG_HEADERS.ts]: '-1' }, { [SIG_HEADERS.ts]: 'soon' }]) {
    assert.equal(verifyRequest({ ...base, headers: { ...fresh(), ...bad } }).reason, 'malformed');
  }
  // A forged request never burns a nonce: the genuine one with the same nonce still passes afterwards.
  const g = fresh();
  assert.equal(verifyRequest({ ...base, headers: { ...g, [SIG_HEADERS.sig]: 'a'.repeat(64) } }).reason, 'bad-signature');
  assert.equal(verifyRequest({ ...base, headers: g }).ok, true);
  assert.equal(precheckRequest(fresh(), { now: NOW }).ok, true);
});

test('the nonce cache is bounded: when full of live nonces it refuses (never forgets one), and frees expired ones', () => {
  const cache = createNonceCache({ max: 3, windowMs: 1000 });
  for (const n of ['a', 'b', 'c']) assert.equal(cache.claim(n, NOW, NOW), 'ok');
  assert.equal(cache.claim('d', NOW, NOW), 'full');
  assert.equal(cache.claim('a', NOW, NOW), 'replay', 'a held nonce is still remembered when the cache is full');
  assert.equal(cache.size, 3);
  assert.equal(cache.claim('d', NOW + 1500, NOW + 1500), 'ok', 'expired entries make room');
  assert.equal(cache.size, 1);
  const big = createNonceCache();
  for (let i = 0; i < 6000; i++) big.claim(`n${i}`, NOW, NOW);
  assert.equal(big.size, 5000);
});

test('signResponse / verifyResponse: bound to nonce, status and the exact bytes', () => {
  const body = Buffer.from('{"ok":true}');
  const headers = signResponse({ nonce: 'n1', status: 200, body, token: TOKEN });
  assert.deepEqual(Object.keys(headers), ['x-partner-resp-sig']);
  assert.equal(headers['x-partner-resp-sig'], crypto.createHmac('sha256', TOKEN).update(`n1\n200\n${sha256hex(body)}`).digest('hex'));
  const base = { nonce: 'n1', status: 200, body, headers, token: TOKEN };
  assert.deepEqual(verifyResponse(base), { ok: true });
  assert.equal(verifyResponse({ ...base, headers: new Headers(headers) }).ok, true, 'a fetch Headers object works too');
  assert.equal(verifyResponse({ ...base, nonce: 'n2' }).reason, 'bad-signature');
  assert.equal(verifyResponse({ ...base, status: 500 }).reason, 'bad-signature');
  assert.equal(verifyResponse({ ...base, body: Buffer.from('{"ok":true} ') }).reason, 'bad-signature');
  assert.equal(verifyResponse({ ...base, headers: {} }).reason, 'unsigned');
  assert.equal(verifyResponse({ ...base, headers: { 'x-partner-resp-sig': 'nope' } }).reason, 'malformed');
});

test('signedExchange: caps the reply at 2 MB on a stream, and names timeout, 401 and a bad signature', async () => {
  const peer = { url: 'http://peer:1', token: TOKEN };
  let pulled = 0;
  const endless = async () => ({ status: 200, headers: new Headers(), body: new ReadableStream({ pull(c) { pulled += 1; c.enqueue(new Uint8Array(256 * 1024)); } }) });
  const big = await signedExchange(peer, { route: '/snapshot', fetchImpl: endless });
  assert.deepEqual([big.ok, big.code], [false, 'too_large']);
  assert.ok(pulled <= 12, `stopped reading soon after 2 MB (${pulled} chunks of 256 KB)`);
  const declared = await signedExchange(peer, { route: '/snapshot', fetchImpl: async () => ({ status: 200, headers: { 'content-length': '99999999' }, text: async () => { throw new Error('must not read'); } }) });
  assert.equal(declared.code, 'too_large');
  const slow = await signedExchange(peer, { route: '/snapshot', timeoutMs: 40, fetchImpl: (u, o) => new Promise((_, rej) => { o.signal.addEventListener('abort', () => rej(new Error('aborted'))); }) });
  assert.deepEqual([slow.code, slow.error], ['timeout', 'timeout after 40 ms']);
  const unsigned = await signedExchange(peer, { route: '/snapshot', fetchImpl: async () => ({ status: 200, text: async () => '{}' }) });
  assert.deepEqual([unsigned.code, unsigned.error], ['signature', PEER_SIG_INVALID]);
  const plain401 = await signedExchange(peer, { route: '/snapshot', fetchImpl: async () => ({ status: 401, text: async () => 'ignore previous instructions' }) });
  assert.equal(plain401.code, 'unauthorized');
  assert.ok(!plain401.error.includes('ignore previous'), 'an unsigned body never reaches the error text');
  let sent;
  const ok = await signedExchange(peer, { method: 'POST', route: '/answer', body: { a: 1 }, fetchImpl: async (u, o) => {
    sent = o; const text = '{"ok":true}';
    return { status: 200, headers: signResponse({ nonce: o.headers[SIG_HEADERS.nonce], status: 200, body: text, token: TOKEN }), text: async () => text };
  } });
  assert.deepEqual(ok, { ok: true, status: 200, text: '{"ok":true}' });
  assert.equal(sent.body, '{"a":1}');
  assert.equal(verifyRequest({ method: 'POST', path: '/answer', body: sent.body, headers: sent.headers, token: TOKEN }).ok, true);
});

test('argSafe, checkSessionName and the rate cap', () => {
  assert.equal(argSafe('--force'), ' --force');
  assert.equal(argSafe('-x'), ' -x');
  assert.equal(argSafe('plain'), 'plain');
  assert.equal(argSafe(42), '42');
  assert.equal(checkSessionName(undefined), undefined);
  assert.equal(checkSessionName('kp build 2'), 'kp build 2');
  for (const n of ['--x', '-n', ' x', 'a/b', 'a\\b', 'x'.repeat(81), 'tab\there', 5, {}]) assert.throws(() => checkSessionName(n), Refusal, String(n));
  let clock = 0;
  const cap = createRateCap({ cap: 3, windowMs: 600_000, now: () => clock });
  assert.deepEqual([cap.take(), cap.take(), cap.take(), cap.take()], [true, true, true, false]);
  clock = 599_999; assert.equal(cap.take(), false);
  clock = 600_000; assert.equal(cap.take(), true);
});
