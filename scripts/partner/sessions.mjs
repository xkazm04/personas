// Claude Code sessions on this machine, from the agent view (`claude agents --json`).
// Read-only: `agents --json` and `logs <id>` only print; nothing here starts, stops or sends.

import { defaultExec, firstLine } from './scan.mjs';

/** States that mean "a question is waiting on the operator". `state` falls back to `status`. */
export const WAITING_STATES = new Set(['blocked', 'waiting']);

const ANSI = /\x1b\[[0-?]*[ -/]*[@-~]|\x1b\][^\x07\x1b]*(?:\x07|\x1b\\)|\x1b[@-Z\\-_]/g;

const isoOf = (v) => {
  if (v === undefined || v === null || v === '') return undefined;
  const d = typeof v === 'number' ? new Date(v) : new Date(String(v));
  return Number.isNaN(d.getTime()) ? undefined : d.toISOString();
};

/** Copy only the keys whose value is present (absent-value convention: omit, never null). */
function present(obj) {
  const out = {};
  for (const [k, v] of Object.entries(obj)) if (v !== undefined && v !== null && v !== '') out[k] = v;
  return out;
}

/** (raw agent row, deviceId) => SessionState | null */
export function toSessionState(s, deviceId) {
  if (!s || typeof s !== 'object') return null;
  const id = s.sessionId || s.id;
  if (!id) return null;
  return present({
    id: String(id), deviceId, cwd: s.cwd ? String(s.cwd) : 'unknown',
    name: s.name ? String(s.name) : undefined,
    kind: s.kind ? String(s.kind) : undefined,
    state: String(s.state ?? s.status ?? 'unknown'),
    waitingFor: s.waitingFor ? String(s.waitingFor) : undefined,
    startedAt: isoOf(s.startedAt),
  });
}

/** (opts) => { sessions: SessionState[], errors: string[] }  // claude agents --json; blocked sessions get question from questionTail */
export function listSessions({ deviceId, exec = defaultExec } = {}) {
  let raw;
  try { raw = exec('claude', ['agents', '--json']); } catch (e) {
    return { sessions: [], errors: [`sessions: claude agents --json failed: ${e.message}`] };
  }
  let rows;
  try { rows = JSON.parse(String(raw).replace(/^\uFEFF/, '')); } catch (e) {
    return { sessions: [], errors: [`sessions: claude agents --json is not JSON: ${firstLine(e.message)}`] };
  }
  if (!Array.isArray(rows)) return { sessions: [], errors: ['sessions: claude agents --json is not an array'] };
  const sessions = []; const errors = []; const tailFailures = [];
  for (const r of rows) {
    const s = toSessionState(r, deviceId);
    if (!s) { errors.push('sessions: a row without sessionId was skipped'); continue; }
    // Only background sessions carry the 8-hex agent id `claude logs` takes.
    if (WAITING_STATES.has(s.state) && r.id) {
      const t = readTail(String(r.id), { exec });
      if (t.text) s.question = t.text;
      else if (t.error) tailFailures.push(`${r.id}: ${t.error}`);
    }
    sessions.push(s);
  }
  // A blocked session without its question is still listed; the missing read is named, once.
  if (tailFailures.length) errors.push(`sessions: claude logs unreadable for ${tailFailures.length} blocked session(s): ${tailFailures[0]}`);
  return { sessions, errors };
}

/** (id, opts) => string  // last lines of claude logs <id>, trimmed; empty string when unavailable */
export function questionTail(id, { exec = defaultExec, maxChars = 600 } = {}) {
  return readTail(id, { exec, maxChars }).text;
}

/** (id, opts) => { text, error? }  // questionTail with the reason it came back empty */
export function readTail(id, { exec = defaultExec, maxChars = 600 } = {}) {
  if (!id) return { text: '', error: 'no agent id' };
  let out;
  try { out = String(exec('claude', ['logs', String(id)])); } catch (e) { return { text: '', error: firstLine(e.message) || 'failed' }; }
  const lines = out.replace(ANSI, '').replace(/\r/g, '').split('\n')
    .map((l) => l.replace(/[\u2500-\u257f\u2580-\u259f]+/g, ' ').replace(/\s+/g, ' ').trim())
    // Meaningful = carries a word; drops box borders, spinners and blank rows.
    .filter((l) => /[\p{L}\p{N}]{2,}/u.test(l));
  if (/^Couldn't read logs for /i.test(lines[0] ?? '') && lines.length === 1) return { text: '', error: lines[0] };
  const text = lines.join('\n').trim();
  return { text: text.length > maxChars ? text.slice(text.length - maxChars).replace(/^\S*\s/, '').trim() : text };
}
