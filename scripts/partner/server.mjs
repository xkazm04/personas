// The collector LAN listener: private address only, signed requests, signed replies, closed verb set.
//
// Security model (in check order, so an outsider learns as little as possible):
//   1. bind: a private / loopback / link-local address only; 0.0.0.0, :: and public addresses refused.
//      config.bindHost pins the address (it must still be private).
//   2. peer: remote address must be LAN                                     -> 403
//   3. Host header must name the bound address:port, localhost or 127.0.0.1 -> 403 (DNS rebinding)
//   4. the three signature headers are present, well formed, and the timestamp is inside +-60 s and
//      not older than this process                                          -> 401, no detail
//      (a timestamp refusal adds the header x-partner-time so the caller can name the clock difference)
//   5. body: at most 64 KB, read for every verb                             -> 413
//   6. HMAC over method, path, timestamp, nonce and the body hash; then the nonce must be new
//                                                                           -> 401, no detail
//   7. route: only ROUTES; a known path with the wrong verb                 -> 405, anything else 404
//   8. POST body must be JSON                                               -> 400
//   9. handler: a Refusal is the caller's fault -> 400 {error} (or the 4xx it names); any other throw -> 500
// Every reply from step 7 on is signed over the request's nonce (auth.mjs). `Authorization: Bearer`
// is not accepted: the secret never travels.

import http from 'node:http';
import crypto from 'node:crypto';
import { DEFAULTS, ROUTES, Refusal } from './contract.mjs';
import { SIG_HEADERS, createNonceCache, precheckRequest, signResponse, verifyRequest } from './auth.mjs';

export const BODY_LIMIT = 64 * 1024;
export const MIN_TOKEN_CHARS = 16;

/** path -> { method, handler name } from the frozen ROUTES table. */
const ROUTE_TABLE = new Map(Object.entries(ROUTES).map(([name, spec]) => {
  const [method, p] = spec.split(' ');
  return [p, { method, name }];
}));

const stripMapped = (ip) => String(ip ?? '').replace(/^::ffff:/i, '').replace(/%.*$/, '');

/** (ip) => boolean  // loopback, RFC1918, link-local */
export function isLanAddress(ip) {
  const a = stripMapped(ip).toLowerCase();
  const v4 = /^(\d{1,3})\.(\d{1,3})\.(\d{1,3})\.(\d{1,3})$/.exec(a);
  if (v4) {
    const [o1, o2] = [+v4[1], +v4[2]];
    if (v4.slice(1).some((o) => +o > 255)) return false;
    return o1 === 127 || o1 === 10 || (o1 === 172 && o2 >= 16 && o2 <= 31)
      || (o1 === 192 && o2 === 168) || (o1 === 169 && o2 === 254);
  }
  if (!a.includes(':')) return false;
  if (a === '::1') return true;
  const head = Number.parseInt(a.split(':')[0] || '0', 16);
  if (Number.isNaN(head)) return false;
  return (head & 0xffc0) === 0xfe80 || (head & 0xfe00) === 0xfc00;   // link-local fe80::/10, ULA fc00::/7
}

/** (os.networkInterfaces()) => string[]  // every private IPv4 this machine could listen on, RFC1918 first */
export function lanCandidates(interfaces) {
  const candidates = [];
  for (const list of Object.values(interfaces ?? {})) {
    for (const i of list ?? []) {
      const v4 = i.family === 'IPv4' || i.family === 4;
      if (!v4 || i.internal || !isLanAddress(i.address) || i.address.startsWith('127.')) continue;
      candidates.push(i.address);
    }
  }
  // An RFC1918 address beats a link-local one (169.254 is what Windows assigns when DHCP failed).
  return [...candidates.filter((a) => !a.startsWith('169.254.')), ...candidates.filter((a) => a.startsWith('169.254.'))];
}

/** (os.networkInterfaces()) => string | undefined  // first private IPv4 */
export function pickLanAddress(interfaces) {
  return lanCandidates(interfaces)[0];
}

/**
 * Constant-time, length-safe compare of a Bearer header. The listener no longer calls this (a
 * bearer token is refused: requests are signed, see auth.mjs); the export stays for its signature.
 */
export function tokenMatches(header, token) {
  const m = /^Bearer\s+(\S+)\s*$/.exec(String(header ?? ''));
  if (!m || !token) return false;
  const h = (s) => crypto.createHash('sha256').update(String(s)).digest();
  return crypto.timingSafeEqual(h(m[1]), h(token));
}

/** `sign` = { nonce, token } once the request is authenticated; before that a reply is unsigned. */
function send(res, status, body, sign, extra = {}) {
  const text = body === undefined ? '' : JSON.stringify(body);
  res.writeHead(status, {
    'content-type': 'application/json; charset=utf-8', 'cache-control': 'no-store',
    'content-length': Buffer.byteLength(text), 'x-content-type-options': 'nosniff',
    ...(sign ? signResponse({ nonce: sign.nonce, status, body: text, token: sign.token }) : {}),
    ...extra,
  });
  res.end(text);
}

