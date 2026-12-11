// The append-only journal under PARTNER_HOME: intent, next step, nudge claims, dispatch and answer log.
// STUB (WP0): final signatures, owned by WP1. Replace the bodies, keep the exports.

/** (key, fields) => line  // intent in INTENTS; parked requires parkedUntil (ISO date) */
export function setIntent(key, { intent, cadenceDays, parkedUntil, note } = {}) { throw new Error('not implemented: ledger.mjs'); }

/** (key, {text}) => line */
export function setNextStep(key, { text } = {}) { throw new Error('not implemented: ledger.mjs'); }

/** (key) => { intent?, cadenceDays?, parkedUntil?, note?, nextStep?, nextStepAt?, lastDispatchAt? }  // latest line per kind wins */
export function projectLedger(key) { throw new Error('not implemented: ledger.mjs'); }

/** () => Map<key, ledger entry> */
export function allLedger() { throw new Error('not implemented: ledger.mjs'); }

/** (claim) => { granted: boolean, reason: string }  // ATOMIC check-and-append: global + per-kind daily budget, quiet hours, same (kind,key) once per day. A refused claim is journaled as deferred */
export function claimNudge({ kind, key, now = new Date(), config } = {}) { throw new Error('not implemented: ledger.mjs'); }

/** (opts) => line[]  // refused claims since the given ISO time, for the next ritual */
export function deferredNudges({ since } = {}) { throw new Error('not implemented: ledger.mjs'); }

/** (kind, fields) => line  // kind in JOURNAL_KINDS; adds id + at */
export function logEvent(kind, fields = {}) { throw new Error('not implemented: ledger.mjs'); }

/** () => line[] */
export function readJournal() { throw new Error('not implemented: ledger.mjs'); }
