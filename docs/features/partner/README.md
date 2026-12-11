# Dev partner

**The dev partner is a voice-first Claude Code session that keeps a ledger of every git project on
two PCs.** It runs on the hub PC as Athena (by identity), knows what state each repo is in, what the
operator intends for it (active, parked until a date, archived), the agreed next step, and every
question waiting on him. He dictates; she answers aloud. Twice a day she briefs and wraps; in
between she speaks only when a question has waited too long, under a daily budget, never in quiet
hours. On his word she starts work on the PC where a repo lives.

It is plain Node under `scripts/partner/`, no npm dependencies, and it works with the Personas app
closed. The app database is read-only to it. Every identifier on the wire (snapshot schema, journal
kinds, MCP tool names, collector routes, defaults) lives in `scripts/partner/contract.mjs`.

| Piece | File | What it does |
|---|---|---|
| Snapshot | `collector.mjs` | one snapshot of this PC: repos, Claude Code sessions, the inbox |
| Hub | `hub.mjs` | this PC merged with every peer, and who is neglected |
| Dispatch | `dispatch.mjs` | start work where a repo lives |
| Answer | `answer.mjs` | file an answer through the door its source owns |
| MCP server | `mcp.mjs` | the eleven tools the partner session calls |
| Journal | `ledger.mjs` | the append-only intent / next step / nudge / dispatch / answer log |

## Collector and ledger

Each PC runs a small collector. It builds one `partner-snapshot/1` of the machine, and on its LAN
port it serves that snapshot plus two verbs (dispatch, answer) to the hub. The hub keeps an
append-only journal that holds the operator's intent for each project, the agreed next step, and
every spoken nudge.

### What a snapshot reads (all read-only)

| Part | Source | Notes |
|---|---|---|
| `projects` | Each configured root and its direct child folders that contain a `.git` (directory or file). `node_modules` and dot folders are skipped | Five git calls per repo: `log -1 --format=%cI`, `rev-list --count --since=30.days HEAD`, `--no-optional-locks status --porcelain`, `rev-parse --abbrev-ref HEAD` and `rev-list --count @{u}..HEAD`. The status call never takes the index lock. A repo with no upstream has no `unpushed` key. A repo with no commits has no `lastCommitAt` and `commits30d: 0` |
| `sessions` | `claude agents --json` | `id` = sessionId. `state` = `state ?? status ?? "unknown"`. For a blocked or waiting background session, `question` is the tail (at most 600 chars) of `claude logs <8-hex id>`. Interactive sessions have no agent id, so they never get a tail |
| `inbox` / appmaster | `<repo>/.claude/master/<slug>/headless/asks.jsonl` | The latest line per `askId` wins (fields are merged). Only `state: open` asks are kept. `ref = {slug, askId}` |
| `inbox` / review | `persona_manual_reviews` with `status='pending'`, in `%APPDATA%/com.personas.desktop/personas.db` | Options come from `suggested_actions`, which may be a string[], `{label}`[] or `{actions:[]}`. With none, the options are `approve` / `reject`. `ref = {reviewId}` |
| `inbox` / standup | `companion_standup` (the `armed` revision) and its `ask_parked` events, in `personas_data.db` next to it | Open by the app's own rule (`report.rs parked_ask_resolved`): an `approval` ask is open while its `companion_approval` row is `pending`; a `standup` ask, or one with no `resolve`, stays open. A `worker` ask is kept open and marked `ref.unverified: true`, because its pending state exists only in the running app's memory. `ref = {standupId, eventId, projectId?, resolveKind?, resolveId?}` |
| `inbox` / session | Sessions whose state is `blocked` or `waiting` | `ref = {sessionId, name?, waitingFor?, permission?}` |

Every database is opened with `readOnly: true` and `busy_timeout = 3000`. Any source that cannot be
read becomes a line in `errors` (a missing database, a missing table, `claude` not on PATH, broken
JSON, unreadable logs, a git failure in one repo, an unconfigured root). An empty list therefore
always means "looked and found nothing", never "could not look".

### The listener's security model

`startServer` refuses to bind `0.0.0.0`, `::` or any address that is not private. It binds the
first private IPv4 (an RFC1918 address is preferred over link-local) and the token must be at least
16 characters. Every request then goes through these checks in order:

1. The remote address is not LAN: **403**
2. The `Host` header is not `<bound address>:<port>`, `localhost:<port>` or `127.0.0.1:<port>`:
   **403** (this blocks DNS rebinding)
3. `Authorization: Bearer <token>` is missing or wrong: **401** `{error:"unauthorized"}`. The
   compare is SHA-256 on both sides and then `timingSafeEqual`, so it runs in constant time and is
   safe for any length. Because auth comes before routing, a caller without the token cannot
   enumerate the routes
4. The path is not `GET /snapshot`, `POST /dispatch` or `POST /answer`: **404**. A known path with
   the wrong method: **405**