function readBody(req) {
  return new Promise((resolve, reject) => {
    const declared = Number(req.headers['content-length']);
    if (Number.isFinite(declared) && declared > BODY_LIMIT) { reject(Object.assign(new Error('too large'), { status: 413 })); return; }
    const chunks = []; let size = 0; let done = false;
    req.on('data', (c) => {
      if (done) return;
      size += c.length;
      if (size > BODY_LIMIT) { done = true; reject(Object.assign(new Error('too large'), { status: 413 })); return; }
      chunks.push(c);
    });
    req.on('end', () => { if (!done) { done = true; resolve(Buffer.concat(chunks)); } });
    req.on('error', (e) => { if (!done) { done = true; reject(e); } });
  });
}

/** The 4xx a Refusal names in its detail, else 400. */
const refusalStatus = (e) => (Number.isInteger(e?.detail?.status) && e.detail.status >= 400 && e.detail.status <= 499 ? e.detail.status : 400);

/** (opts) => { port, address, close() }  // handlers: { snapshot(), dispatch(body), answer(body) } */
export async function startServer({ config, token, handlers, host, onRequest, now = () => Date.now() } = {}) {
  const bindHost = host ?? (config?.bindHost || undefined) ?? pickLanAddress((await import('node:os')).networkInterfaces());
  if (!bindHost) throw new Refusal('no private LAN address on this machine to bind');
  if (!isLanAddress(bindHost)) throw new Refusal(`refusing to bind ${bindHost}: not a private LAN address`, { host: bindHost });
  if (typeof token !== 'string' || token.trim().length < MIN_TOKEN_CHARS) {
    throw new Refusal(`a shared secret of at least ${MIN_TOKEN_CHARS} characters is required`);
  }
  const secret = token.trim();
  const port = config?.port ?? DEFAULTS.port;
  let allowedHosts = new Set();
  const nonces = createNonceCache();
  // The nonce cache lives in memory. A request signed before this process started is refused, so
  // a restart cannot be used to replay one recorded in the minute before it.
  const bootAt = now();
  const unauthorized = (res, reason) => send(res, 401, { error: 'unauthorized' }, undefined,
    reason === 'ts-window' ? { [SIG_HEADERS.time]: String(now()) } : {});

  const server = http.createServer(async (req, res) => {
    const started = Date.now();
    const urlPath = String(req.url ?? '/').split('?')[0];
    res.on('finish', () => {
      try { onRequest?.({ method: req.method, path: urlPath, status: res.statusCode, ms: Date.now() - started }); } catch { /* logging never breaks a reply */ }
    });
    let sign;
    try {
      if (!isLanAddress(req.socket.remoteAddress)) return send(res, 403, { error: 'forbidden' });
      if (!allowedHosts.has(String(req.headers.host ?? '').toLowerCase())) return send(res, 403, { error: 'forbidden' });
      const pre = precheckRequest(req.headers, { now: now(), notBefore: bootAt });
      if (!pre.ok) return unauthorized(res, pre.reason);
      let raw;
      try { raw = await readBody(req); } catch (e) {
        res.setHeader('connection', 'close');
        return send(res, e.status ?? 400, { error: e.status === 413 ? 'body too large' : 'bad body' });
      }
      // The signature covers the path exactly as sent, query included.
      const v = verifyRequest({ method: req.method, path: String(req.url ?? '/'), body: raw, headers: req.headers, token: secret, now: now(), nonces, notBefore: bootAt });
      if (!v.ok) return unauthorized(res, v.reason);
      sign = { nonce: v.nonce, token: secret };

      const route = ROUTE_TABLE.get(urlPath);
      if (!route) return send(res, 404, { error: 'not found' }, sign);
      if (req.method !== route.method) return send(res, 405, { error: 'method not allowed' }, sign, { allow: route.method });
      let body;
      if (route.method === 'POST') {
        try { body = JSON.parse(raw.toString('utf8')); } catch { return send(res, 400, { error: 'body is not JSON' }, sign); }
      }
      const handler = handlers?.[route.name];
      if (typeof handler !== 'function') return send(res, 404, { error: 'not found' }, sign);
      const result = route.method === 'POST' ? await handler(body) : await handler();
      return send(res, 200, result ?? {}, sign);
    } catch (e) {
      if (res.headersSent) { res.destroy(); return undefined; }
      return send(res, e instanceof Refusal ? refusalStatus(e) : 500, { error: String(e?.message ?? e) }, sign);
    }
  });
  server.headersTimeout = 10_000;
  server.requestTimeout = 60_000;

  await new Promise((resolve, reject) => {
    server.once('error', reject);
    server.listen(port, bindHost, () => { server.off('error', reject); resolve(); });
  });
  const addr = server.address();
  const hostPart = addr.family === 'IPv6' || addr.family === 6 ? `[${addr.address}]` : addr.address;
  allowedHosts = new Set([`${hostPart}:${addr.port}`, `localhost:${addr.port}`, `127.0.0.1:${addr.port}`].map((s) => s.toLowerCase()));

  return {
    port: addr.port,
    address: addr.address,
    close: () => new Promise((resolve) => { server.close(() => resolve()); server.closeAllConnections?.(); }),
  };
}
