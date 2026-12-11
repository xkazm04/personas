// File the operator answer to one inbox item through the door its source owns.
// STUB (WP0): final signatures, owned by WP2. Replace the bodies, keep the exports.

/** (item, answer, deps) => { ok, via, detail }  // appmaster -> AM answer; review -> outbox; session -> local send or peer /answer */
export async function answerItem(item, { choice, notes = "" }, deps = {}) { throw new Error('not implemented: answer.mjs'); }

/** (item, answer, deps) => { ok, via, detail }  // the half that runs on the PC owning the item */
export async function answerLocal(item, { choice, notes = "" }, deps = {}) { throw new Error('not implemented: answer.mjs'); }
