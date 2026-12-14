---
product: "Personas desktop app"
stack: "Tauri 2 + React 19 + TS + Tailwind 4 + Zustand 5; local-first SQLite; Rust backend under src-tauri/"
vault: ["C:/Users/kazda/Documents/Obsidian/personas", "C:/Users/mkdol/Documents/Obsidian/personas"]
vault_subdir: Perfect
base_branch: master
wave_size: 3
lot_caps: {rust: 2}
pool_target: 10
round_shape: pool
cooldown_rounds: 2
commit_format: "feat(<context>): <title>"
context_map: context-map.json
active_runs_ledger: .claude/active-runs.md
locale_count: 14
---

# perfect overlay - personas (desktop)

`.claude/active-runs.md` is the live-sessions ledger: read it at Phase 0, surface overlaps, append this
session's entry; move it to Recently completed with SHAs at Wrap. If it shows another session live in the
main checkout, the wave goes to ONE worktree (never one per builder).

**Rust-touching lots: <= 2 concurrent** (`lot_caps.rust`). Round 4 measured why: three different source
paths thrashing one `CARGO_TARGET_DIR` produced single compiles of 24m05s and 28m29s. Within one tree
cargo's target-dir lock serialises compiles for free - a lock wait is normal; ending the turn is not.

## Gates
- always: `npm run check`, `npm run test -- --run`
- when Rust touched: `cargo clippy`/`cargo check` + `cargo test --lib --features desktop`
- slow: none
- builder: `npm run gate` (warm tsc + eslint on your changed files + census, answered for YOUR
  worktree as a delta against master; falls back to the cold commands by itself and says so) | targeted vitest
  | `cargo test export_bindings` (+ commit
  `src/lib/bindings/`) if you touched Rust structs. Then drive the actual flow when a dev server is
  available; report what you COULD NOT verify honestly.
- Gate calibration: gate on *no NEW warnings in files this diff touched* - full-crate clippy
  `-D warnings` fails on hundreds of pre-existing warnings here; compare against master's warnings for
  the same files before blaming the diff.

## Class B
- `src-tauri/src/lib.rs` command registrations
- `mod` / `pub use` lists
- `CHANGELOG.md`

## Class C
- `src/i18n/locales/*.json` + everything generated from them
- `src/lib/bindings/`
- `commandNames.generated.ts`
- any codegen output
- Director applies at quiescence, once each: regenerate i18n from the builders' reported key fragments
  (`gen-types.mjs` + `split-locales.mjs`), `cargo test export_bindings`, `generate-command-names.mjs`.
  Builders report new i18n keys as a JSON fragment and new ts-rs structs by name. This deletes the
  locale-conflict machinery rounds 1-2 had to invent.
- Commit form: the repo's `.claude/CLAUDE.md` parallel-safety primitive #5 mandates an **isolated-index**
  commit (`GIT_INDEX_FILE` seeded with `git read-tree HEAD`) over the builder's paths; use it in briefs
  in place of `--only` where the repo law says so. Both take whole-file working-tree content.

## Repo law
Authority: `.claude/CLAUDE.md` (parallel-safety primitives apply in full).
- Read `.claude/CLAUDE.md` § Styling before any UI; reuse `shared/components` (CATALOG.md) - never
  hand-roll spinners/modals/tooltips/buttons; semantic tokens only (`typo-*`, `rounded-*`,
  `shadow-elevation-*`).
- Every user-facing string: add key to `src/i18n/locales/en.json`. Do NOT translate it - the app
  ships English only since 2026-10-25 (`.claude/rules/i18n.md`).
- IPC via `invokeWithTimeout`; errors via `toastCatch`/`silentCatch` + error registry; components < 200
  LOC.
- New Rust types with ts-rs: run `cargo test export_bindings` and commit `src/lib/bindings/` changes.
- Review conventions (Director): shared-component catalog, design tokens, i18n keys,
  `invokeWithTimeout`, error registry.
