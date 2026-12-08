import { useCallback, useEffect, useMemo, useRef } from 'react';
import * as credApi from '@/api/vault/credentials';
import { testCredentialDesignHealthcheck, type CredentialDesignHealthcheckResult } from '@/api/overview/healthcheckApi';
import type { HealthProbeState } from '@/lib/bindings/HealthProbeState';
import { isHealthVerdict } from '@/lib/credentials/healthState';
import { encryptWithSessionKey } from '@/lib/utils/platform/crypto';
import { toCredentialMetadata } from '@/lib/types/types';
import { useVaultStore } from "@/stores/vaultStore";
import { createModuleCache, useModuleSubscription } from '@/hooks/utility/data/useModuleSubscription';
import { silentCatch, extractMessage } from '@/lib/silentCatch';

// -- Types -------------------------------------------------------------

/**
 * Health result storage contract
 *
 * Health results exist in three layers with the following priority:
 *
 * 1. **Module cache** (authoritative for the current session)
 *    `resultCache` -- a module-level `ModuleCache<string, HealthResult>`.
 *    Populated by `checkStored`, `checkPreview`, `checkDesign`, or `setResult`.
 *    Cleared on page reload. This is the source of truth when present.
 *
 * 2. **Credential metadata** (persisted, possibly stale)
 *    `credential.healthcheck_last_success` / `healthcheck_last_message` /
 *    `healthcheck_last_tested_at` -- written by `checkStored` via
 *    `patchCredentialMetadata` after each healthcheck. Survives reloads.
 *    Used as a fallback in `CredentialCard` when the module cache has
 *    no entry for that credential ID.
 *
 * 3. **Zustand credentialSlice** (pass-through, not authoritative)
 *    `credentialSlice.healthcheckCredential` calls the API but does NOT
 *    cache the result. It exists for one-off calls from non-hook code.
 *    Consumers should prefer `useCredentialHealth` for cached results.
 *
 * When `CredentialCard` falls back to persisted metadata, it marks the
 * result with `isStale: true` so the UI can show a staleness indicator.
 */

export interface HealthResult {
  success: boolean;
  message: string;
  /** Typed probe state (wave 9), mirroring the backend `HealthProbeState`:
   *  verified | unverifiable | failed | unreachable. Absent on
   *  legacy/persisted results — consumers fall back to `success`. */
  state?: HealthProbeState | null;
  /** Only populated for design-flow healthchecks */
  healthcheckConfig?: Record<string, unknown> | null;
  lastSuccessfulTestAt?: string | null;
  /** True when this result was loaded from persisted metadata rather than a live check. */
  isStale?: boolean;
}

type CredentialHealthPreviewTarget = {
  mode: 'preview';
  serviceType?: string | null;
};

type CredentialHealthTarget = string | CredentialHealthPreviewTarget;

// -- Shared module-level caches ---------------------------------------

// Keyed by credential id (plus preview pseudo-keys), so its key space grows
// with the vault and has no ceiling of its own -- it must carry one. 256 is
// far above any realistic on-screen working set, so the bound is invisible in
// practice and only stops unbounded process-lifetime growth.
const resultCache = createModuleCache<string, HealthResult>({ maxSize: 256 });
const loadingRefCounts = new Map<string, number>();

function beginLoading(key: string) {
  loadingRefCounts.set(key, (loadingRefCounts.get(key) ?? 0) + 1);
}

function endLoading(key: string) {
  const next = (loadingRefCounts.get(key) ?? 0) - 1;
  if (next <= 0) loadingRefCounts.delete(key);
  else loadingRefCounts.set(key, next);
}

// -- Hook --------------------------------------------------------------

/**
 * Unified credential health service.
 *
 * All healthcheck results are cached in a shared `ModuleCache<string, HealthResult>`
 * so that any component reading the same key sees the same data without
 * redundant API calls. Pass either:
 * - a credential ID string for stored credentials, or
 * - `{ mode: 'preview', serviceType }` for ephemeral preview checks.
 */
