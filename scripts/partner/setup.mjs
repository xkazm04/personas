// Per-PC setup CLI: node setup.mjs hub|collector|status [--roots a,b] [--bind-host ip]
//   [--peer url (--peer-token-file path | --peer-token t) --peer-name n --peer-id id] [--apply]
// It writes only under PARTNER_HOME. The two user-level registrations (the MCP server and the Stop
// hook) are PRINTED for the operator to run; only `hub --apply` writes them, and then it merges
// into ~/.claude/settings.json without removing anything, after writing a .bak beside it.

import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import crypto from 'node:crypto';
import { spawnSync } from 'node:child_process';
import { fileURLToPath, pathToFileURL } from 'node:url';
import { DEFAULTS, PARTNER_HOME, configPath, journalPath, readJson, readJsonl, tokenPath, writeJson } from './contract.mjs';
import { isLanAddress, lanCandidates } from './server.mjs';

const HERE = path.dirname(fileURLToPath(import.meta.url));
const TASK_NAME = 'Personas Partner Collector';

/** Minimal flag parser: repeated flags collect, bare flags are true. */
export function parseArgs(argv) {
  const out = { _: [] };
  for (let i = 0; i < argv.length; i++) {
    const a = argv[i];
    if (!a.startsWith('--')) { out._.push(a); continue; }
    const key = a.slice(2);
    const val = argv[i + 1] !== undefined && !argv[i + 1].startsWith('--') ? argv[++i] : true;
    (out[key] ??= []).push(val);
  }
  return out;
}
const last = (a, k) => (a[k] ? a[k][a[k].length - 1] : undefined);

