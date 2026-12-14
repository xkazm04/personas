/**
 * Lifecycle hook orchestrating the post-build test/approve/reject/refine/promote flow.
 *
 * After the matrix build reaches draft_ready, this hook handles:
 *   1. Starting a test via testBuildDraft. Credential-backed tools are executed
 *      against live APIs with real credentials; built-in platform tools
 *      (database, messaging, file, vector-db, CLI-native web) are marked
 *      available-at-runtime WITHOUT a live call — they are not exercised here,
 *      so their result is "available", not "verified".
 *   2. Listening for streaming per-tool test results via Tauri events
 *   3. Promoting a tested draft to production (credential coverage + updatePersona)
 *   4. Rejecting a test and returning to draft_ready for refinement
 *   5. Refining: sending feedback through the build session conversation
 */
import { useCallback, useEffect, useRef } from "react";
import { useTranslation, interpolate as tx } from "@/i18n/useTranslation";
import { listen } from "@tauri-apps/api/event";
import { EventName } from "@/lib/eventRegistry";
import { answerBuildQuestion, cancelBuildSession, promoteBuildDraft, testBuildDraft } from "@/api/agents/buildSession";
import { sendAppNotification } from "@/api/system/system";
import { extractMessage, silentCatch, toastCatch } from "@/lib/silentCatch";
import { useSystemStore } from "@/stores/systemStore";
import {
  updatePersona,
  buildUpdateInput,
  getPersona,
} from "@/api/agents/personas";
import {
  derivePromoteReceipt,
  promoteFailedReceipt,
  type PromoteReceipt,
  type PromotedPersonaReadiness,
} from "./promoteReceipt";
import type { PromoteBuildResult, ToolTestResult } from "@/lib/types/buildTypes";
// Deep module import ON PURPOSE: the personaCore barrel also exports the codex
// React components + the archetype API hook; this pure module keeps the promote
// path's import graph free of them.
import {
  composeManifestSeed,
  composeModelProfilePatch,
  extractDesignSeed,
  type PersonaCoreLaunchSnapshot,
} from "@/features/agents/sub_glyph/personaCore/composeCoreProfile";
import { getPersonaManifest } from "@/api/agents/personaBrain";
import { useAgentStore } from "@/stores/agentStore";
import { createLogger } from "@/lib/log";

const logger = createLogger("matrix-lifecycle");

// ---------------------------------------------------------------------------
// Types
// ---------------------------------------------------------------------------

interface UseLifecycleOptions {
  personaId: string | null;
  /** Callback to start a new build session (from useBuild.handleGenerate). */
  handleGenerate?: (intent: string, overridePersonaId?: string) => Promise<void>;
  /** Persona Core Codex → typed runtime Core (seam b). Read-and-clear accessor
   *  for the codex snapshot the build layout (Sheet · Cinema) captured at
   *  Launch; `handlePromote` consumes it once and composes it into
   *  `personas.core_profile`. Absent (template adoption) means the Rust
   *  promote stamp's own source stands unchanged. */
  consumeCoreSnapshot?: () => PersonaCoreLaunchSnapshot | null;
}

interface ToolTestEventPayload {
  session_id: string;
  tool_name: string;
  status: string;
  http_status?: number;
  latency_ms?: number;
  error?: string;
  connector?: string;
  tested: number;
  total: number;
}

export interface PromoteResult {
  success: boolean;
  triggersCreated: number;
  toolsCreated: number;
  connectorsNeedingSetup: string[];
  entityErrors: Array<{ entity_type: string; entity_name: string; error: string }>;
  /** What the surface should do next (see promoteReceipt.ts). `null` when a
   *  guard refused the call before anything was attempted. */
  receipt: PromoteReceipt | null;
}

/** Read the promoted persona's runtime-verified readiness columns back.
 *  A failed read yields null, which the receipt treats as today's "ready". */
async function readPromotedReadiness(personaId: string): Promise<PromotedPersonaReadiness | null> {
  try {
    const persona = await getPersona(personaId);
    return { setupStatus: persona.setup_status, setupDetail: persona.setup_detail };
  } catch (err) {
    silentCatch("lifecycle:promote:readReadiness")(err);
    return null;
  }
}

// ---------------------------------------------------------------------------
// Hook
// ---------------------------------------------------------------------------

