import test from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { EventEmitter } from 'node:events';

const home = fs.mkdtempSync(path.join(os.tmpdir(), 'partner-speak-test-'));
process.env.PARTNER_HOME = home;
const { speakable, speak, runHook, isPartnerSession, isPartnerCommandLine, chunkSentences, synthArgs, synthText, stopPrevious, playerArgs, playerEnv, SPEAK_DIR_ENV } = await import('../speak.mjs');
const { partnerSessionPath, speakStatePath, writeJson } = await import('../contract.mjs');

test.after(() => fs.rmSync(home, { recursive: true, force: true }));

// ---------------------------------------------------------------- speakable

test('speakable drops fenced code, including an unclosed fence', () => {
  const s = speakable('Here is the fix.\n\n```js\nconst x = 1;\nconsole.log(x)\n```\n\nIt works now.\n\n```\nunclosed();');
  assert.deepEqual(s, ['Here is the fix.', 'It works now.']);
});

test('speakable drops tables', () => {
  const s = speakable('Two projects moved.\n\n| project | commits |\n|---|---|\n| kp | 3 |\n| pof | 1 |\n\nThat is all.');
  assert.deepEqual(s, ['Two projects moved.', 'That is all.']);
});

test('speakable drops urls and keeps link words', () => {
  const s = speakable('See https://example.com/a?b=1 and [the plan](https://x.y/plan) today.');
  assert.deepEqual(s, ['See and the plan today.']);
});

test('speakable drops paths and command-like inline code, keeps plain inline words', () => {
  const s = speakable('I edited `src/lib/a.ts` and C:\\Users\\me\\kiro\\kp\\x.md, ran `npm run gate`, and the `useShallow` hook is fine. Also ./scripts/partner/speak.mjs.');
  assert.equal(s.length, 2);
  assert.ok(!/src|lib|npm|gate|Users|scripts|\.mjs|\.md/.test(s.join(' ')), s.join(' '));
  assert.ok(s[0].includes('useShallow hook'));
});

test('speakable drops emoji and markdown markup', () => {
  const s = speakable('# Morning 🌅\n\n**Three** things are _waiting_ ✅ for you 👍🏽.\n\n> quoted line\n\n- one\n- two');
  assert.deepEqual(s, ['Morning.', 'Three things are waiting for you.', 'quoted line.', 'one.', 'two.']);
  for (const x of s) assert.ok(!/\p{Extended_Pictographic}/u.test(x));
});

test('speakable collapses whitespace and splits sentences', () => {
  assert.deepEqual(speakable('First   one.   Second\n one!  Third?'), ['First one.', 'Second one!', 'Third?']);
});

test('speakable caps long text on a sentence boundary', () => {
  const long = Array.from({ length: 80 }, (_, i) => `Sentence number ${i} is here.`).join(' ');
  const s = speakable(long, { maxChars: 120 });
  const joined = s.join(' ');
  assert.ok(joined.length <= 120, `${joined.length}`);
  assert.ok(/\.$/.test(joined));
  assert.equal(s[s.length - 1], `Sentence number ${s.length - 1} is here.`);
  assert.ok(speakable(long).join(' ').length <= 1200);
});

test('speakable clips a single over-long sentence at a word boundary', () => {
  const s = speakable('word '.repeat(300), { maxChars: 50 });
  assert.equal(s.length, 1);
  assert.ok(s[0].length <= 50 && s[0].endsWith('word.'));
});

test('speakable of pure code or empty is nothing to say', () => {
  assert.deepEqual(speakable('```\nx\n```'), []);
  assert.deepEqual(speakable(''), []);
  assert.deepEqual(speakable(undefined), []);
});

test('chunks: a short first chunk, then grouped sentences', () => {
  const c = chunkSentences(['This opening sentence is long enough, so it splits at the comma for a faster first sound in the ear.', 'Two.', 'Three.']);
  assert.equal(c[0], 'This opening sentence is long enough,');
  assert.equal(c[1], 'so it splits at the comma for a faster first sound in the ear. Two. Three.');
});

