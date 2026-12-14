---
subject: pipeline-dag
evidence:
  - src-tauri/src/commands/teams/teams.rs              # run-start topo sort; cycle refusal with the cycle's member ids named; BEGIN IMMEDIATE single-run-per-graph guard
  - src-tauri/engine/src/automation_runner.rs          # external dispatch: SSRF-validated endpoint, auth resolved before the run record exists, run record brackets the wire, typed audit row
counter_evidence:
deviations:
  - w8-pipeline-dag   # anchor in docs/concepts/golden-path-deferred-fixes.md
  - w2-hitl-approval    # pipeline approval pending state in-memory; restart sweep fails running/awaiting_approval runs instead of resuming — anchor in docs/concepts/golden-path-deferred-fixes.md
  - w2-retry-backoff    # registered "retryable set omits 429" — 429 since added in code (2026-08-16); the Retry-After hint remains unread, so the residual stands
---

# Pipeline Dag - evidence

How this codebase measures against the [`pipeline-dag`](https://github.com/xkazm04/ai-registry) golden path. The standard lives in the registry; this file is the consumer-side layer and is edited here. Deviation anchors resolve in [golden-path-deferred-fixes.md](../concepts/golden-path-deferred-fixes.md).