export function useLifecycle({
  personaId,
  consumeCoreSnapshot,
}: UseLifecycleOptions) {
  // OS notifications leave the app for good, so their copy is resolved from the
  // latest catalog at send time. Callbacks read it through a ref and stay stable.
  const { t } = useTranslation();
  const copyRef = useRef(t.agents.lifecycle_notify);
  copyRef.current = t.agents.lifecycle_notify;

  // -- Read build slice state from Zustand selectors -------------------------

  const buildPhase = useAgentStore((s) => s.buildPhase);
  const buildTestPassed = useAgentStore((s) => s.buildTestPassed);
  const buildTestError = useAgentStore((s) => s.buildTestError);
  const buildTestOutputLines = useAgentStore((s) => s.buildTestOutputLines);
  const buildToolTestResults = useAgentStore((s) => s.buildToolTestResults);
  const buildTestSummary = useAgentStore((s) => s.buildTestSummary);
  const buildTestConnectors = useAgentStore((s) => s.buildTestConnectors);

  // -- Event listeners for per-tool test results ----------------------------

  useEffect(() => {
    let unlisten: (() => void) | null = null;
    let cancelled = false;

    async function setup() {
      const stop = await listen<ToolTestEventPayload>(
        EventName.BUILD_TEST_TOOL_RESULT,
        (event) => {
          if (cancelled) return;
          const store = useAgentStore.getState();
          if (!store.buildSessionId || event.payload.session_id !== store.buildSessionId) return;

          const result: ToolTestResult = {
            tool_name: event.payload.tool_name,
            status: event.payload.status as ToolTestResult["status"],
            http_status: event.payload.http_status,
            latency_ms: event.payload.latency_ms,
            error: event.payload.error,
            connector: event.payload.connector,
          };
          store.appendToolTestResult(result);
          const marker =
            result.status === "passed" ? "PASS"
            : result.status === "skipped" ? "SKIP"
            // Never called — logging it as FAIL would blame a tool that may be
            // perfectly fine, and logging it as PASS is the lie this whole
            // path exists to remove.
            : result.status === "unverified" ? "UNVERIFIED"
            : "FAIL";
          store.appendTestOutput(
            `${marker} ${result.tool_name}${result.http_status ? ` (${result.http_status})` : ""}${result.latency_ms ? ` ${result.latency_ms}ms` : ""}`
          );
        },
      );
      // Unmounted while `listen` was still resolving: the cleanup below ran
      // with nothing to detach, so detach here or the channel leaks for the
      // session (StrictMode's double mount does exactly this every time).
      if (cancelled) stop();
      else unlisten = stop;
    }

    setup().catch(silentCatch("lifecycle:listenToolResults"));
    return () => { cancelled = true; unlisten?.(); };
  }, []);

  // -- handleStartTest -------------------------------------------------------
  // Calls testBuildDraft: credential-backed tools run against real APIs; built-in
  // platform tools are reported available-at-runtime, not executed (see docblock).

  const handleStartTest = useCallback(async () => {
    // Always read fresh from the store — closure `personaId` can be stale
    // when the component remounts (React Suspense / lazy) while the Zustand
    // store already holds the correct ids from the running session.
    const state = useAgentStore.getState();
    if (state.buildPhase !== "draft_ready" && state.buildPhase !== "test_complete") return;


    const effectivePersonaId = state.buildPersonaId || personaId;
    const sessionId = state.buildSessionId;

    if (!sessionId || !effectivePersonaId) {
      logger.warn("Cannot start test: missing sessionId or personaId",
        { sessionId, storePersonaId: state.buildPersonaId, closurePersonaId: personaId, buildPhase: state.buildPhase });
      return;
    }

    // Optimistic: transition to testing immediately
    const testId = `test_${Date.now()}`;
    useAgentStore.getState().handleStartTest(testId);

    try {
      const report = await testBuildDraft(sessionId, effectivePersonaId);

      // Store full results, summary, and connector resolution
      const store = useAgentStore.getState();
      store.setToolTestResults(report.results);
      if (report.summary) store.setTestSummary(report.summary);
      if (report.connectors_resolved) store.setTestConnectors(report.connectors_resolved);

      // All passed = no failures, nothing unverified, AND at least one tool
      // actually passed. Skipped tools (e.g. missing credentials) are NOT
      // tested, so a draft whose tools were all skipped must not read as
      // "passed / ready to promote" — and neither must one whose tools were
      // counted but never called. `unverified` is what the backend's promote
      // gate holds on (oneshot.rs::evaluate_promote_gate); showing a green
      // "Approve and promote" over a held build would put the two decision
      // centres back out of step.
      const unverified = report.tools_unverified ?? 0;
      const allPassed = report.tools_failed === 0 && unverified === 0 && report.tools_passed > 0;
      const c = copyRef.current;
      const unverifiedPart = unverified > 0 ? [tx(c.sum_unverified, { count: unverified })] : [];
      const summary = (report.tools_failed === 0
        ? [
            tx(c.sum_passed, { count: report.tools_passed }),
            ...(report.tools_skipped > 0 ? [tx(c.sum_skipped, { count: report.tools_skipped })] : []),
            ...unverifiedPart,
          ]
        : [
            tx(c.sum_passed_of, { passed: report.tools_passed, tested: report.tools_tested }),
            tx(c.sum_failed, { count: report.tools_failed }),
            ...unverifiedPart,
            ...(report.credential_issues.length > 0 ? [tx(c.sum_credential_issues, { count: report.credential_issues.length })] : []),
          ]
      ).join(', ');
      store.handleTestComplete(allPassed, summary);
      sendAppNotification(
        allPassed ? c.test_passed_title : c.test_complete_title,
        allPassed ? tx(c.test_all_passed_body, { count: report.tools_passed }) : summary,
      ).catch(silentCatch("lifecycle:testComplete"));
    } catch (err) {
      // IPC rejects with an AppError object, not an Error: reading `.message`
      // off `instanceof Error` dropped every backend reason for a fixed string.
      const message = extractMessage(err) || copyRef.current.test_failed_fallback;
      useAgentStore.getState().handleTestFailed(message);
      sendAppNotification(copyRef.current.test_failed_title, message).catch(silentCatch("lifecycle:testFailed"));
    }
  }, [personaId]);

  // -- handleRefine -----------------------------------------------------------
  // Sends a _refine message through the build session conversation

  const handleRefine = useCallback(
    // Resolves `true` once the refine was sent, `false` when it was not (wrong
    // phase, or the send failed and was toasted). A composer that cleared its
    // text on Send uses the `false` to put the user's feedback back.
    async (feedback: string): Promise<boolean> => {
      const state = useAgentStore.getState();
      if (state.buildPhase !== "draft_ready" && state.buildPhase !== "test_complete") return false;

      const sessionId = state.buildSessionId;
      if (!sessionId) return false;

      // Reset test state before refining
      useAgentStore.getState().handleRejectTest();

      try {
        await answerBuildQuestion(sessionId, "_refine", feedback);
        return true;
      } catch (err) {
        logger.error("Refinement failed", { error: err });
        toastCatch("lifecycle:refine")(err);
        return false;
      }
    },
    [],
  );

  // -- handlePromote ----------------------------------------------------------

  /**
   * Promote the current draft to a live persona.
   *
   * @param options.force  When true, bypass the `buildTestPassed === true`
   *                       guard and promote regardless of test outcome.
   *                       Used by the "Approve Anyway" flow when tests were
   *                       skipped / partially failed but the user wants to
   *                       proceed (e.g. missing credentials, connector gaps).
   */
  // Double-submit guard. The phase stays `test_complete` for the whole promote
  // round-trip (it flips to `promoted` only after the IPC resolves), so the
  // phase guard below cannot stop a second click; this ref can, synchronously.
  const promoteInFlightRef = useRef(false);

  const handlePromote = useCallback(async (options?: { force?: boolean }): Promise<PromoteResult> => {
    const force = options?.force ?? false;
    const state = useAgentStore.getState();
    const emptyResult: PromoteResult = {
      success: false,
      triggersCreated: 0,
      toolsCreated: 0,
      connectorsNeedingSetup: [],
      entityErrors: [],
      receipt: null,
    };

    if (promoteInFlightRef.current) {
      return { ...emptyResult, receipt: { kind: "in_flight" } };
    }

    // Guard: must be in test_complete phase. Test result check is skipped
    // when force=true so users can promote after skipped/failed tests.
    if (state.buildPhase !== "test_complete") {
      return emptyResult;
    }
    if (!force && state.buildTestPassed !== true) {
      return emptyResult;
    }

    const effectivePid = personaId || state.buildPersonaId;
    if (!effectivePid) {
      return emptyResult;
    }

    const sessionId = state.buildSessionId;
    if (!sessionId) {
      return emptyResult;
    }

    promoteInFlightRef.current = true;
    try {
      const agentIR = state.buildDraft as Record<string, unknown> | null;
      // Check for rich draft data OR the presence of a build session (which stores
      // agent_ir on the Rust side even when buildDraft is null in the frontend).
      // Template adoptions via bridge don't populate buildDraft but DO create
      // a session with agent_ir — the Rust promote reads from agent_ir directly.
      const hasRichDraft = agentIR?.system_prompt || agentIR?.tools || agentIR?.triggers
        || agentIR?.structured_prompt || agentIR?.suggested_tools || agentIR?.suggested_triggers
        || sessionId;  // Always use Rust promote path when a session exists

      if (hasRichDraft) {
        // A-grade Phase 5b: read the active session's user-driven
        // capability exclusions and pass them through. Empty list /
        // missing session falls through to "promote everything".
        const excluded = state.activeBuildSessionId
          ? state.buildSessions[state.activeBuildSessionId]?.excludedCapabilityIds ?? []
          : [];
        // New path: use atomic promote that creates entities from agent_ir
        const result: PromoteBuildResult = await promoteBuildDraft(
          sessionId,
          effectivePid,
          excluded.length > 0 ? excluded : undefined,
        );

        // Persona Core Codex → MANIFEST SEED PROSE (seam b). This is
        // deterministic ordering, not a race: `promote_build_draft` runs its
        // seed-if-absent `core_profile` stamp (build_sessions.rs "Design D",
        // write-if-null) inside the command body BEFORE returning, so this
        // explicit update always lands after the stamp and wins — and the
        // stamp's guard can never resurrect the seeded value. When no snapshot
        // exists (codex untouched; adoption flow),
        // the stamp source stands unchanged. Best-effort: a failed update
        // leaves the seeded core in place, so the persona is never core-less.
        //
        // The `getPersonaManifest` call that follows is NOT a read — it is the
        // seeder's only door. `core_profile` is the manifest MIRROR now, and
        // the codex's prose reaches the persona's `# Mandate` / `# Boundaries`
        // only when `manifest::ensure` folds it in. Without this call the JSON
        // sits in the column until someone opens the Manifest tab, and the
        // prompt's `## Manifest` section skips it in the meantime (a
        // prose-only blob no longer deserializes as the legacy `PersonaCore`,
        // whose dial fields are still required). Best-effort, same as above.
        const coreSnapshot = consumeCoreSnapshot?.() ?? null;
        if (coreSnapshot) {
          const composed = composeManifestSeed(
            coreSnapshot.state,
            coreSnapshot.archetype,
            extractDesignSeed(agentIR),
          );
          if (composed) {
            await updatePersona(
              effectivePid,
              buildUpdateInput({ core_profile: JSON.stringify(composed) }),
            )
              .then(() => getPersonaManifest(effectivePid))
              .catch(silentCatch("lifecycle:codexManifestSeed"));
          }

          // Model tier + reasoning effort → `model_profile`. The intent line
          // only asks the build to design for the tier; the build sets
          // `model_profile` solely from a single use case's `model_override`,
          // so without this write the pick did not stick. Read after promote
          // (its solo-use-case seed has landed) so the merge keeps the rest of
          // that profile; an untouched core writes nothing. Same SwitchModel
          // op the editor's model picker uses. Best-effort, as above.
          await getPersona(effectivePid)
            .then(async (persona) => {
              const profile = composeModelProfilePatch(coreSnapshot.state, persona.model_profile);
              if (profile === null) return;
              await useAgentStore
                .getState()
                .applyPersonaOp(effectivePid, { kind: "SwitchModel", model_profile: profile });
            })
            .catch(silentCatch("lifecycle:codexModelProfile"));
        }

        // Readiness receipt: read the persona's runtime-verified setup columns
        // BEFORE flipping the phase, so the surface holds the receipt by the
        // time `promoted` arms its auto-redirect timer. `promote_build_draft`
        // has already run the connector-readiness resolver and the
        // verification run, so these columns are final for this promote.
        const receipt = derivePromoteReceipt(await readPromotedReadiness(effectivePid));

        // Transition to promoted
        useAgentStore.getState().handleBuildSessionStatus({
          type: "session_status",
          session_id: sessionId,
          phase: "promoted",
          resolved_count: 8,
          total_count: 8,
        });

        // Be honest about readiness. Claiming "ready to use" while a persona is
        // being marked needs_credentials is the exact silent failure a
        // non-technical founder gets burned by (UAT 2026-07-20: promoted "ready
        // to use", then the agent had no way into Gmail). Name what's
        // outstanding instead, from the verified blockers: the promote JSON's
        // `connectors_needing_setup` is an IR pre-filter that also lists
        // connectors which are already connected. The OS notification stays
        // for a backgrounded window; the in-app receipt is the primary channel.
        const needsSetup = receipt.kind === "needs_setup" ? receipt.connectors : [];
        const unverified = receipt.kind === "needs_setup" && receipt.unverified;
        const entityErrors = result.entity_errors ?? [];
        if (receipt.kind === "needs_setup" || entityErrors.length > 0) {
          const c = copyRef.current;
          const parts: string[] = [];
          if (needsSetup.length > 0) {
            parts.push(
              tx(needsSetup.length === 1 ? c.promoted_connect_one : c.promoted_connect_other, {
                count: needsSetup.length,
                names: needsSetup.join(', '),
              }),
            );
          }
          if (unverified) {
            parts.push(c.promoted_unverified);
          }
          if (entityErrors.length > 0) {
            parts.push(
              tx(entityErrors.length === 1 ? c.promoted_items_one : c.promoted_items_other, {
                count: entityErrors.length,
                names: entityErrors.map((e) => e.entity_name).join(', '),
              }),
            );
          }
          sendAppNotification(c.promoted_setup_title, parts.join(' ')).catch(
            silentCatch('lifecycle:promoted-needs-setup'),
          );
        } else {
          sendAppNotification(copyRef.current.promoted_title, copyRef.current.promoted_body).catch(silentCatch("lifecycle:promoted"));
        }
        return {
          success: true,
          triggersCreated: result.triggers_created,
          toolsCreated: result.tools_created,
          connectorsNeedingSetup: result.connectors_needing_setup ?? [],
          entityErrors,
          receipt,
        };
      } else {
        // Fallback: old-format agent_ir without entities — just enable the persona
        const input = buildUpdateInput({
          enabled: true,
          design_context: JSON.stringify({
            credential_links: state.buildConnectorLinks,
          }),
          name: (agentIR?.name as string) ?? undefined,
          description: (agentIR?.description as string) ?? undefined,
        });

        await updatePersona(effectivePid, input);

        useAgentStore.getState().handleBuildSessionStatus({
          type: "session_status",
          session_id: sessionId,
          phase: "promoted",
          resolved_count: 8,
          total_count: 8,
        });

        sendAppNotification(copyRef.current.promoted_title, copyRef.current.promoted_body).catch(silentCatch("lifecycle:promoted"));
        return { ...emptyResult, success: true, receipt: { kind: "ready" } };
      }
    } catch (err) {
      // The backend's refusal (invalid transition, agent_ir null or
      // unparsable) is the receipt: the surface shows it with a Retry instead
      // of leaving a dead button. The phase stays `test_complete`.
      const receipt = promoteFailedReceipt(err);
      logger.error("handlePromote failed", {
        message: receipt.kind === "failed" ? receipt.message : "",
      });
      return { ...emptyResult, receipt };
    } finally {
      promoteInFlightRef.current = false;
    }
  }, [personaId, consumeCoreSnapshot]);

  // -- handleRejectTest ------------------------------------------------------
  //
  // Pre-2026-05-04: Reject just snapped the session phase back to
  // `draft_ready` so the user could retest. In practice users hit Reject
  // because they wanted to abandon the draft, not iterate on it — and the
  // draft kept showing in the sidebar's "Draft Builds" list with no obvious
  // way to dismiss it. The new flow fully discards: cancel server-side,
  // remove the session from the store, delete the placeholder persona row
  // (created at session start), and route the user back to All Agents.

  const handleRejectTest = useCallback(async () => {
    const state = useAgentStore.getState();
    const sessionId = state.buildSessionId;
    const personaIdToDelete = state.buildPersonaId;

    if (sessionId) {
      await cancelBuildSession(sessionId).catch(silentCatch("lifecycle:rejectTest:cancel"));
      state.removeBuildSession(sessionId);
    }
    if (personaIdToDelete) {
      // Build flow always creates a draft persona row up-front; deleting it
      // here keeps the personas list and the sidebar in sync. Failures are
      // silenced — the session is already gone from the UI; if the persona
      // row lingers the user can clean it up from the all-agents list.
      await state.deletePersona(personaIdToDelete).catch(silentCatch("lifecycle:rejectTest:deletePersona"));
    }
    useSystemStore.getState().setIsCreatingPersona(false);
    useSystemStore.getState().setAgentTab('all');
    state.selectPersona(null);
  }, []);

  // -- Return ----------------------------------------------------------------

  return {
    handleStartTest,
    handlePromote,
    handleRefine,
    handleRejectTest,
    buildTestPassed,
    buildTestError,
    buildTestOutputLines,
    buildToolTestResults,
    buildTestSummary,
    buildTestConnectors,
    isTesting: buildPhase === "testing",
    isTestComplete: buildPhase === "test_complete",
  };
}
