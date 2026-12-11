import test from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';

const root = fs.mkdtempSync(path.join(os.tmpdir(), 'partner-setup-test-'));
process.env.PARTNER_HOME = path.join(root, 'partner');
const { runSetup, mergeHook, hookPresent, registrations, mask } = await import('../setup.mjs');
const { configPath, tokenPath, journalPath } = await import('../contract.mjs');

test.after(() => fs.rmSync(root, { recursive: true, force: true }));

const fakeHome = () => {
  const home = fs.mkdtempSync(path.join(root, 'home-'));
  fs.mkdirSync(path.join(home, 'kiro'));
  return home;
};
const capture = () => { const lines = []; const print = (s) => lines.push(s); print.text = () => lines.join('\n'); return print; };
const fixedBytes = (n) => Buffer.alloc(n, 0xab);
const spyExec = (result = { code: 0, stdout: '', stderr: '' }) => {
  const calls = [];
  const fn = async (cmd, args) => { calls.push([cmd, ...args]); return typeof result === 'function' ? result(cmd, args) : result; };
  fn.calls = calls;
  return fn;
};
const reset = () => fs.rmSync(process.env.PARTNER_HOME, { recursive: true, force: true });

test('hub writes config and a token into PARTNER_HOME, prints and does not apply the registrations', async () => {
  reset();
  const home = fakeHome();
  const exec = spyExec();
  const print = capture();
  const r = await runSetup(['hub', '--peer', 'http://192.168.1.20:17480', '--peer-token', 'peertoken123456', '--peer-name', 'Laptop'],
    { home, exec, print, randomBytes: fixedBytes, hostname: 'DESK', repoRoot: 'C:\\repo' });
  const cfg = JSON.parse(fs.readFileSync(configPath(), 'utf8'));
  assert.equal(cfg.role, 'hub');
  assert.deepEqual(cfg.roots, [path.join(home, 'kiro')]);
  assert.deepEqual(cfg.peers, [{ deviceId: 'laptop', name: 'Laptop', url: 'http://192.168.1.20:17480', token: 'peertoken123456' }]);
  assert.equal(cfg.deviceId, 'desk');
  assert.equal(fs.readFileSync(tokenPath(), 'utf8'), 'ab'.repeat(32));
  assert.deepEqual(r.wrote, [configPath(), tokenPath()]);
  assert.equal(exec.calls.length, 0, 'nothing applied');
  assert.ok(!fs.existsSync(path.join(home, '.claude', 'settings.json')));
  const out = print.text();
  assert.ok(out.includes('claude mcp add --scope user partner -- node "C:\\repo\\scripts\\partner\\mcp.mjs"'));
  assert.ok(out.includes('"async": true') && out.includes('speak.mjs'));
  assert.ok(!out.includes('ab'.repeat(32)), 'the hub never prints its own token');
});

test('hub keeps an existing token and an existing peer list, replacing a peer by url', async () => {
  const home = fakeHome();
  const print = capture();
  await runSetup(['hub', '--roots', `${path.join(home, 'a')},${path.join(home, 'b')}`, '--peer', 'http://192.168.1.20:17480/', '--peer-token', 'newtoken12345', '--peer-name', 'Laptop'],
    { home, exec: spyExec(), print, randomBytes: () => { throw new Error('token exists'); }, hostname: 'DESK', repoRoot: 'C:\\repo' });
  const cfg = JSON.parse(fs.readFileSync(configPath(), 'utf8'));
  assert.deepEqual(cfg.roots, [path.join(home, 'a'), path.join(home, 'b')]);
  assert.equal(cfg.peers.length, 1);
  assert.equal(cfg.peers[0].token, 'newtoken12345');
});

test('hub --apply merges the hook keeping every existing settings key, and writes a .bak', async () => {
  reset();
  const home = fakeHome();
  const settingsPath = path.join(home, '.claude', 'settings.json');
  fs.mkdirSync(path.dirname(settingsPath));
  const original = {
    model: 'opus', permissions: { allow: ['Bash(ls)'], deny: ['Bash(rm -rf)'] }, env: { A: '1' },
    hooks: { Stop: [{ hooks: [{ type: 'command', command: 'node other.mjs' }] }], PreToolUse: [{ matcher: 'Bash', hooks: [{ type: 'command', command: 'x' }] }] },
    statusLine: { type: 'command', command: 'y' },
  };
  fs.writeFileSync(settingsPath, JSON.stringify(original, null, 2));
  const exec = spyExec();
  const r = await runSetup(['hub', '--apply'], { home, exec, print: capture(), randomBytes: fixedBytes, hostname: 'DESK', repoRoot: 'C:\\repo' });
  assert.deepEqual(exec.calls, [['claude', 'mcp', 'add', '--scope', 'user', 'partner', '--', 'node', 'C:\\repo\\scripts\\partner\\mcp.mjs']]);
  assert.deepEqual(JSON.parse(fs.readFileSync(`${settingsPath}.bak`, 'utf8')), original);
  const merged = JSON.parse(fs.readFileSync(settingsPath, 'utf8'));
  for (const k of Object.keys(original)) if (k !== 'hooks') assert.deepEqual(merged[k], original[k], k);
  assert.deepEqual(merged.hooks.PreToolUse, original.hooks.PreToolUse);
  assert.equal(merged.hooks.Stop.length, 2);
  assert.deepEqual(merged.hooks.Stop[0], original.hooks.Stop[0]);
  assert.deepEqual(merged.hooks.Stop[1].hooks[0], { type: 'command', command: 'node "C:\\repo\\scripts\\partner\\speak.mjs"', async: true, timeout: 600 });
  assert.ok(r.wrote.includes(settingsPath) && r.wrote.includes(`${settingsPath}.bak`));

  // A second apply is idempotent: no duplicate hook, no new write.
  const again = await runSetup(['hub', '--apply'], { home, exec: spyExec({ code: 1, stdout: '', stderr: 'MCP server partner already exists in user config' }), print: capture(), randomBytes: fixedBytes, hostname: 'DESK', repoRoot: 'C:\\repo' });
  assert.equal(JSON.parse(fs.readFileSync(settingsPath, 'utf8')).hooks.Stop.length, 2);
  assert.ok(!again.wrote.includes(settingsPath));
  assert.deepEqual(again.next, []);
});

