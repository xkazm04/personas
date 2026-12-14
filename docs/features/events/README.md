# Events and Triggers

Events and Triggers are the routing layer that lets personas react to schedules, webhooks, filesystem changes, shared events, composite conditions, and other app activity.

## Page host

`src/features/triggers/TriggersPage.tsx` owns the Events section. It reads the active tab from `useSystemStore().eventBusTab`, loads triggers through `listAllTriggers()` only while the rate-limits tab is open, and lazily mounts heavier canvas tabs. It does not read trigger health: the page deliberately makes no `getTriggerHealthMap()` call.

The Live Stream header includes a shortcut into `Overview -> Events` for the full event log. On mount the stream's backfill snapshot is merged *under* any live rows already buffered (2026-09-02), so events that fire during the first fetch are no longer dropped.

## Tabs

| Tab | Behavior | Implementation |
| --- | --- | --- |
| Live Stream | Rolling 24h real-time event stream. The Type column shows the raw event type on a single line (e.g. `document.edited`); the Source column resolves `persona:<id-or-name>` values to the persona's icon + name (other sources keep their cloud/relay glyph). JSON highlighting + detail modal. **System operations surface here too** — e.g. `dev_tools.context_scan_started` / `dev_tools.context_scan_completed` are published to the bus by every context-map scan (manual or triggered) with no target persona, so they appear as observable lifecycle markers (icons in `sub_live_stream/eventTypeMeta.ts`). | `sub_live_stream` |
| Speed Limits | Counts the triggers with a rate limit configured. Nothing records firings yet and the backend does not read these limits, so running, queued and throttled stay at zero and no run is limited | `sub_speed_limits/RateLimitDashboard.tsx` |
| Test | Manual event test surface. Its Listeners panel names subscriptions and `event_listener` triggers for the chosen type (at most 500 of each are read), and omits its "no listener" sentence when either read failed | `sub_test/TestTab.tsx` |
| Local Relay | Smee relay control and switch-back to live stream | `sub_smee_relay/SmeeRelayTab.tsx` |
| Cloud Events | Dev-only cloud webhook relay status | `sub_cloud_webhooks/CloudWebhooksTab.tsx` |
| Dead Letter Queue | Dev-only failed event review with checkbox multi-select, bulk retry/discard, event-type/source/error/age filters, and a Group-by-error view that clusters rows by Jaccard similarity so an operator can retry-or-discard an entire failure mode at once | `sub_dead_letter/DeadLetterTab.tsx` |
| Chain Studio | Switchboard for composing trigger chains without a canvas: a sources rail (9 signal types + persona completions), a targets rail, and a routes ledger in between. Both rails are **hidden-by-default overlay drawers** — each has its own edge toggle button (`aria-expanded`/`aria-label`) and opens independently, overlaying the ledger rather than reflowing it, so opening a rail never resizes the canvas underneath; Escape closes an open rail. The ledger column is the sole flex child and always owns the full width. The targets rail has two tabs: **Personas** (compact name + description cards — persona routes stage into a localStorage draft) and **System events** (built-in operations: **Context Scan Update** and **Memory Reflection**). Arm a Schedule or Event Listener source + a System event target and a commit modal captures the op params (project for context scan; an agent-or-team scope for memory reflection) + trigger config (cadence cron, or the event type to listen for) and persists a real **`SystemOpAutomation`** — a trigger → built-in-op binding the backend scheduler runs (no persona involved). Committed automations show in an "Active system events" panel with enable / run-now / delete. Persona→persona routes carry a cyclable run condition and, via a per-route **Save** (or **Save all**), commit to a real `chain` trigger on the target persona (condition any / success / failure / output-match). Picking the **output match** condition reveals inline JSONPath + expected-value fields and commits as the backend `jsonpath` chain condition. Signal-source routes (schedule / webhook / polling / event listener / file watcher / clipboard / app focus / composite) save through a **configure-&-commit modal** that hosts the full trigger form locked to the source's type — same per-type config and validation as the classic form (cron preview, timezone, secrets) — and creates the trigger on the route's target persona. **Save all** covers direct-committable routes only (signal-source routes need the interactive config step). Below the switchboard, a collapsible **Existing routes** section embeds the live, event-centric inventory of all current routing with inline management (add-listener, disconnect, rename event) — the routing view under `sub_studio/routing/` (formerly the standalone Builder tab, then a "Routes" sub-tab; both retired). It's **one surface** now — no Compose/Routes sub-tab switcher — and committing a route in the switchboard refreshes the inventory immediately, with a live route-count shown in the section header. | `sub_studio/TriggerStudioCanvas.tsx`, `sub_studio/StudioPatchbay.tsx`, `sub_studio/StudioTriggerCommitModal.tsx`, `sub_studio/routing/`, `sub_studio/system_ops/`, `sub_studio/libs/` |
| — System operations | A `SystemOpAutomation` (`system_op_automations` table) binds a trigger to a registered backend op that is **not** a persona execution. The catalog + runner live in `engine/system_ops.rs` (`run_op`, `run_due_schedule_automations`, `dispatch_event_automations`); the background event-bus tick runs due **schedule** rows (cron) and matches **event** rows against live bus events. IPC: `system_ops_list_kinds` / `_list_automations` / `_create_automation` / `_set_enabled` / `_delete_automation` / `_run_now`. The first op, `context_scan`, calls the existing `launch_context_scan` (incremental). The second, `memory_reflection`, enqueues a `memory_reflection_run` / `team_memory_reflection_run` background job (params `personaId` or `teamId`) — the up-to-8-minute CLI pipeline runs asynchronously and its output is a proposal reviewed in Overview → Memories, so a scheduled reflection can never mutate memories unattended. The third, **`health_ingest`** (params `projectId`), drives the findings loop (`docs/features/plugins/dev tools/findings-loop.md`): it sweeps every sensor for new findings **and verifies the ones already shipped** — did the number actually move? Unlike its siblings it does NOT reimplement its work in Rust: the five emitters, the telemetry adapters, the verdict engine and the passport derive are all TypeScript, so the op emits a `health-ingest-requested` event and the app runs the sweep it already owns. Maintaining a second Rust implementation of the same thresholds could let the two silently diverge — precisely the bug class the findings loop exists to catch. The cost of that choice, stated plainly: **the sweep only runs while the app is open** — which is already true of the whole scheduler (an in-app tick, not a daemon), so a schedule that comes due while the app is closed fires on next launch. | `commands/infrastructure/system_ops.rs`, `db/repos/system_ops.rs` |
> **Findings-loop dispatch (`signal_dispatch_runner` / `signal_dispatch_fleet`).** Two
> system ops that get work started on a finding. They differ ONLY in who does the work:
> **runner** hands it to the Dev Task Runner (autonomous — it builds and PRs; *"let the
> app do it"*), **fleet** opens a Claude Code session in the project's cwd seeded with
> the finding as its first prompt (interactive — *"I want to steer it"*). Bind either to
> a `signal.raised` event listener in Chain Studio; **switching between them is a rewire,
> not a code change** — that A/B is the feature, not a fork. Both create a `dev_tasks`
> row linked by `source_idea_id`, so **verification works identically whichever executor
> ran it** (without that link a Fleet-dispatched finding could never be judged, and the
> two arms would not be comparable). The finding is taken from the triggering event —
> event-fired ops now receive their trigger under a reserved `_event` param. Dispatch acts
> on production signal, so it inherits the existing gate: an `approval`-mode trigger holds
> its fire in `pending_trigger_fires` for a human, and `dry_run` makes it observable-but-inert.
> (System-op automations are a separate gate: `SystemOpAutomation.unattended_mode`
> — `auto` | `approval` — enforced in `engine/system_ops.rs` for the signal-dispatch
> ops; an approval-mode run records `held` and the human acts from Idea Triage.)

> **Findings-loop signals (`signal.raised` / `signal.verified`).** The findings loop
> (`docs/features/plugins/dev tools/findings-loop.md`) publishes onto the bus like any other source, so
> findings are routable in Chain Studio exactly like a webhook or a schedule.
> `signal.raised` fires when a sensor raises a finding; `signal.verified` fires when a
> shipped finding is re-measured and gets its verdict (`cleared` / `moved` /
> `unchanged` / `regressed`). Both are published **from the repo layer**
> (`create_finding` / `set_finding_verify_state`), not from the sweep — so every path
> that raises work or lands a verdict emits, and no future caller can silently starve a
> route by forgetting to. `source_type` is `findings`; the payload carries `idea_id`,
> `origin`, `dedup_key`, `project_id`, `use_case_id`, `impact`/`effort`/`risk`,
> `evidence` and `verify_state` — everything a route needs to decide who acts. There is
> no `target_persona_id`: a signal is an **observation, not an instruction**; a trigger
> (or a dispatch op) decides whether anyone acts on it. Both surface in the Live Stream.

| Marketplace | Curated shared-event catalog and subscriptions. Ships **curated connector API-update feeds** — one subscribable entry per connector with public API docs (e.g. *"ElevenLabs API updates"*). Browse/search/filter by category, subscribe, and the change fires into your triggers/chains as a `shared:<slug>` event. | `sub_shared/SharedEventsTab.tsx` |

> **Chain output forwarding.** A persona→persona route committed from Chain Studio sets `payload_forward: true` in the `chain` trigger config (`sub_studio/libs/studioCommit.ts`), so the target step receives the source step's output as `source_output`. The engine only injects it when the flag is true (`engine/chain.rs`); earlier Studio-built chains advanced control flow but dropped the upstream payload (UAT L1 F-CHAIN-NO-PAYLOAD-FORWARD). Intra-team handoff wiring (`engine/team_handoff.rs`) already set the flag.

> **Destructive-action gate (`unattended_mode`).** Each trigger has a
> `persona_triggers.unattended_mode` — `auto` (default), `dry_run`, or `approval`
> — controlling what happens when it fires UNATTENDED (UAT P5
> F-NO-DESTRUCTIVE-GATE + F-MAJOR-11). The gate covers the trigger types that
> fire a run autonomously on **external** input: scheduler-fired
> (`schedule`/`polling`) **and** externally-fired `webhook` triggers. It does
> NOT cover `event_listener` triggers (internal chain steps reacting to persona
> events), where surfacing a control the run-gate can't honor would be a worse,
> lying signal. **`dry_run`:** at the event-bus execution-creation point
> (`src-tauri/src/engine/background/event_bus.rs`) the launched run is flagged `is_simulation`, so
> dispatch suppresses real outbound notification/connector delivery — the run is
> observable but inert (both scheduler and webhook fires). **`approval`:** a
> scheduler trigger holds at its tick (the event is never published); a webhook
> trigger publishes its event directly, so its hold happens at dispatch
> (`src-tauri/src/engine/background/event_bus.rs`, once per event before any match). Either way a
> `pending_trigger_fires` row is recorded and the fire is held until a human
> resolves it (`resolve_pending_trigger_fire` republishes the held event on
> approve, discards on reject). The trigger detail drawer exposes the mode
> (`UnattendedModeSection`, shown for schedule/polling/webhook), the trigger list
> surfaces held fires (`PendingTriggerApprovals`, where a discard asks first and both outcomes toast) + a per-row mode badge.
> Commands: `set_trigger_unattended_mode` / `list_pending_trigger_fires` /
> `resolve_pending_trigger_fire`.

> **Row blast-radius cues (`triggerArmState.ts`).** A trigger row reports a
> three-state arm status so an enabled trigger sitting outside its active window
> no longer reads identically to a disabled one (UAT P5 F-TRIGGER-BLAST-RADIUS):
> `disabled` (toggled off), `sleeping` (enabled but outside its `active_window`
> right now — shown with a Moon "Sleeping" badge), or `armed`. `getTriggerArmState`
> is a client-side mirror of Rust `ActiveWindow::is_active_at`. The unattended
> fire-mode is also surfaced on the row via the shared `TriggerModeBadge`
> (dry_run / approval), so both the global list and per-persona rows describe
> "armed to do what" identically.

## Curated connector-API-change events (local-first)

> **Wiring a subscribed feed into a persona (Chain Studio).** Once you subscribe
> to a Marketplace feed, it appears in Chain Studio's **Signals** source rail
> under a **Marketplace** category (`sub_studio/StudioRails.tsx`). Arm a feed +
> a target persona and commit — it creates an **`event_listener`** trigger on the
> persona with `listen_event_type: shared:<slug>`, so the persona runs whenever
> that feed reports a change. The mapping lives in `sub_studio/libs/studioCommit.ts`
> (`draftLinkToTriggerInput`, the `marketplace` `DraftSource` kind); it commits
> directly (no config form) because the subscription fully specifies the event.

> **Baseline + monthly cadence.** The pumper `connector-api-watch` app diffs each
> connector's docs against the snapshot in its change-detected `connector_docs`
> dataset. The **first** run is a baseline (every doc is *New*, so it emits **zero**
> firings — it just records what future runs diff against). Establish it once with
> `node scripts/events/run-connector-baseline.mjs` (needs the pumper server running);
> after that the app's monthly cron (`0 0 6 1 * *`) surfaces real changes as
> `changes.json`, which the bridge bakes into the next release.

The Marketplace ships **curated global events** for connector API changes,
distributed inside each release with **no cloud dependency**. Three stages:

1. **Detection (dev side, `pumper` repo).** A monthly `connector-api-watch`
   pumper app fetches each connector's public `docs_url` (watch list generated
   from `scripts/connectors/builtin/*.json`), converts to Markdown, and uses
   pumper's change-detected Datasets to flag docs that changed. A Claude pass
   diffs old-vs-new and produces a `{ summary, tags[], severity }`. Output:
   `pumper/data/artifacts/connector-api-watch/<job>/changes.json`.
