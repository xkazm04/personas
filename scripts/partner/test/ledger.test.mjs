import test from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { spawn } from 'node:child_process';
import { fileURLToPath, pathToFileURL } from 'node:url';
import { DEFAULTS, Refusal, journalPath } from '../contract.mjs';
import {
  acquireLock, allLedger, claimNudge, deferredNudges, inQuietHours, logEvent, projectLedger, readJournal,
  setIntent, setNextStep,
} from '../ledger.mjs';

const tmp = fs.mkdtempSync(path.join(os.tmpdir(), 'partner-ledger-'));
test.after(() => fs.rmSync(tmp, { recursive: true, force: true }));
let n = 0;
/** A fresh PARTNER_HOME per test, so journals never mix. */
const fresh = () => { process.env.PARTNER_HOME = path.join(tmp, `h${n++}`); return process.env.PARTNER_HOME; };
const LEDGER_URL = pathToFileURL(path.join(path.dirname(fileURLToPath(import.meta.url)), '..', 'ledger.mjs')).href;
const noon = (day = 11) => new Date(2026, 11, day, 12, 0, 0);
const cfg = (over = {}) => ({ ...DEFAULTS, quietHours: { start: '22:00', end: '07:30' }, ...over });

test('setIntent validates and journals one whole line', () => {
  fresh();
  assert.throws(() => setIntent('pc:x', { intent: 'sleeping' }), Refusal);
  assert.throws(() => setIntent('pc:x', { intent: 'parked' }), Refusal);
  assert.throws(() => setIntent('pc:x', { intent: 'parked', parkedUntil: '2026-02-30' }), Refusal);
  assert.throws(() => setIntent('pc:x', { intent: 'active', cadenceDays: 0 }), Refusal);
  assert.throws(() => setIntent('pc:x', { intent: 'active', cadenceDays: 1.5 }), Refusal);
  assert.throws(() => setIntent('', { intent: 'active' }), Refusal);
  assert.equal(readJournal().length, 0, 'a refusal writes nothing');
  const line = setIntent('pc:x', { intent: 'parked', parkedUntil: '2027-01-15', note: 'after holidays' });
  assert.deepEqual(Object.keys(line), ['id', 'at', 'kind', 'key', 'intent', 'parkedUntil', 'note']);
  assert.equal(line.kind, 'intent');
  assert.ok(!('cadenceDays' in line), 'absent keys are omitted');
});

test('projectLedger: latest intent replaces whole, then next step, then last dispatch', () => {
  fresh();
  setIntent('pc:a', { intent: 'parked', parkedUntil: '2027-01-15', cadenceDays: 5 });
  setIntent('pc:a', { intent: 'active' });
  setNextStep('pc:a', { text: 'first' });
  setNextStep('pc:a', { text: '  wire the hub  ' });
  logEvent('dispatch', { key: 'pc:a', at: '2026-12-10T08:00:00.000Z', runId: 'r1' });
  logEvent('dispatch', { key: 'pc:a', at: '2026-12-11T08:00:00.000Z', runId: 'r2' });
  setIntent('pc:b', { intent: 'archived' });
  const a = projectLedger('pc:a');
  assert.equal(a.intent, 'active');
  assert.equal('parkedUntil' in a, false, 'the later active line cleared parkedUntil');
  assert.equal('cadenceDays' in a, false);
  assert.equal(a.nextStep, 'wire the hub');
  assert.ok(a.nextStepAt);
  assert.equal(a.lastDispatchAt, '2026-12-11T08:00:00.000Z');
  assert.deepEqual(projectLedger('pc:none'), {});
  const all = allLedger();
  assert.ok(all instanceof Map);
  assert.deepEqual([...all.keys()].sort(), ['pc:a', 'pc:b']);
  assert.equal(all.get('pc:b').intent, 'archived');
  assert.throws(() => setNextStep('pc:a', { text: '  ' }), Refusal);
  assert.throws(() => logEvent('gossip', {}), Refusal);
});

