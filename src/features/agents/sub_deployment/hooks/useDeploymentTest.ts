import { useState, useCallback, useRef, useEffect } from 'react';
import { getExecution } from '@/api/agents/executions';
import { cloudExecutePersona } from '@/api/system/cloud';
import { getActiveTranslations } from '@/i18n/useTranslation';
import { awaitExecutionResult } from './awaitExecutionResult';
import { extractMessage, silentCatch } from '@/lib/silentCatch';

export interface TestResult {
  status: 'pass' | 'fail';
  durationMs: number | null;
  /** `null` when the run's cost was never recorded — not the same as free. */
  costUsd: number | null;
  error?: string;
}

interface TestState {
  running: boolean;
  result: TestResult | null;
}

const DEFAULT_TEST_PROMPT = 'Hello, this is a deployment smoke test. Respond briefly to confirm you are operational.';
const RESULT_DISPLAY_MS = 15_000;

/**
 * Manages one-click test execution state keyed by deployment ID.
 *
 * The test runs THROUGH THE CLOUD ORCHESTRATOR (`cloud_execute_persona`), not
 * locally: a deployment's verdict must come from the deployment. That command
 * returns the id of a local execution row which its runner finalizes with the
 * cloud run's own status, error, duration and cost
 * (src-tauri/src/commands/infrastructure/cloud.rs, `run_cloud_execution` ->
 * `update_status_if_not_final`), so waiting on that row reads the cloud
 * outcome. A refusal (not connected, submission rejected) rejects the invoke
 * and lands as a fail carrying the orchestrator's reason.
 */
export function useDeploymentTest() {
  const [tests, setTests] = useState<Record<string, TestState>>({});
  const timers = useRef<Record<string, ReturnType<typeof setTimeout>>>({});
  const unmountedRef = useRef(false);
  // In-flight ids live in a ref (not read from `tests`) so runTest keeps one
  // identity and the double-fire guard holds even before a re-render lands.
  const runningRef = useRef<Set<string>>(new Set());

  // Walk all pending dismiss timers and clear them on unmount so stale
  // setTests calls don't fire on an unmounted hook (memory retention of
  // closure + test result map; React 19 silently no-ops the setState but
  // the timer still holds the closure until it fires).
  useEffect(() => {
    const timerMap = timers.current;
    unmountedRef.current = false;
    return () => {
      unmountedRef.current = true;
      for (const id of Object.keys(timerMap)) {
        clearTimeout(timerMap[id]);
        delete timerMap[id];
      }
    };
  }, []);

  const runTest = useCallback(async (deploymentId: string, personaId: string, prompt?: string) => {
    // Prevent double-fire
    if (runningRef.current.has(deploymentId)) return;
    runningRef.current.add(deploymentId);

    // Clear any previous dismiss timer
    if (timers.current[deploymentId]) {
      clearTimeout(timers.current[deploymentId]);
    }

    setTests((prev) => ({
      ...prev,
      [deploymentId]: { running: true, result: null },
    }));

    try {
      // `cloud_execute_persona` parses its input as JSON (a plain string is a
      // Validation error), so the prompt travels as a JSON object.
      const executionId = await cloudExecutePersona(
        personaId,
        JSON.stringify({ prompt: prompt || DEFAULT_TEST_PROMPT }),
      );
      if (unmountedRef.current) return;
      // The id names the run as submitted, not its outcome - wait for the
      // cloud runner to finalize it before calling it a pass or a fail.
      const started = await getExecution(executionId, personaId);
      const exec = await awaitExecutionResult(started, personaId, { isCancelled: () => unmountedRef.current });
      if (unmountedRef.current) return;

      const result: TestResult = exec
        ? {
            status: exec.status === 'completed' ? 'pass' : 'fail',
            durationMs: exec.duration_ms,
            costUsd: exec.cost_usd,
            error: exec.error_message ?? undefined,
          }
        : {
            // Still going when the wait budget ran out: not a pass, and its
            // cost is not recorded yet - null, never 0.
            status: 'fail',
            durationMs: null,
            costUsd: null,
            error: getActiveTranslations().errors.stream_timeout,
          };

      setTests((prev) => ({
        ...prev,
        [deploymentId]: { running: false, result },
      }));

      // Auto-dismiss after 15s
      timers.current[deploymentId] = setTimeout(() => {
        setTests((prev) => {
          const next = { ...prev };
          delete next[deploymentId];
          return next;
        });
      }, RESULT_DISPLAY_MS);
    } catch (err) {
      // An IPC rejection is usually a plain AppError object, not an Error:
      // `String(err)` painted it as "[object Object]" and no door saw it.
      silentCatch('features/agents/sub_deployment/useDeploymentTest:run')(err);
      setTests((prev) => ({
        ...prev,
        [deploymentId]: {
          running: false,
          result: {
            status: 'fail',
            durationMs: null,
            // The run never happened, so its cost was never recorded - null,
            // per the TestResult contract, not 0 ("free").
            costUsd: null,
            error: extractMessage(err),
          },
        },
      }));

      timers.current[deploymentId] = setTimeout(() => {
        setTests((prev) => {
          const next = { ...prev };
          delete next[deploymentId];
          return next;
        });
      }, RESULT_DISPLAY_MS);
    } finally {
      runningRef.current.delete(deploymentId);
    }
  }, []);

  const dismissResult = useCallback((deploymentId: string) => {
    if (timers.current[deploymentId]) {
      clearTimeout(timers.current[deploymentId]);
    }
    setTests((prev) => {
      const next = { ...prev };
      delete next[deploymentId];
      return next;
    });
  }, []);

  return { tests, runTest, dismissResult };
}
