import test from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { listSessions, questionTail, readTail, toSessionState } from '../sessions.mjs';

const tmp = fs.mkdtempSync(path.join(os.tmpdir(), 'partner-sessions-'));
process.env.PARTNER_HOME = tmp;
test.after(() => fs.rmSync(tmp, { recursive: true, force: true }));

// Shapes copied from a real `claude agents --json` (Claude Code 2.1.345), names changed.
const AGENTS = [
  { id: '072d3fab', cwd: 'C:\\kiro\\vibeman', kind: 'background', startedAt: 1796000000000, sessionId: 'sess-bg-1', name: 'Wave 4', state: 'blocked' },
  { id: '1111aaaa', cwd: 'C:\\kiro\\kp', kind: 'background', startedAt: 1796000000000, sessionId: 'sess-bg-2', name: 'kp work', state: 'working' },
  { pid: 42, cwd: 'C:\\grinex', kind: 'interactive', startedAt: 1796000001000, sessionId: 'sess-i-1', name: 'Grix', status: 'waiting', waitingFor: 'permission prompt' },
  { pid: 43, cwd: 'C:\\dp', kind: 'interactive', startedAt: 1796000002000, sessionId: 'sess-i-2', name: 'dp', status: 'idle' },
  { pid: 44, cwd: 'C:\\x', kind: 'interactive', sessionId: 'sess-i-3' },
];

const fakeExec = (logs = {}) => (cmd, args) => {
  assert.equal(cmd, 'claude');
  if (args[0] === 'agents') return JSON.stringify(AGENTS);
  if (args[0] === 'logs') {
    if (logs[args[1]] instanceof Error) throw logs[args[1]];
    return logs[args[1]] ?? '';
  }
  throw new Error('unexpected');
};

test('maps the real agent-view fields to SessionState', () => {
  const { sessions, errors } = listSessions({ deviceId: 'pc', exec: fakeExec({ '072d3fab': 'Should I ship wave 4?' }) });
  assert.deepEqual(errors, []);
  assert.equal(sessions.length, 5);
  const bg = sessions[0];
  assert.deepEqual(bg, { id: 'sess-bg-1', deviceId: 'pc', cwd: 'C:\\kiro\\vibeman', name: 'Wave 4', kind: 'background',
    state: 'blocked', startedAt: new Date(1796000000000).toISOString(), question: 'Should I ship wave 4?' });
  assert.equal(sessions[1].state, 'working');
  assert.equal(sessions[2].state, 'waiting', 'state falls back to status');
  assert.equal(sessions[2].waitingFor, 'permission prompt');
  assert.equal('question' in sessions[2], false, 'interactive sessions have no agent id to read logs from');
  assert.equal(sessions[4].state, 'unknown');
  for (const s of sessions) assert.ok(Object.values(s).every((v) => v !== null && v !== undefined));
});

test('claude missing -> no sessions and an error, never a throw', () => {
  const exec = () => { throw new Error("spawn claude ENOENT"); };
  const r = listSessions({ deviceId: 'pc', exec });
  assert.deepEqual(r.sessions, []);
  assert.equal(r.errors.length, 1);
  assert.match(r.errors[0], /^sessions: .*ENOENT/);
});

test('broken JSON -> no sessions and an error', () => {
  const r = listSessions({ deviceId: 'pc', exec: () => '[{"id":' });
  assert.deepEqual(r.sessions, []);
  assert.match(r.errors[0], /not JSON/);
  const r2 = listSessions({ deviceId: 'pc', exec: () => '{"a":1}' });
  assert.match(r2.errors[0], /not an array/);
});

test('an unreadable log is named once in errors; the blocked session is still listed', () => {
  const r = listSessions({ deviceId: 'pc', exec: fakeExec({ '072d3fab': new Error("Couldn't read logs for 072d3fab - connect ENOENT") }) });
  assert.equal(r.sessions.length, 5);
  assert.equal(r.errors.length, 1);
  assert.match(r.errors[0], /claude logs unreadable for 1 blocked session/);
});

test('questionTail strips ANSI and box drawing and keeps the last maxChars', () => {
  const body = `\x1b[2J\x1b[1m╭──────╮\x1b[0m\n│ step one │\n${'filler words here '.repeat(60)}\n\x1b[33mDo you want me to merge the branch?\x1b[0m\n╰──────╯\n`;
  const t = questionTail('abc', { exec: () => body, maxChars: 120 });
  assert.ok(t.length <= 120, `${t.length}`);
  assert.ok(t.endsWith('Do you want me to merge the branch?'), t);
  assert.ok(!/\x1b|[╭╮╰╯│─]/.test(t), t);
});

test('questionTail returns empty when logs fail or the daemon is unreachable', () => {
  assert.equal(questionTail('abc', { exec: () => { throw new Error('exit 1'); } }), '');
  assert.equal(questionTail('abc', { exec: () => "Couldn't read logs for abc — connect ENOENT\n" }), '');
  assert.match(readTail('abc', { exec: () => "Couldn't read logs for abc — x\n" }).error, /Couldn't read logs/);
  assert.equal(questionTail('', {}), '');
});

test('a row without any id is skipped and named', () => {
  assert.equal(toSessionState({ cwd: 'x' }, 'pc'), null);
  const r = listSessions({ deviceId: 'pc', exec: () => JSON.stringify([{ cwd: 'x' }]) });
  assert.equal(r.sessions.length, 0);
  assert.equal(r.errors.length, 1);
});