2. **Distribution (dev side, this repo).**
   `node scripts/events/generate-connector-events.mjs [--changes changes.json]`
   emits the watch-list manifest (`scripts/events/connector-docs.manifest.json`,
   copied into `pumper/catalog/connector-docs.json`), merges detected changes
   into the durable ledger `scripts/events/connector-events.ledger.json`, and
   code-generates `src-tauri/db/src/builtin_shared_events.rs` (one catalog feed
   per public-docs connector + the baked firings). The dev reviews the ledger +
   `.rs` diff and commits → it ships in the next release.
3. **Consumption (shipped app).** On startup `src-tauri/db/src/lib.rs::seed_builtin_shared_events`
   seeds `shared_event_catalog` (feeds) + `shared_event_firings` (baked changes).
   A user subscribes to *"ElevenLabs API updates"* in the Marketplace;
   `engine/shared_event_local_relay.rs` delivers unseen firings (`seq` >
   subscription cursor) onto the bus as `shared:<slug>`, deduped by `source_id`.
   The subscription cursor is seeded at the current MAX(`seq`) so a new
   subscriber gets only *future-release* firings — no historical backfill flood.

The firing payload is `{ connector, label, docs_url, detected_at, summary,
tags[], severity, release_version }`. This is independent of the cloud relay
(`engine/shared_event_relay.rs`), which remains as a secondary path for
cloud-fed feeds.