- Doc-sync: user-visible changes update the mapped `docs/features/*` (+ onboarding flow / marketing
  module if mapped) - the Stop hook will demand it anyway.

## Context sources
- As of 2026-08-08 THREE sources disagree: the committed `context-map.json` is a **peer device's**
  post-consolidation partition (208 contexts, produced by `consolidate-contexts`, commit `976da4c5f`
  "767 -> 208", confirmed correct by the operator); the **local app DB holds 49 coarse contexts / 8
  groups** from an older scan; `.personas/contexts.txt` holds 773 pre-consolidation names dumped by the
  peer. Map ∩ local DB = 2 names. There is no import path - `context-map.json` is export-only - so
  `git pull` does NOT sync a peer's rescan into this machine's DB.
- **CORRECTED 2026-09-02: the "480 contexts" figure was the WHOLE `dev_contexts` table across 15 projects.** Filter by
  `project_id = '07fe9de7-ef68-4ce6-a78e-551c09acbdce'` (personas): it still holds **49** contexts, so the 49-name rule above stands. Map names such as `fleet-session-grid` / `commands-fleet` / `fleet-monitor-channels` are still
  NOT DB names; `fleet-monitor` and `team-channels` are. Query the DB before anchoring:
  `sqlite3 "file:C:/Users/mkdol/AppData/Roaming/com.personas.desktop/personas.db?mode=ro" "select name from dev_contexts where name like ...".`
- Use the map for the QUEUE (the finer, truer partition) and the LOCAL DB's `dev_contexts` names for
  anything the app anchors to (outbox `context`). Provenance check:
  `node -e 'const m=require("./context-map.json");console.log(JSON.stringify(m.project||m.$schema||{}))'`

## Smoke
- Drive the USER'S running instance via the **:17320 bridge** (verify a new-code marker first - never
  trust a stale port); read-mostly navigation.
- Primary diagnostic: read-only sqlite3 against the live DB (`sqlite3 "file:<path>?mode=ro"`) - the same
  DB whose `dev_contexts` table names the coverage contexts.
- State-dependent surfaces that keep rolling over go to a fresh-DB harness session instead.

## Opportunity arcs
- Judged from context-map metadata, `docs/features/*`, and memory; active arcs in memory.

## Vetoes
- "Langfuse REMOVED - don't re-suggest" (and any other "removed, don't re-suggest" memory).

## User taste
- Learned through round 8: accepts **outcome-value work** (features / optimizations with a visible user
  payoff); rejects **cosmetic churn** (e.g. dark-mode remount tweaks).
- Engine depth for contexts with backend/algorithmic substance (data model, algorithms, lifecycle,
  prompt/recall paths, cost structure); UI surfacing at most once-twice unless steered.