test('hub --apply leaves an unparseable settings file alone', async () => {
  const home = fakeHome();
  const settingsPath = path.join(home, '.claude', 'settings.json');
  fs.mkdirSync(path.dirname(settingsPath));
  fs.writeFileSync(settingsPath, '{ not json');
  const r = await runSetup(['hub', '--apply'], { home, exec: spyExec(), print: capture(), randomBytes: fixedBytes, hostname: 'DESK', repoRoot: 'C:\\repo' });
  assert.equal(fs.readFileSync(settingsPath, 'utf8'), '{ not json');
  assert.ok(r.next.some((n) => n.includes('speak.mjs')));
});

test('collector writes role, roots and token, and prints the peer line the hub needs', async () => {
  reset();
  const home = fakeHome();
  const print = capture();
  const r = await runSetup(['collector'], { home, exec: spyExec(), print, randomBytes: fixedBytes, hostname: 'LAPTOP', repoRoot: 'C:\\repo', lanIp: '192.168.1.20' });
  const cfg = JSON.parse(fs.readFileSync(configPath(), 'utf8'));
  assert.equal(cfg.role, 'collector');
  assert.deepEqual(cfg.roots, [path.join(home, 'kiro')]);
  assert.ok(fs.existsSync(tokenPath()));
  assert.equal(r.next[0], `node scripts/partner/setup.mjs hub --peer http://192.168.1.20:17480 --peer-token ${'ab'.repeat(32)} --peer-name LAPTOP`);
  assert.ok(print.text().includes('collector.mjs\" serve'));
  assert.ok(print.text().includes('schtasks /Create'));
});

test('status masks every token and reads registrations read-only', async () => {
  reset();
  const home = fakeHome();
  await runSetup(['hub', '--peer', 'http://10.0.0.2:17480', '--peer-token', 'supersecretpeertoken', '--peer-name', 'Lap'], { home, exec: spyExec(), print: capture(), randomBytes: fixedBytes, hostname: 'DESK', repoRoot: 'C:\\repo' });
  fs.writeFileSync(journalPath(), '{"kind":"intent"}\n{"kind":"ritual"}\n');
  const settingsPath = path.join(home, '.claude', 'settings.json');
  fs.mkdirSync(path.dirname(settingsPath));
  fs.writeFileSync(settingsPath, JSON.stringify(registrations('C:\\repo').hookJson));
  const exec = spyExec({ code: 0, stdout: 'partner: node C:\\repo\\scripts\\partner\\mcp.mjs - ✓ Connected\n', stderr: '' });
  const print = capture();
  await runSetup(['status'], { home, exec, print, repoRoot: 'C:\\repo' });
  const out = print.text();
  assert.ok(!out.includes('supersecretpeertoken'));
  assert.ok(!out.includes('ab'.repeat(32)));
  assert.ok(out.includes('supe...(20 chars)'));
  assert.ok(out.includes('journal: 2 lines'));
  assert.ok(out.includes('MCP server "partner": registered'));
  assert.ok(out.includes('present'));
  assert.deepEqual(exec.calls, [['claude', 'mcp', 'list']]);
  assert.ok(/engine MISSING .*sherpa-onnx-offline-tts\.exe/.test(out));
});

test('helpers: mask, hookPresent, mergeHook on an empty object', () => {
  assert.equal(mask('abcdefghijkl'), 'abcd...(12 chars)');
  assert.equal(mask('short'), '****');
  const reg = registrations('C:\\repo');
  const { settings, changed } = mergeHook({}, reg.hookEntry, reg.speakPath);
  assert.ok(changed && hookPresent(settings, reg.speakPath));
  assert.equal(hookPresent({ hooks: { Stop: [{ hooks: [{ command: 'node other.mjs' }] }] } }, reg.speakPath), false);
});
