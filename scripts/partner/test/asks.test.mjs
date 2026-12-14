import test from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { DatabaseSync } from 'node:sqlite';
import { collectInbox, reviewOptions, sessionAsks, userDbPathFor } from '../asks.mjs';
import { INBOX_SOURCES } from '../contract.mjs';

const tmp = fs.mkdtempSync(path.join(os.tmpdir(), 'partner-asks-'));
process.env.PARTNER_HOME = path.join(tmp, 'home');
test.after(() => fs.rmSync(tmp, { recursive: true, force: true }));

const jsonl = (rows) => rows.map((r) => JSON.stringify(r)).join('\n') + '\n';

// ---------------------------------------------------------------- fixtures (temp files only)

const stateRoot = path.join(tmp, 'master');
function writeAsks(slug, rows) {
  const dir = path.join(stateRoot, slug, 'headless');
  fs.mkdirSync(dir, { recursive: true });
  fs.writeFileSync(path.join(dir, 'asks.jsonl'), jsonl(rows));
}
writeAsks('kp', [
  { askId: 'a1', slug: 'kp', state: 'open', raisedAt: '2026-12-01T10:00:00.000Z', question: 'Who commits scene/?',
    options: [{ label: 'I will', action: 'wait' }, { label: 'Builder', action: 'dispatch' }] },
  { askId: 'a2', slug: 'kp', state: 'open', raisedAt: '2026-12-01T11:00:00.000Z', question: 'Release all 13?', options: [] },
  { askId: 'a2', state: 'answered', answer: { choice: 'x' } },            // later line wins: a2 is closed
]);
writeAsks('pof', [{ askId: 'b1', slug: 'pof', state: 'open', raisedAt: '2026-12-02T08:00:00.000Z', question: 'Merge?' }]);
fs.mkdirSync(path.join(stateRoot, '_standup'), { recursive: true });       // a folder with no asks file is ignored
fs.appendFileSync(path.join(stateRoot, 'kp', 'headless', 'asks.jsonl'), '{"askId":"a3","state":"op'); // torn last line

const dataDir = path.join(tmp, 'appdata');
fs.mkdirSync(dataDir, { recursive: true });
const dbPath = path.join(dataDir, 'personas.db');
{
  const d = new DatabaseSync(dbPath);
  d.exec(`create table persona_manual_reviews (id text primary key, persona_id text, title text, description text,
    severity text, suggested_actions text, status text, created_at text)`);
  const ins = d.prepare('insert into persona_manual_reviews values (?,?,?,?,?,?,?,?)');
  ins.run('r1', 'p1', 'Gate is red', 'x'.repeat(500), 'high', JSON.stringify(['A - fix', 'B - skip']), 'pending', '2026-12-03 09:00:00');
  ins.run('r2', 'p1', 'Renew?', null, 'low', JSON.stringify({ actions: ['activate', 'retire'] }), 'pending', '2026-12-03 10:00:00');
  ins.run('r3', 'p2', 'No actions', 'd', 'low', null, 'pending', '2026-12-03 11:00:00');
  ins.run('r4', 'p2', 'Done one', 'd', 'low', null, 'resolved', '2026-12-03 12:00:00');
  d.close();
}
{
  const u = new DatabaseSync(userDbPathFor(dbPath));
  u.exec(`create table companion_standup (id text primary key, revision integer, status text, armed_at integer, opened_at integer);
    create table companion_standup_event (id text primary key, standup_id text, at integer, kind text, project_id text, summary text, detail_json text);
    create table companion_approval (id text primary key, status text)`);
  u.prepare('insert into companion_standup values (?,?,?,?,?)').run('s-old', 1, 'superseded', 100, 50);
  u.prepare('insert into companion_standup values (?,?,?,?,?)').run('s-armed', 2, 'armed', 200, 150);
  const ev = u.prepare('insert into companion_standup_event values (?,?,?,?,?,?,?)');
  const opts = ['Approve', 'Reject'];
  ev.run('e1', 's-armed', 1796000000000, 'ask_parked', 'proj-1', 'Parked for you: drop_table (schema)', JSON.stringify({ options: opts, resolve: { kind: 'standup' } }));
  ev.run('e2', 's-armed', 1796000001000, 'ask_parked', null, 'Parked: push', JSON.stringify({ options: opts, resolve: { kind: 'approval', id: 'ap-pending' } }));
  ev.run('e3', 's-armed', 1796000002000, 'ask_parked', null, 'Parked: done', JSON.stringify({ options: opts, resolve: { kind: 'approval', id: 'ap-done' } }));
  ev.run('e4', 's-armed', 1796000003000, 'ask_parked', null, 'Parked: gone row', JSON.stringify({ options: opts, resolve: { kind: 'approval', id: 'ap-missing' } }));
  ev.run('e5', 's-armed', 1796000004000, 'ask_parked', null, 'Parked: worker q', JSON.stringify({ options: [], resolve: { kind: 'worker', id: 'w1' } }));
  ev.run('e6', 's-armed', 1796000005000, 'ask_delegated', null, 'Delegated', '{}');
  ev.run('e7', 's-old', 1796000006000, 'ask_parked', null, 'Old revision', '{}');
  u.prepare('insert into companion_approval values (?,?)').run('ap-pending', 'pending');
  u.prepare('insert into companion_approval values (?,?)').run('ap-done', 'approved');
  u.close();
}