test('synth args match the app (kokoro.rs)', () => {
  const p = { model: 'M', voices: 'V', tokens: 'T', dataDir: 'D', lexicon: 'L', hasLexicon: true };
  assert.deepEqual(synthArgs(p, 3, 'out.wav', 'Hi.'), ['--kokoro-model=M', '--kokoro-voices=V', '--kokoro-tokens=T', '--kokoro-data-dir=D', '--kokoro-lexicon=L', '--num-threads=2', '--sid=3', '--output-filename=out.wav', 'Hi.']);
  assert.ok(!synthArgs({ ...p, hasLexicon: false }, 3, 'o', 't').some((a) => a.startsWith('--kokoro-lexicon')));
});

test('the text argument never parses as an option: leading whitespace and dashes are stripped', () => {
  const p = { model: 'M', voices: 'V', tokens: 'T', dataDir: 'D', hasLexicon: false };
  for (const [text, want] of [['--output-filename=evil.wav is what it prints.', 'output-filename=evil.wav is what it prints.'],
    ['  -h', 'h'], ['\t--\u2014 - dashes first', 'dashes first'], ['\u2212\u2013x', 'x'], ['Plain.', 'Plain.'], ['mid-word stays', 'mid-word stays']]) {
    assert.equal(synthArgs(p, 3, 'o.wav', text).at(-1), want);
    assert.ok(!/^[\s-]/.test(synthArgs(p, 3, 'o.wav', text).at(-1)));
  }
  assert.equal(synthText('---'), '');
  // The probe case: a long first sentence splits at its comma, and the second chunk began with an option.
  const ch = chunkSentences(speakable('Run the long setup command for the hub now, --output-filename=evil.wav is what it prints and then more words follow here to be long.'));
  for (const c of ch) assert.ok(!synthArgs(p, 3, 'o.wav', c).at(-1).startsWith('-'), c);
});

test('the player never has the temp dir in its script text: it reads it from the environment', () => {
  const hostile = "C:\\Users\\o'brien\\T\u2019; calc; \u2019\\partner-speak-x";
  const script = playerArgs(hostile)[3];
  assert.ok(!script.includes('brien') && !script.includes('calc'), script);
  assert.ok(script.includes(`$d=$env:${SPEAK_DIR_ENV}`));
  assert.ok(script.includes("$tag='partner-speak-x'"), 'only the dir name, which is letters and digits, is in the command line');
  assert.equal(playerEnv(hostile, { A: '1' })[SPEAK_DIR_ENV], hostile);
  assert.equal(playerEnv(hostile, { A: '1' }).A, '1');
  // A dir whose own name is not the safe mkdtemp shape leaves no tag at all.
  assert.ok(playerArgs("C:\\T\\partner-speak-a'b")[3].startsWith("$tag=''; "));
});

// ---------------------------------------------------------------- the hook

function transcript(lines) {
  const p = path.join(home, `t-${Math.random().toString(16).slice(2)}.jsonl`);
  fs.writeFileSync(p, lines.map((l) => JSON.stringify(l)).join('\n') + '\n');
  return p;
}
const spyExec = () => { const calls = []; const fn = (...a) => { calls.push(a); throw new Error('must not spawn'); }; fn.calls = calls; return fn; };

test('a non-partner session exits quietly without spawning anything', async () => {
  fs.rmSync(partnerSessionPath(), { force: true });
  const exec = spyExec();
  const tp = transcript([{ type: 'user', message: { content: 'hello' } }]);
  const r = await runHook({ session_id: 'other', transcript_path: tp, last_assistant_message: 'Hi there.' }, { exec });
  assert.equal(r.spoke, 0);
  assert.equal(exec.calls.length, 0);
  assert.ok(!fs.existsSync(partnerSessionPath()));
});

test('a missing transcript is not the partner, and never throws', async () => {
  const exec = spyExec();
  const r = await runHook({ session_id: 'x', transcript_path: path.join(home, 'nope.jsonl') }, { exec });
  assert.equal(r.spoke, 0);
  assert.equal(exec.calls.length, 0);
});