## Skill improvement log
- (migrate the existing entries from `$VAULT/Perfect/config.md` on the first 2.3 run, then append here)
- 2026-09-01 (round 2): 8/8 accepted, 8/8 shipped in ONE wave on master (4 lots, rust cap 2, B after A). What dragged: the shared `.git/index` goes stale after every isolated-index commit, so `git status` shows phantom `MM`/`D` and `git diff HEAD --stat` REPORTS NEW FILES AS DELETED (they are on disk; the index simply lacks them) - resync with a guarded mixed `git reset` only when `git diff --cached --name-status` lists nothing foreign. Python `open(p,'w')` on Windows writes CRLF into LF files (en.json, 3 .rs files) - use `newline='
'` or `sed -i 's/$//'` after. `printf` with a literal `%` truncates a vault note silently. A SendMessage addendum to a builder that already reported DOES resume it (lot D converted transcript.rs after its final report). Builder-corrected brief numbers: ai-title 32/60 (scout) was really 7/60 - re-measure counts before they reach a brief. The builder-brief template's tsc-vs-Class-C contradiction from session 1 was fixed in these briefs ("missing t.<key> errors are EXPECTED") and produced zero confusion.
- 2026-09-01 (round 2): the registry map's `deviation` entries are the best direction seed in the vault - both slates carried one pre-approved deviation (one-state-door shipped; heterogeneous-model-panels deferred to the engine context). Read `.ai/registry-map.json` for the cursor context BEFORE scouting; it names the file:line.
- 2026-09-02 (round 3): 24/24 accepted, 24/24 shipped in TWO waves on master (5 lots each; rust cap 2; sequential lots gated on reports). Five contexts slated (fleet-terminal-manager, fleet-monitor-shell, execution-replay, agents-executions-components, engine-build-session); one operator REJECT (cacheable-prompt inversion) and two product decisions asked as their own question (revive vs retire ExecutionList; fan-out fate) - separate decision questions work well for slate items that are really product calls. What dragged: two builders died AT THEIR GATE with complete test-green work on disk (session limit / stall) - salvage first, always; a builder (lot E) wrote CRLF into three LF files and used jest-dom matchers no tsc types are wired for - briefs now say LF explicitly and the Director normalises before commit. `cd src-tauri` in a Bash spot-check persisted across tool calls and broke a later relative path - never cd in Director shell calls. The corpus check failed on a golden path citing a file a builder deleted - deletions need a `grep -rn <path> docs/` before commit. Census: real drops from deletions are the normal outcome of a wave and want a Director ratchet commit; rises from test fixtures want the rule EXCLUDE with a reason, never --update. Lot G/I builders corrected the brief premise with measurements (denominator unknowable; drop-rows on the persona-switch path) - premise corrections are evidence, keep them in the vault. build.rs is a Director-grade file: the first embed shipped 2.2 MB because serde_json was not a build-dep and Cargo.toml was outside the write set; extend the write set rather than accept the deviation. The '480 contexts' note was wrong: the DB spans 15 projects; personas still has 49 - always filter dev_contexts by project_id.
- 2026-09-02 (round 3): the registry-map deviations seeded 4 of the 24 directions and two of them were MIS-DESCRIBED (broadcast text\r: the split already existed, the real hole was paste framing; cost_usd coercion: real mechanism, zero occurrences) - a deviation is a lead, the scout still re-verifies it, and a refuted-as-written deviation is worth recording in the context note for /conform.
- 2026-09-03 (round 3, cycles 2-3): 21 more directions accepted (commands-execution 4/5, hooks-realtime 6/6 incl. a separately-gated repo-wide addendum, hooks-execution 5/5, lib-execution 6/6) and 21/21 shipped in waves 3-4. New this cycle: an addendum via SendMessage extended a running lot's write set (Cargo.toml for a build-dep) rather than accepting a 2.2 MB deviation; a sequential lot (Q after R) shared a file cleanly; two limit-killed builders were resumed from their transcripts with a state-on-disk message and both finished. Recurring: the shared .git/index accumulates phantom AD/D entries for siblings' new files - resync with a guarded mixed reset at each quiescence and tell every brief that git status lies. A builder's zero-result Node execSync+grep scan on Windows was entirely invalid (cmd.exe argv) - scouts and builders must scan with the Grep tool or Git Bash and prove a known positive. Builders that ended a turn on a pending cargo lock needed a nudge (6-9 min lock contention between two Rust lots is normal). Doc citations of deleted files: the corpus gate reads evidence frontmatter only; prose citations are annotated by the Director, not rewritten. Vitest reds that pass alone are load timeouts under parallel builders - re-run in isolation before calling them regressions.
- 2026-09-03 (round 3, cycle 4 / wave 5): 12/12 accepted and shipped across TWO contexts with five lots (Rust cap 2 held; W and X ran on the companion crate together, U and V on the db crate). **The wave's best outcome was two builders correcting their own briefs rather than complying with them:** the backlog direction assumed a rebuild-from-disk path that does not exist anywhere in the tree (the real harm was the re-embedding pass deriving a closed promise's vector from its unresolved text), and the dashboard direction assumed user-owned fields that do not exist (the race was Athena against herself). Both said so and shipped the thing that was actually wrong. Direction notes should keep saying "measure X and report it" rather than "X is the problem" — lot X's own measurement showed BM25 had ALREADY reduced correlator recall to 0 of 570 slots on real human turns, so its cap bounds a terse-query case rather than everyday recall, and it wrote that down instead of claiming the win.
- 2026-09-03 (round 3, cycle 4): **a truncated gate output is not a gate result.** The Director read the first census walk through `tail -25` and reported "4 rules drifted"; the real number was 10, and the six invisible ones were all the wave's own. Same family as the `head -3` error already recorded in this repo's CLAUDE.md — the tool answered a different question than the one asked and the answer looked complete. Read a gate's verdict line, never its tail. **Attribution then has to be measured too:** two drops had no owner in any builder report, so each rule's own pattern was re-run against the pre-wave content of every file the wave touched, which named the file that stopped matching (`assertions.rs` for one, `engine/director.rs` for the other, both real fixes). That technique turns "a number went down" into evidence and is cheap — one `git show` per file per rule.
- 2026-09-03 (round 3, cycle 4): the honest split on census drift held at 8 conformed / 2 baselined. A rise that duplicates a statement (the reconciler's own copy of the episode-index writes) is a refactor, not a baseline entry. A rise that follows a file's established idiom (the new command's persistence handle, matching the seven already there) is baselined WITH the file-wide fix registered, because conforming one site leaves the file speaking two idioms. And a rise that cannot be designed out (a hand-written cross-language mirror whose Rust struct is `pub(super)` and whose TS side is deliberately all-optional) earns a structural test asserting the two agree, THEN the baseline — the mechanism is what makes the ratchet honest, not the commit message.
- 2026-10-07 (athena-fusion arc, 9/9 shipped, merge c4eb2feb3c): THE ISOLATED-INDEX COMMIT RACES in a shared wave tree - a builder read HEAD, a sibling committed during its pre-commit hooks, and its commit took the sibling as parent with a tree from before it, silently reverting the sibling (restored by hand). Briefs must now say: record BASE before read-tree, then assert `git log -1 --format=%P` == BASE and `git diff --stat BASE HEAD` lists only your files, else STOP and report. Same wave: a builder helper piping a failed node step into hash-object committed an EMPTY fusion.css - forbid hash-object/update-index/commit-tree pipelines in briefs. All 3 builders died together at the API session limit; SendMessage resume with a state-on-disk note recovered all 3 with zero rework. Director misread a table pill behind the capsule as a visual defect - zoom the crop before filing.
- 2026-10-17 (blueprint realtime arc, 6/6 shipped 5eb74990d7..4c3723a710): a "port X as the reference app does" direction must carry the reference's EVIDENCE, not the Director's memory of it - "the flyout narrows the plan, as bp does" was false (bp's setFlyoutWidth only keeps overlays clear); the builder followed the criterion, and the result was worse at 1280 on both sides until a threshold redo. Read the reference's code before writing "as bp does" into a slate.
- 2026-10-17: when a sibling session edits the SAME locale files mid-wave (it added Monitor keys to all 14 locales between extract and commit), commit locale + generated-types blobs as HEAD + only your keys (scratchpad mine_blobs.js + icommit_blobs.sh pattern: hash-object from a verified non-empty blob, update-index --cacheinfo into an isolated index). And read `git diff HEAD`, not `git diff`, after an isolated commit: the stale shared index makes your own committed lines look uncommitted.
- 2026-12-08 (all-contexts sweep, 161 shipped `b208dbec96..13c99ca2dc`, 41 lots, 3 checkpoints): **the shared `.git/COMMIT_EDITMSG` is not protected by an isolated index.** Two builders' overlapping pre-commit hooks swapped commit messages (`9cd65cbb45` carries another lot's subject; a `git notes` entry says so). A mkdir-locked helper that builds the isolated index, refuses unintended deletions and verifies parent and subject ended it for the remaining ~110 commits. Briefs must name a locked commit helper, not a hand-written ritual. Copy kept in the vault at `sessions/2026-12-08-scouts/commit-locked.sh`.
- 2026-12-08: **Class C locale handling breaks builders' tests on master.** A builder reports a key, writes a test that asserts or spreads a placeholder for it, and the test fails (or stops compiling) the moment the Director adds the real key. Briefs now say: assert behaviour or a role; mock `useTranslation` with the real keys spread first; import `@/i18n/locales/en.json`, not `@/i18n/en`.
- 2026-12-08: **retirements break `check:corpus` and `check:evidence` through `evidence:` lists**, and the evidence home must equal the lists in `docs/concepts/paths/**` (edit BOTH or `check:evidence` reports drift). Also check `scripts/census/rules.json` excludes, `scripts/docs/feature-doc-map.json`, `scripts/event-listener-allowlist.txt`, the binding allowlists and the camelCase baseline. Five serial Director fixes this session; a retirement brief should make the builder REPORT each of these with file and line, and the Director should batch them.
- 2026-12-08: **ratchet only after per-file attribution.** `lotZ-attrib.mjs` (vault copy) runs each rule's matcher over every changed file at the last ratchet and at HEAD on committed content; ratchet when the per-file sum equals the census delta (94 rules over three ratchets, all exact). Rises are conformed by one dedicated builder at quiescence, never baselined (7 of 7 this session). A long run needs an integration checkpoint about every 40-50 findings: census attribution, `check:all`, full Vitest, clippy, `desktop-full`, both Rust test lanes.
- 2026-12-08: scout premises are leads. Corrected by builders this session: a "sweep" bug that was a CHECK constraint never allowing the status; 43 templates, not 56; 141 binding duplicates, not 82; one reader of a secret listed where there were four; two "dead" modules a persona run still calls; a "cloud relay" gate that cannot exist client-side. Keep "REFUTED is a good outcome" and "grep every caller/reader" in every brief. New `#[ts(export)]` structs need `#[serde(rename_all = "camelCase")]` (structural ratchet) - say it in any brief that may add one.
- 2026-12-11 (Athena mastery arc, 10/10 shipped `bdebc936ef..6f21013833`, 6 lots + 1 conformance lot on master beside a live sibling): **builders read the census gate backwards.** Its columns are `[measured, baseline]` and unlabelled; six builders reported 18 of their own rises as "drops, probably a sibling's". Briefs must say the column order in words and require `npm run census -- --rule <id> --verbose` on every drifted rule that names a file in the write set. Run the attribution script (vault `lotZ-attrib.mjs`) before believing any builder's census line.
- 2026-12-11: **a change to a shared seam needs the whole crate lane, not the module filter.** The test wall in `disk::brain_root` turned 7 `cloud::sync` tests red that every builder's `companion::` filter never ran. The Director's `npm run test:rust` (no filter) is the only place that showed it. Also `npm run test:rust` queues forever behind any cargo (a dev `cargo run` included): put `CARGO_FULL_SEND=1` in every brief (about 3 builder-hours lost before it was).
- 2026-12-11: **scout against the live DB, then re-check it is still the same DB.** Athena's tables are in `personas_data.db`, not `personas.db`. A dev build started mid-session, ran the 30-day prune, and deleted the history a direction's "measure and report" criterion depended on. Take a read-only copy of the data file at scout time when a later measurement needs it.
- 2026-12-11: a criterion the Director wrote was wrong in direction ("first JSON object"); the builder read the recorded failure text and showed the last object is the correction. Keep writing criteria as outcomes ("a self-corrected reply parses") with the mechanism left to the builder's evidence. Two review catches worth keeping as brief text: a safety gate must fail closed on an unresolvable input; a "fade when ignored" rule must exempt kinds that report a live fault.
