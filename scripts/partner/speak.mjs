// The Stop hook that speaks the partner session's reply through the local Kokoro engine.
// Registered (async) in the user settings by `setup.mjs hub`; it fires for EVERY session, so the
// first thing it does is decide, cheaply, whether this session is the partner. A hook must never
// disturb a session: it always exits 0 and writes its troubles to PARTNER_HOME/speak.log.

import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { spawn } from 'node:child_process';
import { pathToFileURL } from 'node:url';
import { loadConfig, mintId, partnerSessionPath, readJson, speakStatePath, writeJson, PARTNER_HOME } from './contract.mjs';

// A typed /partner. Measured on this PC's transcripts (Claude Code 2.1.339-2.1.345, n=3 shapes): a
// skill command is `<command-message>partner</command-message>\n<command-name>/partner</command-name>`,
// a built-in puts <command-name> first. Either way the user's message STARTS with the marker; the
// same text quoted anywhere else in a transcript (a tool result, a pasted file) is not a command.
const PARTNER_COMMAND = /^\s*(?:<command-message>[^<]{0,80}<\/command-message>\s*)?<command-name>\/partner<\/command-name>/;
const MARKER_LINES = 40;
const MARKER_BYTES = 256 * 1024;
const SYNTH_TIMEOUT_MS = 60_000;
const SYNTH_PARALLEL = 3;
const FIRST_CHUNK_MAX = 90;
const SECOND_CHUNK_MAX = 110;
const CHUNK_MAX = 220;

export const logPath = () => path.join(PARTNER_HOME(), 'speak.log');
export function log(line) {
  try {
    fs.mkdirSync(PARTNER_HOME(), { recursive: true });
    fs.appendFileSync(logPath(), `${new Date().toISOString()} ${line}\n`);
  } catch { /* a hook that cannot log still must not fail */ }
}

// ---------------------------------------------------------------- speakable

const EMOJI = /[\p{Extended_Pictographic}\p{Regional_Indicator}\u{FE0F}\u{200D}\u{20E3}\u{1F3FB}-\u{1F3FF}]/gu;
const URL_RE = /\b(?:https?:\/\/|www\.)\S+/gi;
const WIN_PATH = /(?:\b[A-Za-z]:[\\/]|\\\\)[^\s,;:)]*/g;
const POSIX_PATH = /(?:^|(?<=\s))(?:~|\.{1,2})?\/[\w.@~-]+(?:\/[\w.@~-]*)+/g;
const REL_PATH = /(?:^|(?<=\s))[\w.@-]+\/[\w.@-]+(?:\/[\w.@-]*)*\.\w{1,6}\b/g;
const COMMANDISH = /^(?:npm|npx|node|git|cargo|python|py|claude|pnpm|yarn|cd|ls|rm|curl|powershell|pwsh)\b/i;