const SESSIONS = [
  { id: 's1', deviceId: 'pc', cwd: 'C:\\kiro\\vibeman', name: 'Wave 4', kind: 'background', state: 'blocked', question: 'Ship it?' },
  { id: 's2', deviceId: 'pc', cwd: 'C:\\grinex', name: 'Grix', kind: 'interactive', state: 'waiting', waitingFor: 'permission prompt' },
  { id: 's3', deviceId: 'pc', cwd: 'C:\\dp', name: 'dp', kind: 'interactive', state: 'working' },
];

// ---------------------------------------------------------------- tests

const all = () => collectInbox({ deviceId: 'pc', stateRoot, dbPath, sessions: SESSIONS });

test('every item is a valid InboxItem with no null anywhere', () => {
  const { items, errors } = all();
  assert.deepEqual(errors, []);
  for (const i of items) {
    assert.ok(INBOX_SOURCES.includes(i.source));
    assert.equal(typeof i.question, 'string');
    assert.ok(Array.isArray(i.options));
    assert.equal(i.deviceId, 'pc');
    assert.ok(!JSON.stringify(i).includes('null'), JSON.stringify(i));
  }
});

test('appmaster: latest line per askId wins, only open asks, torn line ignored', () => {
  const items = all().items.filter((i) => i.source === 'appmaster');
  assert.deepEqual(items.map((i) => i.id).sort(), ['appmaster:a1', 'appmaster:b1']);
  const a1 = items.find((i) => i.id === 'appmaster:a1');
  assert.deepEqual(a1.options, ['I will', 'Builder']);
  assert.deepEqual(a1.ref, { slug: 'kp', askId: 'a1' });
  assert.equal(a1.project, 'kp');
  assert.equal(a1.waitingSince, '2026-12-01T10:00:00.000Z');
});

test('review: pending only, description capped, options parsed or defaulted', () => {
  const items = all().items.filter((i) => i.source === 'review');
  assert.deepEqual(items.map((i) => i.ref.reviewId), ['r1', 'r2', 'r3']);
  const [r1, r2, r3] = items;
  assert.ok(r1.question.startsWith('Gate is red\n'));
  assert.equal(r1.question.length, 'Gate is red\n'.length + 300);
  assert.deepEqual(r1.options, ['A - fix', 'B - skip']);
  assert.deepEqual(r2.options, ['activate', 'retire']);
  assert.deepEqual(r3.options, ['approve', 'reject']);
  assert.equal(r1.waitingSince, '2026-12-03T09:00:00.000Z');
});

test('reviewOptions handles every shape seen in the wild', () => {
  assert.deepEqual(reviewOptions(null), ['approve', 'reject']);
  assert.deepEqual(reviewOptions('not json'), ['approve', 'reject']);
  assert.deepEqual(reviewOptions('[]'), ['approve', 'reject']);
  assert.deepEqual(reviewOptions('[{"label":"Go"},{"title":"Stop"}]'), ['Go', 'Stop']);
});

test('standup: parked asks of the ARMED revision, resolved by the app rule', () => {
  const items = all().items.filter((i) => i.source === 'standup');
  assert.deepEqual(items.map((i) => i.ref.eventId), ['e1', 'e2', 'e5']);
  const [e1, e2, e5] = items;
  assert.deepEqual(e1.ref, { standupId: 's-armed', eventId: 'e1', projectId: 'proj-1', resolveKind: 'standup' });
  assert.deepEqual(e1.options, ['Approve', 'Reject']);
  assert.equal(e1.waitingSince, new Date(1796000000000).toISOString());
  assert.equal(e2.ref.resolveId, 'ap-pending');
  assert.equal(e5.ref.unverified, true, 'a worker ask cannot be checked from disk and says so');
});

test('session: blocked and waiting sessions only; permission prompts are flagged', () => {
  const items = sessionAsks(SESSIONS, 'pc');
  assert.equal(items.length, 2);
  assert.equal(items[0].question, 'Ship it?');
  assert.deepEqual(items[0].ref, { sessionId: 's1', name: 'Wave 4' });
  assert.equal(items[1].question, 'Grix is waiting (permission prompt)');
  assert.deepEqual(items[1].ref, { sessionId: 's2', name: 'Grix', waitingFor: 'permission prompt', permission: true });
  assert.deepEqual(items[1].options, []);
});

test('a missing DB and a missing state root are errors, never an empty success', () => {
  const r = collectInbox({ deviceId: 'pc', stateRoot: path.join(tmp, 'no-master'), dbPath: path.join(tmp, 'no', 'personas.db'), sessions: [] });
  assert.deepEqual(r.items, []);
  assert.equal(r.errors.length, 3);
  assert.ok(r.errors.some((e) => e.startsWith('appmaster: ')));
  assert.ok(r.errors.some((e) => e.startsWith('review: ')));
  assert.ok(r.errors.some((e) => e.startsWith('standup: ')));
});

test('a DB without the table is an error naming the source', () => {
  const bare = path.join(tmp, 'bare'); fs.mkdirSync(bare);
  const p = path.join(bare, 'personas.db');
  new DatabaseSync(p).close();
  new DatabaseSync(userDbPathFor(p)).close();
  const r = collectInbox({ deviceId: 'pc', stateRoot, dbPath: p, sessions: [] });
  assert.ok(r.errors.some((e) => /^review: .*no such table/.test(e)), r.errors.join('\n'));
  assert.ok(r.errors.some((e) => /^standup: .*no such table/.test(e)), r.errors.join('\n'));
});

test('the app DB is opened read-only: the file is unchanged after a read', () => {
  const before = fs.statSync(dbPath).mtimeMs;
  all();
  assert.equal(fs.statSync(dbPath).mtimeMs, before);
});
