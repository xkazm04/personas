# Desktop memory plan

Measure the same release build, workspace and window size before and after each step.

1. Reduce frontend residency. Defer speculative imports and keep required listeners running.
2. Limit background workers. Bound idle process lifetimes and constrain new admissions without interrupting active turns.
3. Decouple startup from the WebView. Start the existing Rust scheduler in the tray and construct the configured main window on demand.
4. Measure the Windows process tree. Track private memory and working set separately, including WebView2 and worker descendants.

The targets are under 100 MiB in the tray before opening the window, under 250 MiB idle and under 400 MiB during navigation, measured without active agents. Track peak usage under load separately and compare post-run idle against the same starting state.

## Launch profiles

Quit the running instance before changing profiles. The release build uses a single instance. No preferences are overwritten.

| Launch | Effect |
|---|---|
| `personas-desktop.exe` | Standard startup and configured queue limits |
| `personas-desktop.exe --eco` | Open the desktop with demand loading and reduced worker concurrency |
| `personas-desktop.exe --eco-tray` | Run the same Eco engine and scheduler without creating the main WebView |

Click the tray icon or launch the release app again without `--eco-tray` to open the desktop. Once open, hiding preserves the current window and drafts. Quit ends the process. Tray startup does not destroy a working window, and the standalone daemon is not required.

Use tray startup for Rust-owned work such as scheduled runs. Until first open, React listeners are absent, including Fleet outbox ingestion, interactive prompts, keyboard shortcuts and UI notification delivery. Open the window before starting work that needs them. Use a normal launch for incoming share links.

## Resource policy

* Eco skips the speculative route and project warm-up. Hover and focus prefetch remain available. Onboarding, tours, the pinned player, search and notifications mount on demand. The palette loads recipes when opened and releases the local summaries on close. First use may take longer.
* Windows Eco requests compact V8 memory use unless the caller already set `WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS`. This hint is runtime-dependent and can increase garbage collection. Unfocused windows also request WebView2's low memory target where supported. Focus restores the normal target. Scripts keep running.
* Eco allows one normal Fleet admission and one persona execution at a time. Explicit Fleet overrides retain their semantics. Existing jobs continue. Interactive Athena uses the existing per-turn CLI path, so subsequent replies may take longer to start. Two idle MCP processes may remain warm. Both profiles sweep the 45-second MCP timeout on the three-second resource tick.
* The default Eco worker budget is 1536 MiB. Set `PERSONAS_ECO_WORKER_MIB` to a positive integer before launch to override it. The governor sums fresh process-tree RAM readings from tracked Fleet and persona runs. New execution admissions and Fleet promotions with dynamic budgets enabled pause at the budget and resume at 90% or lower, subject to the normal host checks. Samples older than 15 seconds expire. This is a soft admission limit. Sampling can lag, overlapping trees can overcount and untracked processes are outside the budget.

## Windows validation

Run the sampler against the desktop PID in a separate PowerShell session. It reads counters only.

```powershell
$desktop = Get-Process -Name personas-desktop
./scripts/perf/desktop-memory.ps1 -RootProcessId $desktop.Id -Samples 20 -IntervalSeconds 3
```

Compare `TreePrivateMiB` (resident private pages) across profiles. `TreeCommitMiB` includes nonresident private allocations. `TreeWorkingSetMiB` can count shared pages more than once. The sampler follows live parent links, so separately hosted services and reparented workers may be absent.

1. Start each profile with a separate empty `PERSONAS_DATA_DIR` and `WEBVIEW2_USER_DATA_FOLDER`. Check startup and settled idle separately. Confirm zero WebView processes before tray wake and the same host PID after opening.
2. With a populated test workspace, visit Home, Agents, Projects, Fleet and Settings twice. Check Ctrl+K, Escape, notifications, onboarding and the mini-player. Record peak and settled private memory.
3. Run representative local agents, then wait for the MCP timeout and the existing five-minute embedding idle interval on ML builds. Confirm queued work resumes and compare the final idle reading. Repeat on the packaged full build before treating these as release guarantees.