test('a kill mid-write loses only the torn line; the next append starts a fresh line', () => {
  fresh();
  setIntent('pc:a', { intent: 'active' });
  setNextStep('pc:a', { text: 'step' });
  fs.appendFileSync(journalPath(), '{"id":"torn","at":"2026-12-11T00:00:00.000Z","kind":"inte');   // the kill
  assert.equal(readJournal().length, 2, 'every whole line survives');
  setIntent('pc:b', { intent: 'archived' });
  const lines = readJournal();
  assert.equal(lines.length, 3, 'the record after the torn line is not glued onto it');
  assert.equal(lines[2].key, 'pc:b');
});

test('quiet hours: a window that wraps midnight, and a plain one', () => {
  const q = { start: '22:00', end: '07:30' };
  assert.equal(inQuietHours(new Date(2026, 0, 1, 23, 0), q), true);
  assert.equal(inQuietHours(new Date(2026, 0, 1, 3, 0), q), true);
  assert.equal(inQuietHours(new Date(2026, 0, 1, 7, 30), q), false);
  assert.equal(inQuietHours(new Date(2026, 0, 1, 12, 0), q), false);
  assert.equal(inQuietHours(new Date(2026, 0, 1, 13, 0), { start: '12:00', end: '14:00' }), true);
  assert.equal(inQuietHours(new Date(2026, 0, 1, 13, 0), { start: 'bad', end: '14:00' }), false);
});

test('claimNudge: quiet hours, once per (kind,key) per day, per-kind and global budgets; refusals journaled', () => {
  fresh();
  const c = cfg({ nudgeBudgetPerDay: 4, nudgeBudgetPerKind: 3 });
  const night = new Date(2026, 11, 11, 23, 0);
  assert.deepEqual(claimNudge({ kind: 'blocked_question', key: 'k1', now: night, config: c }), { granted: false, reason: 'quiet_hours' });
  assert.deepEqual(claimNudge({ kind: 'blocked_question', key: 'k1', now: noon(), config: c }), { granted: true, reason: 'granted' });
  assert.equal(claimNudge({ kind: 'blocked_question', key: 'k1', now: noon(), config: c }).reason, 'already_today');
  assert.equal(claimNudge({ kind: 'blocked_question', key: 'k2', now: noon(), config: c }).granted, true);
  assert.equal(claimNudge({ kind: 'blocked_question', key: 'k3', now: noon(), config: c }).granted, true);
  assert.equal(claimNudge({ kind: 'blocked_question', key: 'k4', now: noon(), config: c }).reason, 'budget_kind');
  assert.equal(claimNudge({ kind: 'neglected_project', key: 'k5', now: noon(), config: c }).granted, true);
  assert.equal(claimNudge({ kind: 'neglected_project', key: 'k6', now: noon(), config: c }).reason, 'budget_day');
  // A new local day resets the budget; yesterday's same (kind,key) may speak again.
  assert.equal(claimNudge({ kind: 'blocked_question', key: 'k1', now: noon(12), config: c }).granted, true);
  assert.throws(() => claimNudge({ kind: 'chatty', key: 'k', now: noon(), config: c }), Refusal);
  assert.ok(!fs.existsSync(`${journalPath()}.lock`), 'the lock is released');

  const deferred = deferredNudges({ since: new Date(2026, 11, 11, 0, 0).toISOString() });
  assert.deepEqual(deferred.map((l) => l.reason), ['quiet_hours', 'already_today', 'budget_kind', 'budget_day']);
  assert.ok(deferred.every((l) => l.kind === 'nudge' && l.granted === false && l.nudgeKind));
  assert.equal(deferredNudges({ since: new Date(2026, 11, 12, 0, 0).toISOString() }).length, 0);
});