test('the /partner marker in the transcript head claims the session file', () => {
  fs.rmSync(partnerSessionPath(), { force: true });
  const tp = transcript([{ type: 'user', message: { role: 'user', content: '<command-message>partner</command-message>\n<command-name>/partner</command-name>\n<command-args></command-args>' } }]);
  assert.equal(isPartnerSession({ session_id: 's-1', transcript_path: tp, cwd: 'C:\\x' }), true);
  assert.equal(JSON.parse(fs.readFileSync(partnerSessionPath(), 'utf8')).sessionId, 's-1');
  // The recorded session is recognised without reading the transcript again.
  assert.equal(isPartnerSession({ session_id: 's-1', transcript_path: path.join(home, 'gone.jsonl') }), true);
  // A marker past the first 40 lines does not count.
  const late = transcript([...Array.from({ length: 45 }, () => ({ type: 'user', message: { role: 'user', content: 'x' } })), { type: 'user', message: { role: 'user', content: '<command-name>/partner</command-name>' } }]);
  assert.equal(isPartnerSession({ session_id: 's-2', transcript_path: late }), false);
});

test('only a user-typed message that STARTS with the /partner command claims a session', () => {
  const M = '<command-name>/partner</command-name>';
  const user = (content, extra = {}) => JSON.stringify({ type: 'user', message: { role: 'user', content }, ...extra });
  // The two shapes Claude Code writes for a typed slash command.
  assert.equal(isPartnerCommandLine(user(`<command-message>partner</command-message>\n${M}\n<command-args>morning</command-args>`)), true);
  assert.equal(isPartnerCommandLine(user(`${M}\n            <command-message>partner</command-message>`)), true);
  assert.equal(isPartnerCommandLine(user([{ type: 'text', text: M }])), true);
  // The marker anywhere else: quoted in prose, inside a tool result, in an assistant turn, another command.
  const not = [
    user(`please read this file: ${M}`),
    user(`<command-message>partner</command-message> and then ${M}`),
    user([{ type: 'tool_result', tool_use_id: 't', content: M }]),
    user([{ type: 'tool_result', tool_use_id: 't', content: [{ type: 'text', text: M }] }]),
    user(M, { isSidechain: true }),
    JSON.stringify({ type: 'assistant', message: { role: 'assistant', content: [{ type: 'text', text: M }] } }),
    JSON.stringify({ type: 'system', subtype: 'local_command', content: M }),
    JSON.stringify({ type: 'user', message: { role: 'user', content: '<command-name>/partner-evil</command-name>' } }),
    user('<command-message>perfect</command-message>\n<command-name>/perfect</command-name>'),
    `not json ${M}`, '',
  ];
  for (const l of not) assert.equal(isPartnerCommandLine(l), false, l.slice(0, 80));
  // The exact failure found on this PC: a build session whose Write tool result quoted the marker.
  fs.rmSync(partnerSessionPath(), { force: true });
  const tp = transcript([
    { type: 'user', message: { role: 'user', content: 'build the partner' } },
    { type: 'assistant', message: { role: 'assistant', content: [{ type: 'tool_use', id: 't', name: 'Write', input: { content: `const PARTNER_MARKER = '${M}';` } }] } },
    { type: 'user', message: { role: 'user', content: [{ type: 'tool_result', tool_use_id: 't', content: `wrote ${M}` }] } },
  ]);
  assert.equal(isPartnerSession({ session_id: 'builder', transcript_path: tp }), false);
  assert.ok(!fs.existsSync(partnerSessionPath()));
});

test('engine missing: logs the fix and spawns nothing', async () => {
  const exec = spyExec();
  const engineDir = path.join(home, 'no-engine');
  const r = await speak('Partner voice check.', { config: { voice: { sid: 3, engineDir } }, exec });
  assert.equal(r.spoke, 0);
  assert.equal(exec.calls.length, 0);
  const logText = fs.readFileSync(path.join(home, 'speak.log'), 'utf8');
  assert.ok(logText.includes('sherpa-onnx-offline-tts.exe') && logText.includes('install Kokoro'));
});