### Feed → project routing + autonomous impact sessions

The Watchtower table carries a **Routing** column: a per-feed pill showing how
many dev projects the feed is pinned to (click → `FeedRoutingPopover`, a
checkbox multi-select over registered projects saved as a whole set via
`shared_events_set_project_routes` into `shared_event_project_routes`).

Routing powers the **`feed_impact_dispatch`** system op (Chain Studio →
System events). Bound to a `shared:<slug>` event, a firing dispatches one
Fleet Claude Code session per routed project (cap 8 per wave, deduped by the
`feed:<entry>:<project>` session-name key) that assesses the change's impact
on that repo, implements the adaptation when warranted, runs the repo's own
gates, and commits to its main branch only when gates are green. Each session
writes `<root>/feed-impact/runs/<id>/result.json`
(`{feed_slug, firing_id, project_id, verdict, summary, commit_sha, details_md}`,
verdict ∈ `no_impact | assessed | committed | gates_red | failed`); the gated
ingest door `dev_tools_feed_impact_ingest` validates it into
`shared_event_impact_runs`, a background sweeper on the fleet ticker ingests
finished waves with no UI open and raises one "<feed>: impact wave complete"
notification, and the per-feed **event-history modal** shows each firing's
impact runs as verdict chips. As a dispatch-class op it honors
`unattended_mode` (`approval` holds the fire).