5. A POST body over 64 KB: **413**. A body that is not JSON: **400**
6. The collector validates the body before any handler runs. For dispatch, `path` must be an
   absolute path that, after realpath, is a git repo and is either a configured root or a direct
   child of one; `prompt` must be a non-empty string of at most 8000 chars. For answer, `item` must
   be an InboxItem with a `ref`, and `choice` a non-empty string. A `Refusal` returns **400**
   `{error}`. Any other thrown error returns **500** `{error}`

Each request writes one line (time, method, path without the query, status, ms) to
`PARTNER_HOME/collector.log`.

### The journal

`PARTNER_HOME/journal.jsonl` holds one JSON object per line, in the form
`{id, at, kind, key?, ...}`. Absent keys are left out, and `null` is never written. A kill
mid-write loses only that line: readers skip a line that does not parse, and the writer starts a
new line when the file does not end in `\n`.

- `setIntent(key, {intent, cadenceDays?, parkedUntil?, note?})`: `intent` must be in `INTENTS`.
  `parked` needs a real `YYYY-MM-DD` date. `cadenceDays` must be a positive integer.
- `projectLedger(key)` returns the latest intent line whole (so a later `active` clears
  `parkedUntil`), the latest next step (`nextStep`, `nextStepAt`) and the newest dispatch
  (`lastDispatchAt`).
- `claimNudge({kind, key, now, config})` is atomic across processes. It takes `journal.jsonl.lock`
  with `open(wx)`, retrying every 50 ms for up to 2 s, and breaks a lock older than 10 s. The checks
  run in this order: quiet hours (the window may wrap midnight), the same (kind, key) already
  granted today (local day), the global daily budget, then the per-kind budget. Every claim is
  journaled as a `nudge` line with `nudgeKind`, `granted` and `reason`
  (`granted | quiet_hours | already_today | budget_day | budget_kind`).
- `deferredNudges({since})` returns the refused claims since that time, for the next ritual.

### CLI

```bash
node scripts/partner/collector.mjs snapshot   # prints this PC's snapshot JSON
node scripts/partner/collector.mjs serve      # LAN listener on config.port (default 17480)
```

`serve` reads `PARTNER_HOME/config.json` and `PARTNER_HOME/token`. If the token is missing it exits
2 with "run setup first". Set `PARTNER_HOME` to use a home other than `~/.personas/partner`.

## The hub view

`mergedPortfolio(config)` takes this PC's snapshot and fetches every configured peer's
`GET /snapshot` (bearer token, 4 s timeout) in parallel. A peer that times out, answers non-200,
sends bad JSON or a snapshot that fails `validateSnapshot` is still a row in `devices[]`, with
`reachable: false` and an `error` naming which of those it was. Projects, sessions and inbox items
are concatenated, and each project carries its `ledger` entry. Nothing is ever silently missing:
`errors[]` names every source that could not be read.

**Neglect.** For an `active` project, idleness is days since the newer of its last commit and the
newest Claude Code session started inside its folder on the same PC. A project is due when its idle
days reach its own cadence (`cadenceDays` in its intent line) or the config default (3). A parked
project whose `parkedUntil` date has come is returned too, with reason `parked_until_passed`. Most
idle first. Projects with no intent at all are not "neglected"; they are **untriaged**, and the
partner walks them with the operator a few at a time.

## Starting work