// A fake engine and player: synth writes the wav named in --output-filename; the player prints
// `playing n` / `done n` per stdin line and exits when stdin ends.
function fakeEngine() {
  const engineDir = fs.mkdtempSync(path.join(home, 'engine-'));
  fs.mkdirSync(path.join(engineDir, 'bin'));
  fs.mkdirSync(path.join(engineDir, 'kokoro', 'espeak-ng-data'), { recursive: true });
  for (const f of ['bin/sherpa-onnx-offline-tts.exe', 'kokoro/model.onnx', 'kokoro/voices.bin', 'kokoro/tokens.txt']) fs.writeFileSync(path.join(engineDir, f), '');
  return engineDir;
}
function fakeExec() {
  const calls = [];
  let pid = 9000;
  const exec = (cmd, args) => {
    calls.push({ cmd, args });
    const child = new EventEmitter();
    child.pid = ++pid;
    child.kill = () => {};
    if (cmd === 'powershell') {
      child.stdout = new EventEmitter();
      let n = 0; let buf = '';
      child.stdin = new EventEmitter();
      child.stdin.write = (s) => {
        buf += s;
        let nl;
        while ((nl = buf.indexOf('\n')) >= 0) {
          buf = buf.slice(nl + 1); n++;
          const k = n;
          setImmediate(() => { child.stdout.emit('data', `playing ${k}\n`); child.stdout.emit('data', `done ${k}\n`); });
        }
        return true;
      };
      child.stdin.end = () => setImmediate(() => setImmediate(() => child.emit('exit', 0)));
    } else {
      const out = args.find((a) => a.startsWith('--output-filename=')).slice('--output-filename='.length);
      setImmediate(() => { fs.writeFileSync(out, 'RIFF'); child.emit('exit', 0); });
    }
    return child;
  };
  exec.calls = calls;
  return exec;
}

test('speak synthesizes every chunk, plays them in order through one player, and cleans up', async () => {
  fs.rmSync(speakStatePath(), { force: true });
  const engineDir = fakeEngine();
  const exec = fakeExec();
  const events = [];
  const tmpRoot = fs.mkdtempSync(path.join(home, 'tmp-'));
  const text = Array.from({ length: 20 }, (_, i) => `Partner voice check, number ${i}.`).join(' ');
  const r = await speak(text, { config: { voice: { sid: 3, engineDir } }, exec, onEvent: (e) => events.push(e), tmpRoot });
  const synths = exec.calls.filter((c) => c.cmd !== 'powershell');
  const players = exec.calls.filter((c) => c.cmd === 'powershell');
  assert.ok(synths.length >= 2);
  assert.equal(r.spoke, synths.length);
  assert.equal(players.length, 1);
  assert.ok(synths.every((c) => c.args.includes('--sid=3') && c.args.includes('--num-threads=2')));
  assert.deepEqual(events.filter((e) => e.type === 'playing').map((e) => e.chunk), synths.map((_, i) => i + 1));
  assert.deepEqual(fs.readdirSync(tmpRoot), [], 'temp wavs cleaned');
  assert.ok(!fs.existsSync(speakStatePath()), 'state cleared after a finished chain');
});

test('a new speak stops the previous player only when its command line names the recorded dir', async () => {
  const killed = [];
  writeJson(speakStatePath(), { runId: 'old', pid: 4242, dir: 'C:\\Temp\\partner-speak-old' });
  let r = await stopPrevious({ cmdline: async () => 'powershell -Command $d=\'C:\\Temp\\partner-speak-old\'; ...', kill: (p) => killed.push(p) });
  assert.equal(r.stopped, true);
  assert.deepEqual(killed, [4242]);
  r = await stopPrevious({ cmdline: async () => 'C:\\Windows\\notepad.exe', kill: (p) => killed.push(p) });
  assert.equal(r.stopped, false);
  assert.deepEqual(killed, [4242], 'a reused pid is never killed');
  fs.rmSync(speakStatePath(), { force: true });
  r = await stopPrevious({ cmdline: async () => { throw new Error('must not look'); }, kill: () => { throw new Error('must not kill'); } });
  assert.equal(r.stopped, false);
});
