// The collector LAN listener: private address only, bearer token, closed verb set.
// STUB (WP0): final signatures, owned by WP1. Replace the bodies, keep the exports.

/** (opts) => { port, address, close() }  // handlers: { snapshot(), dispatch(body), answer(body) } */
export async function startServer({ config, token, handlers, host } = {}) { throw new Error('not implemented: server.mjs'); }

/** (ip) => boolean  // loopback, RFC1918, link-local */
export function isLanAddress(ip) { throw new Error('not implemented: server.mjs'); }

/** (os.networkInterfaces()) => string | undefined  // first private IPv4 */
export function pickLanAddress(interfaces) { throw new Error('not implemented: server.mjs'); }