/** Inline code is read aloud only when it is a plain word or phrase, never a path or command. */
function inlineCodeSpeech(code) {
  const c = code.trim();
  if (!c) return '';
  if (COMMANDISH.test(c)) return '';
  if (/[\\/=(){}<>$|;`]|--|::|^\.|\.\w{1,6}$|^-/.test(c)) return '';
  if (/[_]/.test(c) && !/\s/.test(c)) return c.replace(/_/g, ' ');
  return c;
}

/** Ends a block of text with sentence punctuation so the block boundary is a sentence boundary. */
const terminate = (s) => (/[.!?]["')\]]?$/.test(s) ? s : `${s}.`);

function splitSentences(block) {
  return block.split(/(?<=[.!?]["')\]]?)\s+(?=["'(\[]?[A-Z0-9])/).map((s) => s.trim()).filter(Boolean);
}

/** Trims one over-long sentence at a word boundary and closes it with a period. */
function clipSentence(s, max) {
  if (s.length <= max) return s;
  const cut = s.slice(0, Math.max(1, max - 1));
  const at = cut.lastIndexOf(' ');
  return `${(at > 0 ? cut.slice(0, at) : cut).replace(/[\s,;:-]+$/, '')}.`;
}

/** (markdown text) => string[]  // sentences, with code blocks, tables, urls and markup removed */
export function speakable(text, { maxChars = 1200 } = {}) {
  let t = String(text ?? '').replace(/\r\n?/g, '\n');
  // Fenced code blocks (``` or ~~~), including one left unclosed at the end.
  t = t.replace(/^\s*(```|~~~)[^\n]*\n[\s\S]*?(?:^\s*\1[^\n]*$|(?![\s\S]))/gm, '\n');
  // HTML/XML tags and comments.
  t = t.replace(/<!--[\s\S]*?-->/g, ' ').replace(/<\/?[A-Za-z][^>]*>/g, ' ');
  const blocks = [];
  for (const raw of t.split('\n')) {
    let line = raw.trim();
    if (!line) { blocks.push(''); continue; }
    if (/^\|.*\|?$/.test(line) || /^[\s|:-]+$/.test(line) && line.includes('-') && line.includes('|')) continue; // table rows
    if (/^(?:[-*_]\s*){3,}$/.test(line)) { blocks.push(''); continue; } // horizontal rule
    if (/^ {4,}|\t/.test(raw) && !/^\s*(?:[-*+]|\d+[.)])\s/.test(raw)) continue; // indented code
    // A heading or list item is a sentence of its own; a plain line may be a soft-wrapped paragraph.
    const unit = /^(?:#{1,6}\s|(?:[-*+]|\d+[.)])\s)/.test(line);
    line = line
      .replace(/^#{1,6}\s+/, '')                       // headings
      .replace(/^>+\s?/, '')                           // blockquote
      .replace(/^(?:[-*+]|\d+[.)])\s+(?:\[[ xX]\]\s+)?/, '') // list markers, task boxes
      .replace(/!\[[^\]]*\]\([^)]*\)/g, ' ')            // images
      .replace(/\[([^\]]+)\]\([^)]*\)/g, '$1')          // links keep their words
      .replace(/\[([^\]]+)\]\[[^\]]*\]/g, '$1')
      .replace(/`([^`]*)`/g, (_, c) => inlineCodeSpeech(c))
      .replace(URL_RE, ' ')
      .replace(WIN_PATH, ' ')
      .replace(POSIX_PATH, ' ')
      .replace(REL_PATH, ' ')
      .replace(EMOJI, '')
      .replace(/(\*\*|__|~~)(.*?)\1/g, '$2')
      .replace(/(^|[\s(])[*_]([^*_\n]+)[*_](?=[\s).,!?:;]|$)/g, '$1$2')
      .replace(/[*_~`#|]+/g, ' ')
      .replace(/\s+(?:->|=>|→)\s+/g, ' to ')
      .replace(/\s+[—–]\s+|—/g, ', ')
      .replace(/["\\]/g, '')
      .replace(/\(\s*\)|\[\s*\]/g, ' ')
      .replace(/\s+([,.;:!?])/g, '$1')
      .replace(/([,;:])(?=[,;:.!?])/g, '')
      .replace(/\s+/g, ' ')
      .trim()
      .replace(/^[,;:.\s-]+|[,;:\s-]+$/g, '');
    if (/[\p{L}\p{N}]/u.test(line)) blocks.push({ line, unit });
  }
  // Consecutive plain lines join into one paragraph; a paragraph, heading or list item ends a sentence.
  const paragraphs = [];
  let cur = [];
  const flush = () => { if (cur.length) { paragraphs.push(terminate(cur.join(' '))); cur = []; } };
  for (const b of blocks) {
    if (!b) flush();
    else if (b.unit) { flush(); paragraphs.push(terminate(b.line)); } else cur.push(b.line);
  }
  flush();
  const sentences = paragraphs.flatMap(splitSentences);

  const out = [];
  let total = 0;
  for (const s of sentences) {
    const add = (out.length ? 1 : 0) + s.length;
    if (total + add > maxChars) {
      if (!out.length) out.push(clipSentence(s, maxChars));
      break;
    }
    out.push(s);
    total += add;
  }
  return out;
}

// ---------------------------------------------------------------- engine

/** Resolves the engine files; `missing` names the first absent one. */
export function enginePaths(config) {
  const base = config?.voice?.engineDir || path.join(os.homedir(), '.personas', 'companion-tts');
  const k = path.join(base, 'kokoro');
  const p = {
    exe: path.join(base, 'bin', 'sherpa-onnx-offline-tts.exe'),
    model: path.join(k, 'model.onnx'),
    voices: path.join(k, 'voices.bin'),
    tokens: path.join(k, 'tokens.txt'),
    dataDir: path.join(k, 'espeak-ng-data'),
    lexicon: path.join(k, 'lexicon-us-en.txt'),
  };
  const missing = ['exe', 'model', 'voices', 'tokens', 'dataDir'].map((x) => p[x]).find((f) => !fs.existsSync(f));
  return { ...p, hasLexicon: fs.existsSync(p.lexicon), ...(missing ? { missing } : {}) };
}

/** The text argument of the engine: leading whitespace and dashes go, so a chunk never parses as an option. */
export const synthText = (text) => String(text ?? '').replace(/^[\s\-\u2010-\u2015\u2212]+/, '');

/** Exactly the args the app passes (src-tauri/src/companion/tts/kokoro.rs); the text is made option-safe. */
export function synthArgs(paths, sid, outFile, text) {
  return [
    `--kokoro-model=${paths.model}`, `--kokoro-voices=${paths.voices}`,
    `--kokoro-tokens=${paths.tokens}`, `--kokoro-data-dir=${paths.dataDir}`,
    ...(paths.hasLexicon ? [`--kokoro-lexicon=${paths.lexicon}`] : []),
    '--num-threads=2', `--sid=${sid}`, `--output-filename=${outFile}`, synthText(text),
  ];
}

export const SPEAK_DIR_ENV = 'PARTNER_SPEAK_DIR';
/** The part of a chain's temp dir that may sit in a command line: mkdtemp's own safe name, or ''. */
const dirTag = (dir) => { const b = path.basename(String(dir ?? '')); return /^partner-speak-[A-Za-z0-9]+$/.test(b) ? b : ''; };

/**
 * One long-lived PowerShell player per chain: it reads wav paths on stdin and plays each with
 * Media.SoundPlayer.PlaySync, printing `playing <n>` / `done <n>`. The temp dir reaches it through
 * the environment (`playerEnv`), read as $env:..., and is never written into the script text: a
 * path is data, whatever quotes it holds. Only the dir's own name (letters and digits) is in the
 * command line, which is what the next speak checks before it may kill this pid.
 */
export function playerArgs(dir) {
  const script = [
    `$tag='${dirTag(dir)}'`,
    `$d=$env:${SPEAK_DIR_ENV}`,
    '$n=0',
    'while(($l=[Console]::In.ReadLine()) -ne $null){',
    ' if([string]::IsNullOrEmpty($d) -or -not $l.StartsWith($d)){continue}',
    ' $p=New-Object Media.SoundPlayer $l; $p.Load(); $n++',
    " [Console]::Out.WriteLine('playing '+$n); [Console]::Out.Flush()",
    ' $p.PlaySync()',
    " [Console]::Out.WriteLine('done '+$n); [Console]::Out.Flush()",
    '}',
  ].join('; ').replace(/\{; /g, '{ ').replace(/; \}/g, ' }');
  return ['-NoProfile', '-NonInteractive', '-Command', script];
}
/** The environment the player is spawned with. */
export const playerEnv = (dir, env = process.env) => ({ ...env, [SPEAK_DIR_ENV]: String(dir) });

/** Groups sentences into synth chunks: a short first chunk (latency), then ~CHUNK_MAX each. */
export function chunkSentences(sentences) {
  const chunks = [];
  const rest = [...sentences];
  if (!rest.length) return chunks;
  let first = rest.shift();
  if (first.length > FIRST_CHUNK_MAX) {
    // Break a long first sentence at its first comma past 20 chars, for a fast first sound.
    const at = first.indexOf(', ', 20);
    if (at > 0 && at < FIRST_CHUNK_MAX) { rest.unshift(first.slice(at + 2)); first = first.slice(0, at + 1); }
  }
  chunks.push(first);
  // Chunks synthesize in parallel from t=0, so the second must be ready by the time the first has
  // played: it stays short (SECOND_CHUNK_MAX), and only the later ones grow to CHUNK_MAX.
  let cur = '';
  const limit = () => (chunks.length === 1 ? SECOND_CHUNK_MAX : CHUNK_MAX);
  for (const s of rest) {
    if (cur && cur.length + 1 + s.length > limit()) { chunks.push(cur); cur = s; } else cur = cur ? `${cur} ${s}` : s;
  }
  if (cur) chunks.push(cur);
  return chunks;
}

/** Default command-line lookup for a pid (Windows). '' when it cannot be read. */
function defaultCmdline(pid) {
  return new Promise((resolve) => {
    let out = '';
    const ps = spawn('powershell', ['-NoProfile', '-NonInteractive', '-Command',
      `(Get-CimInstance Win32_Process -Filter 'ProcessId=${Number(pid)}').CommandLine`], { windowsHide: true });
    ps.stdout.on('data', (d) => { out += d; });
    ps.on('error', () => resolve(''));
    ps.on('exit', () => resolve(out.trim()));
  });
}

/**
 * Stops the previous chain: only the pid recorded in speakStatePath(), only after printing its
 * command line and confirming it contains the recorded temp dir's own name.
 */
export async function stopPrevious({ cmdline = defaultCmdline, kill = (pid) => process.kill(pid) } = {}) {
  const prev = readJson(speakStatePath(), null);
  if (!prev?.pid || !prev?.dir) return { stopped: false };
  const line = await cmdline(prev.pid);
  log(`previous player pid ${prev.pid} cmdline: ${line || '(gone)'}`);
  const tag = dirTag(prev.dir);
  if (!line || !tag || !line.toLowerCase().includes(tag.toLowerCase())) return { stopped: false };
  try { kill(prev.pid); log(`stopped previous player pid ${prev.pid}`); return { stopped: true }; } catch (e) {
    log(`could not stop pid ${prev.pid}: ${e?.message ?? e}`);
    return { stopped: false };
  }
}

/** spawn() wrapped as a promise of the exit code; `onChild` sees the child first. */
function runToExit(exec, cmd, args, { timeoutMs, onChild } = {}) {
  return new Promise((resolve) => {
    let child;
    try { child = exec(cmd, args, { windowsHide: true, stdio: ['ignore', 'ignore', 'pipe'] }); } catch (e) {
      resolve({ code: -1, error: String(e?.message ?? e) }); return;
    }
    onChild?.(child);
    let err = '';
    child.stderr?.on?.('data', (d) => { if (err.length < 4000) err += d; });
    const timer = timeoutMs ? setTimeout(() => { try { child.kill(); } catch { /* gone */ } }, timeoutMs) : null;
    child.on('error', (e) => { clearTimeout(timer); resolve({ code: -1, error: String(e?.message ?? e) }); });
    child.on('exit', (code) => { clearTimeout(timer); resolve({ code: code ?? -1, error: err.trim().split('\n').slice(-2).join(' ') }); });
  });
}

/** (text, opts) => { spoke: number }  // synth + play sentence by sentence; cuts a playback still running */
export async function speak(text, { config, exec = spawn, cmdline, kill, onEvent, tmpRoot = os.tmpdir() } = {}) {
  const t0 = Date.now();
  const ev = (type, extra = {}) => onEvent?.({ type, ms: Date.now() - t0, ...extra });
  const cfg = config ?? loadConfig();
  const sentences = speakable(text);
  if (!sentences.length) return { spoke: 0 };
  const paths = enginePaths(cfg);
  if (paths.missing) {
    log(`engine missing: ${paths.missing} - open Personas > Athena > Voice and install Kokoro`);
    return { spoke: 0 };
  }
  const sid = Number.isInteger(cfg?.voice?.sid) ? cfg.voice.sid : 3;
  const chunks = chunkSentences(sentences);
  const dir = fs.mkdtempSync(path.join(tmpRoot, 'partner-speak-'));
  const runId = mintId();
  const stopping = stopPrevious({ cmdline, kill });
  const current = () => readJson(speakStatePath(), null)?.runId === runId;
  writeJson(speakStatePath(), { runId, dir, at: new Date().toISOString() });

  // Synthesize every chunk, up to SYNTH_PARALLEL at a time, in order of need.
  const wavs = chunks.map((_, i) => path.join(dir, `${String(i + 1).padStart(3, '0')}.wav`));
  const ready = chunks.map(() => { let r; const p = new Promise((res) => { r = res; }); return { p, r }; });
  let next = 0;
  const worker = async () => {
    while (next < chunks.length) {
      const i = next++;
      if (!current() || !synthText(chunks[i])) { ready[i].r(false); continue; }
      const res = await runToExit(exec, paths.exe, synthArgs(paths, sid, wavs[i], chunks[i]), { timeoutMs: SYNTH_TIMEOUT_MS });
      const ok = res.code === 0 && fs.existsSync(wavs[i]);
      if (!ok) log(`synth chunk ${i + 1} failed (code ${res.code}): ${res.error ?? ''}`);
      ev('synth', { chunk: i + 1, ok });
      ready[i].r(ok);
    }
  };
  const workers = Array.from({ length: Math.min(SYNTH_PARALLEL, chunks.length) }, worker);

  let spoke = 0;
  let player;
  let exited = Promise.resolve();
  try {
    // The player starts now, beside the first synth, so its ~0.25 s PowerShell start-up is not
    // on the path to the first sound. It plays nothing until a wav path arrives on its stdin.
    player = exec('powershell', playerArgs(dir), { windowsHide: true, stdio: ['pipe', 'pipe', 'ignore'], env: playerEnv(dir) });
    writeJson(speakStatePath(), { runId, dir, pid: player.pid, at: new Date().toISOString() });
    exited = new Promise((resolve) => {
      player.on('exit', () => resolve());
      player.on('error', (e) => { log(`player failed: ${e?.message ?? e}`); resolve(); });
    });
    let buf = '';
    player.stdout?.on?.('data', (d) => {
      buf += d;
      let nl;
      while ((nl = buf.indexOf('\n')) >= 0) {
        const l = buf.slice(0, nl).trim(); buf = buf.slice(nl + 1);
        if (l.startsWith('playing ')) ev('playing', { chunk: Number(l.slice(8)) });
        if (l.startsWith('done ')) ev('done', { chunk: Number(l.slice(5)) });
      }
    });
    player.stdin?.on?.('error', () => { /* player was cut by a newer turn */ });
    await stopping;
    for (let i = 0; i < chunks.length; i++) {
      const ok = await ready[i].p;
      if (!current()) break;
      if (!ok) continue;
      player.stdin.write(`${wavs[i]}\n`);
      spoke++;
    }
    // The player drains every queued line, then ReadLine returns null and it exits.
    try { player.stdin.end(); } catch { /* gone */ }
    await exited;
  } catch (e) {
    log(`speak failed: ${e?.message ?? e}`);
  } finally {
    await Promise.allSettled(workers);
    if (current()) { try { fs.rmSync(speakStatePath(), { force: true }); } catch { /* best effort */ } }
    try { fs.rmSync(dir, { recursive: true, force: true }); } catch { /* the player may still hold a wav */ }
  }
  return { spoke };
}

// ---------------------------------------------------------------- the hook

/** First ~40 lines of the transcript, one bounded read. */
function transcriptHead(p) {
  let fd;
  try {
    fd = fs.openSync(p, 'r');
    const buf = Buffer.alloc(MARKER_BYTES);
    const n = fs.readSync(fd, buf, 0, MARKER_BYTES, 0);
    return buf.subarray(0, n).toString('utf8').split('\n').slice(0, MARKER_LINES);
  } catch { return []; } finally { if (fd !== undefined) try { fs.closeSync(fd); } catch { /* closed */ } }
}

/** Is this transcript line a message the user typed that starts with the /partner command? */
export function isPartnerCommandLine(line) {
  let o; try { o = JSON.parse(line); } catch { return false; }
  if (o?.type !== 'user' || o.isSidechain === true || o.message?.role !== 'user') return false;
  const c = o.message.content;
  // A typed message is a string, or text blocks; a tool result is never a command.
  const text = typeof c === 'string' ? c
    : (Array.isArray(c) && c.length && c.every((b) => b?.type === 'text') ? String(c[0].text ?? '') : null);
  return text !== null && PARTNER_COMMAND.test(text);
}

/** Is this Stop event from the partner session? Writes partnerSessionPath() when the marker proves it. */
export function isPartnerSession(input) {
  const sid = input?.session_id;
  if (!sid) return false;
  if (readJson(partnerSessionPath(), null)?.sessionId === sid) return true;
  if (!input.transcript_path || !transcriptHead(input.transcript_path).some(isPartnerCommandLine)) return false;
  writeJson(partnerSessionPath(), { sessionId: sid, cwd: input.cwd, at: new Date().toISOString() });
  return true;
}

/** Last assistant text from the transcript tail, for a hook payload without last_assistant_message. */
function lastAssistantFromTranscript(p) {
  try {
    const size = fs.statSync(p).size;
    const len = Math.min(size, 512 * 1024);
    const fd = fs.openSync(p, 'r');
    const buf = Buffer.alloc(len);
    fs.readSync(fd, buf, 0, len, size - len);
    fs.closeSync(fd);
    const lines = buf.toString('utf8').split('\n').reverse();
    for (const l of lines) {
      let o; try { o = JSON.parse(l); } catch { continue; }
      if (o?.type !== 'assistant') continue;
      const c = o.message?.content;
      const text = Array.isArray(c) ? c.filter((b) => b?.type === 'text').map((b) => b.text).join('\n') : (typeof c === 'string' ? c : '');
      if (text.trim()) return text;
    }
  } catch { /* nothing to say */ }
  return '';
}

/** (hook input, deps) => { spoke, reason }  // never throws */
export async function runHook(input, deps = {}) {
  try {
    if (!isPartnerSession(input)) return { spoke: 0, reason: 'not the partner session' };
    const text = input.last_assistant_message || (input.transcript_path ? lastAssistantFromTranscript(input.transcript_path) : '');
    if (!text) return { spoke: 0, reason: 'nothing to say' };
    const r = await speak(text, deps);
    return { ...r, reason: 'spoken' };
  } catch (e) {
    log(`hook failed: ${e?.stack ?? e}`);
    return { spoke: 0, reason: 'error' };
  }
}

function readStdin() {
  return new Promise((resolve) => {
    let s = '';
    process.stdin.setEncoding('utf8');
    process.stdin.on('data', (d) => { s += d; });
    process.stdin.on('end', () => resolve(s));
    process.stdin.on('error', () => resolve(s));
  });
}

if (process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href) {
  (async () => {
    try {
      const raw = await readStdin();
      let input = {};
      try { input = JSON.parse(raw.replace(/^﻿/, '') || '{}'); } catch { log('hook: stdin was not JSON'); }
      await runHook(input);
    } catch (e) { log(`hook crashed: ${e?.stack ?? e}`); }
    process.exitCode = 0;
  })();
}