export function useCredentialHealth(target: CredentialHealthTarget) {
  const targetMode = typeof target === 'string' ? 'stored' : target.mode;
  const key = useMemo(() => {
    if (typeof target === 'string') return target;
    return `preview:${target.serviceType ?? '_none'}`;
  }, [target]);

  const previousPreviewKeyRef = useRef<string | null>(null);

  // Preview health entries are ephemeral; clear old keys when switching connector.
  useEffect(() => {
    if (targetMode !== 'preview') return;
    const prevKey = previousPreviewKeyRef.current;
    if (prevKey && prevKey !== key) {
      resultCache.delete(prevKey);
    }
    previousPreviewKeyRef.current = key;
    resultCache.notify();

    return () => {
      resultCache.delete(key);
      resultCache.notify();
    };
  }, [key, targetMode]);

  // Track in-flight checks so we can clean up orphaned refcounts on unmount.
  const inflightRef = useRef(0);
  // Set on unmount so an in-flight check's `finally` doesn't resurrect a
  // preview-mode cache entry the cleanup effect already deleted (the entry
  // would then survive with nothing left mounted to ever clear it).
  const unmountedRef = useRef(false);

  useEffect(() => {
    unmountedRef.current = false;
    return () => {
      unmountedRef.current = true;
      // On unmount, if any checks are still in-flight, their finally blocks
      // will eventually decrement. But if the component is destroyed due to
      // an uncaught error boundary, force-clear to prevent stuck loading.
      if (inflightRef.current > 0) {
        const count = loadingRefCounts.get(key) ?? 0;
        const corrected = count - inflightRef.current;
        if (corrected <= 0) loadingRefCounts.delete(key);
        else loadingRefCounts.set(key, corrected);
        inflightRef.current = 0;
      }
    };
  }, [key]);

  const result = useModuleSubscription(resultCache, key) ?? null;
  const isHealthchecking = (loadingRefCounts.get(key) ?? 0) > 0;

  /** Generic async check: sets loading, runs fn, caches result. */
  const check = useCallback(async (fn: () => Promise<HealthResult>) => {
    beginLoading(key);
    inflightRef.current += 1;
    resultCache.delete(key);
    resultCache.notify();
    try {
      const r = await fn();
      // If a preview-mode key was already torn down by the unmount cleanup,
      // don't resurrect it — nothing remains mounted to ever clear it again.
      if (!(targetMode === 'preview' && unmountedRef.current)) {
        resultCache.set(key, r);
      }
    } catch (e) {
      if (!(targetMode === 'preview' && unmountedRef.current)) {
        resultCache.set(key, {
          success: false,
          // invokeWithTimeout rejects with a serialized AppError object, never
          // an Error, so an instanceof ladder dropped every backend reason.
          message: extractMessage(e) || 'Healthcheck failed',
          // A throw at the IPC boundary means no probe verdict was ever
          // produced: the command timed out, the machine is offline, the
          // transport died. That is `unreachable`, NOT `failed` -- a rejected
          // key answers, and this did not. Recording it as `failed` is how one
          // offline moment painted a whole vault of good credentials red.
          state: 'unreachable',
        });
      }
    } finally {
      endLoading(key);
      inflightRef.current = Math.max(0, inflightRef.current - 1);
      resultCache.notify();
    }
  }, [key, targetMode]);

  /**
   * Check a stored credential by ID. Also persists the result into
   * credential metadata and updates the Zustand store.
   */
  const checkStored = useCallback(async () => {
    await check(async () => {
      const hcResult = await credApi.healthcheckCredential(key);

      // Persist healthcheck metadata on the credential -- but only when the
      // probe actually reached a verdict. `unreachable` is not one: writing
      // `healthcheck_last_success: false` for a connect/DNS/timeout failure is
      // what let a laptop that was briefly offline mark every stored key
      // broken until each one happened to be probed again.
      const credentials = useVaultStore.getState().credentials;
      const cred = credentials.find((c) => c.id === key);
      if (cred && isHealthVerdict(hcResult.state)) {
        const nowIso = new Date().toISOString();
        const patch: Record<string, unknown> = {
          healthcheck_last_success: hcResult.success,
          healthcheck_last_message: hcResult.message,
          healthcheck_last_tested_at: nowIso,
          // The typed token, so readCredentialHealthState can tell
          // "stored but uncheckable" from "checked and passing".
          healthcheck_last_state: hcResult.state,
        };
        if (hcResult.success) patch.healthcheck_last_success_at = nowIso;

        // Persisting is bookkeeping, not part of the verdict: a failed patch
        // (DB busy, IPC timeout) must not throw into `check`'s catch, which
        // would repaint a probe that answered as `unreachable`.
        try {
          const updatedRaw = await credApi.patchCredentialMetadata(key, patch);
          const updated = toCredentialMetadata(updatedRaw);
          useVaultStore.setState((s) => ({
            credentials: s.credentials.map((c) => (c.id === key ? updated : c)),
          }));
        } catch (err) {
          silentCatch('useCredentialHealth:persistVerdict')(err);
        }
      }

      return hcResult;
    });
  }, [key, check]);

  /** Check unsaved credential values against a known service type. */
  const checkPreview = useCallback(async (serviceType: string, fieldValues: Record<string, string>) => {
    await check(async () => {
      const encrypted = await encryptWithSessionKey(JSON.stringify(fieldValues));
      return await credApi.healthcheckCredentialPreview(serviceType, encrypted);
    });
  }, [check]);

  /** Design-flow healthcheck via `testCredentialDesignHealthcheck`. */
  const checkDesign = useCallback(async (
    instruction: string,
    connector: Record<string, unknown>,
    values: Record<string, string>,
  ) => {
    await check(async () => {
      const response: CredentialDesignHealthcheckResult =
        await testCredentialDesignHealthcheck(instruction, connector, values);
      const entry: HealthResult = {
        success: response.success,
        message: response.message,
        // The verdict: a skipped probe is `unverifiable` and a transport
        // error `unreachable`, neither of which is the `failed` that
        // `success: false` alone resolves to.
        state: response.state,
      };
      if (response.healthcheck_config && (response.healthcheck_config as Record<string, unknown>).skip !== true) {
        entry.healthcheckConfig = response.healthcheck_config;
        if (response.success) {
          entry.lastSuccessfulTestAt = new Date().toLocaleTimeString();
        }
      }
      return entry;
    });
  }, [check]);

  /** Directly set a result (e.g. from an OAuth callback). */
  const setResult = useCallback((r: HealthResult | null) => {
    if (r) resultCache.set(key, r);
    else resultCache.delete(key);
    resultCache.notify();
  }, [key]);

  /** Clear the cached result for this key. */
  const invalidate = useCallback(() => {
    resultCache.delete(key);
    resultCache.notify();
  }, [key]);

  return {
    result,
    isHealthchecking,
    check,
    checkStored,
    checkPreview,
    checkDesign,
    setResult,
    invalidate,
  };
}

// -- Static helpers (read cache without subscribing) -------------------

/** Write a result into the shared module cache (e.g. from bulk healthcheck). */
export function setHealthResultStatic(key: string, result: HealthResult): void {
  resultCache.set(key, result);
  resultCache.notify();
}