## Scraper Signals (local scraper → Signals)

The **local scraper** (Plugins → Scraper) is an event *producer*, not a
connector: it never presents persona-invoked tools. Each saved scrape pipeline
emits two events on the bus per run (from `engine/scraper.rs::config_run`, which
both the cron scheduler and a manual "Run" flow through):

- `shared:scrape.<configId>.changed` — fired when a run detects **new or changed**
  records (silent on clean no-op runs). Payload: `{ pipelineId, name, dataset,
  new, changed, unchanged, sampleKeys[], status }`.
- `shared:scrape.<configId>.error` — fired when a run **fails** to fetch/extract.
  Payload: `{ pipelineId, name, dataset, error, status }`.

`<configId>` (a UUID) namespaces the events so pipelines never collide (canonical
matching preserves `:`). On **save**, each pipeline registers its two feeds in
`shared_event_catalog` (category `scraper`) and auto-subscribes them, so they
appear as **Signal cards in Chain Studio** exactly like Marketplace feeds — arm a
feed + target persona and the commit path writes an `event_listener` trigger on
`shared:scrape.<configId>.<polarity>`. On **delete** the feeds are removed;
`reconcile_signal_feeds` re-registers feeds for any pre-existing/seeded pipeline at
startup. A persona reacting to a scrape Signal pulls the records with the
`query_dataset` MCP tool (the one scraper tool kept after the connector pivot).

