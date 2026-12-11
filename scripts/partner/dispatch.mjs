// Start work on a project on the PC where it lives.
// STUB (WP0): final signatures, owned by WP2. Replace the bodies, keep the exports.

/** (req, deps) => { runId, via: "appmaster"|"session", deviceId, detail }  // journal line BEFORE the effect; unreachable peer throws and leaves no started line */
export async function startDispatch({ key, prompt, name }, deps = {}) { throw new Error('not implemented: dispatch.mjs'); }

/** (req, deps) => { via, sessionId?, branch?, detail }  // brief exists -> appmaster queue; else claude --bg on a new worktree branch; never merges, never pushes */
export async function runLocalDispatch({ path, prompt, name }, deps = {}) { throw new Error('not implemented: dispatch.mjs'); }