`dispatch_start` needs `confirmed: true`: the partner restates the project, the PC and the task
aloud and waits for a yes before calling it. A `dispatch` journal line with `state: requested` is
written **before** anything happens; then one of two routes runs on the PC that owns the repo
(locally, or through that PC's collector `POST /dispatch`):

- **The project has an App Master** (a managed brief under `.claude/master/<slug>/`, whose recorded
  project root is this repo): no builder is started. The instruction is appended to that master's
  channel with `appmaster.mjs say`, and the master decides at its next wake.
- **Any other repo:** a background Claude Code session,
  `claude --bg -n <name> -w partner-<id> --permission-mode acceptEdits <prompt>`, in its own
  worktree. The prompt tells it to commit on that branch only, never merge, never push, and to stop
  and ask when blocked. The session can be attached with `claude attach <id or name>`.

A dispatch that fails, including one to an unreachable peer, journals `state: failed` and raises an
error: it never looks started.

## Answering

`inbox_answer` routes by the item's source and journals an `answer` line either way:

| Source | Door | Needs the app |
|---|---|---|
| App Master ask | `appmaster.mjs answer --ask <id> --choice <option> --notes <text>`; the choice must be one of the ask's options, or Other with notes | no |
| Manual review | `master.mjs answer --review <id> --status approved/rejected`, which goes through the running app | yes: with the app closed the answer is "the Personas app must be open: answer it in Approvals" |
| Claude Code session | none by script: the tool returns a SendMessage action the partner session performs itself. A permission prompt cannot be approved by message; the operator taps it in the Claude app | no |
| Standup item | `PATCH /companion/standup/item` on the app's local HTTP server | yes: the partner says so and names the door |

An item that lives on the other PC is answered there, through its collector's `POST /answer`.

## The MCP tools

`portfolio_list`, `portfolio_project`, `portfolio_set_intent`, `portfolio_set_next_step`,
`neglect_due`, `inbox_list`, `inbox_answer`, `dispatch_start`, `brief_morning`, `wrap_evening`,
`nudge_claim`. The server speaks newline-delimited JSON-RPC on stdio with nothing else on stdout,
and caches the merged portfolio for 30 seconds, because one voice turn calls several tools. The
ledger is re-read on every call, so a change of intent shows at once.

- **Morning brief:** questions waiting (oldest first), neglected projects, next steps of active
  projects, nudges deferred since the last evening wrap, devices that could not be reached.
- **Evening wrap:** what moved today (projects committed today, dispatches, answers), what is owed
  (next steps on active projects that did not move), what is still waiting.

## Voice and rituals

Every reply the partner session writes is spoken aloud. `scripts/partner/speak.mjs` is registered
as a user-level **async Stop hook**, so it fires for every Claude Code session on the PC. First it
checks whether this session is the partner. It reads `partner-session.json` under `PARTNER_HOME`.
If that does not name this session, it does one bounded read (at most 256 KB, the first 40 lines)
of the transcript, looking for `<command-name>/partner</command-name>`. A session without the
marker exits 0 and spawns nothing. A session with the marker claims `partner-session.json` and is
spoken from then on. The hook always exits 0, and its problems go to `PARTNER_HOME/speak.log`.

What gets spoken: `speakable()` removes fenced and indented code, tables, URLs, paths, inline
code that looks like a path or a command, HTML tags, markdown markup and emoji. It keeps link
text and plain inline words. It collapses whitespace and splits the text into sentences. A
heading or list item counts as a sentence of its own. The total is capped at 1,200 characters and
ends on a sentence boundary.

How it is spoken: the local Kokoro engine (`~/.personas/companion-tts`, or `voice.engineDir`),
called with exactly the arguments the app uses (`kokoro.rs`). The voice is `voice.sid`, default 3,
`af_heart` (US English female, the app's only catalog voice). Each call to the engine loads the
325 MB model, which takes about 2.2 s, so the text is cut into chunks. The first chunk is one
sentence, split at a comma when it is long. The second is at most 110 characters and later ones
220. Up to three chunks synthesize in parallel. One PowerShell player per reply plays them in
order from its stdin. When a new reply starts, the player still talking from the last one is
stopped. Only its recorded pid is stopped, and only after its command line was logged and found
to contain that reply's temp folder. The temp wav files are deleted afterwards.
If the engine is missing, the log names the missing file and the fix: open Personas > Athena >
Voice and install Kokoro.

Measured on the hub PC (16 cores, 2026-12-11), from `speak()` starting to the player starting the
first wav, n = 12 one-sentence replies: median 2.94 s, max 3.12 s, min 2.70 s. Synthesis takes
about 2.7 s of that. The gap between chunks of a multi-sentence reply was about 0.1 s.

Rituals: `node scripts/partner/rituals.mjs tick`, run every 15 minutes by the partner session,
prints one JSON line `{due, blocked, quiet, errors}`.
- A ritual (morning 08:30, evening 18:00) is due once its time has passed today and the journal
  has no `ritual` line for it today (local date).
- Morning is never due during quiet hours. The default quiet hours are 22:00 to 07:30, and the
  window may cross midnight.
- During quiet hours the tick returns nothing at all.
- A question is blocked when it has waited longer than `blockedMinutes` (15). It reaches `blocked`
  only if its `blocked_question` nudge claim is granted under the daily budget.
- A source the tick could not read is named in `errors`, so "could not look" never reads as
  "nothing waiting".

## Setup on two PCs

On the **second PC** (collector):

    node scripts/partner/setup.mjs collector [--roots C:\Users\<you>\kiro]

This writes `config.json` (role collector) and a random token under `~/.personas/partner`. It then
prints:
- the exact `setup.mjs hub --peer http://<lan ip>:17480 --peer-token ... --peer-name ...` line to
  run on the hub
- the command that keeps the collector running: `node scripts/partner/collector.mjs serve`
- an optional Task Scheduler line and an optional firewall line. Both are printed only; you run
  them yourself.

On the **hub PC**:

    node scripts/partner/setup.mjs hub [--roots ...] --peer <url> --peer-token <t> --peer-name <n>

This writes `config.json` (role hub, peers) and the token. It prints the two user-level
registrations and does not apply them:
1. `claude mcp add --scope user partner -- node "<repo>\scripts\partner\mcp.mjs"`
2. the Stop hook JSON to merge into `~/.claude/settings.json`: a command
   `node "<repo>\scripts\partner\speak.mjs"` with `async: true`.

`--apply` runs the first and merges the second. The merge removes nothing already in the file,
writes `settings.json.bak` first, is idempotent, and leaves an unparseable settings file untouched.

`node scripts/partner/setup.mjs status` shows:
- the config, with every token masked
- the journal line count
- whether `partner` is in `claude mcp list` (read-only)
- whether the hook is present
- which engine files are present

Then open Claude Code in the repo and type `/partner`.