## Trigger editor mechanics

`sub_triggers` contains the reusable trigger list/detail/editing components:

- `TriggerAddForm`, `TriggerTypeSelector`, and config components create typed trigger configs.
- Config families include webhook, schedule, polling, file watcher, event listener, clipboard, app focus, and composite triggers.
- **Who can wake a webhook trigger (2026-12-08).** A signed GitHub/GitLab delivery wakes the
  agent only if its author passes `decide_author` (`src-tauri/src/engine/webhook.rs`), which
  reads `allowed_authors` from the trigger config. Absent (the default) = only the account that
  owns the repository or project; `["*"]` = anyone; a list of logins = exactly those; an empty
  list `[]` = nobody. A delivery that names no author is not gated. The trigger detail's
  "Who can wake it" control (`AuthorPolicyField` in `configs/WebhookConfig.tsx`) reads and
  writes that key over the raw config, so every other key survives the edit. A denied delivery
  is answered 202 (no retry) and shows in the Request inspector as "not run", counted in its
  header. Smee and cloud-relay deliveries are NOT author-gated yet (see the 2026-12-08 builder
  report: the smee relay has no place to store an allowlist without a migration, and the cloud
  relay never receives the delivery body).
- **One vocabulary (2026-08-17).** The ten trigger types are declared once, in Rust,
  as `personas_core::models::TriggerKind`. Everything derives from it: the door
  validator (`VALID_TRIGGER_TYPES`), the SQL `CHECK` on
  `persona_triggers.trigger_type` (substituted into the base schema at bootstrap
  from `TriggerKind::sql_check_list()`), and the client menu — `TRIGGER_TYPE_OPTIONS`
  is *generated* from the ts-rs-exported `TriggerKind` union, and the icon /
  copy / i18n-key records are `satisfies Record<TriggerKind, …>`, so a type
  added in Rust will not compile on the client until it has a label, an icon and
  a config panel. **Before this, the `CHECK` admitted six while the menu offered
  ten**, so `file_watcher`, `clipboard`, `app_focus` and `composite` triggers —
  including all six one-click quick templates — could not be saved on any
  install and failed with an unactionable "Something went wrong." All ten are
  now storable, and the engine loops that dispatch them
  (`engine/src/{file_watcher,clipboard_monitor,app_focus}.rs`,
  `src/engine/composite.rs`) finally receive rows.
- **A trigger is armed at creation, or refused with a reason.** `triggers::create`
  computes `next_trigger_at` and, for the two clock-driven types (`schedule`,
  `polling`), **refuses** rather than storing a row that would be invisible to
  `get_due` forever. The refusal names what is wrong — a missing cron/interval,
  a timezone that is not an IANA zone name — and the error registry renders it.
  The same check runs on update, so a working schedule cannot be edited into a
  dead one. Template adoption, build-session promotion, n8n import and bundle
  import all arm their triggers the same way.
- **The polling form writes `url`.** It used to write `endpoint`, which the
  poller does not read — the URL validated, the Test tab reported "Reachable",
  the row showed the hostname, and nothing was ever fetched. The URL field is
  now always shown, including when a credential event is selected.
- **A trigger row can say it will never fire.** Alongside `Sleeping` (outside
  its active window), the row shows **Not scheduled** for a clock-driven trigger
  with no next run time. The arm badge reads the `status` column — the one both
  dispatch predicates (`get_due`, `get_enabled_by_type`) read — rather than
  `enabled`, which neither reads.
- `NlTriggerInput` and `nlTriggerParser.ts` translate natural-language schedule text into structured trigger config.
- `TriggerSchedulePreview` makes schedule timing visible before save.
- `TriggerExecutionHistory` links a trigger back to executions it caused.
- `DryRunResultView` displays backend dry-run feedback.

## Delivery & hygiene (2026-07)

