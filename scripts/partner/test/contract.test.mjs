import test from 'node:test';
import assert from 'node:assert/strict';
import * as c from '../contract.mjs';

const MODULES = ['scan', 'sessions', 'asks', 'ledger', 'server', 'collector', 'hub', 'dispatch', 'answer', 'mcp', 'rituals', 'speak', 'setup'];

test('every module imports', async () => {
  for (const m of MODULES) assert.ok(await import(`../${m}.mjs`), m);
});

test('snapshot validation names every problem', () => {
  const ok = { schema: c.SNAPSHOT_SCHEMA, deviceId: 'a', deviceName: 'A', takenAt: c.nowIso(), projects: [], sessions: [], inbox: [], errors: [] };
  assert.deepEqual(c.validateSnapshot(ok), []);
  assert.ok(c.validateSnapshot({ ...ok, schema: 'x' }).length === 1);
  assert.ok(c.validateSnapshot({ ...ok, errors: undefined }).some((e) => e.includes('errors')));
  assert.ok(c.validateSnapshot({ ...ok, inbox: [{ source: 'mail' }] }).length === 1);
  assert.deepEqual(c.validateSnapshot(null), ['not an object']);
});

test('project key is stable across slash style and case', () => {
  assert.equal(c.projectKey('pc', 'C:/Users/X/kiro/kp/'), c.projectKey('pc', 'c:\\users\\x\\kiro\\kp'));
});

test('eleven MCP tools, three intents', () => {
  assert.equal(c.MCP_TOOLS.length, 11);
  assert.equal(new Set(c.MCP_TOOLS).size, 11);
  assert.deepEqual(c.INTENTS, ['active', 'parked', 'archived']);
});
