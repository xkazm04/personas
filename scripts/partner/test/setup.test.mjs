import test from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';

const root = fs.mkdtempSync(path.join(os.tmpdir(), 'partner-setup-test-'));
process.env.PARTNER_HOME = path.join(root, 'partner');
const { runSetup, mergeHook, hookPresent, registrations, mask, riskyAllows, peerTokenFilePath } = await import('../setup.mjs');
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
  assert.equal(r.next[0], `node scripts/partner/setup.mjs hub --peer http://192.168.1.20:17480 --peer-token ${'ab'.repeat(32)} --peer-name LAPTOP --peer-id laptop`);
  assert.ok(print.text().includes('collector.mjs\" serve'));
  assert.ok(print.text().includes('schtasks /Create'));
  // The same secret in a file, its path printed beside the line that carries it.
  assert.equal(fs.readFileSync(peerTokenFilePath(), 'utf8').trim(), 'ab'.repeat(32));
  assert.ok(r.wrote.includes(peerTokenFilePath()));
  assert.ok(print.text().includes(`the same secret is in ${peerTokenFilePath()}`));
  assert.ok(print.text().includes('--peer-token-file'));
  assert.ok(!print.text().includes('private addresses'), 'one address: nothing to choose');
});

test('collector with several private addresses lists them and says how to pin; --bind-host pins and must be private', async () => {
  reset();
  const home = fakeHome();
  const print = capture();
  const deps = { home, exec: spyExec(), print, randomBytes: fixedBytes, hostname: 'LAPTOP', repoRoot: 'C:\\repo', lanCandidates: ['192.168.1.20', '10.8.0.3', '169.254.7.7'] };
  const r = await runSetup(['collector'], deps);
  assert.ok(print.text().includes('This PC has 3 private addresses: 192.168.1.20, 10.8.0.3, 169.254.7.7'));
  assert.ok(print.text().includes('the collector will listen on 192.168.1.20. To pin another one: node scripts/partner/setup.mjs collector --bind-host <address>'));
  assert.ok(r.next[0].includes('--peer http://192.168.1.20:17480 '));
  assert.equal(JSON.parse(fs.readFileSync(configPath(), 'utf8')).bindHost, undefined);
  const print2 = capture();
  const r2 = await runSetup(['collector', '--bind-host', '10.8.0.3'], { ...deps, print: print2 });
  assert.equal(JSON.parse(fs.readFileSync(configPath(), 'utf8')).bindHost, '10.8.0.3');
  assert.ok(r2.next[0].includes('--peer http://10.8.0.3:17480 '));
  assert.ok(print2.text().includes('the collector is pinned to 10.8.0.3'));
  await assert.rejects(runSetup(['collector', '--bind-host', '8.8.8.8'], deps), /not a private LAN address/);
  await assert.rejects(runSetup(['collector', '--bind-host', '0.0.0.0'], deps), /not a private LAN address/);
});

test('hub --peer-token-file reads the secret from a file; a missing or empty file is an error', async () => {
  reset();
  const home = fakeHome();
  const f = path.join(home, 'carried-token.txt');
  fs.writeFileSync(f, '\uFEFFfilesecret0123456789\r\n');
  const print = capture();
  await runSetup(['hub', '--peer', 'http://192.168.1.20:17480', '--peer-token-file', f, '--peer-name', 'Laptop', '--peer-id', 'lap-1'],
    { home, exec: spyExec(), print, randomBytes: fixedBytes, hostname: 'DESK', repoRoot: 'C:\\repo' });
  assert.deepEqual(JSON.parse(fs.readFileSync(configPath(), 'utf8')).peers, [{ deviceId: 'lap-1', name: 'Laptop', url: 'http://192.168.1.20:17480', token: 'filesecret0123456789' }]);
  assert.ok(!print.text().includes('filesecret0123456789'));
  const d = { home, exec: spyExec(), print: capture(), randomBytes: fixedBytes, hostname: 'DESK', repoRoot: 'C:\\repo' };
  await assert.rejects(runSetup(['hub', '--peer', 'http://10.0.0.2:1', '--peer-token-file', path.join(home, 'nope.txt')], d), /could not be read/);
  fs.writeFileSync(f, '  \n');
  await assert.rejects(runSetup(['hub', '--peer', 'http://10.0.0.2:1', '--peer-token-file', f], d), /is empty/);
  await assert.rejects(runSetup(['hub', '--peer', 'http://10.0.0.2:1'], d), /needs --peer-token-file/);
});