- **Push dispatch:** a CDC insert on `persona_events` wakes the event→execution dispatch loop immediately (`engine/subscription.rs` wake signal); the 2s/10s poll remains only as a degraded-mode heartbeat, so trigger latency is sub-second and bursts drain without the old 50-events-per-tick ceiling. CDC delivery itself counts drops observably and replays rows written during the startup warm-up window (and now decrypts encrypted payloads before emitting).
- **Event-type vocabulary:** `publish_event` validates the free-form `event_type` against a known-type registry (`engine/event_vocabulary.rs`) — unknown types log a warning with the nearest canonical suggestion (never rejected), and the Events page type filter is fed from the registry (`list_known_event_types`) instead of only the loaded rows.
- **Retention & dead triggers:** cleanup is count-bounded (`event_retention_max_count`, default 10,000 — terminal rows only; DLQ and pending rows exempt) on top of the 30-day age sweep, and the Events header shows an "N skipped" pill (from `get_event_skipped_stats`) so events that fire with no matching subscriber — dead triggers — are visible instead of silently marked Skipped.
- **SLA breach events:** the reliability monitor (`engine/sla_breach.rs`) publishes `sla.breach.opened` / `sla.breach.recovered` onto the bus from the execution-completion path (`source_type = "sla_monitor"`, broadcast — not targeted at a persona). Zero-config, conservative fixed thresholds (≥ 5 consecutive failures, or < 50% success over ≥ 5 decided runs; recovery at 75% with hysteresis); durable per-persona episode dedup (`sla_breach_episodes`) means exactly one enter-event and one recovery per episode. See [overview → SLA breach events](../overview/README.md#sla-breach-events-zero-config). The payload (`SlaBreachEventPayload`) carries `personaId` + reason + streak/rate for healing.

- **Scheduler reliability events:** the scheduler emits two informational (never listener-matched, so they never spawn an execution) bus events, both registered in the vocabulary and given feed labels: `schedule.missed.offline` (scheduled slots discarded while the app was offline — carries `missed_count`) and `schedule.skipped.overlap` (a due fire skipped because a previous run from the same trigger was still active). See [execution → entry points](../execution/01-entry-points.md#schedule-cron) for the full schedule-reliability behaviour (missed-runs badge, overlap skip, lost-fire healing issues, invalid-timezone reason).

### Why an event did not run (2026-08)

Every event that reaches the bus and does *not* start an execution now records **why**, as a machine token in
`persona_events.error_message` (an existing column — no migration). The dispatch loop accumulates tokens per event
(`EventGateReason` / `EventGateLedger` in `src-tauri/src/engine/background/event_bus.rs`) and writes them comma-joined at the terminal status
write. Tokens are language-agnostic and resolved for display through `tokenLabel(t, 'event_reason', …)`; Rust never
emits display English.

| Token | Meaning |
| --- | --- |
| `no_subscriber` | Nothing matched the event |
| `approval_held` | The trigger is in `approval` mode; the fire is queued in `pending_trigger_fires` |
| `persona_disabled` | The matched persona's Active switch is off |
| `handoff_target_disabled` | A targeted handoff's destination persona is off |
| `cross_team_blocked` | A wildcard match was refused across a team boundary |
| `cascade_guard` | That persona/use-case was already running |
| `dry_run` | The trigger is in `dry_run` mode, so the fire was simulated |
| `stuck_reclaimed` / `stuck_retry_exhausted` | Written by the stuck-event reaper below |

The reason renders as a **Reason** column in the Live Stream tab and in the Dead Letter tab (list + grouped + detail
modal). Rows written before this shipped have no reason and render honestly as **Unknown** with a tooltip saying so —
never a fabricated reason.

Two real defects were fixed while wiring this: the approval-hold branch previously `continue`d out of the dispatch
loop **without writing any terminal status**, stranding the event in `processing` forever; and the stalled-handoff
dead-letter went through `update_status`, whose `can_transition_to` table has **no `Processing → DeadLetter` edge**, so
that write always failed validation, was swallowed by a `let _ =`, and stranded the row *while the UI was told
"dead_letter"*. Terminal dead-lettering from `processing` now goes through a guarded `dead_letter_from_processing`.

### Stuck-event reaper (2026-08)

`claim_pending` flips events `pending → processing` atomically, but nothing used to return a row whose tick died
mid-flight — and retention deliberately exempts `processing` as in-flight, so such a row was never delivered, never
retried, never pruned, and absent from both the pending and dead-letter counts.

A reaper now runs inside `event_bus_tick` (reusing that loop's leadership gate and panic boundary rather than spawning
its own task). `persona_events` has **no claim timestamp**, and `created_at` is not a proxy — a backlog claimed at boot
is hours "old" the instant it is claimed — so an age heuristic would be wrong, and would also yank in-flight rows
belonging to the **headless daemon**, a separate process claiming from the same table. Instead a row must be seen in
**two consecutive snapshots** of the processing set before it is reaped (so the first pass after boot observes only).
Reaped rows return to `pending`, or dead-letter with `stuck_retry_exhausted` if retries are spent. Interval:
`STUCK_EVENT_REAP_INTERVAL` (300s). Observable as the cumulative `SchedulerStats.events_reaped`, plus a `tracing::warn!`
per non-empty pass split by redelivered / dead-lettered / raced.

### Approval mode is now reachable end to end (2026-08)

A trigger's `unattended_mode` (`auto` | `dry_run` | `approval`) is set from `UnattendedModeSection` in the trigger
detail drawer. Until 2026-08 there was no way to *release* a fire the `approval` mode held: the approvals panel existed
but its only importer was an orphaned `TriggerList.tsx` with zero importers of its own, so held fires accumulated in
`pending_trigger_fires` with no UI. The panel is now mounted in two places — persona-scoped inside `TriggerConfig`, and
workspace-wide above the tabs on the Events page — backed by a shared `usePendingTriggerFires` hook (20s poll), with
rows showing trigger type and age and a header badge that collapses at zero. The orphaned `TriggerList.tsx` was
deleted.

## Backend command surface

| Family | Commands |
| --- | --- |
| Event log | `list_events`, `list_events_in_range`, `search_events`, `publish_event`, `list_known_event_types`, `get_event_skipped_stats` |
| Subscriptions | `list_subscriptions`, `list_all_subscriptions`, `create_subscription`, `update_subscription`, `delete_subscription` |
| Testing | `test_event_flow`, `seed_mock_event` |
| Dead letters | `list_dead_letter_events`, `count_dead_letter_events`, `retry_dead_letter_event`, `discard_dead_letter_event`, `bulk_retry_dead_letter_events`, `bulk_discard_dead_letter_events`, `get_dead_letter_config` |
| Shared events | `shared_events_browse_catalog`, `shared_events_refresh_catalog`, `shared_events_subscribe`, `shared_events_unsubscribe`, `shared_events_list_subscriptions` |
| Outbound webhooks | `list_notification_subscriptions`, `get_notification_subscription`, `create_notification_subscription`, `update_notification_subscription`, `delete_notification_subscription`, `test_notification_subscription` |
| Scheduler/triggers | `src-tauri/src/commands/execution/scheduler.rs`, trigger APIs under `src/api/pipeline/triggers` |

## Data flow

1. A source publishes an event, either directly (`publish_event`) or through a domain side effect such as Drive file changes.
2. Communication repositories persist the event and expose it to logs/search.
3. The execution engine/scheduler evaluates trigger and subscription matches.
4. Matching persona triggers enqueue executions or route into chain/composite logic.
5. Failures move into dead-letter handling after retry limits. A **targeted handoff to a disabled persona** dead-letters *immediately* (no retries) with reason "target persona disabled — cascade stalled here", so a stalled team chain surfaces in the Dead Letter Queue (and is replayable once the persona is re-enabled) instead of looking delivered (UAT F-TEAM-STALL-INVISIBLE).

## Outbound webhook notifications

A separate dispatcher (`src-tauri/src/engine/webhook_notifier.rs`) routes the same `persona_events` stream out to user-configured HTTP endpoints — Slack incoming webhooks, Discord channel webhooks, Microsoft Teams incoming webhooks, or a generic JSON POST. Each subscription declares one or more event-type patterns (`execution.finished`, `healing.*`, or the wildcard `*`); the dispatcher polls events on a 5s tick, matches them against enabled subscriptions, renders a Mustache-style template against the event payload, and POSTs the provider-shaped body via `SSRF_SAFE_HTTP`. A single-row watermark in `notification_dispatch_watermark` keeps deliveries idempotent across restarts. The configuration UI lives under Settings → Notifications (`src/features/settings/sub_notifications/components/WebhookSubscriptionsPanel.tsx`); the four `*-webhook` connectors in the vault catalog hand-roll the URL credential for credential-backed subscriptions.

## Discord inbound polling

`src-tauri/src/engine/discord_poller.rs` is the mirror of `webhook_notifier` for the receive side. A 5s background tick scans every enabled persona whose `notification_channels` contains at least one `type: "discord"` entry with `config.pollInbound == true` and `config.channelId` set, then for each such (persona, channel) it:

1. Reads the per-(persona, channel) cursor from `discord_poll_state` (`last_message_id`).
2. Fetches `GET https://discord.com/api/v10/channels/{id}/messages?after={cursor}&limit=50` using the Bot token from the persona's Discord credential.
3. Skips messages from bots (`author.bot == true`) and messages we've already logged in `discord_inbound_messages` (PRIMARY KEY on `message_id`), then for each new message fires `commands::execution::executions::execute_persona_inner` with `input_data = { source: "discord", channelId, messageId, author, content, timestamp }` and `idempotency_key = "discord:{channel_id}:{message_id}"`.
4. Advances the cursor to the newest message id seen, even when the only new message was a bot's own — so the loop can't get stuck behind its own replies.

A second pass within the same tick scans `discord_inbound_messages` for rows whose execution is finished but `replied_message_id IS NULL`, extracts the user-facing reply from the execution's `output_data`, and POSTs it back to the same channel via `POST /channels/{id}/messages` with a `message_reference` to the originating message.

Reply extraction understands the **persona dispatch protocol**: a persona with notification channels emits standalone JSON blocks (`{"user_message": {...}}`, `{"agent_memory": {...}}`, `{"emit_event": {...}}`, `{"outcome_assessment": {...}}`) interleaved with prose. The poller walks every brace-delimited JSON object in the output and posts only `user_message.content` — the meta-narration and the other protocol blocks are dropped. It falls back to legacy envelope keys (`reply`/`message`/`text`/`content`) and finally the raw output, so a persona that just prints plain text still works. Replies are truncated to ~1990 chars with a `… (truncated)` marker so Claude's longer answers don't 400 the post. Failures land in the row's `error` column so a stuck delivery surfaces in inspection without blocking subsequent messages.

If the bot reads a channel but every user message comes back with empty `content`, the poller logs a warning naming the **Message Content Intent** — a privileged intent that must be enabled in the Discord Developer Portal (Application → Bot → Privileged Gateway Intents), without which Discord strips message text from REST responses.

Why polling, not Gateway WebSocket: Gateway is the right long-term answer, but polling is enough for the 1:1 test-channel use case the feature ships with, has no external dependency beyond the bot-token credential already in the vault, and survives restarts trivially via the persisted cursor. The upgrade path is to swap `fetch_new_messages` for a WSS consumer that pushes onto the same dispatch path.

## Slack inbound polling

`src-tauri/src/engine/slack_poller.rs` is the Slack analogue of the Discord poller above; both share the dispatch-protocol reply extractor in `src-tauri/src/engine/channel_reply.rs`. A 5s background tick scans every enabled persona whose `notification_channels` contains at least one `type: "slack"` entry with `config.pollInbound == true` and a channel id (`config.channel` — the key the messaging picker writes; `channelId`/`channel_id` are also accepted), then for each such (persona, channel) it:

1. Reads the per-(persona, channel) cursor from `slack_poll_state` (`last_ts`).
2. Fetches `GET https://slack.com/api/conversations.history?channel={id}&oldest={cursor}&inclusive=false&limit=50` using the Bot token from the persona's Slack credential. Slack returns HTTP 200 with `{"ok":false,"error":"..."}` for most failures, so the poller checks the `ok` field and surfaces `not_in_channel` / `missing_scope` with a hint to invite the bot and grant `channels:history` / `groups:history`.
3. Skips messages authored by a bot (any `bot_id` — which includes the persona's own replies) and Slack system events (any `subtype`), plus messages already logged in `slack_inbound_messages` (composite PRIMARY KEY on `(channel_id, message_ts)`), then for each new message fires `execute_persona_inner` with `input_data = { source: "slack", channelId, messageId, author, content, timestamp }` and `idempotency_key = "slack:{channel_id}:{message_ts}"`.
4. Advances the cursor to the newest `ts` seen (compared numerically, not lexically), even when the only new message was a bot's own — so the loop can't get stuck behind its own replies.

A second pass within the same tick scans `slack_inbound_messages` for rows whose execution is finished but `replied_message_ts IS NULL`, extracts the user-facing reply via the shared `channel_reply::build_reply_text`, and POSTs it back via `POST https://slack.com/api/chat.postMessage` with `thread_ts` set to the originating message's thread root — so replies land in-thread. Replies are truncated to ~39000 chars (Slack's `text` ceiling) with a `… (truncated)` marker; failures land in the row's `error` column so a stuck delivery surfaces in inspection without blocking subsequent messages.

The bot must be a **member of the channel** for `conversations.history` to return messages (otherwise `not_in_channel`). Real-Time Search of private channels and DMs (a later phase) needs a user token (`xoxp`) rather than the bot token — the Slack connector exposes an optional `user_token` field for that. Why polling, not the Events API / Socket Mode: same trade-off as Discord — polling needs no inbound HTTP endpoint, reuses the bot-token credential already in the vault, and survives restarts via the persisted cursor; the realtime upgrade swaps `fetch_new_messages` for an Events / Socket Mode consumer on the same dispatch path.

For deeper routing design details, see [event-routing.md](event-routing.md).