/** Default exec: runs a command line through the shell (claude is a .cmd/.exe shim on Windows). */
function defaultExec(cmd, args) {
  const quoted = [cmd, ...args.map((x) => (/[\s"]/.test(x) ? `"${x.replace(/"/g, '\\"')}"` : x))].join(' ');
  const r = spawnSync(quoted, { shell: true, encoding: 'utf8', windowsHide: true, timeout: 60_000 });
  return { code: r.status ?? -1, stdout: r.stdout ?? '', stderr: r.stderr ?? (r.error ? String(r.error.message) : '') };
}

/** Where the collector writes its secret for the operator to carry to the hub. */
export const peerTokenFilePath = () => path.join(PARTNER_HOME(), 'peer-token.txt');

/** The tools whose permission prompt IS the human confirmation: they must never be pre-allowed. */
export const ACTING_TOOLS = ['mcp__partner__dispatch_start', 'mcp__partner__inbox_answer'];

/** permissions.allow entries in a settings object that pre-allow an acting tool (exact, server-wide or wildcard). */
export function riskyAllows(settings) {
  const allow = settings?.permissions?.allow;
  if (!Array.isArray(allow)) return [];
  return allow.filter((entry) => {
    if (typeof entry !== 'string') return false;
    const e = entry.trim();
    if (e === 'mcp__partner') return true;   // a bare server name allows every tool of that server
    const re = new RegExp(`^${e.replace(/[.+?^${}()|[\]\\]/g, '\\$&').replace(/\*/g, '.*')}$`);
    return ACTING_TOOLS.some((t) => re.test(t));
  });
}

export const mask = (t) => (typeof t === 'string' && t.length > 8 ? `${t.slice(0, 4)}...(${t.length} chars)` : t ? '****' : t);

/** Creates the token file when missing: 32 random bytes, hex. Returns { token, created }. */
function ensureToken(randomBytes) {
  const p = tokenPath();
  try {
    const t = fs.readFileSync(p, 'utf8').trim();
    if (t) return { token: t, created: false };
  } catch { /* create below */ }
  const token = randomBytes(32).toString('hex');
  fs.mkdirSync(path.dirname(p), { recursive: true });
  fs.writeFileSync(p, token, { mode: 0o600 });
  return { token, created: true };
}

function rootsFrom(args, existing, home) {
  const given = (args.roots ?? []).concat(args.root ?? []).filter((x) => typeof x === 'string')
    .flatMap((x) => x.split(',')).map((x) => x.trim()).filter(Boolean).map((x) => path.resolve(x));
  if (given.length) return given;
  if (Array.isArray(existing) && existing.length) return existing;
  const kiro = path.join(home, 'kiro');
  return fs.existsSync(kiro) ? [kiro] : [];
}

export function registrations(repoRoot) {
  const mcp = path.join(repoRoot, 'scripts', 'partner', 'mcp.mjs');
  const speak = path.join(repoRoot, 'scripts', 'partner', 'speak.mjs');
  const hookEntry = { type: 'command', command: `node "${speak}"`, async: true, timeout: 600 };
  return {
    mcpArgs: ['mcp', 'add', '--scope', 'user', 'partner', '--', 'node', mcp],
    mcpLine: `claude mcp add --scope user partner -- node "${mcp}"`,
    hookEntry,
    hookJson: { hooks: { Stop: [{ hooks: [hookEntry] }] } },
    speakPath: speak,
  };
}

/** True when any Stop hook in the settings object runs this speak.mjs. */
export function hookPresent(settings, speakPath) {
  const needle = path.basename(path.dirname(speakPath)) + path.sep + 'speak.mjs';
  const groups = settings?.hooks?.Stop;
  if (!Array.isArray(groups)) return false;
  return groups.some((g) => (g?.hooks ?? []).some((h) => typeof h?.command === 'string'
    && (h.command.includes(speakPath) || h.command.replace(/\//g, path.sep).includes(needle))));
}

/** Merges the Stop hook in without removing or reordering anything already there. */
export function mergeHook(settings, hookEntry, speakPath) {
  const s = settings && typeof settings === 'object' ? settings : {};
  if (hookPresent(s, speakPath)) return { settings: s, changed: false };
  const hooks = s.hooks && typeof s.hooks === 'object' ? s.hooks : {};
  const stop = Array.isArray(hooks.Stop) ? hooks.Stop : [];
  return { settings: { ...s, hooks: { ...hooks, Stop: [...stop, { hooks: [hookEntry] }] } }, changed: true };
}

/** Engine files the speak hook needs, each with whether it exists. */
export function engineFiles(config, home) {
  const base = config?.voice?.engineDir || path.join(home, '.personas', 'companion-tts');
  return ['bin/sherpa-onnx-offline-tts.exe', 'kokoro/model.onnx', 'kokoro/voices.bin', 'kokoro/tokens.txt', 'kokoro/espeak-ng-data', 'kokoro/lexicon-us-en.txt']
    .map((f) => ({ file: path.join(base, ...f.split('/')), present: fs.existsSync(path.join(base, ...f.split('/'))), optional: f.endsWith('lexicon-us-en.txt') }));
}

/** (argv, deps) => { wrote: string[], next: string[] }  // prints, never edits user settings without --apply */
export async function runSetup(argv, deps = {}) {
  const home = deps.home ?? os.homedir();
  const repoRoot = deps.repoRoot ?? path.resolve(HERE, '..', '..');
  const exec = deps.exec ?? defaultExec;
  const print = deps.print ?? ((s) => process.stdout.write(`${s}\n`));
  const randomBytes = deps.randomBytes ?? crypto.randomBytes;
  const hostname = deps.hostname ?? os.hostname();
  const settingsPath = deps.settingsPath ?? path.join(home, '.claude', 'settings.json');
  const args = parseArgs(argv);
  const mode = args._[0];
  const wrote = [];
  const next = [];
  const file = readJson(configPath(), {}) ?? {};
  const reg = registrations(repoRoot);

  if (mode === 'hub' || mode === 'collector') {
    const cfg = {
      ...file,
      role: mode,
      roots: rootsFrom(args, file.roots, home),
      deviceId: file.deviceId || last(args, 'device-id') || hostname.toLowerCase(),
      deviceName: file.deviceName || last(args, 'device-name') || hostname,
    };
    if (last(args, 'port')) cfg.port = Number(last(args, 'port'));
    const pin = last(args, 'bind-host');
    if (typeof pin === 'string') {
      if (!isLanAddress(pin)) throw new Error(`--bind-host ${pin} is not a private LAN address`);
      cfg.bindHost = pin;
    }
    if (mode === 'hub') {
      const peers = Array.isArray(file.peers) ? [...file.peers] : [];
      const urls = (args.peer ?? []).filter((x) => typeof x === 'string');
      urls.forEach((url, i) => {
        // The secret from a file keeps it out of the shell history and the process list.
        const tokenFile = args['peer-token-file']?.[i];
        let token = args['peer-token']?.[i];
        if (typeof tokenFile === 'string') {
          try { token = fs.readFileSync(path.resolve(tokenFile), 'utf8').replace(/^\uFEFF/, '').trim(); } catch (e) {
            throw new Error(`--peer-token-file ${tokenFile} could not be read: ${e?.code ?? e?.message ?? e}`);
          }
          if (!token) throw new Error(`--peer-token-file ${tokenFile} is empty`);
        }
        const name = args['peer-name']?.[i] ?? new URL(url).hostname;
        const deviceId = args['peer-id']?.[i] ?? String(name).toLowerCase();
        if (typeof token !== 'string') throw new Error(`--peer ${url} needs --peer-token-file <path> (or --peer-token)`);
        const entry = { deviceId, name, url: url.replace(/\/+$/, ''), token };
        const at = peers.findIndex((p) => p.url === entry.url || p.deviceId === deviceId);
        if (at >= 0) peers[at] = entry; else peers.push(entry);
      });
      cfg.peers = peers;
    }
    writeJson(configPath(), cfg);
    wrote.push(configPath());
    const { token, created } = ensureToken(randomBytes);
    if (created) wrote.push(tokenPath());

    print(`partner ${mode}: wrote ${configPath()}`);
    print(`  roots: ${cfg.roots.length ? cfg.roots.join(', ') : '(none - pass --roots)'}`);
    print(`  token: ${created ? 'created' : 'kept'} at ${tokenPath()}`);

    if (mode === 'hub') {
      print(`  peers: ${cfg.peers.length ? cfg.peers.map((p) => `${p.name} ${p.url}`).join(', ') : '(none)'}`);
      if (args.apply) {
        const r = await exec('claude', reg.mcpArgs);
        const out = `${r.stdout}\n${r.stderr}`;
        if (r.code === 0 || /already exists/i.test(out)) print('  MCP server "partner": registered (user scope)');
        else { print(`  MCP registration failed (exit ${r.code}): ${out.trim().split('\n').pop()}`); next.push(reg.mcpLine); }
        const rawOf = () => { try { return fs.readFileSync(settingsPath, 'utf8'); } catch { return null; } };
        const before = rawOf();
        const current = readJson(settingsPath, null);
        const byHand = (why) => {
          print(`  ${settingsPath} ${why}; not touched. Add the hook by hand:`);
          print(JSON.stringify(reg.hookJson, null, 2).split('\n').map((l) => `     ${l}`).join('\n'));
          next.push(JSON.stringify(reg.hookJson, null, 2));
        };
        const stop = current?.hooks?.Stop;
        if (before !== null && (current === null || typeof current !== 'object' || Array.isArray(current))) byHand('is not valid JSON');
        else if (stop !== undefined && !Array.isArray(stop)) byHand('has a hooks.Stop that is not a list');
        else if (current?.hooks !== undefined && (typeof current.hooks !== 'object' || current.hooks === null || Array.isArray(current.hooks))) byHand('has a hooks value that is not an object');
        else {
          const { settings, changed } = mergeHook(current ?? {}, reg.hookEntry, reg.speakPath);
          if (changed) {
            // Write beside it, then re-read the original immediately before the rename: if any
            // other program changed settings.json since it was read, its change wins and nothing is replaced.
            const tmp = `${settingsPath}.partner-${process.pid}.tmp`;
            fs.mkdirSync(path.dirname(settingsPath), { recursive: true });
            fs.writeFileSync(tmp, `${JSON.stringify(settings, null, 2)}\n`);
            await deps.beforeRename?.();
            if (rawOf() !== before) {
              fs.rmSync(tmp, { force: true });
              byHand('changed while setup was running');
            } else {
              if (before !== null) { fs.writeFileSync(`${settingsPath}.bak`, before); wrote.push(`${settingsPath}.bak`); }
              fs.renameSync(tmp, settingsPath);
              wrote.push(settingsPath);
              print(`  Stop hook merged into ${settingsPath} (backup: ${settingsPath}.bak)`);
            }
          } else print(`  Stop hook already present in ${settingsPath}`);
        }
      } else {
        next.push(reg.mcpLine, JSON.stringify(reg.hookJson, null, 2));
        print('');
        print('Register the partner for your user (not applied - rerun with --apply to let setup do it):');
        print(`  1. ${reg.mcpLine}`);
        print(`  2. merge into ${settingsPath}:`);
        print(JSON.stringify(reg.hookJson, null, 2).split('\n').map((l) => `     ${l}`).join('\n'));
      }
      print('Then open Claude Code in this repo and type /partner.');
    } else {
      const port = cfg.port ?? DEFAULTS.port;
      const candidates = deps.lanCandidates ?? (deps.lanIp ? [deps.lanIp] : lanCandidates(os.networkInterfaces()));
      const address = cfg.bindHost ?? candidates[0] ?? '127.0.0.1';
      const url = `http://${address}:${port}`;
      const collector = path.join(repoRoot, 'scripts', 'partner', 'collector.mjs');
      const hubLine = `node scripts/partner/setup.mjs hub --peer ${url} --peer-token ${token} --peer-name ${cfg.deviceName} --peer-id ${cfg.deviceId}`;
      // The same secret in a file, so it can be carried to the hub without typing it on a command line.
      const tokenFile = peerTokenFilePath();
      fs.writeFileSync(tokenFile, `${token}\n`, { mode: 0o600 });
      wrote.push(tokenFile);
      const keep = `node "${collector}" serve`;
      const task = `schtasks /Create /TN "${TASK_NAME}" /SC ONLOGON /RL LIMITED /F /TR "node \\"${collector}\\" serve"`;
      const firewall = `netsh advfirewall firewall add rule name="${TASK_NAME}" dir=in action=allow protocol=TCP localport=${port} profile=private`;
      next.push(hubLine, keep);
      print('');
      if (candidates.length > 1) {
        print(`This PC has ${candidates.length} private addresses: ${candidates.join(', ')}`);
        print(cfg.bindHost
          ? `  the collector is pinned to ${cfg.bindHost} (config bindHost)`
          : `  the collector will listen on ${address}. To pin another one: node scripts/partner/setup.mjs collector --bind-host <address>`);
      }
      print('On the hub PC, add this PC as a peer:');
      print(`  ${hubLine}`);
      print(`  the same secret is in ${tokenFile}`);
      print('  safer: copy that file to the hub and pass --peer-token-file <its path there> instead of --peer-token <secret>');
      print('Keep the collector running here:');
      print(`  ${keep}`);
      print('Optional, start it at logon (print only, run it yourself):');
      print(`  ${task}`);
      print('Optional, let the hub reach it on a Private network (elevated prompt):');
      print(`  ${firewall}`);
    }
    return { wrote, next };
  }

  if (mode === 'status') {
    const cfg = { ...DEFAULTS, ...file };
    const shown = { ...cfg, peers: (cfg.peers ?? []).map((p) => ({ ...p, token: mask(p.token) })) };
    let token = '';
    try { token = fs.readFileSync(tokenPath(), 'utf8').trim(); } catch { /* none */ }
    print(`config ${configPath()}${fs.existsSync(configPath()) ? '' : ' (missing - run setup hub or collector)'}`);
    print(JSON.stringify(shown, null, 2));
    print(`token: ${token ? mask(token) : 'missing'}`);
    print(`journal: ${readJsonl(journalPath()).length} lines (${journalPath()})`);
    const list = await exec('claude', ['mcp', 'list']);
    const mcpOk = list.code === 0 && /^partner:/m.test(list.stdout);
    print(`MCP server "partner": ${list.code !== 0 ? `unknown (claude mcp list exited ${list.code})` : mcpOk ? 'registered' : 'not registered'}`);
    const hook = hookPresent(readJson(settingsPath, {}), reg.speakPath);
    print(`Stop hook in ${settingsPath}: ${hook ? 'present' : 'absent'}`);
    // Read-only: the permission prompt of the two acting tools is the human confirmation.
    const settingsFiles = [settingsPath, path.join(path.dirname(settingsPath), 'settings.local.json'),
      path.join(repoRoot, '.claude', 'settings.json'), path.join(repoRoot, '.claude', 'settings.local.json')];
    let warned = 0;
    for (const f of settingsFiles) {
      const st = readJson(f, null);
      for (const entry of riskyAllows(st)) {
        warned += 1;
        print(`WARN ${f} allows "${entry}": remove it. dispatch_start and inbox_answer must ask every time - the prompt is the human confirmation.`);
      }
      if (st?.permissions?.defaultMode === 'bypassPermissions') {
        warned += 1;
        print(`WARN ${f} sets permissions.defaultMode to bypassPermissions: the partner's acting tools would run without a prompt.`);
      }
    }
    if (!warned) print('permissions: dispatch_start and inbox_answer are not pre-allowed (good)');
    for (const f of engineFiles(cfg, home)) print(`engine ${f.present ? 'ok     ' : f.optional ? 'absent ' : 'MISSING'} ${f.file}`);
    return { wrote, next };
  }

  print('usage: node scripts/partner/setup.mjs hub|collector|status [--roots a,b] [--bind-host <ip>] [--peer <url> --peer-token-file <path> --peer-name <n> --peer-id <id>] [--apply]');
  return { wrote, next };
}

if (process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href) {
  runSetup(process.argv.slice(2)).catch((e) => { process.stderr.write(`setup: ${e?.message ?? e}\n`); process.exitCode = 1; });
}