test('a stale lock (> 10 s) is broken; a live one makes the claim wait then refuse', () => {
  const home = fresh();
  fs.mkdirSync(home, { recursive: true });
  const lock = `${journalPath()}.lock`;
  fs.writeFileSync(lock, 'dead');
  const old = new Date(Date.now() - 60_000);
  fs.utimesSync(lock, old, old);
  assert.equal(claimNudge({ kind: 'blocked_question', key: 'k', now: noon(), config: cfg() }).granted, true);
  assert.ok(!fs.existsSync(lock));
  const release = acquireLock();
  try {
    const t = Date.now();
    assert.throws(() => acquireLock({ waitMs: 200 }), /journal lock busy/);
    assert.ok(Date.now() - t >= 150);
  } finally { release(); }
});

test('breaking a stale lock leaves no renamed lock behind, and release never unlinks a lock that is not ours', () => {
  const home = fresh();
  fs.mkdirSync(home, { recursive: true });
  const lock = `${journalPath()}.lock`;
  fs.writeFileSync(lock, 'dead');
  const old = new Date(Date.now() - 60_000);
  fs.utimesSync(lock, old, old);
  const release = acquireLock();
  assert.deepEqual(fs.readdirSync(home).filter((f) => f.includes('.stale.')), [], 'the renamed stale lock was unlinked');
  assert.match(fs.readFileSync(lock, 'utf8'), new RegExp(`^${process.pid} [0-9a-f]{12} `));
  // Someone broke OUR lock as stale and took it: our release must leave theirs alone.
  fs.writeFileSync(lock, '4242 abcdefabcdef 2026-12-11T00:00:00.000Z\n');
  release();
  assert.equal(fs.readFileSync(lock, 'utf8'), '4242 abcdefabcdef 2026-12-11T00:00:00.000Z\n');
  fs.rmSync(lock);
  const again = acquireLock(); again();
  assert.ok(!fs.existsSync(lock), 'our own lock is still released');
});

/** Run one claim in a child process; resolves with its parsed stdout. Every child spins until the
 * same wall-clock instant, so the claims really overlap instead of trailing process start-up. */
function childClaim(home, key, budget, startAt) {
  const code = `import { claimNudge } from ${JSON.stringify(LEDGER_URL)};
    while (Date.now() < ${startAt}) { /* barrier */ }
    const r = claimNudge({ kind: 'blocked_question', key: ${JSON.stringify(key)}, now: new Date(2026, 11, 11, 12, 0),
      config: { quietHours: { start: '22:00', end: '07:30' }, nudgeBudgetPerDay: ${budget}, nudgeBudgetPerKind: ${budget} } });
    process.stdout.write(JSON.stringify(r));`;
  return new Promise((resolve, reject) => {
    const child = spawn(process.execPath, ['--input-type=module', '-e', code], {
      env: { ...process.env, PARTNER_HOME: home }, stdio: ['ignore', 'pipe', 'pipe'], windowsHide: true,
    });
    let out = ''; let err = '';
    child.stdout.on('data', (d) => { out += d; });
    child.stderr.on('data', (d) => { err += d; });
    child.on('error', reject);
    child.on('exit', (codeNum) => (codeNum === 0 ? resolve(JSON.parse(out)) : reject(new Error(`child ${codeNum}: ${err}`))));
  });
}

test('the race: 10 concurrent claims from child processes against budget 4 grant exactly 4', async () => {
  const home = fresh();
  fs.mkdirSync(home, { recursive: true });
  const startAt = Date.now() + 2500;
  const results = await Promise.all(Array.from({ length: 10 }, (_, i) => childClaim(home, `k${i}`, 4, startAt)));
  assert.equal(results.filter((r) => r.granted).length, 4, JSON.stringify(results));
  const lines = readJournal().filter((l) => l.kind === 'nudge');
  assert.equal(lines.length, 10, 'every claim journaled, none lost to an interleaved write');
  assert.equal(lines.filter((l) => l.granted).length, 4);
});
