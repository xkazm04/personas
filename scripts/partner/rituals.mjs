// When she may speak unprompted: ritual times, the blocked rule, quiet hours.
// STUB (WP0): final signatures, owned by WP3. Replace the bodies, keep the exports.

/** (Date, config) => boolean  // window may wrap midnight */
export function inQuietHours(now, config) { throw new Error('not implemented: rituals.mjs'); }

/** (Date, config, journal lines) => ("morning"|"evening")[]  // due = time passed today and no ritual line for it today */
export function dueRituals(now, config, journal) { throw new Error('not implemented: rituals.mjs'); }

/** (InboxItem[], Date, config) => InboxItem[]  // waitingSince older than blockedMinutes */
export function blockedDue(inbox, now, config) { throw new Error('not implemented: rituals.mjs'); }