test('hub --apply refuses a hooks.Stop that is not a list, and aborts when settings.json changes under it', async () => {
  reset();
  const home = fakeHome();
  const settingsPath = path.join(home, '.claude', 'settings.json');
  fs.mkdirSync(path.dirname(settingsPath));
  const d = { home, exec: spyExec(), randomBytes: fixedBytes, hostname: 'DESK', repoRoot: 'C:\\repo' };
  for (const odd of [{ hooks: { Stop: { hooks: [{ type: 'command', command: 'node keep.mjs' }] } } }, { hooks: { Stop: 'node keep.mjs' } }, { hooks: 'x' }, ['not', 'an', 'object']]) {
    const raw = JSON.stringify(odd, null, 2);
    fs.writeFileSync(settingsPath, raw);
    const print = capture();
    const r = await runSetup(['hub', '--apply'], { ...d, print });
    assert.equal(fs.readFileSync(settingsPath, 'utf8'), raw, 'untouched');
    assert.ok(!fs.existsSync(`${settingsPath}.bak`));
    assert.ok(r.next.some((n) => n.includes('speak.mjs')), 'the hook to add by hand is handed back');
    assert.ok(print.text().includes('not touched. Add the hook by hand:') && print.text().includes('"async": true'));
  }
  // Another program rewrites settings.json between the read and the rename: its write wins.
  fs.writeFileSync(settingsPath, JSON.stringify({ model: 'opus' }));
  const theirs = JSON.stringify({ model: 'sonnet', permissions: { allow: ['Bash(ls)'] } });
  const print = capture();
  const r = await runSetup(['hub', '--apply'], { ...d, print, beforeRename: () => fs.writeFileSync(settingsPath, theirs) });
  assert.equal(fs.readFileSync(settingsPath, 'utf8'), theirs);
  assert.ok(!r.wrote.includes(settingsPath));
  assert.ok(print.text().includes('changed while setup was running'));
  assert.deepEqual(fs.readdirSync(path.dirname(settingsPath)), ['settings.json'], 'no temp file and no backup left behind');
});

test('status WARNs when the acting tools are pre-allowed, exactly or by wildcard; it reads only', async () => {
  assert.deepEqual(riskyAllows({ permissions: { allow: ['Bash(ls)', 'mcp__partner__portfolio_list', 'mcp__partner__inbox_list', 'mcp__other__*', 'Read'] } }), []);
  for (const entry of ['mcp__partner__dispatch_start', 'mcp__partner__inbox_answer', 'mcp__partner', 'mcp__partner__*', 'mcp__*', '*', 'mcp__partner__inbox_*', ' mcp__partner__dispatch_start ']) {
    assert.deepEqual(riskyAllows({ permissions: { allow: ['Read', entry] } }), [entry], entry);
  }
  assert.deepEqual(riskyAllows({}), []); assert.deepEqual(riskyAllows(null), []); assert.deepEqual(riskyAllows({ permissions: { allow: 'x' } }), []);

  reset();
  const home = fakeHome();
  const repoRoot = path.join(home, 'repo');
  fs.mkdirSync(path.join(repoRoot, '.claude'), { recursive: true });
  fs.mkdirSync(path.join(home, '.claude'));
  const user = JSON.stringify({ permissions: { allow: ['mcp__partner__*'] } });
  const project = JSON.stringify({ permissions: { allow: ['mcp__partner__portfolio_list', 'mcp__partner__inbox_answer'], defaultMode: 'bypassPermissions' } });
  fs.writeFileSync(path.join(home, '.claude', 'settings.json'), user);
  fs.writeFileSync(path.join(repoRoot, '.claude', 'settings.local.json'), project);
  const print = capture();
  const r = await runSetup(['status'], { home, exec: spyExec(), print, repoRoot });
  const warns = print.text().split('\n').filter((l) => l.startsWith('WARN '));
  assert.equal(warns.length, 3, print.text());
  assert.ok(warns[0].includes(path.join(home, '.claude', 'settings.json')) && warns[0].includes('"mcp__partner__*"'));
  assert.ok(warns[1].includes('settings.local.json') && warns[1].includes('"mcp__partner__inbox_answer"'));
  assert.ok(warns[2].includes('bypassPermissions'));
  assert.deepEqual(r.wrote, []);
  assert.equal(fs.readFileSync(path.join(home, '.claude', 'settings.json'), 'utf8'), user);
  assert.equal(fs.readFileSync(path.join(repoRoot, '.claude', 'settings.local.json'), 'utf8'), project);
  // Clean settings: no WARN, and it says so.
  fs.writeFileSync(path.join(home, '.claude', 'settings.json'), '{}');
  fs.rmSync(path.join(repoRoot, '.claude', 'settings.local.json'));
  const clean = capture();
  await runSetup(['status'], { home, exec: spyExec(), print: clean, repoRoot });
  assert.ok(!clean.text().includes('WARN') && clean.text().includes('are not pre-allowed'));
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
