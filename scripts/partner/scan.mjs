// Git repo scan: one ProjectState per repo found under the configured roots.
// STUB (WP0): final signatures, owned by WP1. Replace the bodies, keep the exports.

/** (roots, opts) => { projects: ProjectState[], errors: string[] }  // a child folder with .git is a repo; read-only git plumbing only */
export function scanRepos(roots, { deviceId, now = new Date(), exec } = {}) { throw new Error('not implemented: scan.mjs'); }
