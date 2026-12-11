// Claude Code sessions on this machine, from the agent view.
// STUB (WP0): final signatures, owned by WP1. Replace the bodies, keep the exports.

/** (opts) => { sessions: SessionState[], errors: string[] }  // claude agents --json; blocked sessions get question from questionTail */
export function listSessions({ deviceId, exec } = {}) { throw new Error('not implemented: sessions.mjs'); }

/** (id, opts) => string  // last lines of claude logs <id>, trimmed; empty string when unavailable */
export function questionTail(id, { exec, maxChars = 600 } = {}) { throw new Error('not implemented: sessions.mjs'); }
