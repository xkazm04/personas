// The Stop hook that speaks the partner session reply through the local Kokoro engine.
// STUB (WP0): final signatures, owned by WP3. Replace the bodies, keep the exports.

/** (markdown text) => string[]  // sentences, with code blocks, tables, urls and markup removed */
export function speakable(text, { maxChars = 1200 } = {}) { throw new Error('not implemented: speak.mjs'); }

/** (text, opts) => { spoke: number }  // synth + play sentence by sentence; cuts a playback still running */
export async function speak(text, { config, exec } = {}) { throw new Error('not implemented: speak.mjs'); }
