// The hub view: this PC merged with every reachable peer.
// STUB (WP0): final signatures, owned by WP2. Replace the bodies, keep the exports.

/** (peer, opts) => { ok: true, snapshot } | { ok: false, error }  // validates with validateSnapshot */
export async function fetchPeer(peer, { fetchImpl, timeoutMs = 4000 } = {}) { throw new Error('not implemented: hub.mjs'); }

/** (config, deps) => { devices: {deviceId, deviceName, reachable, takenAt?, error?}[], projects, sessions, inbox }  // an unreachable peer is a device row with reachable:false, never missing */
export async function mergedPortfolio(config, deps = {}) { throw new Error('not implemented: hub.mjs'); }

/** (portfolio, ledgerMap, opts) => { key, name, deviceId, idleDays, cadenceDays, nextStep? }[]  // active only; idle = no commit AND no session inside cadence; parked whose date passed are returned with reason */
export function neglectDue(portfolio, ledger, { now = new Date(), config } = {}) { throw new Error('not implemented: hub.mjs'); }
