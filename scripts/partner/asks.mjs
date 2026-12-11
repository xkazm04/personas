// The one inbox: every question waiting on the operator, from every queue, as InboxItem.
// STUB (WP0): final signatures, owned by WP1. Replace the bodies, keep the exports.

/** (opts) => { items: InboxItem[], errors: string[] }  // appmaster asks.jsonl (open) + persona_manual_reviews (pending, readOnly) + standup parked + blocked sessions */
export function collectInbox({ deviceId, stateRoot, dbPath, sessions = [] } = {}) { throw new Error('not implemented: asks.mjs'); }
