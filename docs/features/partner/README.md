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

<!-- WP1 -->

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

<!-- WP3 -->
